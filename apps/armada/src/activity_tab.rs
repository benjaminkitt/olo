//! The Activity tab: what concerns the person in the tree shown, newest first, as the host's
//! daemon keeps it (`olo_armada_proto::activity`): files an agent sent, pins added, changed
//! or removed, what an agent asks of them (an approval, a question, a decision), an agent
//! stopped on a failure or out of quota, a failed job, a top-level agent waiting for them.
//! Each item says where it stands now (answered, removed). What the person has seen and
//! archived is kept by the host, theirs alone, so their other computers agree; where this
//! app saved a file is this computer's own ([`Saved`]).
//!
//! The list is asked for when the tree is shown, and again (once, a moment after) when the
//! daemon tells of something that may change it: nothing is asked while nothing happens.
//! Shown in front, what it lists is seen: the tab's count goes, and the items new to the
//! person keep their dot until they leave the tab. A host whose daemon is older has no
//! Activity: its files are listed alone, by what it does have (`DeliveryList`), and a line
//! says so.

use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use olo_armada_proto::activity::{
    ACTIVITY_PAGE_MAX, ActivityCounts, ActivityFind, ActivityItem, ActivityKind, ActivityPage, ActivityReading, ActivitySort, ActivitySortBy, ActivityState, ActivityTarget, FIND_KEYS, FIND_MOST,
    NoSearch, PinCounted, act, activity_of,
};
use olo_armada_proto::files::{Delivery, DeliveryKind};
use olo_armada_proto::{DaemonStatus, Request, ResponseData};
use olo_kit::menu::Menu;
use olo_kit::search::{Facet, FilterBar, SearchEvent, SearchField, search_field};
use olo_kit::widgets::{Button, Cell, Column, ColumnListView, ListModel, StringView};
use olo_kit::{Cx, Element, FontWeight, InteractiveElement as _, IntoElement as _, Painter, ParentElement as _, SharedString, Styled as _, View as _, div, metrics as m, px, style, theme};
use olo_kit_base::files::format_size;

use crate::activity_marks::{self, Marks};
use crate::arrivals::Arrival;
use crate::saving::{self, Progress, save_folder, save_items};
use crate::transport::ArmadaConn;
use crate::{ArmadaApp, MainTab, Msg, WARNING_AMBER};

#[cfg(test)]
thread_local! {
    static FOLLOW_UP_ROW_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// How long after the daemon tells of something the list is asked for again: what comes
/// together (a burst of a pin's data, an approval and its answer) is one asking.
const GATHER: Duration = Duration::from_millis(400);

/// A page of the list: more rows than a tall window shows; the rest are asked for as the
/// list is scrolled to its end.
const PAGE: u32 = 100;

/// What the list shows: its filter's choices, in the menu's order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Filter {
    #[default]
    All,
    Files,
    Pins,
    WantsYou,
    AgentsAndJobs,
    /// Every message: people's, the agents' replies, and those between agents.
    Messages,
    /// What people did (the person's own too).
    People,
    Archived,
}

const FILTER_COMMANDS: [&str; 8] = ["activity.all", "activity.files", "activity.pins", "activity.wants", "activity.jobs", "activity.messages", "activity.people", "activity.archived"];

impl Filter {
    const ALL: [Filter; 8] = [Filter::All, Filter::Files, Filter::Pins, Filter::WantsYou, Filter::AgentsAndJobs, Filter::Messages, Filter::People, Filter::Archived];

    fn label(self) -> &'static str {
        match self {
            Filter::All => "All",
            Filter::Files => "Files",
            Filter::Pins => "Pins",
            Filter::WantsYou => "Wants You",
            Filter::AgentsAndJobs => "Agents & Jobs",
            Filter::Messages => "Messages",
            Filter::People => "People",
            Filter::Archived => "Archived",
        }
    }

    /// Its value in a search's `kind:` (none: every kind).
    fn kind_word(self) -> Option<&'static str> {
        match self {
            Filter::All => None,
            Filter::Files => Some("files"),
            Filter::Pins => Some("pins"),
            Filter::WantsYou => Some("wants-you"),
            Filter::AgentsAndJobs => Some("agents"),
            Filter::Messages => Some("messages"),
            Filter::People => Some("people"),
            Filter::Archived => Some("archived"),
        }
    }

    /// The choice a search's `kind:` makes of `kinds` and the archived, where it makes one
    /// of them (`kind:files,pins` makes none).
    fn of(kinds: &[ActivityKind], archived: bool) -> Option<Filter> {
        // (In any order: `kind:jobs,agents` is Agents & Jobs.)
        let same = |of: Vec<ActivityKind>| of.len() == kinds.len() && of.iter().all(|k| kinds.contains(k));
        Filter::ALL.into_iter().find(|f| same(f.kinds()) && (*f == Filter::Archived) == archived)
    }

    /// The kinds the daemon is asked for (none: every kind).
    fn kinds(self) -> Vec<ActivityKind> {
        match self {
            Filter::All | Filter::Archived => Vec::new(),
            Filter::Files => vec![ActivityKind::File],
            Filter::Pins => vec![ActivityKind::Pin],
            Filter::WantsYou => vec![ActivityKind::WantsYou],
            Filter::AgentsAndJobs => vec![ActivityKind::Agent, ActivityKind::Job],
            Filter::Messages => vec![ActivityKind::Message],
            Filter::People => vec![ActivityKind::People],
        }
    }

    /// Those a host has whose daemon says `status`: an older one keeps no messages.
    fn of_host(status: Option<&DaemonStatus>) -> impl Iterator<Item = Filter> {
        let replies = status.is_some_and(|s| s.replies);
        Filter::ALL.into_iter().filter(move |f| *f != Filter::Messages || replies)
    }
}

/// An event number belongs to one visit to one host and project.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct PendingItem {
    pub(super) seq: u64,
    since: u64,
    /// A conversation link can ask for more pages to find a message.
    seek: bool,
}

/// The Activity tab's own state, kept by the window.
pub struct ActivityPane {
    /// The tree and host these items are of (the host as the app keys it).
    pub tree_id: Option<String>,
    pub host: String,
    /// The items the filter shows, newest first, as the daemon last answered (older pages
    /// put after); and the page's counts.
    pub items: Vec<ActivityItem>,
    language: &'static str,
    // Only translated rows on the current page need their original
    // line for a later language change, including rows from older hosts.
    original: BTreeMap<u64, String>,
    pub unseen: u32,
    pub total: u32,
    pub more: bool,
    /// Answered at least once for this tree.
    pub listed: bool,
    /// The newest event listed: what comes after it, unseen, is said in a note.
    pub newest: u64,
    /// The search as typed (words, `kind:`, `by:`, `when:`, `is:`), kept with the window:
    /// the list is what it finds. Its field, and the first of its filters' menus.
    pub query: String,
    pub search: olo_kit::Child<SearchField>,
    /// The field holds a search too long to ask for ([`TooLong`]): `query` stays the last one
    /// asked, and so does what is listed.
    pub too_long: bool,
    pub first_filter: olo_kit::FocusHandle,
    /// The whole history's counts as the host last said them: what the filters show beside
    /// their values and the heading's "8 of 340". None from an older host, and till this one
    /// has counted its older items; while it counts them again, the last ones stay.
    pub counts: Option<ActivityCounts>,
    /// The last search found more than it lists: "the newest 5,000 found".
    pub capped: bool,
    /// The host was still storing its older history's words as it searched them: "8 found so
    /// far". Asked again as it says it is done.
    pub so_far: bool,
    /// Which list is wanted: another once the project, the search, or an item by the person's
    /// own mark has changed. An answer to what was asked before that is let go.
    pub(crate) wanted: u64,
    /// The first of them of the project shown: an answer to an earlier one is another's.
    since: u64,
    /// The search changed since the list was last asked for: the next asks for a page, not
    /// as many as are listed.
    restart: bool,
    pub list: ListModel,
    /// What is selected, by item (its newest event's seq): the rows move as items come.
    pub selected: BTreeSet<u64>,
    /// Each name under Who, once, and whether it is a person's (drawn after their mark):
    /// the column is as wide as the longest.
    pub who_names: BTreeSet<(String, bool)>,
    /// Items unseen when the tab was last shown in front: drawn new until it is left.
    pub fresh: Looked,
    /// The page needs a first look when it comes out from behind the sidebar.
    look_on_reveal: bool,
    /// Marks the person put on items by a command, on their way to their hosts; and what is
    /// said as each is answered, by the host and project it is of, in the order they were
    /// made.
    marking: Marks,
    marks: BTreeMap<activity_marks::Of, VecDeque<String>>,
    /// How many were made.
    marked: u64,
    /// The files being opened by Open File, whose items are read once they are.
    opening: Vec<Weak<Opening>>,
    /// An item to select once it is listed (a note pressed).
    pub(super) want: Option<PendingItem>,
    /// Remove File… asked of these files (their ids), waiting for the person's word.
    pub confirm: Option<Vec<String>>,
    /// A transfer can outlive the visit that started it. Each host has its own.
    pub saving: Vec<Saving>,
    save_check: Option<SaveCheck>,
    presence_pending: BTreeMap<(SavedKey, u64), bool>,
    pub saved: Saved,
    /// When the list was last answered ("Checked 14:02").
    pub checked: Option<chrono::NaiveTime>,
    /// A list asked for and not answered; another wanted once it is; one due to be asked.
    pub asking: bool,
    /// How many times it was asked for: one at a time, so the one that comes is the last.
    pub asks: u64,
    pub again: bool,
    pub due: bool,
    /// The host's daemon is older, with no Activity: its files listed alone.
    pub older: bool,
    /// The host is still reading its older history, once after an update: nothing is
    /// listed till it has, and how far it has come is said.
    pub reading: Option<ActivityReading>,
    /// The order the person chose for the list by its columns, the same for every project
    /// and kept with the window, as the Jobs view's is: none, newest first (the host's own).
    pub sort: Option<ActivitySort>,
    /// The list's columns as last laid out, by key: what its sort's column is.
    pub columns: Vec<&'static str>,
    /// A sort just chosen, till the list comes in its order: the item it follows (the one
    /// the keyboard is on, else the first selected), asked for till it is listed and shown
    /// then; none, the list shown from its top.
    pub resort: Option<Option<u64>>,
    /// The split pane under the list showing the selected item's preview, kept apart from
    /// Status's reader split.
    pub split: olo_kit::widgets::Split,
    /// Preview pane views and bounded caches for files, details and job output.
    pub preview: crate::activity_preview::ActivityPreview,
}

impl ActivityPane {
    /// How many saved files a worker is checking now.
    #[cfg(test)]
    pub(crate) fn checks_under_way(&self) -> usize {
        self.presence_pending.len()
    }

    /// Its pane, keeping where it saved each item in `saved_at`, and the search the window
    /// kept (`query`).
    pub fn new(saved_at: PathBuf, sort: Option<ActivitySort>, split_kept: Option<(f32, bool)>, query: String, cx: &mut Cx<ArmadaApp>) -> Self {
        let split = olo_kit::widgets::Split::new(crate::activity_preview::PREVIEW_HEIGHT, crate::activity_preview::PREVIEW_LEAST)
            .restored(split_kept.map(|(h, _)| h), split_kept.is_some_and(|(_, away)| away));
        let search = search_field(cx, "Search: words, kind:, by:");
        search.update(cx, |s, cx| s.set_text(query.clone(), cx));
        cx.subscribe(&search, |app: &mut ArmadaApp, e: &SearchEvent, cx| {
            if let SearchEvent::Changed = e {
                app.message(Msg::Activity(ActivityMsg::Searched), cx);
            }
        });
        ActivityPane {
            tree_id: None,
            host: String::new(),
            items: Vec::new(),
            language: olo_kit::words::current().code,
            original: BTreeMap::new(),
            who_names: BTreeSet::new(),
            unseen: 0,
            total: 0,
            more: false,
            listed: false,
            newest: 0,
            query,
            search,
            too_long: false,
            first_filter: Default::default(),
            counts: None,
            capped: false,
            so_far: false,
            wanted: 0,
            since: 0,
            restart: false,
            list: ListModel::new(true),
            selected: BTreeSet::new(),
            fresh: Looked::default(),
            look_on_reveal: false,
            marking: Marks::default(),
            marks: BTreeMap::new(),
            marked: 0,
            opening: Vec::new(),
            want: None,
            confirm: None,
            saving: Vec::new(),
            save_check: None,
            presence_pending: BTreeMap::new(),
            saved: Saved::opening(saved_at, cx),
            checked: None,
            asking: false,
            asks: 0,
            again: false,
            due: false,
            older: false,
            reading: None,
            sort,
            columns: Vec::new(),
            resort: None,
            split,
            preview: crate::activity_preview::ActivityPreview::new(cx),
        }
    }
}

/// The list's own order: newest first.
const NEWEST: ActivitySort = ActivitySort { by: ActivitySortBy::When, up: false };

/// The column of the list an order is by, by its key.
fn column_of(by: ActivitySortBy) -> &'static str {
    match by {
        ActivitySortBy::When => "When",
        ActivitySortBy::Who => "Who",
        ActivitySortBy::What => "What",
    }
}

/// What a list was asked for: which was wanted ([`ActivityPane::wanted`]) and the order it was
/// asked in; the page after those listed, to be put after them, where `past`; the first page
/// alone of a search just changed, where `restart`; and the rows said to be drawn new still
/// ([`ArmadaApp::activity_still_new`]).
#[derive(Clone, Debug)]
pub struct Asked {
    pub wanted: u64,
    pub sort: Option<ActivitySort>,
    pub past: bool,
    pub restart: bool,
    pub fresh: Vec<u64>,
}

/// The rows the person has looked at since they came to the tab, drawn new till they leave
/// it, in the order they were looked at: the last [`FIND_MOST`], as many as one list has and
/// as a search by `is:` is told of. A row that goes is drawn read, and no search takes it for
/// new.
#[derive(Default)]
pub struct Looked {
    order: VecDeque<u64>,
    rows: HashSet<u64>,
}

impl Looked {
    pub(crate) fn contains(&self, seq: &u64) -> bool {
        self.rows.contains(seq)
    }

    /// `rows` looked at now, together: past the most kept, those looked at longest ago go
    /// first, and of rows looked at together the oldest.
    fn look(&mut self, mut rows: Vec<u64>) {
        rows.sort_unstable();
        self.forget(&rows);
        self.rows.extend(&rows);
        self.order.extend(rows);
        while self.order.len() > FIND_MOST
            && let Some(first) = self.order.pop_front()
        {
            self.rows.remove(&first);
        }
    }

    /// `rows` drawn new no longer.
    fn forget(&mut self, rows: &[u64]) {
        let had = self.rows.len();
        for seq in rows {
            self.rows.remove(seq);
        }
        if self.rows.len() < had {
            self.order.retain(|seq| self.rows.contains(seq));
        }
    }

    fn clear(&mut self) {
        *self = Looked::default();
    }

    /// Each, oldest first.
    fn sorted(&self) -> Vec<u64> {
        let mut rows: Vec<u64> = self.order.iter().copied().collect();
        rows.sort_unstable();
        rows
    }
}

/// What the list asks of the host for the search typed ([`ArmadaApp::activity_shown`]):
/// the kinds and whether the archived, by its `kind:`; and the whole search, where it asks
/// for anything and the host searches its whole history.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Shown {
    pub kinds: Vec<ActivityKind>,
    pub archived: bool,
    pub find: Option<ActivityFind>,
}

/// Whether a host whose daemon says `status` searches Activity's whole history.
pub(crate) fn searches(status: Option<&DaemonStatus>) -> bool {
    status.is_some_and(|s| s.activity && s.activity_search)
}

/// The order `chosen` as a host whose daemon says `status` lists in it: none, newest first,
/// where it sorts nothing.
pub(crate) fn order_on(chosen: Option<ActivitySort>, status: Option<&DaemonStatus>) -> Option<ActivitySort> {
    chosen.filter(|_| status.is_some_and(|s| s.activity && s.activity_sort))
}

impl Shown {
    /// What search `query` shows at `now` of a host whose daemon says `status`.
    pub(crate) fn of(query: &str, status: Option<&DaemonStatus>, now: i64) -> Shown {
        let find = find_of(query, now).unwrap_or_default();
        Shown { kinds: find.kinds.clone(), archived: find.archived, find: (!find.is_empty() && searches(status)).then_some(find) }
    }

    /// Whether it shows less than the whole list: a kind, the archived, or a search.
    pub(crate) fn narrows(&self) -> bool {
        !self.kinds.is_empty() || self.archived || self.find.is_some()
    }

    /// Whether it is a search for more than kinds: words, who, when, or what is new.
    fn searches(&self) -> bool {
        self.find.as_ref().is_some_and(|f| !f.only_kinds())
    }
}

/// The search that shows `filter` alone (a place an older build kept, by its filter).
pub(crate) fn query_of(filter: Filter) -> String {
    filter.kind_word().map(|k| format!("kind:{k}")).unwrap_or_default()
}

/// A search with more words and filters than the host takes, or one of them too long.
#[derive(Debug)]
pub(crate) struct TooLong;

/// The search `query` as the host takes it, on this computer's clock at `now`: the parts it
/// can't take (`when:soon`, `-kind:files`) left out, as the field draws them in red; none of it
/// where it is too long.
fn find_of(query: &str, now: i64) -> Result<ActivityFind, TooLong> {
    let offset_at = |at: i64| chrono::DateTime::from_timestamp_millis(at).map_or(0, |t| i64::from(t.with_timezone(&chrono::Local).offset().local_minus_utc()));
    let parse = |text: &str| ActivityFind::parse(text, now, offset_at);
    parse(query).or_else(|_| {
        let tokens = olo_kit::search::tokens(query, FIND_KEYS);
        let kept: Vec<&str> = tokens.iter().map(|t| &query[t.range.clone()]).filter(|t| !matches!(parse(t), Err(NoSearch::Unknown(_)))).collect();
        match parse(&kept.join(" ")) {
            Ok(find) => Ok(find),
            Err(NoSearch::TooLong(_)) => Err(TooLong),
            Err(NoSearch::Unknown(_)) => Ok(ActivityFind::default()),
        }
    })
}

/// What an older host can't do, said in a menu or a tip as Olo to update.
#[derive(Clone, Copy, Debug)]
enum OlderHost {
    Search,
    Mark,
    Reference,
}

/// Where the Item menu is shown: on the menu bar, over a row, or from the footer's More.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ItemPlace {
    Bar,
    Row,
    More,
}

/// Items being saved: how far, and the way to stop.
pub struct Saving {
    pub(crate) host: String,
    pub(crate) picture: Option<olo_kit::Messenger<crate::picture_window::PictureMsg>>,
    pub stop: Arc<AtomicBool>,
    pub progress: Progress,
}

#[derive(Clone, Debug)]
pub(crate) struct FileVisit {
    host: String,
    project: u64,
    /// What Open File was asked of.
    opening: Option<Arc<Opening>>,
}

/// The items kept unread as Open File was asked of their files: read once the file is open,
/// wherever the person has gone since, but for those they mark unread again meanwhile.
#[derive(Debug)]
pub(crate) struct Opening {
    of: activity_marks::Of,
    conn: Weak<ArmadaConn>,
    rows: Mutex<Vec<OpeningRow>>,
}

#[derive(Clone, Debug)]
struct OpeningRow {
    file: String,
    seq: u64,
    seqs: Vec<u64>,
}

struct SaveCheck {
    id: u64,
    picture: Option<SavedKey>,
    conn: Weak<ArmadaConn>,
    project: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FileAction {
    Save,
    Open,
    Show,
    OpenRow,
}

#[derive(Clone, Debug)]
pub(crate) struct CheckedFile {
    item: String,
    delivery: Option<Delivery>,
    saved: Option<(SavedProbe, bool)>,
}

#[derive(Clone, Debug)]
pub(crate) enum SavingEnd {
    Saved(PathBuf),
    Stopped,
    Failed(String),
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum PinsSeen {
    Activity,
    AgentPins(u64),
}

#[derive(Clone, Debug)]
pub enum ActivityMsg {
    /// The list asked for again now (its gathering's moment up).
    Ask,
    /// The daemon's answer, on the connection asked, to what was asked.
    Listed(Weak<ArmadaConn>, Asked, Result<ActivityPage, String>),
    /// A column's title clicked: the list sorted by it (again: the other way).
    Sorted,
    Filter(usize),
    /// The search's text changed (typed, or a filter chosen).
    Searched,
    /// A command of the Item menu chosen over a row or from the footer's More: done where
    /// that menu, made again, has it on.
    Command(ItemPlace, String),
    /// Mark as Read (true) or Mark as Unread (false), of what is selected.
    MarkRead(bool),
    CopyReference,
    SelectNone,
    Picked,
    /// A row opened (a double click, Return): a file saved, or opened once saved; anything
    /// else shown where it is.
    Opened(usize),
    /// A row's own menu asked for (a right click), where.
    Context(usize, olo_kit::Point<olo_kit::Pixels>),
    Save,
    SaveAll,
    Open,
    ShowInFolder,
    PathsChecked(Vec<(SavedProbe, bool)>),
    FilesChecked(FileVisit, Option<u64>, FileAction, Vec<CheckedFile>),
    /// The files opened, by their ids, and why one couldn't be.
    FilesOpened(FileVisit, Vec<String>, Result<(), String>),
    Archive(bool),
    RemoveFiles,
    ConfirmRemove,
    CancelRemove,
    Progress(Arc<AtomicBool>, Progress),
    Stop(Arc<AtomicBool>),
    /// The index read on a worker while the window opened.
    PathsLoaded(SavedWriter, SavedPaths),
    /// One file saved and recorded, as the rest go on.
    Saved(SavedReceipt),
    /// Saving ended, with the actual folder used or why it stopped short.
    SavingEnded(Arc<AtomicBool>, SavingEnd),
    /// The host's answer to a removal or to marks put on as the person looks, what to say of
    /// it, and which telling of pins seen it answers ([`ArmadaApp::pins_told`]).
    Done(u64, Result<(), String>, String, Option<PinsSeen>),
    /// A host's answer to the first of a project's marks on their way.
    Marked((String, String), Result<(), String>),
    /// The preview split divider was dragged or double-clicked.
    SplitMoved,
    /// An async preview load finished or a picture preview was clicked.
    Preview(crate::activity_preview::PreviewMsg),
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct SavedKey {
    pub host: String,
    pub tree: String,
    pub item: String,
}

fn next_check() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

#[derive(Clone, Debug)]
pub(crate) struct SavedProbe {
    key: SavedKey,
    path: PathBuf,
    pub(crate) revision: u64,
    order: u64,
}

impl SavedProbe {
    pub(crate) fn new(key: SavedKey, path: PathBuf, revision: u64) -> Self {
        Self { key, path, revision, order: next_check() }
    }

    pub(crate) fn check(&self) -> bool {
        crate::picture_window::picture_is_file(&self.path)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

#[derive(Clone, Debug, Default)]
struct Presence {
    missing: bool,
    confirmed: u64,
    passive: u64,
    fence: u64,
    change: u64,
}

#[derive(Clone, Debug)]
pub(crate) struct SavedReceipt {
    key: SavedKey,
    path: PathBuf,
    revision: u64,
}

/// Keep the original JSON strings for UTF-8 paths. A Downloads folder can also have
/// a name that only round-trips as Unix bytes.
#[derive(Clone, Debug)]
struct SavedPath(PathBuf);

impl serde::Serialize for SavedPath {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use std::os::unix::ffi::OsStrExt as _;
        match self.0.to_str() {
            Some(text) => serializer.serialize_str(text),
            None => serializer.serialize_bytes(self.0.as_os_str().as_bytes()),
        }
    }
}

impl<'de> serde::Deserialize<'de> for SavedPath {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use std::os::unix::ffi::OsStringExt as _;
        #[derive(serde::Deserialize)]
        #[serde(untagged)]
        enum Name {
            Text(String),
            Bytes(Vec<u8>),
        }
        Ok(Self(match Name::deserialize(deserializer)? {
            Name::Text(text) => text.into(),
            Name::Bytes(bytes) => std::ffi::OsString::from_vec(bytes).into(),
        }))
    }
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct SavedPaths {
    #[serde(default)]
    hosts: BTreeMap<String, BTreeMap<String, BTreeMap<String, SavedPath>>>,
}

impl SavedPaths {
    fn read(path: &Path) -> std::io::Result<Self> {
        use std::os::unix::fs::OpenOptionsExt as _;
        #[cfg(test)]
        crate::picture_window::saved_io_test::reach(path);
        let file = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(path)?;
        if !file.metadata()?.is_file() {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
        serde_json::from_reader(std::io::BufReader::new(file)).map_err(std::io::Error::other)
    }

    fn put(&mut self, key: &SavedKey, path: PathBuf) {
        self.hosts.entry(key.host.clone()).or_default().entry(key.tree.clone()).or_default().insert(key.item.clone(), SavedPath(path));
    }
}

/// The window's in-memory index of saved files.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Saved {
    /// Where it is kept (the window's, [`crate::config::AppFiles`]).
    #[serde(skip)]
    path: PathBuf,
    #[serde(flatten)]
    paths: SavedPaths,
    #[serde(skip)]
    revisions: BTreeMap<SavedKey, u64>,
    #[serde(skip)]
    presence: BTreeMap<SavedKey, Presence>,
    #[serde(skip)]
    writer: OnceLock<SavedWriter>,
}

impl Saved {
    /// Its file in the state folder `state` (`olo_kit::state_dir()`, the account's).
    pub(crate) fn file_in(state: &Path) -> PathBuf {
        state.join("armada").join("saved.json")
    }

    fn opening(path: PathBuf, cx: &mut Cx<ArmadaApp>) -> Self {
        let saved = Self { path, ..Self::default() };
        let writer = saved.writer();
        cx.work(
            move || {
                let paths = writer.file().paths.clone();
                (writer, paths)
            },
            |(writer, paths)| Msg::Activity(ActivityMsg::PathsLoaded(writer, paths)),
        );
        saved
    }

    #[cfg(test)]
    fn load_at(path: PathBuf) -> Self {
        let mut saved = Self { path, ..Self::default() };
        saved.paths = saved.writer().file().paths.clone();
        saved
    }

    fn loaded(&mut self, writer: SavedWriter, mut paths: SavedPaths) -> bool {
        if paths.hosts.is_empty() || self.writer.get().is_none_or(|current| !Arc::ptr_eq(&current.0, &writer.0)) {
            return false;
        }
        // A receipt can reach the window before the startup read does.
        for key in self.revisions.keys() {
            if let Some(path) = self.get(&key.host, &key.tree, &key.item) {
                paths.put(key, path.clone());
            }
        }
        self.paths = paths;
        true
    }

    /// The save workers share a writer. The looper uses its own copy of the paths.
    pub(crate) fn writer(&self) -> SavedWriter {
        self.writer.get_or_init(|| SavedWriter(Arc::new(Mutex::new(SavedFile { path: self.path.clone(), paths: self.paths.clone(), revision: 0 })))).clone()
    }

    /// Where item `item` of project `tree` on host `host` (as the app keys it) was saved.
    pub(crate) fn get(&self, host: &str, tree: &str, item: &str) -> Option<&PathBuf> {
        Some(&self.paths.hosts.get(host)?.get(tree)?.get(item)?.0)
    }

    pub(crate) fn revision(&self, key: &SavedKey) -> u64 {
        // A preview made before the index arrived has revision zero.
        self.revisions.get(key).copied().unwrap_or_else(|| u64::from(self.get(&key.host, &key.tree, &key.item).is_some()))
    }

    pub(crate) fn missing(&self, key: &SavedKey) -> bool {
        self.presence.get(key).is_some_and(|p| p.missing)
    }

    fn preview_version(&self, key: &SavedKey) -> (u64, u64) {
        (self.revision(key), self.presence.get(key).map_or(0, |presence| presence.change))
    }

    pub(crate) fn probe(&self, key: SavedKey) -> Option<SavedProbe> {
        let path = self.get(&key.host, &key.tree, &key.item)?.clone();
        let revision = self.revision(&key);
        Some(SavedProbe::new(key, path, revision))
    }

    pub(crate) fn observe(&mut self, probe: SavedProbe, exists: bool, confirmed: bool) -> bool {
        if self.revision(&probe.key) != probe.revision || self.get(&probe.key.host, &probe.key.tree, &probe.key.item) != Some(&probe.path) {
            return false;
        }
        let presence = self.presence.entry(probe.key).or_default();
        if confirmed {
            if probe.order <= presence.confirmed || probe.order <= presence.passive {
                return false;
            }
            presence.confirmed = probe.order;
            // A direct check takes precedence over refreshes already in flight.
            presence.fence = next_check();
        } else {
            if probe.order <= presence.passive || probe.order <= presence.fence {
                return false;
            }
            presence.passive = probe.order;
        }
        let changed = presence.missing == exists;
        presence.missing = !exists;
        if changed {
            presence.change = next_check();
        }
        changed
    }

    /// Apply a save receipt from a worker, unless a newer receipt for that file arrived first.
    pub(crate) fn recorded(&mut self, receipt: SavedReceipt) {
        let SavedReceipt { key, path, revision } = receipt;
        let latest = self.revisions.entry(key.clone()).or_default();
        if revision > *latest {
            *latest = revision;
            self.paths.put(&key, path);
            self.presence.remove(&key);
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct SavedWriter(Arc<Mutex<SavedFile>>);

impl SavedWriter {
    /// The startup read and the first save use the same lock. Whichever
    /// worker gets there first loads the earlier paths before any write.
    fn file(&self) -> std::sync::MutexGuard<'_, SavedFile> {
        let mut file = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if file.revision == 0 {
            if !file.path.as_os_str().is_empty() {
                match SavedPaths::read(&file.path) {
                    Ok(paths) => file.paths = paths,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    // Keep new paths in this window without overwriting a
                    // saved.json we couldn't read.
                    Err(_) => file.path.clear(),
                }
            }
            file.revision = 1;
        }
        file
    }

    /// Called on a save worker. The lock covers the new entry and its replacement of saved.json.
    pub(crate) fn record(&self, key: SavedKey, path: PathBuf) -> SavedReceipt {
        #[cfg(test)]
        crate::picture_window::saved_io_test::reach(&path);
        let mut file = self.file();
        file.paths.put(&key, path.clone());
        file.revision += 1;
        file.keep();
        SavedReceipt { key, path, revision: file.revision }
    }
}

#[derive(Debug)]
struct SavedFile {
    path: PathBuf,
    paths: SavedPaths,
    revision: u64,
}

impl SavedFile {
    fn keep(&self) {
        let path = &self.path;
        if path.as_os_str().is_empty() {
            return;
        }
        #[cfg(test)]
        crate::picture_window::saved_io_test::reach(path);
        if let Ok(json) = serde_json::to_vec(&self.paths) {
            let _ = olo_kit_base::store::write_private(path, &json);
        }
    }
}

#[cfg(test)]
#[test]
fn a_late_saved_receipt_keeps_the_newer_path_in_the_window_and_on_disk() {
    let dir = crate::test_dir::TestDir::new("saved-receipts");
    let file = dir.join("saved.json");
    let mut saved = Saved::load_at(file.clone());
    let writer = saved.writer();
    let key = SavedKey { host: "host".into(), tree: "project".into(), item: "picture".into() };
    let newer = dir.join("newer.png");
    let first = writer.record(key.clone(), dir.join("earlier.png"));
    let second = writer.record(key.clone(), newer.clone());
    saved.recorded(second);
    saved.recorded(first);
    assert_eq!(saved.get(&key.host, &key.tree, &key.item), Some(&newer));
    assert_eq!(Saved::load_at(file).get(&key.host, &key.tree, &key.item), Some(&newer));
}

/// The event stores a menu outcome. An older daemon sent the app
/// only the English line. Keep the two inputs distinct.
fn codex_menu(outcome: Option<&str>, line: &str) -> Option<&'static str> {
    Some(match (outcome, line) {
        (Some("kept_model"), _) | (None, "Armada kept the model at Codex’s rate-limit menu.") => olo_kit::tr!("Armada kept the model at Codex’s rate-limit menu."),
        (Some("changed"), _) | (None, "Codex’s rate-limit menu has changed. Choose an option in the terminal.") => {
            olo_kit::tr!("Codex’s rate-limit menu has changed. Choose an option in the terminal.")
        }
        (Some("still_open"), _) | (None, "Codex’s rate-limit menu stayed open. Choose an option in the terminal.") => {
            olo_kit::tr!("Codex’s rate-limit menu stayed open. Choose an option in the terminal.")
        }
        (Some("unverified_keys"), _) | (None, "Armada couldn’t verify the shortcut for Codex’s rate-limit menu. Choose an option in the terminal.") => {
            olo_kit::tr!("Armada couldn’t verify the shortcut for Codex’s rate-limit menu. Choose an option in the terminal.")
        }
        _ => return None,
    })
}

fn release_name(target: &str) -> &str {
    if target == "this release" { olo_kit::tr!("this release") } else { target }
}

/// The project sees the program and its own agents. The account name belongs in Providers.
fn account_line(program: olo_armada_proto::CliKind, step: olo_armada_proto::activity::AccountStep, who: &str) -> String {
    use crate::provider_accounts::{mode_name, time};
    use olo_armada_proto::activity::AccountStep as S;
    use olo_kit::{tr, words};

    let text = match step {
        S::ChangeRequested => tr!("Armada started the account change.").to_owned(),
        S::WaitingForHandoffs => tr!("Waiting for agents to finish their handoffs.").to_owned(),
        S::ModeChanged { mode } => tr!("Armada changed the sign-in mode to {}.", words::tr(mode_name(mode))),
        S::ModeBlocked => tr!("Armada couldn’t finish the mode change. Check Providers.").to_owned(),
        S::Added { replaced: false } => tr!("Account added.").to_owned(),
        S::Added { replaced: true } => tr!("Saved sign-in replaced.").to_owned(),
        S::NotAdded => tr!("No account added.").to_owned(),
        S::LoginBlocked => tr!("Armada couldn’t verify the account after sign-in. Check Providers.").to_owned(),
        S::PauseRequested => tr!("Armada asked {} to write a handoff and pause.", who),
        S::Stopping { missing: 0 } => tr!("Armada is stopping {} and its jobs.", who),
        S::Stopping { missing } => tr!("Armada is stopping {} and its jobs. {}.", who, words::count(missing as u64, "1 handoff is missing", "{n} handoffs are missing")),
        S::Saved => tr!("Armada saved the sign-in and transcript for {}.", who),
        S::MissingHandoff => tr!("{} stopped without a handoff. The next session will use the saved transcript.", who),
        S::RepairTranscript => tr!("Armada couldn’t save the transcript of {0}. Choose another conversation for {0} before you start it again.", who),
        S::SaveBlocked { given_up: false } => tr!("Armada couldn’t confirm the save for {}. The original files are still on this host.", who),
        S::SaveBlocked { given_up: true } => {
            tr!("The active account’s sign-in on this host is incomplete, or it isn’t the one Token Manager saved last. Nothing was overwritten. Sign in to that account again in Providers.")
                .to_owned()
        }
        S::PauseBlocked => tr!("Armada couldn’t save the pause for {}. Check the database and retry.", who),
        S::StopBlocked => tr!("Check the jobs, pins and locks for {}. Armada couldn’t verify that all work stopped.", who),
        S::SwitchBlocked => tr!("Armada couldn’t change accounts for {}. Check Providers.", who),
        S::WaitingForQuota { wake, expected } => match (wake, expected) {
            (Some(next), Some(reset)) if next != reset => tr!("{} is waiting for quota. Expected reset at {}. Next check at {}.", who, time(reset), time(next)),
            (_, Some(reset)) => tr!("{} is waiting for quota. Expected reset at {}.", who, time(reset)),
            (Some(next), None) => tr!("{} is waiting for quota. Next check at {}.", who, time(next)),
            (None, None) => tr!("{} is waiting for quota.", who),
        },
        S::Changed => tr!("Armada changed the active account.").to_owned(),
        S::Resumed => tr!("{} resumed in a fresh session with the saved transcript.", who),
        S::RestartBlocked { another_runs: false } => tr!("{} couldn’t resume. Check Providers.", who),
        S::RestartBlocked { another_runs: true } => tr!("{} stays stopped. Account Pool runs one {} agent at a time on a host.", who, program.display_name()),
        S::Finished => tr!("Armada finished the account handoff.").to_owned(),
    };
    format!("{} · {text}", program.display_name())
}

/// Translate only Armada's words. Keep what the person typed, even if it
/// contains the name of an action or punctuation used in the English line.
fn activity_line(item: &ActivityItem, wording: &olo_armada_proto::activity::ActivityWording) -> Option<String> {
    use olo_armada_proto::activity::{ActivitySender, ActivityWording as W};
    use olo_armada_proto::{JobStatus, PinWaitsOn};
    use olo_kit::{tr, words};

    let who = who_of(item).unwrap_or_else(|| words::tr("Someone"));
    let with_text = |line: String, text: &str| if text.is_empty() { line } else { tr!("{}: {}", line, text) };
    let folded = |fold: &Option<bool>, what: String| match fold {
        Some(true) => tr!("{} collapsed {}", who, what),
        Some(false) => tr!("{} expanded {}", who, what),
        None => tr!("{} let fold as its view suggests {}", who, what),
    };
    let until_utc = |until: i64| {
        let m = until.div_euclid(60).rem_euclid(1440);
        format!("{:02}:{:02} UTC", m / 60, m % 60)
    };
    Some(match wording {
        W::ShareExpired { item } => tr!("Sharing expired for Vault item {}.", item),
        W::ShareRefused { item, caller } => tr!("Vault item {} is no longer shared. The service refused a request from {}.", item, caller),
        W::Signed { repo, tag, role, item } => tr!("{} signed {} {} with the {} key ({}).", who, repo, tag, role, item),
        W::HostUpdated { target, skills, screens, from } => {
            let mut pieces = Vec::new();
            if *screens {
                let versions = from.as_ref().map_or_else(|| target.clone(), |old| format!("{old} → {target}"));
                pieces.push(format!("{} {versions}", tr!("Agent Screens")));
            }
            if *skills {
                pieces.push(tr!("Skills").to_owned());
            }
            tr!("Host updated to {} · {}", release_name(target), pieces.join(", "))
        }
        W::HostNeedsHelper { target } => tr!("Connect to the host once with Olo Agent Armada to update Agent Screens to {}.", release_name(target)),
        W::HostScreensReloaded { release, names } => tr!("{} updated Agent Screens on this host to {}. This project’s running screens reloaded: {}.", who, release_name(release), names.join(", ")),
        W::HostHeld { target, screens } => {
            let line = tr!("Agent Screens will update to {} when the running screens stop.", release_name(target));
            if screens.is_empty() { line } else { tr!("{} · {}", line, screens.join(", ")) }
        }
        W::HostFailed { target, reason } if reason == olo_armada_proto::release::SCREENS_MISSING => {
            tr!("Agent Screens is missing after the update to {}. Check the Agent Screens tab in Olo Agent Armada.", release_name(target))
        }
        W::HostFailed { target, reason } if reason == olo_armada_proto::release::SCREENS_NEWER => {
            tr!("Agent Screens is newer than {}. Keep the installed release.", release_name(target))
        }
        W::HostFailed { target, reason } => tr!("Agent Screens could not update to {} ({}). Press Update in Olo Agent Armada to try again.", release_name(target), words::of_said(reason)),
        W::CodexMenu { outcome } => codex_menu(Some(outcome), &item.line)?.to_owned(),
        W::Settings { whose, clauses, unread } => {
            let parts = crate::brings_said::clauses(*whose, clauses, unread);
            if parts.len() != clauses.len() + unread.len() || parts.is_empty() {
                return None;
            }
            tr!("{} started · {}", who, parts.join(" · "))
        }
        W::Waiting { excerpt } => with_text(tr!("{} is waiting for you", who), excerpt.as_deref().unwrap_or_default()),
        W::PinChanged { title, last, multiple } => match (item.count, multiple) {
            (1, _) => tr!("{} changed the pin “{}”", last, title),
            (n, true) => tr!("The pin “{}” was changed {} times, last by {}", title, n, last),
            (n, false) => tr!("{} changed the pin “{}” {} times", last, title, n),
        },
        W::FileSent { name, size, note } => {
            let amount = if *size < 1000 { format!("{size} B") } else { format_size(*size) };
            with_text(tr!("{} sent {} ({})", who, name, amount), note.as_deref().unwrap_or_default())
        }
        W::PinAdded { title } => tr!("{} pinned “{}”", who, title),
        W::PinRemoved { title } => tr!("{} removed the pin “{}”", who, title),
        W::PinTransferred { title, from, to } => tr!("{} gave the pin “{}” to {} and removed the command set by {}", who, title, to, from),
        W::PinSourceOff { title } => tr!("{} removed the source of the pin “{}”", who, title),
        W::PinSourceSet { title, command, seconds, cwd } => tr!("{} set the pin “{}” to run “{}” every {} s in {}", who, title, command, seconds, cwd),
        W::Question { prompt, dialog } => match dialog.as_deref().and_then(crate::question_label) {
            Some(label) => tr!("{}: {}", who, label),
            None => tr!("{} asks: {}", who, prompt),
        },
        W::ApprovalNeeded { summary, call, silent } => {
            let line = with_text(tr!("{} asks: {}", who, summary), call.as_deref().unwrap_or_default());
            if *silent { tr!("{} · {}", line, tr!("The hook sent no request. Armada read this from the screen.")) } else { line }
        }
        W::UnreadApproval { tool, call } => {
            let what = match tool.as_deref() {
                Some("Bash") => tr!("{} asks to run a command", who),
                Some(tool) => tr!("{} asks to use {}", who, tool),
                None => tr!("{} asks to use a tool", who),
            };
            tr!("{} · {}", with_text(what, call), tr!("The prompt is too tall to read here. Answer in the agent’s terminal."))
        }
        W::PinAsked { title, waits, why } => {
            let message = match waits {
                Some(PinWaitsOn::Answer) => tr!("{} waits for your answer on the pin “{}”", who, title),
                Some(PinWaitsOn::Approval) => tr!("{} waits for your approval of the pin “{}”", who, title),
                _ => tr!("{} asks you to look at the pin “{}”", who, title),
            };
            with_text(message, why)
        }
        W::DecisionAsked { text } => tr!("{} asks you to decide: {}", who, text),
        W::Quota { provider, menu: true } => tr!("{} ran out of quota ({}). Choose an option in the terminal.", who, provider),
        W::Quota { provider, menu: false } => tr!("{} ran out of quota ({})", who, provider),
        W::CutOff { why: Some(why) } => words::of_said(&format!("{who} is cut off from the daemon: {why}")),
        W::CutOff { why: None } => tr!("{} is cut off from the daemon", who),
        W::ExitAtStart { code, first } => tr!("{} stopped as it started: it exited with code {}: {}", who, code, first),
        W::Exited { code } => tr!("{} stopped: it exited with code {}", who, code),
        W::Lost => tr!("Olo Agent Armada lost contact with {} when it restarted on the host.", who),
        W::ChooseConversation => tr!("{}’s conversation may have changed. Choose which one to resume.", who),
        W::UnknownScreen { kept, tries, sender, excerpt, inspect } => {
            let held = if item.state == ActivityState::Open {
                words::count(*kept, "1 message is held behind an unknown screen.", "{n} messages are held behind an unknown screen.")
            } else {
                words::count(*kept, "1 message was held behind an unknown screen.", "{n} messages were held behind an unknown screen.")
            };
            let mut parts = vec![tr!("{}: {}", who, held), tr!("Delivery attempts: {}", tries)];
            if let Some(sender) = sender {
                let name = match sender {
                    ActivitySender::Person { name: Some(name) } => tr!("{} ({})", name, tr!("Person")),
                    ActivitySender::Person { name: None } => tr!("Person").to_owned(),
                    ActivitySender::Peer { name } => tr!("Agent: {}", name),
                    ActivitySender::Relayed { name, via } => tr!("{} via agent {} (no approval)", name, via),
                    ActivitySender::Unknown => return None,
                };
                parts.push(with_text(tr!("Oldest message from {}", name), excerpt.as_deref().unwrap_or_default()));
            }
            if let Some(command) = inspect {
                parts.push(tr!("Inspect with {}", command));
            }
            parts.join(" · ")
        }
        W::JobResult { name, status, code } => match status {
            JobStatus::Succeeded => tr!("Job {} passed", name),
            JobStatus::Cancelled => tr!("Job {} was canceled", name),
            _ => match code {
                Some(code) => tr!("Job {} failed (exit {})", name, code),
                None => tr!("Job {} failed (no exit code)", name),
            },
        },
        W::JobAsking { name } => tr!("Job {} may be waiting for an answer in its terminal", name),
        W::Generic => match item.kind {
            ActivityKind::File => tr!("{} sent a file", who),
            ActivityKind::Pin => tr!("{} changed a pin", who),
            ActivityKind::WantsYou => tr!("{} asked for your attention", who),
            ActivityKind::Agent => tr!("{} stopped running", who),
            ActivityKind::Job => tr!("A job ended").to_owned(),
            ActivityKind::People => tr!("{} did something", who),
            ActivityKind::Message => tr!("{} sent a message", who),
            ActivityKind::Unknown => return None,
        },
        W::PortForwarded { port, person } => tr!("{} forwarded port {} for {}.", who, port, person),
        W::PortChanged { port, person } => tr!("{} changed the forward to port {} for {}.", who, port, person),
        W::PortStopped { port, person } => tr!("{} stopped forwarding port {} for {}.", who, port, person),
        W::Pressed { action, title } => tr!("{} pressed “{}” on the pin “{}”", who, action, title),
        W::Command { handle, text } => tr!("{} gave {} its own command: {}", who, handle, text),
        W::Message { handle: to, text } | W::Replied { to, text } if text.is_empty() => tr!("{} sent {} a message", who, to),
        W::Message { handle, text } => tr!("{} wrote to {}: {}", who, handle, crate::message_words::first_words(text)),
        W::Replied { to, text } => tr!("{} replied to {}: {}", who, to, crate::message_words::first_words(text)),
        W::AccountHold { hold } => crate::account_hold_line(hold),
        W::Account { program, step } => account_line(*program, *step, who),
        W::Started { handle } => tr!("{} started {}", who, handle),
        W::Paused { handle } => tr!("{} paused {}", who, handle),
        W::WindDown { handle } => tr!("{} asked {} to wind down and save its work", who, handle),
        W::Approval { handle, label } if label.is_empty() => tr!("{} answered {}’s approval", who, handle),
        W::Approval { handle, label } => tr!("{} answered {}’s approval: {}", who, handle, label),
        W::Board { text, section, removed } => {
            // The daemon writes the full section name. Translations use
            // the label on the board (“Next” elsewhere is a button).
            let name = if words::current().code == "en" { section.label() } else { crate::board::short_label(*section) };
            if *removed { tr!("{} took “{}” off the Status Board, from {}", who, text, name) } else { tr!("{} put “{}” under {} on the Status Board", who, text, name) }
        }
        W::Conversation { handle, fresh: true } => tr!("{} chose a new conversation for {}", who, handle),
        W::Conversation { handle, fresh: false } => tr!("{} chose the conversation {} resumes", who, handle),
        W::MadeProject { name, folder } => tr!("{} made the project “{}”, in {}", who, name, folder),
        W::RenamedProject { from, to } => tr!("{} renamed the project “{}” to “{}”", who, from, to),
        W::MovedProject { name, folder } => tr!("{} changed the folder of the project “{}” to {}", who, name, folder),
        W::ChangedAccent { name, accent } => {
            // (In English the host's own word for the colour, “teal”; in another language
            // the catalog's “Teal”, so the line has no English word in it.)
            let colour = crate::accent::hue(Some(accent)).filter(|_| words::current().code != "en").map_or_else(|| accent.clone(), |hue| crate::accent::said(hue).to_string());
            tr!("{} changed the accent color of the project “{}” to {}", who, name, colour)
        }
        W::RemovedAccent { name } => tr!("{} removed the accent color of the project “{}”", who, name),
        W::SetScrollback { lines } => words::fill(&words::grouped_count(u64::from(*lines), "{} set scrollback on this host to {n} lines.", "{} set scrollback on this host to {n} lines."), &[&who]),
        W::AppliedManifest { name } => tr!("{} changed the project “{}” from a manifest", who, name),
        W::MadeLead { handle, fork: true } => tr!("{} made the fork {} the project’s lead", who, handle),
        W::MadeLead { handle, fork: false } => tr!("{} made {} the project’s lead", who, handle),
        W::Resumed { handle } => tr!("{} resumed {}", who, handle),
        W::Stopped { handle } => tr!("{} stopped {}", who, handle),
        W::Removed { handle } => tr!("{} removed {}", who, handle),
        W::Answered { handle } => tr!("{} answered {}’s question", who, handle),
        W::FoldPin { title, fold } => folded(fold, tr!("“{}”", title)),
        W::FoldPins { count, fold } => folded(fold, words::count(*count, "{n} pin", "{n} pins")),
        W::FoldSection { title, section, fold } => folded(fold, tr!("the section “{}” of “{}”", section, title)),
        W::FoldSections { title, count, fold } => folded(fold, tr!("{} of “{}”", words::count(*count, "{n} section", "{n} sections"), title)),
        W::Acknowledged { title } => tr!("{} said Got It to “{}”", who, title),
        W::Switched { handle, setting, on } => {
            let name = match setting.as_str() {
                "auto_approve" => return Some(if *on { tr!("{} turned Auto Approve on for {}", who, handle) } else { tr!("{} turned Auto Approve off for {}", who, handle) }),
                "keep_going" => tr!("Keep It Going"),
                "full_permissions" => tr!("Full Permissions"),
                "account_mcp" => tr!("the account’s MCP servers"),
                _ => return None,
            };
            if *on { tr!("{} turned {} on for {}", who, name, handle) } else { tr!("{} turned {} off for {}", who, name, handle) }
        }
        W::KeepGoingMessage { handle } => tr!("{} changed Keep It Going’s words for {}", who, handle),
        W::ChangedSettings { handle, settings } => {
            let (last, rest) = settings.split_last()?;
            let mut list = rest.iter().map(|key| setting_name(key));
            let last = setting_name(last)?;
            let names = if let Some(first) = list.next() {
                let others = list.try_fold(first?.to_owned(), |s, name| Some(tr!("{}, {}", s, name?)))?;
                tr!("{} and {}", others, last)
            } else {
                last.to_owned()
            };
            tr!("{} changed {}’s {}", who, handle, names)
        }
        W::HeldCountdown { handle } => tr!("{} stopped Auto Approve’s countdown on {}", who, handle),
        W::AddedReminder { handle, text } => tr!("{} added a reminder for {}: {}", who, handle, text),
        W::EditedReminder { handle, text } => tr!("{} changed a reminder of {}’s: {}", who, handle, text),
        W::RemovedReminder { handle, text } => tr!("{} removed a reminder of {}’s: {}", who, handle, text),
        W::GaveReminder { handle, text } => tr!("{} gave {} its reminder: {}", who, handle, text),
        W::ChangedHarness { handle, from, from_model, entry, to, to_model } => {
            let choice = |cli: &str, model: &Option<String>, entry: bool| {
                let model = model.as_deref().unwrap_or_else(|| tr!("CLI default"));
                let cli = if cli == "Command" { tr!("Command") } else { cli };
                if entry { tr!("{} ({})", cli, tr!("entry model {}", model)) } else { tr!("{} ({})", cli, model) }
            };
            tr!("{} changed {} from {} to {}", who, handle, choice(from, from_model, *entry), choice(to, to_model, false))
        }
        W::Elevated { handle, minutes, until } => tr!("{} elevated {} for {}, until {}", who, handle, words::count(*minutes, "{n} minute", "{n} minutes"), until_utc(*until)),
        W::ResetElevation { handle, until } => tr!("{} reset {}’s elevation until {}", who, handle, until_utc(*until)),
        W::EndedElevation { handle } => tr!("{} ended {}’s elevation", who, handle),
        W::Unknown => return None,
    })
}

fn setting_name(key: &str) -> Option<&'static str> {
    use olo_kit::tr;
    Some(match key {
        "model" => tr!("model"),
        "effort" => tr!("effort"),
        "allow_token_pool" => tr!("use of Token Manager"),
        "keep_going_message" => tr!("Keep It Going’s words"),
        "keep_going_after_minutes" => tr!("Keep It Going’s wait"),
        "keep_going_in_a_row" => tr!("Keep It Going’s most in a row"),
        "auto_approve_after_secs" => tr!("Auto Approve’s countdown"),
        "kept_prompt" => tr!("kept prompt"),
        "environment" => tr!("environment"),
        "denied tools" => tr!("denied tools"),
        "flags" => tr!("flags"),
        "tags" => tr!("tags"),
        _ => return None,
    })
}

/// Format one row in the window's language. Preserve the daemon's
/// wording when it tells us nothing that we can translate.
fn display_line(item: &mut ActivityItem, translate: bool) -> Option<String> {
    use olo_armada_proto::activity::ActivityWording as W;
    // Even in English the account reset is local, messages lose their
    // Markdown and a job from an older host has the current spelling.
    let ours = matches!(item.wording.as_deref(), Some(W::Account { .. } | W::Message { .. } | W::Replied { .. } | W::ChangedAccent { .. } | W::RemovedAccent { .. }))
        || (item.kind == ActivityKind::Job && item.line.ends_with(" was cancelled"));
    let line = if translate || ours {
        translated_activity(item)
    } else if matches!(item.target, ActivityTarget::HostUpdate) && matches!(item.wording.as_deref(), Some(W::HostFailed { reason, .. }) if reason == olo_armada_proto::release::SCREENS_MISSING) {
        // Older hosts named a button some hosts lack. Keep the original failure details.
        item.line.strip_suffix(". Choose Set Up Agent Screens in Olo Agent Armada.").map(|failure| format!("{failure}. Check the Agent Screens tab in Olo Agent Armada."))
    } else {
        None
    };
    let line = line.or_else(|| if translate && item.kind == ActivityKind::Agent { codex_menu(None, &item.line).map(str::to_owned) } else { None })?;
    (line != item.line).then(|| std::mem::replace(&mut item.line, line))
}

/// An older daemon or event may have only the English line. Check the
/// event kind too, since a message can contain any of these phrases.
fn translated_activity(item: &ActivityItem) -> Option<String> {
    use olo_kit::tr;

    if let Some(wording) = item.wording.as_deref()
        && let Some(line) = activity_line(item, wording)
    {
        return Some(line);
    }
    let line = item.line.as_str();
    if item.kind == ActivityKind::Job {
        let job = line.strip_prefix("job ")?;
        return if let Some(name) = job.strip_suffix(" passed") {
            Some(tr!("Job {} passed", name))
        } else if let Some(name) = job.strip_suffix(" was canceled").or_else(|| job.strip_suffix(" was cancelled")) {
            Some(tr!("Job {} was canceled", name))
        } else if let Some(name) = job.strip_suffix(" may be waiting at its terminal for an answer") {
            Some(tr!("Job {} may be waiting for an answer in its terminal", name))
        } else if let Some(name) = job.strip_suffix(" failed (no exit code)") {
            Some(tr!("Job {} failed (no exit code)", name))
        } else {
            let (name, code) = job.strip_suffix(')')?.rsplit_once(" failed (exit ")?;
            Some(tr!("Job {} failed (exit {})", name, code))
        };
    }
    let who = who_of(item)?;
    let action = line.strip_prefix(who)?;
    match item.kind {
        ActivityKind::People => {
            // PinResolve sends its title between the outer quotes. A
            // title can have quotes of its own, including a final one.
            if is_persons(item) && item.wording.is_none() && item.message.is_none() {
                if let Some(title) = action.strip_prefix(" resolved “").and_then(|s| s.strip_suffix('”')) {
                    return Some(tr!("{} resolved “{}”", who, title));
                }
                if let Some(title) = action.strip_prefix(" reopened “").and_then(|s| s.strip_suffix('”')) {
                    return Some(tr!("{} reopened “{}”", who, title));
                }
            }
            if let Some(message) = action.strip_prefix(" told ") {
                let (handle, text) = message.split_once(": ")?;
                return Some(tr!("{} told {}: {}", who, handle, text));
            }
            if let Some(handle) = action.strip_prefix(" started ") {
                return Some(tr!("{} started {}", who, handle));
            }
            if let Some(project) = action.strip_prefix(" made the project “") {
                let (name, folder) = project.split_once("”, in ")?;
                return Some(tr!("{} made the project “{}”, in {}", who, name, folder));
            }
            if let Some(project) = action.strip_prefix(" renamed the project “") {
                let (from, to) = project.strip_suffix('”')?.split_once("” to “")?;
                return Some(tr!("{} renamed the project “{}” to “{}”", who, from, to));
            }
            if let Some(project) = action.strip_prefix(" changed the folder of the project “") {
                let (name, folder) = project.split_once("” to ")?;
                return Some(tr!("{} changed the folder of the project “{}” to {}", who, name, folder));
            }
            if let Some(card) = action.strip_prefix(" put “") {
                let (text, label) = card.strip_suffix(" on the Status Board")?.rsplit_once("” under ")?;
                let section = crate::board::SECTIONS.into_iter().find(|s| s.label() == label)?;
                return Some(tr!("{} put “{}” under {} on the Status Board", who, text, crate::board::short_label(section)));
            }
            if let Some(reminder) = action.strip_prefix(" added a reminder for ") {
                let (handle, text) = reminder.split_once(": ")?;
                return Some(tr!("{} added a reminder for {}: {}", who, handle, text));
            }
            if let Some(handle) = action.strip_prefix(" turned Auto Approve on for ") {
                return Some(tr!("{} turned Auto Approve on for {}", who, handle));
            }
            if let Some(handle) = action.strip_prefix(" turned Auto Approve off for ") {
                return Some(tr!("{} turned Auto Approve off for {}", who, handle));
            }
            if let Some(handle) = action.strip_prefix(" chose the conversation ").and_then(|s| s.strip_suffix(" resumes")) {
                return Some(tr!("{} chose the conversation {} resumes", who, handle));
            }
            None
        }
        ActivityKind::Pin => {
            if let Some(title) = action.strip_prefix(" pinned “") {
                return Some(tr!("{} pinned “{}”", who, title.strip_suffix('”')?));
            }
            let changed = action.strip_prefix(" changed the pin “")?;
            if let Some(title) = changed.strip_suffix('”') {
                return Some(tr!("{} changed the pin “{}”", who, title));
            }
            let (title, n) = changed.strip_suffix(" times")?.rsplit_once("” ")?;
            Some(tr!("{} changed the pin “{}” {} times", who, title, n))
        }
        ActivityKind::WantsYou if matches!(item.target, ActivityTarget::Decision { .. }) => Some(tr!("{} asks you to decide: {}", who, action.strip_prefix(" asks you to decide: ")?)),
        ActivityKind::Agent => {
            if let Some(reason) = action.strip_prefix(" stopped as it started: it exited with code ") {
                let (code, text) = reason.split_once(": ")?;
                return Some(tr!("{} stopped as it started: it exited with code {}: {}", who, code, text));
            }
            if let Some(code) = action.strip_prefix(" stopped: it exited with code ") {
                return Some(tr!("{} stopped: it exited with code {}", who, code));
            }
            if action == " stopped: it was lost as the host’s Olo Agent Armada restarted" {
                return Some(tr!("Olo Agent Armada lost contact with {} when it restarted on the host.", who));
            }
            if let Some(provider) = action.strip_prefix(" ran out of quota (") {
                if let Some(name) = provider.strip_suffix("): its menu is yours to answer") {
                    return Some(tr!("{} ran out of quota ({}). Choose an option in the terminal.", who, name));
                }
                return Some(tr!("{} ran out of quota ({})", who, provider.strip_suffix(')')?));
            }
            action.starts_with(" is cut off from the daemon").then(|| olo_kit::words::of_said(line))
        }
        ActivityKind::File => {
            let file = item.file.as_ref()?;
            let sent = action.strip_prefix(" sent ")?.strip_prefix(&file.name)?.strip_prefix(" (")?;
            let (size, note) = sent.split_once(')')?;
            Some(format!("{}{note}", tr!("{} sent {} ({})", who, file.name, size)))
        }
        _ => None,
    }
}

impl ArmadaApp {
    fn activity_file_visit(&self) -> FileVisit {
        FileVisit { host: self.activity.host.clone(), project: self.project_generation, opening: None }
    }

    fn activity_file_visit_is_current(&self, visit: &FileVisit) -> bool {
        visit.project == self.project_generation && visit.host == self.activity.host && visit.host == self.host_key() && !self.leaving_host()
    }

    fn saving_here(&self) -> Option<&Saving> {
        if self.leaving_host() {
            return None;
        }
        self.activity.saving.iter().find(|s| s.host == self.activity.host)
    }

    pub(crate) fn activity_save_busy_on(&self, host: &str) -> bool {
        self.activity.saving.iter().any(|s| s.host == host) || (host == self.activity.host && self.activity.save_check.is_some())
    }

    pub(crate) fn activity_save_busy(&self) -> bool {
        self.activity_save_busy_on(&self.activity.host)
    }

    pub(crate) fn checking_activity_picture(&self, key: &SavedKey) -> bool {
        self.activity.save_check.as_ref().and_then(|check| check.picture.as_ref()) == Some(key)
    }

    pub(crate) fn reserve_activity_save(&mut self, picture: Option<SavedKey>, cx: &mut Cx<Self>) -> Option<u64> {
        if self.activity_save_busy() {
            return None;
        }
        let conn = Arc::downgrade(self.conn.as_ref()?);
        if !self.still_connected_by(&conn) {
            return None;
        }
        let id = next_check();
        self.activity.save_check = Some(SaveCheck { id, picture, conn, project: self.project_generation });
        self.update_picture_windows();
        cx.invalidate();
        Some(id)
    }

    pub(crate) fn take_activity_save_check(&mut self, id: u64, cx: &mut Cx<Self>) -> bool {
        let Some(check) = self.activity.save_check.take_if(|check| check.id == id) else { return false };
        cx.invalidate();
        if !self.still_connected_by(&check.conn) || (check.picture.is_none() && check.project != self.project_generation) {
            self.update_picture_windows();
            return false;
        }
        true
    }

    pub(crate) fn cancel_activity_save_check(&mut self, cx: &mut Cx<Self>) {
        if self.activity.save_check.take().is_some() {
            self.update_picture_windows();
            cx.invalidate();
        }
    }

    /// What the list shows now, by its search ([`Shown`]).
    pub(crate) fn activity_shown(&self) -> Shown {
        Shown::of(&self.activity.query, self.status.as_ref(), olo_armada_proto::now_ms())
    }

    /// The one of View ▸ Show the search chooses, else All.
    pub(crate) fn activity_filter(&self) -> Filter {
        let shown = self.activity_shown();
        Filter::of(&shown.kinds, shown.archived).unwrap_or_default()
    }

    /// Whether the host searches Activity's whole history (an older one lists by kind alone).
    pub(crate) fn activity_searches(&self) -> bool {
        searches(self.status.as_ref())
    }

    /// What to say of what an older host can't do: "Update Olo on {host} to …".
    fn update_olo_to(&self, to: OlderHost) -> String {
        use crate::HostName::{Here, Named, Unknown};
        match (to, self.connection_name()) {
            (OlderHost::Search, Here) => olo_kit::tr!("Update Olo on this computer to search Activity.").to_owned(),
            (OlderHost::Search, Named(host)) => olo_kit::tr!("Update Olo on {} to search Activity.", host),
            (OlderHost::Search, Unknown) => olo_kit::tr!("Update Olo on the host to search Activity.").to_owned(),
            (OlderHost::Mark, Here) => olo_kit::tr!("Update Olo on this computer to mark items read.").to_owned(),
            (OlderHost::Mark, Named(host)) => olo_kit::tr!("Update Olo on {} to mark items read.", host),
            (OlderHost::Mark, Unknown) => olo_kit::tr!("Update Olo on the host to mark items read.").to_owned(),
            (OlderHost::Reference, Here) => olo_kit::tr!("Update Olo on this computer to copy a reference to an item.").to_owned(),
            (OlderHost::Reference, Named(host)) => olo_kit::tr!("Update Olo on {} to copy a reference to an item.", host),
            (OlderHost::Reference, Unknown) => olo_kit::tr!("Update Olo on the host to copy a reference to an item.").to_owned(),
        }
    }

    /// View ▸ Show: the list's kind, as the search's `kind:` says it, the rest of the search
    /// kept.
    pub(super) fn activity_show_menu(&self) -> Menu {
        let a = &self.activity;
        let shown = self.activity_shown();
        let chosen = Filter::of(&shown.kinds, shown.archived);
        let mut menu = Menu::new("Show");
        for filter in Filter::of_host(self.status.as_ref()) {
            menu = menu.item(filter.label(), FILTER_COMMANDS[filter as usize]).checked(chosen == Some(filter)).enabled(!a.older);
        }
        menu
    }

    /// The Item menu: what can be done with the items selected. One list, the same on the
    /// menu bar, over a row and from the footer's More; Stop Saving is on the bar always (off
    /// while nothing is saved), elsewhere only while something is.
    pub(crate) fn activity_item_menu(&self, menu: Menu, place: ItemPlace) -> Menu {
        let a = &self.activity;
        let ready = a.confirm.is_none() && self.conn.is_some();
        let saving = self.saving_here().is_some();
        let idle = !saving && ready;
        let can_save = !self.activity_save_busy() && ready;
        let mut files = 0;
        let mut saved = 0;
        let mut local_row = false;
        let mut unsaved = false;
        for item in &a.items {
            let selected = a.selected.contains(&item.seq);
            if selected && let ActivityTarget::File { item_id } = &item.target {
                local_row |= self.activity_saved_path(item_id).is_some();
            }
            let Some(file) = &item.file else { continue };
            let here = self.activity_saved_path(&file.item_id).is_some();
            unsaved |= !here;
            if selected {
                files += 1;
                saved += usize::from(here);
            }
        }
        let chosen = self.activity_chosen();
        // (Read or unread: Mark as Read where any of them is drawn new; else Mark as Unread,
        // of those that aren't what people did.)
        let new = chosen.iter().any(|i| !i.archived && self.activity_drawn_new(i));
        let unreadable = chosen.iter().any(|i| !i.archived && !for_the_record(i));
        let status = self.status.as_ref();
        let marks = status.is_some_and(|s| s.activity_unread);
        let refers = status.is_some_and(|s| s.activity_show);
        let mut menu = menu
            .item("Open Selected Activity", "activity.visit")
            .enabled(a.selected.len() == 1 && (idle || (local_row && a.confirm.is_none() && !self.leaving_host())))
            .separator()
            .item(if files - saved > 1 { "Save Files" } else { "Save File" }, "activity.save")
            .enabled(can_save && files > saved)
            .item("Save All Files", "activity.save_all")
            .enabled(can_save && unsaved)
            .item("Open File", "activity.open")
            .enabled(idle && saved > 0)
            .item("Show File in Folder", "activity.show")
            .enabled(idle && saved > 0);
        if place == ItemPlace::Bar || saving {
            menu = menu.item("Stop Saving", "activity.stop").enabled(saving);
        }
        menu = menu.separator().item(if new { "Mark as Read" } else { "Mark as Unread" }, "activity.read").enabled(marks && ready && !a.older && (new || unreadable));
        if !marks && self.status.is_some() {
            menu = menu.detail(self.update_olo_to(OlderHost::Mark));
        }
        menu = menu.item("Copy Reference", "activity.copy_reference").enabled(refers && !a.older && !chosen.is_empty());
        if !refers && self.status.is_some() {
            menu = menu.detail(self.update_olo_to(OlderHost::Reference));
        }
        menu.separator()
            .item(if self.activity_to_archive() { "Archive" } else { "Unarchive" }, "activity.archive")
            .enabled(can_save && !a.older && !a.selected.is_empty())
            .item(if files > 1 { "Remove Files…" } else { "Remove File…" }, "activity.remove")
            .enabled(can_save && files > 0)
    }

    /// Whether what is selected is to be archived, else brought back: by the items
    /// themselves, as the last search's stay listed till this one's are here. With none
    /// selected, by the search.
    fn activity_to_archive(&self) -> bool {
        match self.activity_chosen()[..] {
            [] => !self.activity_shown().archived,
            ref chosen => chosen.iter().any(|i| !i.archived),
        }
    }

    /// Whether `item` is drawn new: unseen, or seen since the tab was shown.
    pub(crate) fn activity_drawn_new(&self, item: &ActivityItem) -> bool {
        olo_armada_proto::activity::is_new(item.seen, item.archived, self.activity.fresh.contains(&item.seq))
    }

    /// The rows still drawn new though marked seen ([`Looked`]). A search by `is:` names
    /// them to the host, whose marks alone would find none of them. Empty where `shown` is
    /// any other list.
    pub(crate) fn activity_still_new(&self, shown: &Shown) -> Vec<u64> {
        if shown.find.as_ref().is_some_and(ActivityFind::asks_seen) { self.activity.fresh.sorted() } else { Vec::new() }
    }

    /// The person has come back to Activity from another tab. A search by `is:` is asked
    /// again, because the rows drawn new when they left are no longer new.
    pub(crate) fn activity_come_back(&mut self, cx: &mut Cx<Self>) {
        if self.activity_shown().find.is_some_and(|f| f.asks_seen()) {
            self.activity_ask(false, cx);
        }
    }

    pub(super) fn activity_command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        let msg = match command {
            "activity.visit" => {
                let Some(row) = self.activity.list.selected_row() else { return false };
                ActivityMsg::Opened(row)
            }
            "activity.save" => ActivityMsg::Save,
            "activity.save_all" => ActivityMsg::SaveAll,
            "activity.open" => ActivityMsg::Open,
            "activity.show" => ActivityMsg::ShowInFolder,
            "activity.stop" => {
                let Some(saving) = self.saving_here() else { return false };
                ActivityMsg::Stop(saving.stop.clone())
            }
            "activity.archive" => ActivityMsg::Archive(self.activity_to_archive()),
            "activity.remove" => ActivityMsg::RemoveFiles,
            "activity.read" => {
                let new = self.activity_chosen().iter().any(|i| self.activity_drawn_new(i));
                ActivityMsg::MarkRead(new)
            }
            "activity.copy_reference" => ActivityMsg::CopyReference,
            "activity.select_none" => ActivityMsg::SelectNone,
            _ => {
                let Some(i) = FILTER_COMMANDS.iter().position(|&id| id == command) else { return false };
                ActivityMsg::Filter(i)
            }
        };
        self.activity_message(msg, cx);
        true
    }

    /// The tree shown changed, or the host: its list asked for, the last one's let go.
    pub(crate) fn activity_tree(&mut self, cx: &mut Cx<Self>) {
        let host = self.host_key();
        if self.activity.tree_id == self.active_tree && self.activity.host == host {
            return;
        }
        if self.activity.host != host || self.activity.save_check.as_ref().is_some_and(|check| check.picture.is_none()) {
            self.cancel_activity_save_check(cx);
        }
        // (Nothing of the last project's is shown for this one's: its counts, nor an answer
        // still on its way. Marks on their way to it go on, and hold nothing of this one's.)
        self.activity.asking = false;
        self.activity.again = false;
        self.activity.wanted += 1;
        self.activity.since = self.activity.wanted;
        self.activity.want = None;
        self.activity.resort = None;
        self.activity.tree_id = self.active_tree.clone();
        self.activity.host = host;
        self.activity.items.clear();
        self.activity.original.clear();
        self.activity.listed = false;
        self.activity.newest = 0;
        self.activity.unseen = 0;
        (self.activity.total, self.activity.more) = (0, false);
        (self.activity.counts, self.activity.capped, self.activity.so_far) = (None, false, false);
        self.pins_new_gone();
        self.activity.selected.clear();
        self.activity.fresh.clear();
        self.activity.confirm = None;
        self.activity.preview.clear();
        self.activity_sync_rows();
        if !self.bringing_activity() {
            self.activity_ask(false, cx);
        }
    }

    /// Whether event `ev` may change the Activity list: an event that is an item of it (a
    /// turn's end only of a top-level agent, whose person it waits for; an exit only on a
    /// failure; a job only failed), as the daemon itself decides ([`activity_of`]).
    pub(crate) fn activity_concerns(&self, ev: &olo_armada_proto::ArmadaEvent) -> bool {
        // (A job archived or put back is no item, and changes its lines: drawn seen for
        // everyone, or news again. Not asked again, an archived job's "may be waiting at its
        // terminal" stayed new in the list and in the tab's count.)
        if ev.kind == olo_armada_proto::EventKind::JobArchived {
            return self.activity.tree_id.as_deref() == Some(ev.tree_id.as_str());
        }
        match activity_of(ev.kind, ev.handle.as_deref(), &ev.payload) {
            Some((act::IDLE, handle)) => self.activity.tree_id.as_deref() == Some(ev.tree_id.as_str()) && self.agents.iter().any(|a| a.handle == handle && a.parent_handle.is_none()),
            Some(_) => true,
            None => false,
        }
    }

    /// Whether agent `was`, now `now`, changes an item the list shows: the approval or the
    /// question it stood on answered, a top-level agent no longer waiting for its person, a
    /// stopped agent running again.
    pub(crate) fn activity_agent_changed(&self, was: &olo_armada_proto::AgentView, now: &olo_armada_proto::AgentView) -> bool {
        let listed = |of: &dyn Fn(&ActivityItem) -> bool| self.activity.items.iter().any(|i| i.state == ActivityState::Open && i.by.as_deref() == Some(now.handle.as_str()) && of(i));
        let answered = was.state.needs_attention() && !now.state.needs_attention() && listed(&|i| i.kind == ActivityKind::WantsYou);
        let waiting = |a: &olo_armada_proto::AgentView| a.parent_handle.is_none() && matches!(a.state, olo_armada_proto::AgentState::Idle) && a.wait_state == olo_armada_proto::WaitState::WaitingForLead;
        // (Out of quota counts as live: its work going on again is running again too.)
        let running = |s: &olo_armada_proto::AgentState| s.is_live() && !matches!(s, olo_armada_proto::AgentState::QuotaExhausted { .. });
        let runs = !running(&was.state) && running(&now.state) && listed(&|i| i.kind == ActivityKind::Agent);
        answered || (waiting(was) && !waiting(now)) || runs
    }

    /// Whether the board, now `entries`, answers a decision the list shows open.
    pub(crate) fn activity_board_changed(&self, entries: &[olo_armada_proto::BoardEntry]) -> bool {
        self.activity.items.iter().any(|i| {
            matches!(&i.target, ActivityTarget::Decision { entry_id } if i.state == ActivityState::Open
                && !entries.iter().any(|e| &e.id == entry_id && e.section == olo_armada_proto::BoardSection::DecisionsForOwner))
        })
    }

    /// Pin `name`'s counted changes are news (`ServerPush::PinNews`): asked again unless its
    /// changes' row is listed as new already, or drawn new while the tab is in front, and the
    /// pin has its dot on Agent Pins. Listed seen, they are new now; not listed, a search may
    /// find them now (`is:new`), and the tab's count has them. (Its other rows, that it was
    /// pinned or asks the person for a look, say nothing of them. Seen on Agent Pins, its dot
    /// goes and its row here is as it was listed.) A search by what the row says, its words,
    /// who or when, is asked again all the same: the row may be one it finds no more.
    pub(crate) fn activity_pin_news(&mut self, tree_id: &str, name: &str, cx: &mut Cx<Self>) {
        use olo_armada_proto::activity::ActivityWording;
        let changes = |i: &ActivityItem| matches!(&i.target, ActivityTarget::Pin { name: n } if n == name) && matches!(i.wording.as_deref(), Some(ActivityWording::PinChanged { .. }));
        let by_what_it_says = self.activity_shown().find.is_some_and(|f| f.reads_words() || f.since_ms.is_some() || f.until_ms.is_some());
        if by_what_it_says || self.pin_shows_seen(name) || !self.activity.items.iter().any(|i| changes(i) && self.activity_drawn_new(i)) {
            self.activity_poke(tree_id, cx);
        }
    }

    /// How far the host has come reading its older history (`ServerPush::ActivityRead`):
    /// said where the tab waits on it, and the list asked again as it ends.
    pub(crate) fn activity_read(&mut self, read: u64, of: u64, cx: &mut Cx<Self>) {
        if read >= of {
            if let Some(tree) = self.activity.tree_id.clone() {
                self.activity_poke(&tree, cx);
            }
        } else if let Some(reading) = self.activity.reading.as_mut() {
            *reading = ActivityReading { read, of };
            cx.invalidate();
        }
    }

    /// The daemon told of something that may change the list (an event of the tree shown,
    /// a file removed, the board changed): asked for again a moment after, once.
    pub(crate) fn activity_poke(&mut self, tree_id: &str, cx: &mut Cx<Self>) {
        if self.activity.tree_id.as_deref() != Some(tree_id) || std::mem::replace(&mut self.activity.due, true) {
            return;
        }
        cx.after(GATHER, Msg::Activity(ActivityMsg::Ask));
    }

    /// Whether the host sorts its Activity as the person chooses (an older one lists newest
    /// first whatever is asked: its headers sort nothing).
    pub(super) fn activity_sorts(&self) -> bool {
        self.status.as_ref().is_some_and(|s| s.activity && s.activity_sort)
    }

    /// The order the list is asked in: the person's, where the host sorts.
    pub(super) fn activity_order(&self) -> Option<ActivitySort> {
        order_on(self.activity.sort, self.status.as_ref())
    }

    /// The list asked of the host on a worker: the first page, or where `past`, the one
    /// after those listed. One at a time, and after the marks the person put on this project's
    /// items: asked while one is out, or they are on their way, it is asked again after.
    fn activity_ask(&mut self, past: bool, cx: &mut Cx<Self>) {
        let (Some(conn), Some(tree)) = (self.conn.clone(), self.activity.tree_id.clone()) else { return };
        if self.activity.asking || self.activity_marks_settled(&self.activity.host, &tree).is_none() {
            self.activity.again = true;
            return;
        }
        self.activity.asking = true;
        self.activity.asks += 1;
        let wanted = self.activity.wanted;
        let shown = self.activity_shown();
        let sort = self.activity_order();
        // (A row read since stays listed until the list is asked again, but `is:new` no longer
        // finds it.)
        let found = match &shown.find {
            Some(find) if sort.is_some() => self.activity.items.iter().filter(|i| find.matches_seen(!self.activity_drawn_new(i))).count(),
            _ => self.activity.items.len(),
        };
        // (And where a sorted search finds more than it lists, an older one takes its place,
        // anywhere in the order: the list is asked for again, with a page more.)
        let refill = past && self.activity.capped && found < self.activity.items.len();
        let past = past && !refill;
        // (Asked again, as many as are loaded, so a list scrolled down stays as it was: past a
        // page's most, the rest after it, a page at a time. A search just changed: a page.)
        let restart = std::mem::take(&mut self.activity.restart) && !past;
        let loaded = if restart { 0 } else { self.activity.items.len() as u32 + if refill { PAGE } else { 0 } };
        let limit = if past { PAGE } else { loaded.clamp(PAGE, ACTIVITY_PAGE_MAX) };
        // (What is new since the last list, whatever the filter shows: its notes.)
        let news_after = (self.activity.listed && !past).then_some(self.activity.newest);
        let fresh = self.activity_still_new(&shown);
        // (A sorted list is asked for past as many rows as the host still finds.)
        let after = match (past, sort.is_some()) {
            (false, _) => (None, 0),
            (true, true) => (None, found as u32),
            (true, false) => page_after(&self.activity.items, false),
        };
        // (A sort just chosen: the list asked on till the row it follows is in it.)
        // (And one wanted from further down, a message of a conversation: asked on till it is.)
        let reach = self.activity.resort.flatten().or(self.activity.want.filter(|item| item.seek).map(|item| item.seq)).filter(|_| !past);
        let older = !self.status.as_ref().is_some_and(|s| s.activity);
        // (The whole list's counts, for the filters and the heading, with a first page, from
        // a host that has them.)
        let counted = self.activity_searches() && !past;
        let weak = Arc::downgrade(&conn);
        let asked_fresh = fresh.clone();
        #[cfg(test)]
        let watch = self.call_watch();
        cx.work(
            move || {
                #[cfg(test)]
                let _watch = watch;
                if older {
                    // (A daemon with no Activity: its files, as items, all of them seen.)
                    return match conn.call(Request::DeliveryList { tree_id: tree }) {
                        Ok(ResponseData::Deliveries(files)) => Ok(files_alone(files, &shown)),
                        Ok(_) => Err(olo_kit::tr!("The host’s answer wasn’t understood.").to_owned()),
                        Err(e) => Err(olo_kit_base::words::of_said(&e).to_string()),
                    };
                }
                let first = std::cell::Cell::new(counted);
                let ask = |(before_seq, skip): (Option<u64>, u32), limit: u32, news_after: Option<u64>| {
                    let (tree_id, counts) = (tree.clone(), first.replace(false));
                    let request = match &shown.find {
                        Some(find) => {
                            Request::ActivitySearch { tree_id, find: find.clone(), kinds: Vec::new(), archived: false, before_seq, limit, news_after, sort, skip, counts, fresh: fresh.clone() }
                        }
                        None => Request::ActivityList { tree_id, kinds: shown.kinds.clone(), archived: shown.archived, before_seq, limit, news_after, sort, skip, counts },
                    };
                    match conn.call(request) {
                        Ok(ResponseData::Activity(page)) => Ok(page),
                        Ok(_) => Err(olo_kit::tr!("The host’s answer wasn’t understood.").to_owned()),
                        Err(e) => Err(olo_kit_base::words::of_said(&e).to_string()),
                    }
                };
                let page = ask(after, limit, news_after)?;
                if past {
                    return Ok(page);
                }
                filled(page, loaded, reach, sort.is_some(), |listed, n| ask(page_after(listed, sort.is_some()), n, None))
            },
            move |page| Msg::Activity(ActivityMsg::Listed(weak, Asked { wanted, sort, past, restart, fresh: asked_fresh }, page)),
        );
    }

    fn activity_listed(&mut self, conn: Weak<ArmadaConn>, asked: Asked, page: Result<ActivityPage, String>, cx: &mut Cx<Self>) {
        let Asked { wanted, sort, past, restart, fresh } = asked;
        // (Another project's, or this one's from before the person left it and came back: it
        // has been asked for since.)
        if !self.still_connected_by(&conn) || wanted < self.activity.since {
            return;
        }
        self.activity.asking = false;
        let wanted = self.activity.wanted == wanted && self.activity_order() == sort;
        // (The person has looked at rows since this was asked. It was found by what was new
        // then, so it could take away rows still drawn new. It is let go, and asked for again.)
        let stale = wanted && self.activity_still_new(&self.activity_shown()) != fresh;
        if stale || !wanted {
            self.activity.restart |= restart;
        } else {
            match page {
                Ok(page) => self.activity_took(page, past, cx),
                // A background refresh must leave the result of a command visible.
                Err(why) if self.toast.is_none() => self.say(olo_kit::tr!("Activity couldn’t be read: {}", why), true, cx),
                Err(_) => {}
            }
        }
        let again = std::mem::take(&mut self.activity.again);
        if again || stale {
            self.activity_ask(past && !again, cx);
        }
        cx.invalidate();
    }

    /// A pin of a project other than the one shown asks for the person, or waits on them
    /// (`ev`, a `PinAsked`): said in a note from the event, as Activity lists only the
    /// project shown. Pressed, its project is chosen and its pin shown.
    pub(crate) fn pin_asked_elsewhere(&mut self, ev: &olo_armada_proto::ArmadaEvent, cx: &mut Cx<Self>) {
        if ev.kind != olo_armada_proto::EventKind::PinAsked || self.active_tree.as_deref() == Some(ev.tree_id.as_str()) {
            return;
        }
        let Some(name) = ev.payload.get("name").and_then(|n| n.as_str()) else { return };
        let Some(tree) = self.trees.iter().find(|t| t.tree_id == ev.tree_id) else { return };
        let arrival = Arrival {
            host: self.host_key(),
            tree_id: ev.tree_id.clone(),
            tab: MainTab::Pins,
            also: Some((MainTab::Activity, None)),
            agent: None,
            item_id: name.to_owned(),
            from: ev.handle.clone().unwrap_or_default(),
            title: ev.summary.clone(),
            body: crate::projects::name(tree).to_owned(),
            asks: true,
        };
        self.arrived(arrival, many_pins, cx);
    }

    pub(super) fn refresh_activity_language(&mut self, cx: &mut Cx<Self>) {
        let pane = &mut self.activity;
        let language = olo_kit::words::current().code;
        if pane.language == language {
            return;
        }
        pane.language = language;
        for (search, hint) in [(&pane.search, "Search: words, kind:, by:"), (&self.sidebar_search, "Filter…")] {
            search.update(cx, |search, cx| {
                search.field().update(cx, |field, cx| {
                    field.set_hint(hint, cx);
                    field.set_name(hint, cx);
                })
            });
        }
        for item in &mut pane.items {
            if let Some(line) = pane.original.remove(&item.seq) {
                item.line = line;
            }
            if let Some(line) = display_line(item, language != "en") {
                pane.original.insert(item.seq, line);
            }
        }
    }

    /// A page taken: the list (or its older part), what is new said in a note, and, in
    /// front, seen.
    pub(super) fn activity_took(&mut self, mut page: ActivityPage, past: bool, cx: &mut Cx<Self>) {
        self.refresh_activity_language(cx);
        let pane = &mut self.activity;
        pane.checked = Some(chrono::Local::now().time());
        // (Nothing listed from part of the host's history, nor taken for listed: what was
        // done while it was read is no burst of notes after.)
        pane.reading = page.reading;
        if page.reading.is_some() {
            pane.items.clear();
            pane.original.clear();
            pane.more = false;
            pane.unseen = page.unseen;
            self.activity_sync_rows();
            return;
        }
        let translate = pane.language != "en";
        let format_rows = |pane: &mut ActivityPane, items: &mut [ActivityItem]| {
            for item in items {
                if let Some(line) = display_line(item, translate) {
                    pane.original.insert(item.seq, line);
                }
            }
        };
        pane.older = !self.status.as_ref().is_some_and(|s| s.activity);
        pane.total = page.total;
        pane.unseen = page.unseen;
        if let Some(counts) = page.counts.take() {
            pane.counts = Some(counts);
        }
        if !past {
            pane.capped = page.found.is_some_and(|f| f.capped);
            pane.so_far = page.found.is_some_and(|f| f.reading.is_some());
        }
        if past {
            // (A page that brings nothing new ends the paging till the list is asked again:
            // its end still in view, the same page would be asked for by itself, for ever.)
            let sorted = self.activity_order().is_some();
            let pane = &mut self.activity;
            let (mut next, more) = next_part(&pane.items, sorted, page);
            format_rows(pane, &mut next);
            pane.more = more;
            pane.items.extend(next);
            self.activity_sync_rows();
            self.refresh_activity_paths(false, cx);
            self.activity_seen(cx);
            return;
        }
        pane.more = page.more;
        let was_listed = std::mem::replace(&mut pane.listed, true);
        if page.newest > pane.newest {
            // (A conversation may have grown: read again, the one in the preview shown till then.)
            pane.preview.forget_threads();
        }
        pane.newest = pane.newest.max(page.newest);
        // (What came since the last list, unseen, of every kind whatever the filter shows:
        // said. Not the first list of a tree: what waited for the person is the tab's count,
        // not a burst of notes.)
        let mut fresh: Vec<ActivityItem> = if was_listed { page.news } else { Vec::new() };
        for item in &mut fresh {
            let _ = display_line(item, translate);
        }
        pane.original.clear();
        format_rows(pane, &mut page.items);
        pane.items = page.items;
        if let Some(item) = pane.want.take().filter(|item| item.since == pane.since) {
            if pane.items.iter().any(|i| i.seq == item.seq || i.seqs.contains(&item.seq)) {
                self.activity_select(item.seq, cx);
            } else if item.seek {
                self.say(olo_kit::tr!("That message is archived, or the host no longer has it.").to_owned(), true, cx);
            }
        }
        let (host, tree) = (self.activity.host.clone(), self.activity.tree_id.clone().unwrap_or_default());
        let project = self.trees.iter().find(|t| t.tree_id == tree).map_or_else(|| tree.clone(), |t| crate::projects::name(t).to_owned());
        for item in fresh.into_iter().rev() {
            // (Nor what the person is looking at already: the agent asking, selected on the
            // Agent tab; a pin with Agent Pins in front; a decision with the Board.)
            let also = match &item.target {
                ActivityTarget::Approval { handle, .. } | ActivityTarget::Question { handle, .. } => Some((MainTab::Agent, Some(handle.clone()))),
                ActivityTarget::Pin { .. } => Some((MainTab::Pins, None)),
                ActivityTarget::Decision { .. } => Some((MainTab::Board, None)),
                _ => None,
            };
            // (A reply to the person, pressed, shows its agent with the messages open at it.)
            if item.kind == ActivityKind::Message
                && let (ActivityTarget::Agent { handle }, Some(message)) = (&item.target, &item.message)
            {
                let words = match item.wording.as_deref() {
                    Some(olo_armada_proto::activity::ActivityWording::Replied { text, .. }) => text.clone(),
                    _ => item.line.clone(),
                };
                let arrival = Arrival {
                    host: host.clone(),
                    tree_id: tree.clone(),
                    tab: MainTab::Agent,
                    also: Some((MainTab::Activity, None)),
                    agent: Some(handle.clone()),
                    item_id: message.clone(),
                    from: handle.clone(),
                    title: olo_kit::tr!("{} replied", handle),
                    body: crate::message_words::first_words(&words),
                    asks: false,
                };
                self.arrived(arrival, many_replies, cx);
                continue;
            }
            let mut arrival = Arrival {
                host: host.clone(),
                tree_id: tree.clone(),
                tab: MainTab::Activity,
                also,
                agent: None,
                item_id: item.seq.to_string(),
                from: item.by.clone().unwrap_or_default(),
                title: item.line.clone(),
                body: project.clone(),
                asks: item.kind == ActivityKind::WantsYou,
            };
            // (A pin's, pressed, shows the pin itself on Agent Pins: Activity in front, it is
            // no news either.)
            if let ActivityTarget::Pin { name } = &item.target {
                (arrival.tab, arrival.also, arrival.item_id) = (MainTab::Pins, Some((MainTab::Activity, None)), name.clone());
                self.arrived(arrival, many_pins, cx);
                continue;
            }
            self.arrived(arrival, many_new, cx);
        }
        self.activity_sync_rows();
        // (The list in a sort just chosen: the row it follows shown, where the keyboard is,
        // or its top.)
        if let Some(follow) = self.activity.resort.take() {
            let row = follow.and_then(|seq| self.activity.items.iter().position(|i| i.seq == seq));
            if let Some(row) = row {
                let mut state = self.activity.list.state_mut();
                (state.cursor, state.anchor) = (Some(row), Some(row));
            }
            self.activity.list.reveal(cx, row.unwrap_or(0));
        }
        self.refresh_activity_paths(false, cx);
        self.activity_seen(cx);
        self.pins_new(page.pins_new, cx);
        self.replies_came(page.replies_new, cx);
    }

    /// Activity shown under Messages, message event `seq` selected in it where given.
    pub(crate) fn activity_messages(&mut self, seq: Option<u64>, cx: &mut Cx<Self>) {
        self.message(Msg::SelectTab(MainTab::Activity.index()), cx);
        let query = query_of(Filter::Messages);
        let listed = |pane: &ActivityPane| seq.is_none_or(|seq| pane.items.iter().any(|i| i.seq == seq));
        if self.activity.query == query && listed(&self.activity) {
            if let Some(seq) = seq {
                self.activity_select(seq, cx);
            }
            return;
        }
        self.activity.want = seq.map(|seq| PendingItem { seq, since: self.activity.since, seek: true });
        if self.activity.query != query {
            self.activity_search_for(query, cx);
        } else {
            self.navigation.cancel_visit();
            self.activity.wanted += 1;
            self.activity_ask(false, cx);
        }
    }

    /// A message of the conversation in the preview pressed: selected in the list, which goes
    /// to Messages where it leaves that one out.
    pub(crate) fn activity_choose_message(&mut self, seq: u64, cx: &mut Cx<Self>) {
        if self.activity.items.iter().any(|i| i.seq == seq) {
            self.navigation.cancel_visit();
            self.activity_select(seq, cx);
        } else {
            self.activity_messages(Some(seq), cx);
        }
    }

    /// The tab in front, in the window the person is using: what it lists is seen now,
    /// and kept new on the rows until the tab is left.
    pub(crate) fn activity_looked(&mut self, cx: &mut Cx<Self>) {
        // (Each saved file shown is checked again: Activity's file rows, and the files of
        // the pins shown, which are Agent Pins' in front or the pin Activity's preview
        // draws. In one call, so a file that is both is checked once.)
        let mut keys = self.activity_file_keys();
        keys.extend(self.pin_file_keys_shown());
        self.check_saved_paths(keys, true, cx);
        self.activity_seen(cx);
    }

    fn activity_seen(&mut self, cx: &mut Cx<Self>) {
        if self.helm.active || self.tab != MainTab::Activity || !cx.is_window_active() || self.activity.older {
            return;
        }
        self.activity.look_on_reveal = self.activity_covered();
        if self.activity.look_on_reveal {
            return;
        }
        // (Not what the person keeps unread: that stays new till they read it.)
        let looked = |i: &ActivityItem| !i.seen && !i.archived && !i.kept_unread;
        // (Those drawn new still are looked at again, whatever else is listed.)
        let drawn: Vec<u64> = self.activity.items.iter().filter(|i| looked(i) || self.activity.fresh.contains(&i.seq)).map(|i| i.seq).collect();
        if !drawn.is_empty() {
            self.activity.fresh.look(drawn);
        }
        let unseen: Vec<&ActivityItem> = self.activity.items.iter().filter(|i| looked(i)).collect();
        if !unseen.is_empty()
            && let Some(under_way) = activity_marks::UnderWay::begin()
        {
            let seqs: Vec<u64> = unseen.iter().flat_map(|i| i.seqs.iter().copied()).collect();
            let to = counted_in(unseen.iter().copied());
            let pins = unseen.iter().any(|item| item.kind == ActivityKind::Pin).then_some(PinsSeen::Activity);
            let n = unseen.iter().filter(|i| counted(i)).count() as u32;
            self.activity.items.iter_mut().filter(|i| looked(i)).for_each(|i| i.seen = true);
            self.activity.unseen = self.activity.unseen.saturating_sub(n);
            self.activity_mark_seen(seqs, to, pins, under_way, cx);
        }
        self.arrivals_seen(MainTab::Activity, cx);
    }

    /// The replies of events `seqs` seen in their agent's messages: seen here too, at once.
    /// (One not listed is off the count as the host hears of it: [`Self::activity_seen_there`].)
    pub(crate) fn activity_replies_seen(&mut self, seqs: &[u64]) {
        let mut gone = 0;
        for item in self.activity.items.iter_mut().filter(|i| !i.kept_unread && i.seqs.iter().any(|seq| seqs.contains(seq))) {
            gone += u32::from(counted(item));
            item.seen = true;
        }
        self.activity.unseen = self.activity.unseen.saturating_sub(gone);
    }

    /// The host has heard so: its list and its count are asked for again.
    pub(crate) fn activity_seen_there(&mut self, cx: &mut Cx<Self>) {
        self.activity_ask(false, cx);
    }

    /// The tab left: its items are no longer drawn new.
    pub(crate) fn activity_left(&mut self) {
        self.activity.fresh.clear();
        self.activity.look_on_reveal = false;
    }

    /// Events `seqs` marked seen on a worker, as the person looks at them: at once, whatever
    /// else is on its way, as the host leaves what they keep unread as it is. They are of the
    /// pins' counted changes as far as `counted_to`: those the person was shown, in the items
    /// listed or in the pins drawn (`told`: which telling of pins seen, [`Self::pins_told`]).
    pub(crate) fn activity_mark_seen(&mut self, seqs: Vec<u64>, counted_to: Vec<PinCounted>, told: Option<PinsSeen>, under_way: activity_marks::UnderWay, cx: &mut Cx<Self>) {
        let (Some(conn), Some(tree)) = (self.conn.clone(), self.activity.tree_id.clone()) else { return };
        let project = self.project_generation;
        cx.work(move || activity_marks::looked(conn, &tree, seqs, counted_to, under_way), move |answer| Msg::Activity(ActivityMsg::Done(project, answer, String::new(), told)));
    }

    /// Marks the person made on items (events `seqs`) by a command, put on their host after
    /// the ones they made before: a list asked for before them is let go, and asked for again
    /// once they are on. `said` then. They are of the pins' counted changes as far as
    /// `counted_to`, as the items were listed ([`counted_in`]).
    #[allow(clippy::too_many_arguments)]
    fn activity_mark(
        &mut self,
        seqs: Vec<u64>,
        counted_to: Vec<PinCounted>,
        seen: Option<bool>,
        archived: Option<bool>,
        unread: Option<bool>,
        under_way: activity_marks::UnderWay,
        said: String,
        cx: &mut Cx<Self>,
    ) {
        let (Some(conn), Some(tree)) = (self.conn.clone(), self.activity.tree_id.clone()) else { return };
        if seqs.is_empty() {
            return;
        }
        // (An older host knows no such mark: asked without it.)
        let unread = unread.filter(|_| self.status.as_ref().is_some_and(|s| s.activity_unread));
        self.activity.wanted += 1;
        // (Archived or brought back, what the counts beside the search are of has changed.)
        self.activity.again |= self.activity.asking || archived.is_some();
        let of = (self.activity.host.clone(), tree);
        self.activity_send_mark(of, activity_marks::Mark { conn, seqs, counted_to, seen, archived, unread, under_way }, said, cx);
    }

    /// `mark` sent after those of project `of` made before it, by a thread of the marks' own:
    /// this window may close before it is.
    fn activity_send_mark(&mut self, of: activity_marks::Of, mark: activity_marks::Mark, said: String, cx: &mut Cx<Self>) {
        self.activity.marked += 1;
        self.activity.marks.entry(of.clone()).or_default().push_back(said);
        let to = cx.messenger();
        self.activity.marking.put(of.clone(), mark, move |answer| {
            to.send(Msg::Activity(ActivityMsg::Marked(of, answer)));
        });
    }

    /// The first of project `of`'s marks answered by its host. With none left, the list that
    /// waited for them is asked for, and a visit that did goes on. One that failed says so,
    /// and the list is asked for again, for the rows and the count to be as the host has them.
    fn activity_marked(&mut self, of: activity_marks::Of, answer: Result<(), String>, cx: &mut Cx<Self>) {
        let Some(marks) = self.activity.marks.get_mut(&of) else { return };
        let said = marks.pop_front().unwrap_or_default();
        if marks.is_empty() {
            self.activity.marks.remove(&of);
            self.visit_after_marks(&of, cx);
        }
        if (Some(&of.1), &of.0) != (self.activity.tree_id.as_ref(), &self.activity.host) {
            return;
        }
        if let Err(why) = answer {
            self.activity.again = true;
            self.say(why, true, cx);
        } else if !said.is_empty() {
            self.say(said, false, cx);
        }
        if !self.activity.marks.contains_key(&of) && std::mem::take(&mut self.activity.again) {
            self.activity_ask(false, cx);
        }
        cx.invalidate();
    }

    /// How many marks the person had made by commands as those on items of `tree`, on `host`
    /// (as [`ArmadaApp::host_key`] says it), were all put on it; none while any is on its way.
    /// A list read since then has them.
    pub(crate) fn activity_marks_settled(&self, host: &str, tree: &str) -> Option<u64> {
        (!self.activity.marks.contains_key(&(host.to_owned(), tree.to_owned()))).then_some(self.activity.marked)
    }

    /// How many items the person hasn't seen (the tab's slate count).
    pub(crate) fn activity_unseen(&self) -> u32 {
        if self.activity.older { 0 } else { self.activity.unseen }
    }

    /// The item of event `seq` selected, alone (a note pressed).
    pub(crate) fn activity_select(&mut self, seq: u64, cx: &mut Cx<Self>) {
        let Some(row) = self.activity.items.iter().position(|i| i.seq == seq || i.seqs.contains(&seq)) else {
            self.activity.want = Some(PendingItem { seq, since: self.activity.since, seek: false });
            return;
        };
        self.activity.want = None;
        self.activity.selected = BTreeSet::from([self.activity.items[row].seq]);
        self.activity_sync_rows();
        self.activity.list.reveal(cx, row);
        cx.invalidate();
    }

    /// A row's own menu: the Item menu, as on the menu bar and under the footer's More. A
    /// row not selected is selected alone first.
    fn activity_context(&mut self, row: usize, at: olo_kit::Point<olo_kit::Pixels>, cx: &mut Cx<Self>) {
        let Some(seq) = self.activity.items.get(row).map(|i| i.seq) else { return };
        if !self.activity.selected.contains(&seq) {
            self.navigation.cancel_visit();
            self.activity.selected = BTreeSet::from([seq]);
            self.activity_sync_rows();
        }
        let menu = self.activity_item_menu(Menu::new("Item"), ItemPlace::Row);
        let view = cx.view_ref();
        olo_kit::menu::context_menu(cx, menu, at, move |command, wcx| {
            view.send(wcx, Msg::Activity(ActivityMsg::Command(ItemPlace::Row, command.to_owned())));
        });
        cx.invalidate();
    }

    /// What is selected, as items, in the list's order.
    fn activity_chosen(&self) -> Vec<&ActivityItem> {
        self.activity.items.iter().filter(|i| self.activity.selected.contains(&i.seq)).collect()
    }

    /// The files of what is selected that are still on the host.
    fn activity_chosen_files(&self) -> Vec<Delivery> {
        self.activity_chosen().into_iter().filter_map(|i| i.file.clone()).collect()
    }

    /// The list's selection, from the items selected (the rows move as items come and go).
    pub(super) fn activity_sync_rows(&mut self) {
        self.activity.who_names = self.activity.items.iter().filter_map(|i| who_of(i).map(|w| (w.to_owned(), is_persons(i)))).collect();
        let rows: Vec<u64> = self.activity.items.iter().map(|i| i.seq).collect();
        let listed: std::collections::HashSet<u64> = rows.iter().copied().collect();
        self.activity.selected.retain(|seq| listed.contains(seq));
        let mut state = self.activity.list.state_mut();
        state.selected = rows.iter().enumerate().filter(|(_, seq)| self.activity.selected.contains(*seq)).map(|(i, _)| i).collect();
        if state.selected.is_empty() {
            state.anchor = None;
        }
        if state.cursor.is_some_and(|c| c >= rows.len()) {
            state.cursor = None;
        }
    }

    /// Edit ▸ Select None: nothing selected in the list (Escape leaves what is).
    pub(crate) fn activity_select_none(&mut self, cx: &mut Cx<Self>) {
        self.navigation.cancel_visit();
        self.activity.want = None;
        self.activity.selected.clear();
        self.activity_sync_rows();
        cx.invalidate();
    }

    /// Edit ▸ Select All, over the list.
    pub(crate) fn activity_select_all(&mut self, cx: &mut Cx<Self>) {
        self.navigation.cancel_visit();
        self.activity.want = None;
        self.activity.selected = self.activity.items.iter().map(|i| i.seq).collect();
        self.activity_sync_rows();
        cx.invalidate();
    }

    fn activity_saved_key(&self, item_id: &str) -> Option<SavedKey> {
        Some(SavedKey { host: self.activity.host.clone(), tree: self.activity.tree_id.clone()?, item: item_id.to_owned() })
    }

    /// Where this computer recorded the file, unless a worker found it missing.
    pub(crate) fn activity_saved_path(&self, item_id: &str) -> Option<PathBuf> {
        let path = self.activity.saved.get(&self.activity.host, self.activity.tree_id.as_deref()?, item_id)?;
        let key = self.activity_saved_key(item_id)?;
        (!self.activity.saved.missing(&key)).then(|| path.clone())
    }

    pub(crate) fn activity_preview_version(&self, item_id: &str) -> (u64, u64) {
        self.activity_saved_key(item_id).map_or((0, 0), |key| self.activity.saved.preview_version(&key))
    }

    pub(crate) fn activity_preview_probe(&self, item_id: &str) -> Option<SavedProbe> {
        self.activity.saved.probe(self.activity_saved_key(item_id)?)
    }

    fn refresh_activity_paths(&mut self, all: bool, cx: &mut Cx<Self>) {
        let keys = self.activity_file_keys();
        self.check_saved_paths(keys, all, cx);
    }

    fn activity_covered(&self) -> bool {
        self.side_pane.alone() && self.side_pane.showing()
    }

    /// The files Activity's rows are of, as its record keys them; none where Activity is
    /// not in front.
    fn activity_file_keys(&self) -> BTreeSet<SavedKey> {
        if self.tab != MainTab::Activity || self.helm.active || self.activity_covered() {
            return BTreeSet::new();
        }
        let Some(tree) = self.activity.tree_id.as_deref() else { return BTreeSet::new() };
        let host = &self.activity.host;
        self.activity
            .items
            .iter()
            .filter_map(|row| match &row.target {
                ActivityTarget::File { item_id } => Some(SavedKey { host: host.clone(), tree: tree.to_owned(), item: item_id.clone() }),
                _ => None,
            })
            .collect()
    }

    /// The pin Activity's preview draws as Agent Pins does: the preview pane drawn, one row
    /// selected, of a pin (its row, or a question of it), the pin not removed and still
    /// among the pins.
    pub(crate) fn previewed_pin(&self) -> Option<&olo_armada_proto::PinInfo> {
        if !self.activity.preview.drawn {
            return None;
        }
        let [item] = self.activity_chosen()[..] else { return None };
        let ActivityTarget::Pin { name } = &item.target else { return None };
        if !matches!(item.kind, ActivityKind::Pin | ActivityKind::WantsYou) || item.state == ActivityState::Removed {
            return None;
        }
        self.pins.iter().find(|pin| &pin.name == name)
    }

    /// The recorded copies of `keys` checked on a worker: each of them (`all`), or those
    /// never checked. A file being checked is not checked a second time beside it; asked
    /// for with `all` meanwhile, it is checked once more after.
    pub(crate) fn check_saved_paths(&mut self, keys: BTreeSet<SavedKey>, all: bool, cx: &mut Cx<Self>) {
        let saved = &self.activity.saved;
        let pending = &mut self.activity.presence_pending;
        let probes = keys
            .into_iter()
            .filter(|key| all || !saved.presence.contains_key(key))
            .filter_map(|key| saved.probe(key))
            .filter(|p| match pending.entry((p.key.clone(), p.revision)) {
                std::collections::btree_map::Entry::Occupied(mut at) => {
                    *at.get_mut() |= all;
                    false
                }
                std::collections::btree_map::Entry::Vacant(at) => {
                    at.insert(false);
                    true
                }
            })
            .collect();
        Self::check_activity_paths(probes, cx);
    }

    fn check_activity_paths(probes: Vec<SavedProbe>, cx: &mut Cx<Self>) {
        if probes.is_empty() {
            return;
        }
        cx.work(
            move || {
                probes
                    .into_iter()
                    .map(|probe| {
                        let exists = probe.check();
                        (probe, exists)
                    })
                    .collect()
            },
            |result| Msg::Activity(ActivityMsg::PathsChecked(result)),
        );
    }

    fn check_activity_files(&mut self, action: FileAction, files: Vec<(String, Option<Delivery>)>, cx: &mut Cx<Self>) {
        let mut visit = self.activity_file_visit();
        if action == FileAction::Open {
            visit.opening = self.activity_opening();
        }
        if files.is_empty() || !self.activity_file_visit_is_current(&visit) {
            return;
        }
        let may_download = action == FileAction::Save || (action == FileAction::OpenRow && files.iter().any(|(_, file)| file.as_ref().is_some_and(|f| f.kind == DeliveryKind::File)));
        let reserved = if may_download { self.reserve_activity_save(None, cx) } else { None };
        if action == FileAction::Save && reserved.is_none() {
            return;
        }
        self.check_activity_file_paths(visit, action, files, reserved, cx);
    }

    fn check_activity_file_paths(&mut self, visit: FileVisit, action: FileAction, files: Vec<(String, Option<Delivery>)>, reserved: Option<u64>, cx: &mut Cx<Self>) {
        let files: Vec<_> = files
            .into_iter()
            .map(|(item, delivery)| {
                let saved = self.activity_saved_key(&item).and_then(|key| self.activity.saved.probe(key));
                (item, delivery, saved)
            })
            .collect();
        cx.work(
            move || {
                files
                    .into_iter()
                    .map(|(item, delivery, saved)| CheckedFile {
                        item,
                        delivery,
                        saved: saved.map(|probe| {
                            let exists = probe.check();
                            (probe, exists)
                        }),
                    })
                    .collect()
            },
            move |checked| Msg::Activity(ActivityMsg::FilesChecked(visit, reserved, action, checked)),
        );
    }

    fn checked_activity_files(&mut self, visit: FileVisit, reserved: Option<u64>, action: FileAction, files: Vec<CheckedFile>, cx: &mut Cx<Self>) {
        let can_download = reserved.is_some_and(|id| self.take_activity_save_check(id, cx));
        if !self.activity_file_visit_is_current(&visit) {
            if can_download {
                self.update_picture_windows();
            }
            return;
        }
        if action == FileAction::Save && !can_download {
            return;
        }
        let changed_path = files.iter().any(|file| {
            let Some(key) = self.activity_saved_key(&file.item) else { return file.saved.is_some() };
            let revision = self.activity.saved.get(&key.host, &key.tree, &key.item).map(|_| self.activity.saved.revision(&key));
            revision != file.saved.as_ref().map(|(probe, _)| probe.revision)
        });
        if changed_path {
            let reserved = if can_download { self.reserve_activity_save(None, cx) } else { None };
            self.check_activity_file_paths(visit, action, files.into_iter().map(|file| (file.item, file.delivery)).collect(), reserved, cx);
            return;
        }
        let mut changed = false;
        let mut present = Vec::new();
        let mut missing = Vec::new();
        for file in files {
            if let Some((probe, exists)) = file.saved {
                changed |= self.activity.saved.observe(probe, exists, true);
            }
            if let Some(path) = self.activity_saved_path(&file.item) {
                let name = file.delivery.map(|f| f.name).unwrap_or_else(|| path.file_name().map_or(file.item.clone(), |n| n.to_string_lossy().into_owned()));
                present.push((file.item, path, name));
            } else if let Some(delivery) = file.delivery {
                missing.push(delivery);
            }
        }
        if changed {
            cx.invalidate();
        }
        let save_missing = action == FileAction::Save || (action == FileAction::OpenRow && present.is_empty());
        if can_download && save_missing && !missing.is_empty() {
            self.activity_save(missing, cx);
            return;
        }
        if changed || reserved.is_some() {
            self.update_picture_windows();
        }
        match action {
            FileAction::Save => {}
            FileAction::OpenRow if present.is_empty() && missing.is_empty() => {
                self.say(olo_kit::tr!("That file has been removed from the host.").to_owned(), false, cx);
            }
            FileAction::Open | FileAction::OpenRow | FileAction::Show if !present.is_empty() => cx.work(
                move || {
                    let mut opened = Vec::new();
                    if action == FileAction::Show {
                        return (opened, saving::show_in_folder(&present[0].1));
                    }
                    let result = present.into_iter().try_for_each(|(item, path, name)| saving::open_saved(&path, &name).map(|()| opened.push(item)));
                    (opened, result)
                },
                move |(opened, result)| Msg::Activity(ActivityMsg::FilesOpened(visit, opened, result)),
            ),
            _ => {}
        }
    }

    /// The host's name, as what is saved from it is filed under.
    pub(crate) fn saves_under(&self) -> String {
        self.host_label().filter(|l| !l.trim().is_empty()).unwrap_or_else(|| "olo-armadad".into())
    }

    /// `item` opened by the person, from its row or from the preview's button: its file saved
    /// or opened, the rest shown where it is; and read.
    pub(crate) fn activity_show_item(&mut self, item: ActivityItem, cx: &mut Cx<Self>) {
        self.activity_opened(|i| i.seq == item.seq, cx);
        self.activity_show(item, cx);
    }

    /// The items of Open File: of those selected, the ones kept unread that have a file.
    fn activity_opening(&mut self) -> Option<Arc<Opening>> {
        let file = |i: &ActivityItem| if let ActivityTarget::File { item_id } = &i.target { Some(item_id.clone()) } else { None };
        let rows: Vec<OpeningRow> = self.activity_chosen().into_iter().filter(|i| i.kept_unread).filter_map(|i| Some(OpeningRow { file: file(i)?, seq: i.seq, seqs: i.seqs.clone() })).collect();
        if rows.is_empty() {
            return None;
        }
        let (conn, tree) = (self.conn.as_ref()?, self.activity.tree_id.clone()?);
        let opening = Arc::new(Opening { of: (self.activity.host.clone(), tree), conn: Arc::downgrade(conn), rows: Mutex::new(rows) });
        self.activity.opening.retain(|o| o.strong_count() > 0);
        self.activity.opening.push(Arc::downgrade(&opening));
        Some(opening)
    }

    /// Files `opened` are open, of those of `opening`: their items kept unread no longer,
    /// listed still or not.
    fn activity_files_opened(&mut self, opening: &Opening, opened: &[String], cx: &mut Cx<Self>) {
        let rows: Vec<OpeningRow> = opening.rows.lock().unwrap_or_else(|e| e.into_inner()).iter().filter(|r| opened.contains(&r.file)).cloned().collect();
        let here = (Some(&opening.of.1), &opening.of.0) == (self.activity.tree_id.as_ref(), &self.activity.host);
        let (listed, gone): (Vec<_>, Vec<_>) = rows.into_iter().partition(|r| here && self.activity.items.iter().any(|i| i.seq == r.seq));
        self.activity_opened(|i| listed.iter().any(|r| r.seq == i.seq), cx);
        let Some(conn) = opening.conn.upgrade().filter(|_| !gone.is_empty()) else { return };
        let Some(under_way) = activity_marks::UnderWay::begin() else { return };
        // (Counted by the tab, though not listed: the list says so once it is asked again.)
        if here {
            self.activity.wanted += 1;
            self.activity.again = true;
        }
        let seqs = gone.into_iter().flat_map(|r| r.seqs).collect();
        self.activity_send_mark(opening.of.clone(), activity_marks::Mark { conn, seqs, counted_to: Vec::new(), seen: Some(true), archived: None, unread: Some(false), under_way }, String::new(), cx);
    }

    /// The person opened the items `which` picks: kept unread no longer.
    pub(crate) fn activity_opened(&mut self, which: impl Fn(&ActivityItem) -> bool, cx: &mut Cx<Self>) {
        let kept: Vec<u64> = self.activity.items.iter().filter(|i| i.kept_unread && which(i)).map(|i| i.seq).collect();
        self.activity_mark_items_read(&kept, cx);
    }

    fn activity_show(&mut self, item: ActivityItem, cx: &mut Cx<Self>) {
        let show_agent = |this: &mut Self, handle: String, cx: &mut Cx<Self>| {
            this.choose_agent(handle);
            this.keep_agent_row();
            this.sync_terminal_for_selected(cx);
            this.message(Msg::SelectTab(MainTab::Agent.index()), cx);
        };
        // (A message with a person at one end is among its agent's: shown there. Its agent
        // removed, the preview has all there is of it.)
        if let (Some(message), ActivityTarget::Agent { handle }) = (&item.message, &item.target)
            && self.replies_kept()
        {
            if self.activity.preview.is_gone(message, self.activity.tree_id.as_deref().unwrap_or_default(), handle, cx) {
                return;
            }
            if !item.between_agents {
                return self.show_message(handle.clone(), message.clone(), cx);
            }
        }
        match item.target {
            ActivityTarget::File { item_id } => self.check_activity_files(FileAction::OpenRow, vec![(item_id, item.file)], cx),
            ActivityTarget::Pin { name } => {
                self.message(Msg::SelectTab(MainTab::Pins.index()), cx);
                self.pin_reveal(name.clone(), cx);
            }
            ActivityTarget::Approval { handle, .. } | ActivityTarget::Question { handle, .. } | ActivityTarget::Agent { handle } => show_agent(self, handle, cx),
            ActivityTarget::Decision { entry_id } => {
                self.board_pane.view = crate::board::BoardView::List;
                let current = self.board.iter().any(|entry| entry.id == entry_id);
                self.select_board_entries(if current { vec![entry_id] } else { Vec::new() });
                self.message(Msg::SelectTab(MainTab::Board.index()), cx);
            }
            ActivityTarget::Job { job_id } => {
                self.board_pane.view = crate::board::BoardView::Jobs;
                self.jobs_pane.show_job(job_id);
                self.message(Msg::SelectTab(MainTab::Board.index()), cx);
            }
            // (Its conversation to choose: its Advanced… window, at Conversation.)
            ActivityTarget::Conversation { handle } => {
                show_agent(self, handle.clone(), cx);
                self.open_advanced(cx);
                if let Some(agent) = self.current_agent().filter(|a| a.handle == handle) {
                    self.tell_advanced(&agent.tree_id, &agent.handle, crate::advanced::AdvancedMsg::Conversation(crate::advanced::ConversationMsg::Show));
                }
            }
            ActivityTarget::HostUpdate => match self.host_update_banner().and_then(|b| b.action) {
                // (Opening what happened doesn't replace Token Manager: Providers has the same Update.)
                Some(crate::update_bar::UpdateAction::UpdateTokenManager { .. }) => self.message(Msg::SelectTab(MainTab::TokenPool.index()), cx),
                Some(crate::update_bar::UpdateAction::RetryHostSync)
                    if self.status.as_ref().and_then(|s| s.host_pieces.as_ref()).is_some_and(|p| matches!(p.helper.sync, olo_armada_proto::PieceSyncState::NeedsHelper)) =>
                {
                    self.message(Msg::SelectTab(MainTab::Screens.index()), cx)
                }
                Some(action) => self.message(Msg::RunUpdateAction(action), cx),
                None => self.message(Msg::SelectTab(MainTab::Screens.index()), cx),
            },
            ActivityTarget::Unknown => {}
        }
        cx.invalidate();
    }

    /// View ▸ Show's `filter`: the search's `kind:` set to it, the rest of the search kept.
    pub(crate) fn activity_set_filter(&mut self, filter: Filter, cx: &mut Cx<Self>) {
        let mut query = self.activity.query.clone();
        olo_kit::search::set_filter(&mut query, FIND_KEYS, "kind", filter.kind_word().as_slice());
        self.activity_search_for(query, cx);
    }

    /// The search put back as `query` (a place gone back to), as its field shows it, with
    /// the list already found for it: nothing asked.
    pub(crate) fn activity_put_query(&mut self, query: String, cx: &mut Cx<Self>) {
        let to = query.clone();
        self.activity.search.update(cx, |s, cx| s.set_text(to, cx));
        (self.activity.query, self.activity.too_long) = (query, false);
        // (An answer on its way was asked for before this one: asked for again after it.)
        self.activity.wanted += 1;
        self.activity.again |= self.activity.asking;
    }

    /// The search put back as `query`, its field showing it, and the list asked for it.
    pub(crate) fn activity_search_for(&mut self, query: String, cx: &mut Cx<Self>) {
        let to = query.clone();
        self.activity.search.update(cx, |s, cx| s.set_text(to, cx));
        self.activity_set_query(query, cx);
    }

    /// The search now `query`: the list asked for again where what it asks changed (not for
    /// a space, or a filter half typed). The last list stays till the new one comes. One too
    /// long to ask for changes nothing but what is said beside the field: the last search
    /// stays, with its list. Whatever it is now, a Back or Forward still on its way would put
    /// another in its place, and goes no further.
    pub(crate) fn activity_set_query(&mut self, query: String, cx: &mut Cx<Self>) {
        if self.activity.too_long || self.activity.query != query {
            self.navigation.cancel_visit();
        }
        let now = olo_armada_proto::now_ms();
        let too_long = find_of(&query, now).is_err();
        if std::mem::replace(&mut self.activity.too_long, too_long) != too_long {
            cx.invalidate();
        }
        if too_long || self.activity.query == query {
            return;
        }
        // (Both at one time: "the past week" is another a moment later.)
        let was = Shown::of(&self.activity.query, self.status.as_ref(), now);
        self.activity.query = query;
        if Shown::of(&self.activity.query, self.status.as_ref(), now) == was {
            cx.invalidate();
            return;
        }
        // Only a conversation link follows its target into the Messages filter.
        self.activity.want = self.activity.want.filter(|item| item.seek && self.activity.query == query_of(Filter::Messages));
        self.activity.confirm = None;
        self.activity.restart = true;
        self.activity.wanted += 1;
        // The last search's reply is let go of when it comes, and the new list asked for.
        self.activity.again = self.activity.asking;
        self.activity_ask(false, cx);
        cx.invalidate();
    }

    pub(crate) fn activity_message(&mut self, msg: ActivityMsg, cx: &mut Cx<Self>) {
        match msg {
            ActivityMsg::Ask => {
                self.activity.due = false;
                self.activity_ask(false, cx);
            }
            ActivityMsg::Listed(conn, asked, page) => self.activity_listed(conn, asked, page, cx),
            ActivityMsg::Sorted => {
                let at = self.activity.list.state().sort;
                let by = |key: &str| [ActivitySortBy::When, ActivitySortBy::Who, ActivitySortBy::What].into_iter().find(|by| column_of(*by) == key);
                let sort = at.and_then(|(column, up)| Some(ActivitySort { by: by(self.activity.columns.get(column)?)?, up })).filter(|s| *s != NEWEST);
                if sort != self.activity.sort {
                    self.activity.sort = sort;
                    // (The row the keyboard is on, or the first selected, followed into the
                    // new order; the list asked for in it, an answer still out in the last
                    // let go when it comes.)
                    let state = self.activity.list.state();
                    let row = state.cursor.filter(|c| state.selected.contains(c)).or_else(|| state.single());
                    drop(state);
                    self.activity.resort = Some(row.and_then(|r| self.activity.items.get(r)).map(|i| i.seq));
                    self.activity.again = self.activity.asking;
                    self.activity_ask(false, cx);
                }
                cx.invalidate();
            }
            ActivityMsg::Archive(_) | ActivityMsg::RemoveFiles | ActivityMsg::ConfirmRemove if self.activity_save_busy() => {}
            ActivityMsg::Filter(i) => self.activity_set_filter(Filter::ALL.get(i).copied().unwrap_or_default(), cx),
            ActivityMsg::Searched => {
                let query = self.activity.search.read(cx).text(cx).to_owned();
                self.activity_set_query(query, cx);
            }
            // (Asked again of the menu as it is now: a menu left open while a save began, or the
            // host went, sent what was on when it opened.)
            ActivityMsg::Command(place, command) => {
                if self.activity_item_menu(Menu::new("Item"), place).find_action(&command).is_some_and(|a| a.enabled) {
                    self.activity_command(&command, cx);
                }
            }
            ActivityMsg::MarkRead(read) => self.activity_mark_read(read, cx),
            ActivityMsg::CopyReference => self.activity_copy_reference(cx),
            ActivityMsg::SelectNone => self.activity_select_none(cx),
            ActivityMsg::Context(row, at) => self.activity_context(row, at, cx),
            ActivityMsg::Picked => {
                self.activity.want = None;
                let rows: Vec<u64> = self.activity.items.iter().map(|i| i.seq).collect();
                let state = self.activity.list.state();
                self.activity.selected = state.selected.iter().filter_map(|r| rows.get(*r).copied()).collect();
                drop(state);
                cx.invalidate();
            }
            ActivityMsg::Opened(row) => {
                if let Some(item) = self.activity.items.get(row).cloned() {
                    self.activity_show_item(item, cx);
                }
            }
            ActivityMsg::Save | ActivityMsg::SaveAll if self.activity_save_busy() => {}
            ActivityMsg::SaveAll => {
                let files = self.activity.items.iter().filter_map(|i| i.file.clone()).filter(|f| f.kind == DeliveryKind::File).map(|file| (file.item_id.clone(), Some(file))).collect();
                self.check_activity_files(FileAction::Save, files, cx);
            }
            ActivityMsg::Save | ActivityMsg::Open | ActivityMsg::ShowInFolder => {
                let action = match msg {
                    ActivityMsg::Save => FileAction::Save,
                    ActivityMsg::Open => FileAction::Open,
                    _ => FileAction::Show,
                };
                let files = self.activity_chosen_files().into_iter().filter(|f| action != FileAction::Save || f.kind == DeliveryKind::File).map(|file| (file.item_id.clone(), Some(file))).collect();
                self.check_activity_files(action, files, cx);
            }
            ActivityMsg::PathsChecked(paths) => {
                let mut changed = false;
                let mut again_keys = Vec::new();
                for (probe, exists) in paths {
                    let key = (probe.key.clone(), probe.revision);
                    let again = self.activity.presence_pending.remove(&key).unwrap_or(false);
                    changed |= self.activity.saved.observe(probe, exists, false);
                    if again && !self.helm.active && self.activity.saved.revision(&key.0) == key.1 {
                        again_keys.push(key);
                    }
                }
                // (A file asked for again while its check ran is checked once more where it
                // is still shown: a file row Activity lists, or a file of a pin shown. Both
                // sets are made once for the batch, not looked up row by row for each file.)
                if !again_keys.is_empty() {
                    let of_pins = self.pin_file_keys_shown();
                    let on_activity = self.tab == MainTab::Activity;
                    let rows = if on_activity { self.activity.items.as_slice() } else { &[] };
                    let listed: BTreeSet<_> = rows
                        .iter()
                        .filter_map(|row| {
                            #[cfg(test)]
                            FOLLOW_UP_ROW_VISITS.with(|visits| visits.set(visits.get() + 1));
                            match &row.target {
                                ActivityTarget::File { item_id } => Some(item_id.as_str()),
                                _ => None,
                            }
                        })
                        .collect();
                    let (host, tree) = (&self.activity.host, self.activity.tree_id.as_deref());
                    let saved = &self.activity.saved;
                    let pending = &mut self.activity.presence_pending;
                    let follow = again_keys
                        .into_iter()
                        .filter(|(key, _)| of_pins.contains(key) || (on_activity && key.host == *host && tree == Some(key.tree.as_str()) && listed.contains(key.item.as_str())))
                        .filter_map(|key| {
                            let probe = saved.probe(key.0.clone())?;
                            pending.insert(key, false);
                            Some(probe)
                        })
                        .collect();
                    Self::check_activity_paths(follow, cx);
                }
                if changed {
                    self.update_picture_windows();
                    cx.invalidate();
                }
            }
            ActivityMsg::FilesChecked(visit, reserved, action, files) => self.checked_activity_files(visit, reserved, action, files, cx),
            ActivityMsg::FilesOpened(visit, opened, result) => {
                // (A row opened was read as it was: marked unread since, it stays so.)
                if let Some(opening) = &visit.opening {
                    self.activity_files_opened(opening, &opened, cx);
                }
                if !self.activity_file_visit_is_current(&visit) {
                    return;
                }
                if let Err(why) = result {
                    self.say(why, true, cx);
                }
            }
            ActivityMsg::Archive(archived) => {
                // (Those that aren't already: one brought back is seen, which none kept
                // unread may be made by this.)
                let mut chosen = self.activity_chosen();
                chosen.retain(|i| i.archived != archived);
                let n = chosen.len() as u64;
                if n == 0 {
                    return;
                }
                let Some(under_way) = activity_marks::UnderWay::begin() else { return };
                let seqs: Vec<u64> = chosen.iter().flat_map(|i| i.seqs.iter().copied()).collect();
                let shown: BTreeSet<u64> = chosen.iter().map(|i| i.seq).collect();
                let unseen_gone = chosen.iter().filter(|i| counted(i)).count() as u32;
                let to = counted_in(chosen.iter().copied());
                let said = if archived {
                    olo_kit::words::count(n, "1 item archived: it is under Archived.", "{n} items archived: they are under Archived.")
                } else {
                    olo_kit::words::count(n, "1 item back in Activity.", "{n} items back in Activity.")
                };
                // (Out of this list and its counts at once, marked seen; the host's next
                // list agrees.)
                self.activity.items.retain(|i| !shown.contains(&i.seq));
                self.activity.original.retain(|seq, _| !shown.contains(seq));
                self.activity.total = self.activity.total.saturating_sub(shown.len() as u32);
                self.activity.unseen = self.activity.unseen.saturating_sub(unseen_gone);
                // (Drawn new no longer: brought back, it is seen.)
                self.activity.fresh.forget(&shown.iter().copied().collect::<Vec<_>>());
                self.activity.selected.clear();
                self.activity_sync_rows();
                self.activity_mark(seqs, to, Some(true), Some(archived), None, under_way, said, cx);
                cx.invalidate();
            }
            ActivityMsg::RemoveFiles => {
                let ids: Vec<String> = self.activity_chosen_files().into_iter().map(|f| f.item_id).collect();
                if !ids.is_empty() {
                    self.focus_confirmation(cx);
                    self.activity.confirm = Some(ids);
                    cx.invalidate();
                }
            }
            ActivityMsg::CancelRemove => {
                self.activity.confirm = None;
                cx.invalidate();
            }
            ActivityMsg::ConfirmRemove => {
                let (Some(ids), Some(conn)) = (self.activity.confirm.take(), self.conn.clone()) else { return };
                let said = olo_kit::words::count(ids.len() as u64, "1 file removed from the host.", "{n} files removed from the host.");
                let tree_id = self.activity.tree_id.clone().unwrap_or_default();
                let project = self.project_generation;
                let watch = self.call_watch();
                cx.work(
                    move || {
                        let _watch = watch;
                        match conn.call(Request::DeliveryRemove { tree_id, item_ids: ids }) {
                            Ok(_) => Ok(()),
                            Err(e) => Err(olo_kit_base::words::of_said(&e).to_string()),
                        }
                    },
                    move |answer| Msg::Activity(ActivityMsg::Done(project, answer, said, None)),
                );
                cx.invalidate();
            }
            ActivityMsg::Stop(token) => {
                if self.saving_here().is_some_and(|saving| Arc::ptr_eq(&saving.stop, &token) && saving.host == self.host_key()) {
                    token.store(true, Ordering::Relaxed);
                }
            }
            ActivityMsg::Progress(token, progress) => {
                if let Some(saving) = self.activity.saving.iter_mut().find(|saving| Arc::ptr_eq(&saving.stop, &token)) {
                    saving.progress = progress;
                    if saving.host == self.activity.host {
                        cx.invalidate();
                    }
                }
            }
            ActivityMsg::PathsLoaded(writer, paths) => {
                if self.activity.saved.loaded(writer, paths) {
                    let mut keys = self.activity_file_keys();
                    keys.extend(self.pin_file_keys_shown());
                    self.check_saved_paths(keys, false, cx);
                    self.update_picture_windows();
                    cx.invalidate();
                }
            }
            ActivityMsg::Saved(receipt) => {
                self.activity.saved.recorded(receipt);
                self.update_picture_windows();
                cx.invalidate();
            }
            ActivityMsg::SavingEnded(token, ended) => {
                let Some(index) = self.activity.saving.iter().position(|saving| Arc::ptr_eq(&saving.stop, &token)) else { return };
                let saving = self.activity.saving.swap_remove(index);
                self.update_picture_windows();
                match (ended, saving.picture) {
                    (SavingEnd::Failed(why), Some(window)) => {
                        self.picture_save_failed(&saving.host, window, why, cx);
                        cx.invalidate();
                    }
                    _ if self.leaving_host() || saving.host != self.activity.host || saving.host != self.host_key() => {}
                    (SavingEnd::Failed(why), None) => self.say(why, true, cx),
                    (SavingEnd::Stopped, _) => self.say(olo_kit::tr!("Saving stopped: what was saved before is kept.").to_owned(), false, cx),
                    (SavingEnd::Saved(folder), _) => self.say(olo_kit::tr!("Saved in {}.", folder.display()), false, cx),
                }
            }
            ActivityMsg::Marked(of, answer) => self.activity_marked(of, answer, cx),
            ActivityMsg::Done(project, answer, said, told) => {
                if let Some(PinsSeen::AgentPins(nth)) = told {
                    self.pins_told(nth, answer.is_ok(), cx);
                }
                match answer {
                    _ if project != self.project_generation => {}
                    // The pin may already have changed again. Ask for its current
                    // dot and count instead of clearing the one we drew earlier.
                    Ok(()) if matches!(told, Some(PinsSeen::Activity)) => self.activity_ask(false, cx),
                    Ok(()) if said.is_empty() => {}
                    Ok(()) => self.say(said, false, cx),
                    Err(why) if !said.is_empty() || self.toast.is_none() => self.say(why, true, cx),
                    Err(_) => {}
                }
            }
            ActivityMsg::SplitMoved => cx.invalidate(),
            ActivityMsg::Preview(pmsg) => self.activity_preview_message(pmsg, cx),
        }
    }

    /// Mark as Read (`read`) or Mark as Unread, of what is selected (not the archived; what
    /// people did is never kept unread). Kept unread, an item stays new, and counted, till
    /// the person reads it, opens it or archives it.
    fn activity_mark_read(&mut self, read: bool, cx: &mut Cx<Self>) {
        let chosen: Vec<u64> = self.activity_chosen().iter().filter(|i| !i.archived && (read || !for_the_record(i))).map(|i| i.seq).collect();
        if read {
            self.activity_mark_items_read(&chosen, cx);
            return;
        }
        self.activity_mark_items(&chosen, false, cx);
    }

    /// Items `chosen` (by their seq) read: seen, kept unread no longer, and drawn read.
    fn activity_mark_items_read(&mut self, chosen: &[u64], cx: &mut Cx<Self>) {
        self.activity_mark_items(chosen, true, cx);
    }

    /// Items `chosen` (by their seq) read, or kept unread; drawn so, and the tab's count
    /// with them. Kept unread, each is counted, one the count had left out too.
    fn activity_mark_items(&mut self, chosen: &[u64], read: bool, cx: &mut Cx<Self>) {
        if chosen.is_empty() {
            return;
        }
        let Some(under_way) = activity_marks::UnderWay::begin() else { return };
        let of: HashSet<u64> = chosen.iter().copied().collect();
        let to = counted_in(self.activity.items.iter().filter(|i| of.contains(&i.seq)));
        let (mut seqs, mut of_pins) = (Vec::new(), false);
        for item in self.activity.items.iter_mut().filter(|i| of.contains(&i.seq)) {
            of_pins |= item.kind == ActivityKind::Pin;
            let was = counted(item);
            (item.seen, item.kept_unread) = (read, !read);
            item.uncounted &= read;
            match (was, counted(item)) {
                (true, false) => self.activity.unseen = self.activity.unseen.saturating_sub(1),
                (false, true) => self.activity.unseen += 1,
                _ => {}
            }
            seqs.extend(item.seqs.iter().copied());
        }
        self.activity.fresh.forget(chosen);
        // (Unread again, no file being opened reads it.)
        for opening in self.activity.opening.iter().filter(|_| !read).filter_map(Weak::upgrade) {
            if (Some(&opening.of.1), &opening.of.0) == (self.activity.tree_id.as_ref(), &self.activity.host) {
                opening.rows.lock().unwrap_or_else(|e| e.into_inner()).retain(|r| !of.contains(&r.seq));
            }
        }
        self.activity_mark(seqs, to, Some(read), None, Some(!read), under_way, String::new(), cx);
        // (A pin's row: once the host has the mark, the list says which pins are new now, for
        // their dots and the sidebar's count.)
        self.activity.again |= of_pins;
        cx.invalidate();
    }

    /// Copy Reference: a line for each item selected that an agent or a person can paste
    /// anywhere, naming it and the command that shows it whole (`oa activity TREE show SEQ`).
    fn activity_copy_reference(&mut self, cx: &mut Cx<Self>) {
        let Some(tree) = self.activity.tree_id.clone() else { return };
        let project = self.trees.iter().find(|t| t.tree_id == tree).map_or(tree.as_str(), |t| t.name.as_str()).to_owned();
        let host = self.connected_host_id.as_deref().and_then(|id| self.config.hosts.iter().find(|h| h.id == id && !h.is_local())).map(crate::config::HostEntry::shown_label);
        let chosen = self.activity_chosen();
        if chosen.is_empty() {
            return;
        }
        let n = chosen.len() as u64;
        let text = chosen.iter().map(|item| olo_armada_proto::activity::reference(&tree, &project, item, host.as_deref())).collect::<Vec<_>>().join("\n");
        let selected = self.activity.selected.clone();
        let said = olo_kit::words::count(n, "Copied a reference to 1 item.", "Copied references to {n} items.");
        self.copy_and_say(text, said, cx, move |app| app.activity.selected == selected);
    }

    /// Save the selected files in order on one worker for this host.
    pub(crate) fn activity_save(&mut self, files: Vec<Delivery>, cx: &mut Cx<Self>) {
        if self.activity_save_busy() || self.leaving_host() || self.activity.host != self.host_key() {
            return;
        }
        let files: Vec<Delivery> = files.into_iter().filter(|f| f.kind == DeliveryKind::File).collect();
        let Some(conn) = self.conn.clone() else { return };
        if files.is_empty() {
            return;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let first = files[0].name.clone();
        let host = self.activity.host.clone();
        let writer = self.activity.saved.writer();
        self.activity.saving.push(Saving {
            host: host.clone(),
            picture: None,
            stop: stop.clone(),
            progress: Progress { name: first, index: 1, count: files.len(), done: 0, total: files.iter().map(|f| f.size).sum() },
        });
        let label = self.saves_under();
        let to = cx.messenger();
        self.update_picture_windows();
        let token = stop.clone();
        cx.work(
            move || {
                if stop.load(Ordering::Relaxed) {
                    return SavingEnd::Stopped;
                }
                let folder = save_folder(&label);
                if stop.load(Ordering::Relaxed) {
                    return SavingEnd::Stopped;
                }
                let (told, saved_to) = (to.clone(), to.clone());
                let failed = save_items(
                    &conn,
                    &files,
                    &folder,
                    &stop,
                    &mut |file, path| {
                        let key = SavedKey { host: host.clone(), tree: file.tree_id.clone(), item: file.item_id.clone() };
                        saved_to.send(Msg::Activity(ActivityMsg::Saved(writer.record(key, path))));
                    },
                    &mut |p| {
                        told.send(Msg::Activity(ActivityMsg::Progress(stop.clone(), p)));
                    },
                );
                match failed {
                    Some(why) => SavingEnd::Failed(why),
                    None if stop.load(Ordering::Relaxed) => SavingEnd::Stopped,
                    None => SavingEnd::Saved(folder),
                }
            },
            move |ended| Msg::Activity(ActivityMsg::SavingEnded(token, ended)),
        );
        cx.invalidate();
    }

    pub(crate) fn build_activity_tab(&mut self, cx: &mut Cx<Self>, avail_w: f32, avail_h: f32) -> Element {
        if self.activity.look_on_reveal && !self.activity_covered() && cx.is_window_active() {
            self.activity.look_on_reveal = false;
            self.activity_looked(cx);
        }
        let p = theme::palette();
        let rows = self.activity.items.len();
        let shown = self.activity_shown();
        let archived = shown.archived;
        let inner_w = avail_w - self.page_insets();

        // The heading: the search, 360 points wide where there is room, and the count,
        // right-aligned; its filters' menus under it where the page is tall enough, else
        // offered by the search as it is typed.
        let searches = self.activity_searches();
        let disabled_why = (!searches && self.status.is_some()).then(|| self.update_olo_to(OlderHost::Search));
        let facets = self.activity_facets();
        self.activity.search.update(cx, |s, cx| {
            s.set_facets(facets.clone(), cx);
            s.set_enabled(searches, cx);
        });
        let mut head = div().flex().flex_row().items_center().gap(px(m::SPACING)).w_full().h(px(m::CONTROL_HEIGHT)).flex_shrink_0();
        if self.back_in_page() {
            head = head.child(olo_kit::widgets::ArrowButton::back("Show Agent Tree").on_click(cx.msg(Msg::ShowSidebar)));
        }
        // (Its own width, given up only where the row is short of it: growing beside the
        // spacer it took half the room, and moved as the count's words changed.)
        let field = div().w(px(360.0)).flex_shrink().min_w_0().child(&self.activity.search).into_element();
        head = head.child(match &disabled_why {
            Some(why) => olo_kit::tip::on(field, "activity-search-older", why.clone()),
            None => field,
        });
        head = head.child(div().flex_1().min_w_0());
        if let Some(count) = self.activity_count_said(rows, &shown) {
            let (text, tip) = match count {
                CountSaid::Plain(said) => (StringView::new(said).dim(true), None),
                CountSaid::SoFar(said) => (StringView::new(said).dim(true), Some(olo_kit::words::tr(SO_FAR))),
                CountSaid::TooLong => (
                    StringView::new("Search is too long").color(style::c(olo_theme::readable(p.failure, p.panel_background, 4.5))),
                    Some(olo_kit::words::tr("A search takes up to 32 words and filters. Use fewer or shorter words.")),
                ),
            };
            let text = div().flex_shrink_0().child(text.small(true).beside(style::PLAIN_SIZE).height(m::LABEL_ROW)).into_element();
            head = head.child(match tip {
                Some(tip) => olo_kit::tip::on(text, "activity-count", tip),
                None => text,
            });
        }
        let roomy = avail_h >= 420.0;
        let bar = roomy.then(|| {
            let bar = FilterBar::new("activity-filters", self.activity.query.clone(), facets.clone())
                .focus_first(&self.activity.first_filter)
                .no_clear()
                .max_width(inner_w)
                .enabled(searches)
                .drives(&self.activity.search)
                .into_element();
            match &disabled_why {
                Some(why) => olo_kit::tip::on(div().w_full().child(bar).into_element(), "activity-filters-older", why.clone()),
                None => div().w_full().child(bar).into_element(),
            }
        });
        // (Its rows: the bar's menus, wrapped where they don't fit across.)
        let bar_h = if roomy {
            let rows = if FilterBar::width(&self.activity.query, &facets) > inner_w { 2.0 } else { 1.0 };
            rows * m::CONTROL_HEIGHT + (rows - 1.0) * m::TIGHT + m::TIGHT
        } else {
            0.0
        };

        // The list: new, the kind's icon, what, who, when; who and when go as it narrows.
        let table_w = inner_w - 4.0 - olo_kit::widgets::SCROLL_BAR;
        const NEW_W: f32 = 14.0;
        const ICON_W: f32 = 24.0;
        // (Who as wide as its longest name, within reason: an account's name is longer than
        // an agent's handle; every name after the marks' room where a person is listed.
        // Measured over the names alone, once each.)
        let room = if self.activity.who_names.iter().any(|(_, person)| *person) { WHO_MARK_ROOM } else { 0.0 };
        let longest = self.activity.who_names.iter().map(|(n, _)| f32::from(style::text_width(n.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL))) + room).fold(0.0, f32::max);
        let who_w = (longest.ceil() + 2.0 * m::CELL_INSET).clamp(80.0, 150.0);
        const WHEN_W: f32 = 88.0;
        let fixed = NEW_W + ICON_W;
        // (Each column with the painter's key for it, kept as it is made: its title is the
        // person's language's, and read back it matched no key but in English, whose rows
        // alone drew their words, who and when; rows-words.)
        // (The two narrow ones, a dot and an icon under no title, sort nothing: a title is
        // pressed to sort by what, who or when.)
        let (new, icon) = (("new", Column::new("", NEW_W).no_sort()), ("icon", Column::new("", ICON_W).no_sort()));
        let keyed: Vec<(&'static str, Column)> = if table_w >= fixed + 220.0 + who_w + WHEN_W {
            vec![new, icon, ("What", Column::new("What", table_w - fixed - who_w - WHEN_W)), ("Who", Column::new("Who", who_w)), ("When", Column::new("When", WHEN_W).right())]
        } else if table_w >= fixed + 180.0 + WHEN_W {
            vec![new, icon, ("What", Column::new("What", table_w - fixed - WHEN_W)), ("When", Column::new("When", WHEN_W).right())]
        } else {
            vec![new, icon, ("What", Column::new("What", (table_w - fixed).max(120.0)))]
        };
        let (names, cols): (Vec<&'static str>, Vec<Column>) = keyed.into_iter().unzip();
        // (The list's order shown by its column's arrow, newest first where the person chose
        // none; none where the host sorts nothing, or the column isn't shown at this width.)
        let sorts = self.activity_sorts();
        let arrow = sorts.then(|| self.activity.sort.unwrap_or(NEWEST)).and_then(|s| names.iter().position(|n| *n == column_of(s.by)).map(|at| (at, s.up)));
        if self.activity.columns != names {
            self.activity.columns = names.clone();
        }
        {
            let mut state = self.activity.list.state_mut();
            if state.sort != arrow {
                state.sort = arrow;
            }
        }
        let table = ColumnListView::new(cx, "activity-items", &self.activity.list, cols, rows, move |this: &Self, cell: &mut Cell, g: &mut Painter| {
            let Some(item) = this.activity.items.get(cell.row) else { return };
            let p = theme::palette();
            let quiet = if cell.selected { cell.text_color } else { style::secondary_text(&p) };
            let new = this.activity_drawn_new(item);
            match names.get(cell.column).copied().unwrap_or_default() {
                "new" => {
                    if new {
                        let dot = if cell.selected { cell.text_color } else { style::c(slate(&p)) };
                        style::dot(g, cell.bounds.center(), 6.0, dot);
                    }
                }
                "icon" => {
                    let at = style::snap_centred(g, cell.bounds.center(), 16.0, 16.0);
                    olo_kit::icons::paint_grey(g, at, icon_of(item));
                }
                "What" => {
                    let weight = if new { FontWeight::BOLD } else { FontWeight::NORMAL };
                    let now = match (item.state, item.answered_by.as_ref()) {
                        (ActivityState::Answered, Some(by)) => Some(olo_kit::tr!("answered by {}", this.people.named(&by.name, by.known_by).name)),
                        (ActivityState::Answered, None) => Some(olo_kit::tr!("answered").to_owned()),
                        (ActivityState::Removed, _) => Some(olo_kit::tr!("removed").to_owned()),
                        (ActivityState::RunningAgain, _) => Some(olo_kit::tr!("running again").to_owned()),
                        _ => None,
                    };
                    let font = style::ui_font(weight);
                    match now {
                        None => cell.text_with(g, item.line.clone(), font, cell.text_color),
                        // (Short of room, the line is cut and how it stands now is kept whole
                        // after it: "… · answered by Kim". Too narrow for that, the whole is
                        // cut at its end.)
                        Some(now) => {
                            let tail = format!(" · {now}");
                            let line = format!("{}{tail}", item.line);
                            let inset = px(m::CELL_INSET);
                            let room = cell.bounds.size.width - inset * 2.0;
                            let tail_w = style::text_width(tail.clone(), style::PLAIN_SIZE, font.clone());
                            if style::text_width(line.clone(), style::PLAIN_SIZE, font.clone()) <= room || tail_w * 2.0 > room {
                                cell.text_with(g, line, font, quiet);
                            } else {
                                let y = cell.bounds.center().y;
                                let cut = style::label_fit(g, cell.bounds.left() + inset, y, style::Align::Left, item.line.clone(), style::PLAIN_SIZE, font.clone(), quiet, room - tail_w);
                                style::label(g, cut.right(), y, style::Align::Left, tail, style::PLAIN_SIZE, font, quiet);
                                cell.say(line);
                            }
                        }
                    }
                }
                "Who" => {
                    let person = item.person.as_deref().filter(|_| is_persons(item)).map(|h| this.people.named(h, item.known_by));
                    who_cell(g, cell, person, item.by.as_deref().unwrap_or_default(), room > 0.0);
                }
                "When" => cell.text_with(g, crate::board::said_when(item.at_ms), style::ui_font(FontWeight::NORMAL), quiet),
                _ => {}
            }
        })
        .type_select(|this: &Self, row| this.activity.items.get(row).map(|i| SharedString::from(i.line.clone())).unwrap_or_default())
        .on_select(cx.msg(Msg::Activity(ActivityMsg::Picked)))
        .on_context(cx.msg_with(|(row, at): &(usize, olo_kit::Point<olo_kit::Pixels>)| Msg::Activity(ActivityMsg::Context(*row, *at))));
        // (Not while Remove asks: Return is its question's, Cancel's. With the list's
        // keyboard it opened the row instead, found-3.)
        let table = if self.activity.confirm.is_none() { table.on_open(cx.msg_with(|row: &usize| Msg::Activity(ActivityMsg::Opened(*row)))) } else { table };
        let table = if sorts { table.on_sort(cx.msg(Msg::Activity(ActivityMsg::Sorted))) } else { table };

        // (A search that found nothing keeps the preview, which says nothing is selected.)
        let searched = shown.searches();
        let show_split = (rows > 0 || searched) && self.activity.reading.is_none() && (self.conn.is_none() || self.activity.listed);
        let requests = self.signing_row(cx);
        let chrome_h = 2.0 * (m::CONTROL_HEIGHT + m::STACK)
            + bar_h
            + if requests.is_some() { m::CONTROL_HEIGHT + self.signing_gap(cx) } else { 0. }
            + if self.activity.older { 2.0 * m::LABEL_ROW + m::STACK } else { 0.0 }
            + if self.saving_here().is_some() { m::CONTROL_HEIGHT + 16.0 + m::STACK } else { 0.0 }
            + if self.activity.confirm.is_some() { 116.0 + m::STACK } else { 0.0 };
        let middle_h = (avail_h - chrome_h).max(0.0);
        let rest = olo_kit::widgets::list_height(3, m::LIST_ROW, true);
        let (pane_h, list_h) = if show_split { crate::board::split_heights(&self.activity.split, middle_h, rest) } else { (0.0, middle_h) };
        // (Set at every build: what the preview draws counts as shown only while it does.
        // In a narrow window with the sidebar in front the page is built and not drawn.)
        let behind_sidebar = self.side_pane.alone() && self.side_pane.showing();
        self.activity.preview.drawn = show_split && pane_h > 0.0 && !self.activity.split.gave_way() && !behind_sidebar;

        let list: Element = if let Some(reading) = self.activity.reading.filter(|_| self.conn.is_some()) {
            let said = olo_kit::tr!("The host reads its history once after an update, to list it here: {}% read.", reading.percent());
            crate::armada_empty_well_for("notifications", "Reading Activity…", said, list_h)
        } else if self.conn.is_some() && !self.activity.listed {
            crate::armada_empty_well_for("notifications", "Reading Activity…", "", list_h)
        } else if rows == 0 && searched && self.activity.so_far {
            crate::armada_empty_well_for("notifications", "No Matching Items Yet", SO_FAR, list_h)
        } else if rows == 0 && searched {
            crate::armada_empty_well_for("notifications", "No Matching Items", "", list_h)
        } else if rows == 0 && archived {
            crate::armada_empty_well_for("archive", "Nothing Archived", "An item archived leaves the list and the tab’s count, and is kept here till you bring it back.", list_h)
        } else if rows == 0 && shown.narrows() {
            crate::armada_empty_well_for("notifications", "Nothing Here", "Nothing of this kind has happened in this tree yet.", list_h)
        } else if rows == 0 {
            crate::armada_empty_well_for("notifications", "Nothing Yet", "Files your agents send, pins they make, and what they need from you appear here.", list_h)
        } else {
            table.into_element()
        };
        let chosen: Vec<ActivityItem> = self.activity_chosen().into_iter().cloned().collect();
        let middle = if show_split {
            let split = self.activity.split.clone();
            let on_change = cx.msg(Msg::Activity(ActivityMsg::SplitMoved));
            crate::board::split_under(&split, pane_h, "Activity Preview", on_change, list, |h| self.build_activity_preview(cx, &chosen, inner_w, h))
        } else {
            div().flex_1().min_h_0().w_full().child(list).into_element()
        };

        let heading = div().flex().flex_col().w_full().flex_shrink_0().gap(px(m::TIGHT)).child(head).children(bar);
        let mut page =
            div().size_full().flex().flex_col().gap(px(m::STACK)).child(div().flex().flex_col().w_full().flex_shrink_0().gap(px(self.signing_gap(cx))).child(heading).children(requests)).child(middle);
        // Only layout knows whether the last row is visible. Before the first
        // layout the scroll range is zero, even for a full page of items.
        if rows > 0 && self.activity.more && !behind_sidebar {
            page = page.on_scroll_of(
                &self.activity.list.scroll(),
                cx.listener(|app, _: &olo_kit::Point<olo_kit::Pixels>, cx| {
                    if app.activity.more && !app.activity.asking && app.activity.list.rows_bounds().size.height > px(0.) && app.activity.list.at_end() {
                        app.activity_ask(true, cx);
                    }
                }),
            );
        }
        if let Some(agent) = self.agents.iter().find(|agent| self.selected_agent.as_ref() == Some(&agent.handle) && agent.codex_wait_menu_dismissals != 0) {
            page = page.child(StringView::new(olo_kit::tr!("{} · Faster-model menus dismissed · {}", agent.handle, agent.codex_wait_menu_dismissals)).small(true).dim(true).wrap(true));
        }
        if self.activity.older {
            page = page.child(
                StringView::new(olo_kit::tr!(
                    "This host’s Olo Agent Armada is older: only files are shown. To update it, choose {}.",
                    olo_kit::words::menu_path(&["Armada", "Set Up This Host Again…"])
                ))
                .small(true)
                .dim(true)
                .wrap(true),
            );
        }
        if let Some(saving) = self.saving_here() {
            let pr = &saving.progress;
            let label = if pr.count > 1 { olo_kit::tr!("Saving {} of {}: {}…", pr.index, pr.count, pr.name) } else { olo_kit::tr!("Saving {}…", pr.name) };
            let fraction = if pr.total > 0 { pr.done as f32 / pr.total as f32 } else { 0.0 };
            let bar = olo_kit::widgets::StatusBar::new(fraction).label(label).trailing(olo_kit_base::files::format_progress(pr.done, pr.total)).color(style::neutral_bar(&p)).bar_height(8.0);
            let stop = Button::new("Stop").small().tip("Stop saving: what was saved is kept, the file being saved isn’t.").on_click(cx.msg(Msg::Activity(ActivityMsg::Stop(saving.stop.clone()))));
            page = page.child(div().flex().flex_row().items_end().gap(px(m::SPACING)).w_full().flex_shrink_0().child(div().flex_1().min_w_0().child(bar)).child(div().flex_shrink_0().child(stop)));
        }
        if let Some(ids) = &self.activity.confirm {
            let n = ids.len();
            let named = self.activity.items.iter().filter_map(|i| i.file.as_ref()).find(|f| Some(&f.item_id) == ids.first()).map(|f| f.name.clone());
            let title = match (n, named) {
                (1, Some(name)) => olo_kit::tr!("Remove “{}” from the host?", name),
                _ => olo_kit::words::count(n as u64, "Remove 1 file from the host?", "Remove {n} files from the host?"),
            };
            let detail = olo_kit::tr!("It is deleted from the host for everyone who uses it; what you saved on this computer stays. To keep it and have it out of the way, Archive it instead.");
            // (Cancel the default, Return's and Escape's, on the right: a stray Return removed
            // the file from the host for everyone, found-3.)
            let remove = Button::new(if n == 1 { "Remove File" } else { "Remove Files" }).enabled(!self.activity_save_busy()).on_click(cx.msg(Msg::Activity(ActivityMsg::ConfirmRemove)));
            let actions = self.confirmation_buttons(cx, remove, "Cancel", Msg::Activity(ActivityMsg::CancelRemove));
            page = page.child(crate::beos_alert_card("activity-remove-alert", "warning", WARNING_AMBER, title, vec![StringView::new(detail).small(true).dim(true).wrap(true).into_element()], actions));
        }

        // The footer: Save, the default, Save All, and More, the Item menu; then the time the
        // list was checked. As the page narrows the time goes first, then Save All: More has
        // all of it.
        let ready = self.activity.confirm.is_none() && self.conn.is_some();
        let can_save = !self.activity_save_busy() && ready;
        let files: Vec<&Delivery> = chosen.iter().filter_map(|i| i.file.as_ref()).collect();
        let unsaved_files = files.iter().filter(|f| self.activity_saved_path(&f.item_id).is_none()).count();
        let unsaved_all = self.activity.items.iter().filter_map(|i| i.file.as_ref()).filter(|f| self.activity_saved_path(&f.item_id).is_none()).count();
        let mut footer = div().flex().flex_row().items_center().gap(px(m::TIGHT)).w_full().flex_shrink_0();
        let save_label = if unsaved_files > 1 { olo_kit::words::count(unsaved_files as u64, "Save {n} File", "Save {n} Files") } else { olo_kit::tr!("Save").to_owned() };
        let save_default = unsaved_files > 0 && can_save && self.page_default();
        let checked = self.activity.checked.map(|at| olo_kit::tr!("Checked {}", crate::hhmm(at)));
        // (Each part only where it fits whole beside Save and More, as wide as it measures in
        // the language shown: Save All kept longer than the time. The page's own width:
        // `inner_w`.)
        let shows = {
            let more_w = olo_kit::widgets::button_width("More", false) + olo_kit::widgets::MENU_MARK_ROOM;
            let mut room =
                inner_w - olo_kit::widgets::button_width_of(save_label.clone(), false) - if save_default { 2.0 * olo_kit::widgets::DEFAULT_RING } else { 0.0 } - m::TIGHT - more_w - m::TIGHT;
            let save_all = olo_kit::widgets::button_width("Save All", false) + m::TIGHT <= room;
            if save_all {
                room -= olo_kit::widgets::button_width("Save All", false) + m::TIGHT;
            }
            let checked_w = checked.as_ref().map(|c| f32::from(style::text_width(c.clone(), style::SMALL_SIZE, style::ui_font(FontWeight::NORMAL))).ceil());
            let checked = save_all && checked_w.is_some_and(|w| w + m::TIGHT <= room);
            FooterShows { checked, save_all }
        };
        footer = footer.child(
            Button::new(save_label)
                .default(save_default)
                .enabled(unsaved_files > 0 && can_save)
                .tip("Save to Downloads ▸ Olo Agent Armada, checked against what the agent sent.")
                .on_click(cx.msg(Msg::Activity(ActivityMsg::Save))),
        );
        if shows.save_all {
            footer = footer.child(
                Button::new("Save All")
                    .enabled(unsaved_all > 0 && can_save)
                    .tip(olo_kit::words::count(unsaved_all as u64, "Save the 1 file of this list not saved yet.", "Save the {n} files of this list not saved yet."))
                    .on_click(cx.msg(Msg::Activity(ActivityMsg::SaveAll))),
            );
        }
        let more_menu = self.activity_item_menu(Menu::new("More"), ItemPlace::More);
        let view = cx.view_ref();
        let more = Button::new("More").menu().on_click(move |_: &olo_kit::ClickEvent, wcx| {
            let at = wcx.listener_bounds();
            olo_kit::menu::popup(wcx, more_menu.clone(), at, olo_kit::Corner::BottomLeft, move |command, wcx| {
                view.send(wcx, Msg::Activity(ActivityMsg::Command(ItemPlace::More, command.to_owned())));
            });
        });
        footer = footer.child(more);
        footer = footer.child(div().flex_1().min_w_0());
        if let Some(checked) = checked.filter(|_| shows.checked) {
            footer = footer.child(StringView::new(checked).small(true).beside(style::PLAIN_SIZE).dim(true).height(m::LABEL_ROW));
        }
        page.child(footer).into_element()
    }

    /// What the heading counts, right of the search: "12 new · 340"; narrowed by the search,
    /// "8 of 340", or "the newest 5,000 found" where it found more, or "8 found so far" while
    /// the host still stores what it searches; with several selected, "12 of 340 selected"
    /// while the list has more than is loaded (Select All takes the rows loaded), else "12
    /// selected". Before all of them, that the field holds a search too long to ask for.
    /// Nothing before the first list, or with none.
    fn activity_count_said(&self, rows: usize, shown: &Shown) -> Option<CountSaid> {
        use CountSaid::{Plain, SoFar, TooLong};
        let a = &self.activity;
        if a.too_long {
            return Some(TooLong);
        }
        if !a.listed {
            return None;
        }
        let number = |n: u64| style::thousands(n as usize);
        let total = a.total.max(rows as u32) as u64;
        if a.selected.len() >= 2 {
            let selected = number(a.selected.len() as u64);
            return Some(Plain(if a.more && !a.capped { olo_kit::tr!("{} of {} selected", selected, number(total)) } else { olo_kit::tr!("{} selected", selected) }));
        }
        if shown.narrows() {
            if a.capped {
                return Some(Plain(olo_kit::tr!("the newest {} found", number(FIND_MOST as u64))));
            }
            if a.so_far {
                return Some(SoFar(olo_kit::tr!("{} found so far", number(total))));
            }
            // (Fewer than it found: from before the host counted what was just archived.)
            let whole = a.counts.as_ref().map(|c| if shown.archived { c.archived } else { c.all }).filter(|n| u64::from(*n) >= total);
            return Some(Plain(match whole {
                Some(whole) => olo_kit::tr!("{} of {}", number(total), number(u64::from(whole))),
                None => number(total),
            }));
        }
        if rows == 0 {
            return None;
        }
        // (New as the rows draw it: unseen, or seen since the tab was shown. What people did,
        // or is listed for the record, is drawn new and not counted: nor is it by the tab.)
        let new = a.items.iter().filter(|i| countable(i) && self.activity_drawn_new(i)).count() as u64;
        Some(Plain(if new > 0 { olo_kit::tr!("{} new · {}", number(new), number(total)) } else { number(total) }))
    }

    /// The search's filters, each value with how many items of the whole list have it, as
    /// the host last counted them: the kind (the archived apart, last) and who.
    fn activity_facets(&self) -> Rc<Vec<Facet>> {
        let tr = olo_kit::words::tr;
        let counts = self.activity.counts.as_ref();
        let of = |kinds: &[ActivityKind]| counts.map(|c| c.kinds.iter().filter(|(k, _)| kinds.contains(k)).map(|(_, n)| *n as usize).sum());
        let mut kind = Facet::new("kind", tr("Kind")).any(tr("All Kinds")).multiple();
        for filter in Filter::of_host(self.status.as_ref()).filter(|f| !matches!(f, Filter::All | Filter::Archived)) {
            kind = kind.value(filter.kind_word().unwrap_or_default(), tr(filter.label()), of(&filter.kinds()));
        }
        kind = kind.value("archived", tr("Archived"), counts.map(|c| c.archived as usize));
        let mut by = Facet::new("by", tr("By")).also("who").any(tr("Anyone")).multiple();
        for (who, n) in counts.map_or(&[][..], |c| c.by.as_slice()) {
            by = by.value(who.clone(), who.clone(), Some(*n as usize));
        }
        // (Typed and suggested: when, and whether the person has seen it.)
        let when = Facet::new("when", tr("When")).typed_only().value("today", tr("Today"), None).value("yesterday", tr("Yesterday"), None).value("week", tr("Past Week"), None).value(
            "month",
            tr("Past Month"),
            None,
        );
        let is = Facet::new("is", tr("Status")).typed_only().value("new", tr("New Items"), None).value("seen", tr("Seen Items"), None);
        Rc::new(vec![kind, by, when, is])
    }
}

/// What stands right of the search ([`ArmadaApp::activity_count_said`]).
#[derive(Debug, PartialEq)]
enum CountSaid {
    Plain(String),
    /// What a host still storing its history's words has found.
    SoFar(String),
    /// The field holds a search too long to ask for.
    TooLong,
}

/// Why what a search found isn't all of it, and what comes of it.
const SO_FAR: &str = "The host is still reading its older history, once after an update. This search runs again when that is done.";

/// Whether the tab's count of what isn't seen can have `item`: not what people did, nor what
/// the host says it leaves out.
fn countable(item: &ActivityItem) -> bool {
    item.kind != ActivityKind::People && !item.uncounted
}

/// Whether the tab's count of what isn't seen has `item` now.
fn counted(item: &ActivityItem) -> bool {
    countable(item) && !item.seen && !item.archived
}

/// The neutral ink of what is new: slate, never a status colour.
fn slate(p: &olo_theme::Palette) -> olo_theme::Rgba {
    if p.mode == olo_theme::ThemeMode::Dark { [0x8C, 0x9D, 0xB3, 0xFF] } else { [0x5E, 0x6E, 0x84, 0xFF] }
}

/// The icon of an item's kind, drawn small and grey in the list: a message's tells a reply.
fn icon_of(item: &ActivityItem) -> &'static str {
    if item.message.is_some() {
        let reply = matches!(item.wording.as_deref(), Some(olo_armada_proto::activity::ActivityWording::Replied { .. }));
        return if reply { "message-reply" } else { "message" };
    }
    match item.kind {
        ActivityKind::File => "document",
        ActivityKind::Pin => "page-view",
        ActivityKind::WantsYou => "notifications",
        ActivityKind::Agent => "terminal",
        ActivityKind::Job => "process",
        ActivityKind::People => "people",
        ActivityKind::Message => "message",
        ActivityKind::Unknown => "notifications",
    }
}

/// Who made an item: its agent, or the person (a pin set, a decision put on the board, what
/// they did).
fn who_of(item: &ActivityItem) -> Option<&str> {
    item.by.as_deref().or(item.person.as_deref())
}

/// Whether an item is a person's doing, shown under Who by their mark and name.
fn is_persons(item: &ActivityItem) -> bool {
    item.by.is_none() && item.person.is_some()
}

/// Whether an item is listed for the record alone and never becomes unread: what people did,
/// and a message that isn't a reply to the person.
fn for_the_record(item: &ActivityItem) -> bool {
    is_persons(item) || (item.kind == ActivityKind::Message && item.uncounted)
}

/// The room a person's mark takes under Who, before their name: the mark, inset as the
/// name is.
const WHO_MARK_ROOM: f32 = m::CELL_INSET + olo_kit::person::MARK_ROW;

/// Activity's Who and Ports' Added By align handles with people's names.
pub(super) fn who_cell(g: &mut Painter, cell: &mut Cell, person: Option<olo_kit::person::Someone>, agent: &str, has_people: bool) {
    let p = theme::palette();
    let quiet = if cell.selected { cell.text_color } else { style::secondary_text(&p) };
    let whole = cell.bounds;
    if has_people {
        cell.bounds = olo_kit::Bounds::from_corners(olo_kit::point(whole.left() + px(WHO_MARK_ROOM), whole.top()), whole.bottom_right());
    }
    if let Some(someone) = person {
        let ground = if cell.selected { p.list_selected_background } else { p.document_background };
        let centre = olo_kit::point(whole.left() + px(m::CELL_INSET + olo_kit::person::MARK_ROW / 2.0), whole.center().y);
        olo_kit::person::mark(g, centre, olo_kit::person::MARK_ROW, &someone, ground);
        let rest = cell.bounds;
        style::label_fit(g, rest.left() + px(m::CELL_INSET), rest.center().y, style::Align::Left, someone.name.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL), quiet, rest.size.width - px(2.0 * m::CELL_INSET));
        g.note_cut(someone.tip, rest);
        cell.say(someone.name);
    } else {
        cell.text_with(g, agent.to_owned(), style::ui_font(FontWeight::NORMAL), quiet);
    }
    cell.bounds = whole;
}

/// A host's files as items, where its daemon has no Activity: newest first, each seen
/// (the host keeps no marks to say otherwise), under All and Files alone.
fn files_alone(files: Vec<Delivery>, shown: &Shown) -> ActivityPage {
    if shown.archived || !(shown.kinds.is_empty() || shown.kinds.contains(&ActivityKind::File)) {
        return ActivityPage::default();
    }
    let mut files: Vec<Delivery> = files.into_iter().filter(|f| f.owner.is_sent()).collect();
    files.sort_by(|a, b| b.at_ms.cmp(&a.at_ms).then_with(|| b.item_id.cmp(&a.item_id)));
    let n = files.len();
    let items: Vec<ActivityItem> = files
        .into_iter()
        .enumerate()
        .map(|(i, f)| {
            // (Its place stands for its event: newest first, as the list goes.)
            let seq = (n - i) as u64;
            let note = f.note.lines().next().map(|l| format!(": {l}")).filter(|l| l.len() > 2).unwrap_or_default();
            ActivityItem {
                seq,
                seqs: vec![seq],
                at_ms: f.at_ms,
                since_ms: f.at_ms,
                kind: ActivityKind::File,
                by: Some(f.from_handle.clone()),
                person: None,
                known_by: None,
                answered_by: None,
                wording: None,
                line: format!("{}{note}", olo_kit::tr!("{} sent {} ({})", f.from_handle, f.name, format_size(f.size))),
                target: ActivityTarget::File { item_id: f.item_id.clone() },
                state: ActivityState::Open,
                count: 1,
                seen: true,
                archived: false,
                kept_unread: false,
                counted_to: None,
                uncounted: false,
                message: None,
                between_agents: false,
                file: Some(f),
            }
        })
        .collect();
    ActivityPage { total: items.len() as u32, items, ..ActivityPage::default() }
}

/// How far the counted changes go that `items` count, by pin: what a mark on them has seen, each
/// item with the number it came with, whichever page brought it.
fn counted_in<'a>(items: impl IntoIterator<Item = &'a ActivityItem>) -> Vec<PinCounted> {
    let mut all: Vec<PinCounted> = Vec::new();
    // Keep the order the pins first appeared in, even across pages.
    let mut index = std::collections::HashMap::new();
    for item in items {
        let (ActivityTarget::Pin { name }, Some(to)) = (&item.target, item.counted_to) else { continue };
        let at = *index.entry(name.as_str()).or_insert_with(|| {
            all.push(PinCounted { name: name.clone(), to });
            all.len() - 1
        });
        all[at].to = all[at].to.max(to);
    }
    all
}

/// The first page, `page`, filled from the pages after it that `ask` gives (`ask(listed,
/// n)`: at most `n` items after those listed) up to `want` items in all, as a refresh keeps
/// a list scrolled down as it was; and on, where `reach` is given, till that item is listed
/// (the row a sort just chosen follows). It ends where a page brings nothing new, and asks
/// at most one page more than `want` takes, or than the whole list (what the host reaches)
/// where it goes on to `reach`: a host that gives a few at a time leaves the rest to the
/// scroll.
fn filled<E>(mut page: ActivityPage, want: u32, reach: Option<u64>, sorted: bool, mut ask: impl FnMut(&[ActivityItem], u32) -> Result<ActivityPage, E>) -> Result<ActivityPage, E> {
    // (As many pages as the row followed may be down: a list goes past its reach for what is
    // still asked or kept unread there.)
    let most = if reach.is_some() { want.max(page.total) } else { want };
    for _ in 0..=most.div_ceil(ACTIVITY_PAGE_MAX) {
        let had = page.items.len() as u32;
        let reaching = reach.is_some_and(|seq| !page.items.iter().any(|i| i.seq == seq));
        if !page.more || (had >= want && !reaching) {
            break;
        }
        let n = if had < want { (want - had).min(ACTIVITY_PAGE_MAX) } else { ACTIVITY_PAGE_MAX };
        let (next, more) = next_part(&page.items, sorted, ask(&page.items, n)?);
        page.more = more;
        page.items.extend(next);
    }
    Ok(page)
}

/// Where the page after `listed` begins: newest first, older than its last item's event;
/// sorted, past as many items as it lists.
fn page_after(listed: &[ActivityItem], sorted: bool) -> (Option<u64>, u32) {
    if sorted { (None, listed.len() as u32) } else { (listed.last().map(|i| i.seq), 0) }
}

/// What the page after `listed` adds: newest first, its items older than the last listed;
/// sorted, those not listed yet (an item that came in at the top since moves the rest one
/// on); and whether there is more to ask for. One that brings none says there is no more,
/// whatever the host said (where it said more and gave nothing: its rows' events removed
/// between its two reads): asked again by itself, it would be the same page.
fn next_part(listed: &[ActivityItem], sorted: bool, page: ActivityPage) -> (Vec<ActivityItem>, bool) {
    let last = listed.last().map_or(u64::MAX, |i| i.seq);
    let had: std::collections::HashSet<u64> = if sorted { listed.iter().map(|i| i.seq).collect() } else { Default::default() };
    let next: Vec<ActivityItem> = page.items.into_iter().filter(|i| if sorted { !had.contains(&i.seq) } else { i.seq < last }).collect();
    let more = page.more && !next.is_empty();
    (next, more)
}

// Locate the exact event before moving the window. Activity groups
// messages and other events, so a former row can now be part of another.
// `fresh`: the rows drawn new still, as the list itself tells the host; `counts`: the host
// says the whole history's counts, for the filters. The list down to the event, and whether
// it is in it: where it isn't, the first page.
pub(super) fn visit_page(conn: &ArmadaConn, tree_id: String, shown: Shown, fresh: Vec<u64>, sort: Option<ActivitySort>, counts: bool, seq: u64) -> Result<(ActivityPage, bool), ()> {
    let first = std::cell::Cell::new(counts);
    let ask = |before_seq, skip| {
        let counts = first.replace(false);
        let req = match &shown.find {
            Some(find) => Request::ActivitySearch {
                tree_id: tree_id.clone(),
                find: find.clone(),
                kinds: Vec::new(),
                archived: false,
                before_seq,
                limit: ACTIVITY_PAGE_MAX,
                news_after: None,
                sort,
                skip,
                counts,
                fresh: fresh.clone(),
            },
            None => {
                Request::ActivityList { tree_id: tree_id.clone(), kinds: shown.kinds.clone(), archived: shown.archived, before_seq, limit: ACTIVITY_PAGE_MAX, news_after: None, sort, skip, counts }
            }
        };
        match conn.call(req) {
            Ok(ResponseData::Activity(page)) if page.reading.is_none() => Ok(page),
            _ => Err(()),
        }
    };
    let mut page = ask(None, 0)?;
    let (one, more) = (page.items.len(), page.more);
    loop {
        if page.items.iter().any(|i| i.seq == seq || i.seqs.contains(&seq)) {
            return Ok((page, true));
        }
        // (To its end: a list goes past its reach for what is still asked or kept unread
        // there, and a search stops where the host does.)
        if !page.more || page.items.is_empty() {
            page.items.truncate(one);
            page.more = more;
            return Ok((page, false));
        }
        let (before, skip) = page_after(&page.items, sort.is_some());
        let (next, more) = next_part(&page.items, sort.is_some(), ask(before, skip)?);
        page.items.extend(next);
        page.more = more;
    }
}

/// A note of several of Agent Pins' (pinned, changed, asking): how many, and from whom.
fn many_pins(arrivals: &[Arrival]) -> (String, String) {
    let (_, body) = many_new(arrivals);
    (olo_kit::words::count(arrivals.len() as u64, "1 new item on Agent Pins", "{n} new items on Agent Pins"), body)
}

/// A note of several replies of one agent: how many, and the first one's words, which a press
/// shows.
fn many_replies(arrivals: &[Arrival]) -> (String, String) {
    let handle = arrivals[0].from.as_str();
    (olo_kit::words::fill(&olo_kit::words::count(arrivals.len() as u64, "{} sent 1 reply", "{} sent {n} replies"), &[&handle]), arrivals[0].body.clone())
}

/// A note of several new items.
fn many_new(arrivals: &[Arrival]) -> (String, String) {
    let mut from: Vec<&str> = Vec::new();
    for a in arrivals {
        if !a.from.is_empty() && !from.contains(&a.from.as_str()) {
            from.push(&a.from);
        }
    }
    let title = olo_kit::words::count(arrivals.len() as u64, "1 new item in Activity", "{n} new items in Activity");
    let body = match from.as_slice() {
        [] => arrivals[0].tree_id.clone(),
        [one] => olo_kit::tr!("From {}", one),
        [rest @ .., last] => olo_kit::tr!("From {} and {}", rest.join(", "), last),
    };
    (title, body)
}

/// Which of the Activity page's footer's parts it has room for (Save and More it always
/// has).
struct FooterShows {
    checked: bool,
    save_all: bool,
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The English catalog keys follow the lines in the daemon's People
    /// events. The app normally skips the formatter in English.
    #[test]
    fn the_english_words_for_each_action_match_oa_activity() {
        use olo_armada_proto::{BoardSection, activity::ActivityWording as W};
        let agent = || "studio".to_owned();
        let settings = |keys: &[&str]| W::ChangedSettings { handle: agent(), settings: keys.iter().map(|k| k.to_string()).collect() };
        let mut cases = vec![
            (
                "Agent Screens is missing after the update to v2026.12.10. Check the Agent Screens tab in Olo Agent Armada.",
                W::HostFailed { target: "v2026.12.10".into(), reason: "the helper ended without leaving Agent Screens in place (no bin/olo-screen)".into() },
            ),
            ("dana pressed “Send” on the pin “Notes”", W::Pressed { action: "Send".into(), title: "Notes".into() }),
            ("dana gave studio its own command: check", W::Command { handle: agent(), text: "check".into() }),
            ("dana sent studio a message", W::Message { handle: agent(), text: String::new() }),
            ("dana wrote to studio: start", W::Message { handle: agent(), text: "start".into() }),
            ("dana replied to studio: start", W::Replied { to: agent(), text: "start".into() }),
            ("dana started studio", W::Started { handle: agent() }),
            ("dana paused studio", W::Paused { handle: agent() }),
            ("dana asked studio to wind down and save its work", W::WindDown { handle: agent() }),
            ("dana answered studio’s approval", W::Approval { handle: agent(), label: String::new() }),
            ("dana answered studio’s approval: Yes", W::Approval { handle: agent(), label: "Yes".into() }),
            ("dana put “Check” under Next on the Status Board", W::Board { section: BoardSection::Next, text: "Check".into(), removed: false }),
            ("dana took “Check” off the Status Board, from Blocked On", W::Board { section: BoardSection::BlockedOn, text: "Check".into(), removed: true }),
            ("dana put “Check” under Decisions for Owner on the Status Board", W::Board { section: BoardSection::DecisionsForOwner, text: "Check".into(), removed: false }),
            ("dana took “Check” off the Status Board, from Doing", W::Board { section: BoardSection::Doing, text: "Check".into(), removed: true }),
            ("dana chose a new conversation for studio", W::Conversation { handle: agent(), fresh: true }),
            ("dana chose the conversation studio resumes", W::Conversation { handle: agent(), fresh: false }),
            ("dana made the project “Maple”, in ~/src", W::MadeProject { name: "Maple".into(), folder: "~/src".into() }),
            ("dana renamed the project “Oak” to “Maple”", W::RenamedProject { from: "Oak".into(), to: "Maple".into() }),
            ("dana changed the folder of the project “Maple” to ~/src", W::MovedProject { name: "Maple".into(), folder: "~/src".into() }),
            ("dana changed the accent color of the project “Maple” to teal", W::ChangedAccent { name: "Maple".into(), accent: "teal".into() }),
            ("dana changed the accent color of the project “Maple” to orange", W::ChangedAccent { name: "Maple".into(), accent: "orange".into() }),
            ("dana removed the accent color of the project “Maple”", W::RemovedAccent { name: "Maple".into() }),
            ("dana set scrollback on this host to 25,000 lines.", W::SetScrollback { lines: 25_000 }),
            ("dana changed the project “Maple” from a manifest", W::AppliedManifest { name: "Maple".into() }),
            ("dana made the fork studio the project’s lead", W::MadeLead { handle: agent(), fork: true }),
            ("dana made studio the project’s lead", W::MadeLead { handle: agent(), fork: false }),
            ("dana resumed studio", W::Resumed { handle: agent() }),
            ("dana stopped studio", W::Stopped { handle: agent() }),
            ("dana removed studio", W::Removed { handle: agent() }),
            ("dana answered studio’s question", W::Answered { handle: agent() }),
            ("dana said Got It to “Notes”", W::Acknowledged { title: "Notes".into() }),
            ("dana changed Keep It Going’s words for studio", W::KeepGoingMessage { handle: agent() }),
            ("dana changed studio’s Keep It Going’s words", settings(&["keep_going_message"])),
            ("dana changed studio’s model and effort", settings(&["model", "effort"])),
            ("dana changed studio’s environment, denied tools and flags", settings(&["environment", "denied tools", "flags"])),
            ("dana changed studio’s tags", settings(&["tags"])),
            ("dana changed studio’s use of Token Manager, Keep It Going’s wait and Keep It Going’s most in a row",
                settings(&["allow_token_pool", "keep_going_after_minutes", "keep_going_in_a_row"])),
            ("dana changed studio’s Auto Approve’s countdown and kept prompt", settings(&["auto_approve_after_secs", "kept_prompt"])),
            ("dana stopped Auto Approve’s countdown on studio", W::HeldCountdown { handle: agent() }),
            ("dana added a reminder for studio: Tuesday", W::AddedReminder { handle: agent(), text: "Tuesday".into() }),
            ("dana changed a reminder of studio’s: Friday", W::EditedReminder { handle: agent(), text: "Friday".into() }),
            ("dana removed a reminder of studio’s: Friday", W::RemovedReminder { handle: agent(), text: "Friday".into() }),
            ("dana gave studio its reminder: Friday", W::GaveReminder { handle: agent(), text: "Friday".into() }),
            ("dana changed studio from Claude Code (Sonnet) to Pi (CLI default)", W::ChangedHarness {
                handle: agent(), from: "Claude Code".into(), from_model: Some("Sonnet".into()), entry: false, to: "Pi".into(), to_model: None,
            }),
            ("dana changed studio from Claude Code (entry model Sonnet) to Pi (Maple)", W::ChangedHarness {
                handle: agent(), from: "Claude Code".into(), from_model: Some("Sonnet".into()), entry: true, to: "Pi".into(), to_model: Some("Maple".into()),
            }),
            ("dana changed studio from Pi (entry model CLI default) to Claude Code (Sonnet)", W::ChangedHarness {
                handle: agent(), from: "Pi".into(), from_model: None, entry: true, to: "Claude Code".into(), to_model: Some("Sonnet".into()),
            }),
            ("dana elevated studio for 15 minutes, until 00:15 UTC", W::Elevated { handle: agent(), minutes: 15, until: 900 }),
            ("dana reset studio’s elevation until 01:00 UTC", W::ResetElevation { handle: agent(), until: 3600 }),
            ("dana ended studio’s elevation", W::EndedElevation { handle: agent() }),
        ];
        for (fold, pin, pins, section, sections) in [
            (Some(true), "dana collapsed “Notes”", "dana collapsed 2 pins", "dana collapsed the section “Bugs” of “Notes”", "dana collapsed 2 sections of “Notes”"),
            (Some(false), "dana expanded “Notes”", "dana expanded 2 pins", "dana expanded the section “Bugs” of “Notes”", "dana expanded 2 sections of “Notes”"),
            (None, "dana let fold as its view suggests “Notes”", "dana let fold as its view suggests 2 pins",
                "dana let fold as its view suggests the section “Bugs” of “Notes”", "dana let fold as its view suggests 2 sections of “Notes”"),
        ] {
            cases.extend([
                (pin, W::FoldPin { title: "Notes".into(), fold }),
                (pins, W::FoldPins { count: 2, fold }),
                (section, W::FoldSection { title: "Notes".into(), section: "Bugs".into(), fold }),
                (sections, W::FoldSections { title: "Notes".into(), count: 2, fold }),
            ]);
        }
        for (key, yes, no) in [
            ("auto_approve", "dana turned Auto Approve on for studio", "dana turned Auto Approve off for studio"),
            ("keep_going", "dana turned Keep It Going on for studio", "dana turned Keep It Going off for studio"),
            ("full_permissions", "dana turned Full Permissions on for studio", "dana turned Full Permissions off for studio"),
            ("account_mcp", "dana turned the account’s MCP servers on for studio", "dana turned the account’s MCP servers off for studio"),
        ] {
            cases.push((yes, W::Switched { handle: agent(), setting: key.into(), on: true }));
            cases.push((no, W::Switched { handle: agent(), setting: key.into(), on: false }));
        }
        for (line, action) in cases {
            assert_eq!(activity_line(&ActivityItem { by: None, person: Some("dana".into()), ..item(1) }, &action).as_deref(), Some(line), "{action:?}");
        }
    }

    #[test]
    fn account_activity_names_the_agent_and_the_repair_in_the_list_and_preview() {
        use crate::projects::test_host::{ask, drawn_sized, status};
        let _lint = olo_kit::lint::Lint::new();
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Olo Agent Armada", 900., 680.), |cx| {
            let config = crate::config::ClientConfig { hosts: Vec::new(), active_host_id: None, ..Default::default() };
            ArmadaApp::with_config(None, config, cx)
        });
        ask(&window, |app, cx| {
            app.connecting = true;
            app.active_tree = Some("tools".into());
            app.status = Some(status(true));
            app.status.as_mut().unwrap().activity = true;
            app.tab = MainTab::Activity;
            let row = |seq, step: &str| ActivityItem {
                by: Some("kim".into()), line: "Fallback from host".into(), seen: true,
                wording: Some(serde_json::from_value(serde_json::json!({"kind":"account","program":"codex","step":{"step":step}})).unwrap()),
                ..item(seq)
            };
            let items = vec![row(2, "repair_transcript"), row(1, "missing_handoff")];
            app.activity_took(ActivityPage { items, ..Default::default() }, false, cx);
            app.activity_select(2, cx);
        });
        let (nodes, _) = drawn_sized(&window, 900., 680., |ns| ns.iter().any(|n| n.role == "Document"));
        for role in ["Row", "Document"] {
            assert!(nodes.iter().any(|n| n.role == role && n.name.iter().chain(n.value.iter()).any(|s| {
                s.contains("Codex") && s.contains("kim") && s.contains("transcript") && s.contains("another conversation")
            })), "{role} must explain the repair");
        }
        assert!(nodes.iter().any(|n| n.role == "Row" && n.name.as_deref().is_some_and(|s| s.contains("without a handoff"))));
        window.close();
    }

    pub(crate) fn item(seq: u64) -> ActivityItem {
        ActivityItem {
            seq,
            seqs: vec![seq],
            at_ms: 0,
            since_ms: 0,
            kind: ActivityKind::Agent,
            by: None,
            person: None,
            known_by: None,
            answered_by: None,
            wording: None,
            line: String::new(),
            target: ActivityTarget::Unknown,
            state: ActivityState::Open,
            count: 1,
            seen: false,
            archived: false,
            kept_unread: false,
            counted_to: None,
            uncounted: false,
            message: None,
            between_agents: false,
            file: None,
        }
    }

    /// What a daemon that keeps the person's marks answers of Activity's `items`, given newest
    /// first: a page of them, past the ones the window has, the archived where it asks for
    /// them; a search's by its words, who, and its `is:` (new is what isn't seen, or what the
    /// window says it still draws new, never the archived);
    /// and a mark, an item kept unread marked seen only by Mark as Read, one archived seen.
    /// None for any other request.
    pub(crate) fn activity_answer(request: &Request, items: &mut [ActivityItem]) -> Option<ResponseData> {
        let (find, archived, before, skip, limit, counts, fresh) = match request {
            Request::ActivityList { archived, before_seq, skip, limit, counts, .. } => (None, *archived, before_seq, skip, limit, counts, None),
            Request::ActivitySearch { find, archived, before_seq, skip, limit, counts, fresh, .. } => (Some(find), *archived || find.archived, before_seq, skip, limit, counts, Some(fresh)),
            Request::ActivityMark { seqs, seen, archived, unread, .. } => {
                for item in items.iter_mut().filter(|i| seqs.contains(&i.seq)) {
                    item.archived = archived.unwrap_or(item.archived);
                    if item.archived {
                        (item.seen, item.kept_unread) = (true, false);
                        continue;
                    }
                    match (seen, unread) {
                        (_, Some(true)) => (item.seen, item.kept_unread) = (false, true),
                        (Some(seen), Some(false)) => (item.seen, item.kept_unread) = (*seen, false),
                        (Some(seen), None) if !item.kept_unread => item.seen = *seen,
                        _ => {}
                    }
                }
                return Some(ResponseData::Ok);
            }
            _ => return None,
        };
        let new = |i: &ActivityItem| !i.archived && (!i.seen || fresh.is_some_and(|f| f.contains(&i.seq)));
        let said = |f: &ActivityFind, i: &ActivityItem| {
            f.terms.iter().all(|t| match t.key.as_deref() {
                None => t.any.iter().any(|w| i.line.to_lowercase().contains(w)) != t.not,
                Some("by") => t.any.iter().any(|w| i.by.as_ref() == Some(w)) != t.not,
                Some(_) => true,
            })
        };
        let found: Vec<ActivityItem> = items.iter().filter(|i| i.archived == archived && find.is_none_or(|f| f.matches_seen(!new(i)) && said(f, i))).cloned().collect();
        let mut rest = found.iter().filter(|i| before.is_none_or(|b| i.seq < b)).skip(*skip as usize);
        let listed: Vec<ActivityItem> = rest.by_ref().take(*limit as usize).cloned().collect();
        Some(ResponseData::Activity(ActivityPage {
            total: found.len() as u32,
            unseen: items.iter().filter(|i| !i.seen && i.kind != ActivityKind::People).count() as u32,
            more: rest.next().is_some(),
            items: listed,
            marked: true,
            counts: counts.then(|| {
                let mut by: BTreeMap<String, u32> = BTreeMap::new();
                items.iter().filter_map(|i| i.by.clone()).for_each(|who| *by.entry(who).or_default() += 1);
                ActivityCounts { all: items.len() as u32, by: by.into_iter().collect(), ..ActivityCounts::default() }
            }),
            ..ActivityPage::default()
        }))
    }

    /// Whether the test host delays a reply until the test lets it go.
    pub(crate) type Held = Arc<(Mutex<bool>, std::sync::Condvar)>;

    pub(crate) fn hold(held: &Held, holds: bool) {
        *held.0.lock().unwrap() = holds;
        held.1.notify_all();
    }

    /// A window on Activity whose host answers for `items` as [`activity_answer`] does. What
    /// the window asked of it comes on the receiver.
    fn marking_window(name: &str, items: Vec<ActivityItem>) -> (olo_kit::WindowHandle<ArmadaApp>, std::sync::mpsc::Receiver<Request>, crate::test_dir::TestDir) {
        marking_window_held(name, items, Held::default())
    }

    /// Waits while `held` holds.
    pub(crate) fn let_go(held: &Held) {
        drop(held.1.wait_while(held.0.lock().unwrap(), |holds| *holds).unwrap());
    }

    /// [`marking_window`] with a way to delay searches and Mark as Read.
    fn marking_window_held(name: &str, items: Vec<ActivityItem>, held: Held) -> (olo_kit::WindowHandle<ArmadaApp>, std::sync::mpsc::Receiver<Request>, crate::test_dir::TestDir) {
        let host = Mutex::new(items);
        window_on_host(name, move |request| {
            if matches!(request, Request::ActivitySearch { .. } | Request::ActivityMark { unread: Some(false), archived: None, .. }) {
                let_go(&held);
            }
            Ok(activity_answer(request, &mut host.lock().unwrap()).unwrap_or(ResponseData::Ok))
        })
    }

    /// A window on Activity whose host, with everything this build asks of one, answers as
    /// `answer` does. What the window asked of it comes on the receiver, once answered.
    pub(crate) fn window_on_host(
        name: &str,
        answer: impl Fn(&Request) -> crate::projects::test_host::Answer + Send + Sync + 'static,
    ) -> (olo_kit::WindowHandle<ArmadaApp>, std::sync::mpsc::Receiver<Request>, crate::test_dir::TestDir) {
        use crate::projects::test_host::{ask, serve};
        let dir = crate::test_dir::TestDir::new(name);
        let sock = dir.join("d.sock");
        let asked = serve(&sock, answer);
        let conn = file_control_conn(sock);
        let status: olo_armada_proto::DaemonStatus = serde_json::from_value(serde_json::json!({
            "version": "test", "protocol_version": olo_armada_proto::PROTOCOL_VERSION, "pid": 1, "user": "person", "home": "/home/person",
            "uptime_secs": 1, "trees": 1, "live_agents": 0, "connected_users": 1, "activity": true, "activity_sort": true, "activity_detail": true,
            "activity_search": true, "activity_show": true, "activity_unread": true
        }))
        .unwrap();
        let config = crate::config::ClientConfig { hosts: Vec::new(), active_host_id: None, ..Default::default() };
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Olo Agent Armada", 1000.0, 720.0), move |cx| ArmadaApp::with_config(None, config, cx));
        ask(&window, move |app, cx| {
            (app.connecting, app.conn, app.status) = (false, Some(conn), Some(status));
            (app.active_tree, app.activity.tree_id, app.tab) = (Some("t".into()), Some("t".into()), MainTab::Activity);
            app.activity_ask(false, cx);
        });
        olo_kit::lint::until_drawn(&window, "the list to come", |app, _| app.activity.listed);
        no_list_asked(&window, "the list drawn");
        (window, asked, dir)
    }

    /// Waits till no list is asked for, nor the next page of the one listed, which is asked for
    /// as that is first drawn.
    fn no_list_asked(window: &olo_kit::WindowHandle<ArmadaApp>, what: &str) {
        for _ in 0..2 {
            olo_kit::lint::until_drawn(window, what, |app, _| !app.activity.asking);
            crate::projects::test_host::ask(window, |_, _| ());
        }
    }

    /// The next mark the window asked of the host: its seqs, seen and unread (what was
    /// asked before it let go).
    fn next_mark(asked: &std::sync::mpsc::Receiver<Request>) -> (Vec<u64>, Option<bool>, Option<bool>) {
        loop {
            match asked.recv_timeout(crate::projects::test_host::WAIT).expect("a mark reaches the host") {
                Request::ActivityMark { seqs, seen, unread, .. } => return (seqs, seen, unread),
                _ => continue,
            }
        }
    }

    /// The rows listed once the marks made are on the host and the list has come after them,
    /// each with whether it is drawn new.
    fn rows_settled(window: &olo_kit::WindowHandle<ArmadaApp>, what: &str) -> Vec<(u64, bool)> {
        olo_kit::lint::until_drawn(window, what, |app, _| app.activity.marks.is_empty() && !app.activity.asking && !app.activity.again);
        rows_new(window, what)
    }

    /// Each menu item as a person reads it: its words, its command and whether it is on.
    fn said(menu: &Menu) -> Vec<(String, String, bool)> {
        menu.entries("olo.armada").entries.into_iter().map(|e| (e.label, e.command, e.enabled)).collect()
    }

    #[test]
    fn a_refused_activity_copy_does_not_report_copied_references() {
        use crate::projects::test_host::ask;
        let _lint = olo_kit::lint::Lint::new();
        let (window, _asked, _dir) = marking_window("activity-copy", vec![item(2), item(1)]);
        crate::tree_rows::refused_copy(|| {
            ask(&window, |app, cx| {
                app.activity.selected = BTreeSet::from([2, 1]);
                app.activity_sync_rows();
                app.command("activity.copy_reference", cx);
            })
        });
        let result = ask(&window, |app, _| app.toast.clone());
        window.close();
        assert_eq!(result, Some(("Couldn’t be copied".into(), true)));
    }

    /// The Item menu is one list, the same on the menu bar, over a row and under the
    /// footer's More, for the same selection: the bar's Stop Saving aside, there to be found
    /// while nothing is saved. (Fault it catches: a command added to one place and not the
    /// others, or on in one and off in another, as the context menu and the footer were
    /// before: the row's menu had no Open Selected Activity and the footer no Copy.)
    #[test]
    fn the_item_menu_is_the_same_on_the_bar_over_a_row_and_under_more() {
        use crate::projects::test_host::{WAIT, ask};
        use olo_kit::{MouseButton, point, px};
        let _lint = olo_kit::lint::Lint::new();
        let items = vec![
            file_control_row(3, "a", "a.txt", b"a"),
            ActivityItem { by: Some("b-1".into()), line: "b-1 stopped".into(), ..item(2) },
            ActivityItem { kind: ActivityKind::People, person: Some("dana".into()), line: "dana added deploy".into(), ..item(1) },
        ];
        let (window, _asked, _dir) = marking_window("activity-item-menus", items);
        ask(&window, |app, cx| {
            app.activity.selected = BTreeSet::from([3, 2]);
            app.activity_sync_rows();
            cx.invalidate();
        });
        let bar = ask(&window, |app, cx| app.menus(cx).into_iter().find(|m| m.title == "Item").map(|m| said(&m)).expect("an Item menu on the bar"));
        ask(&window, |app, cx| app.activity_message(ActivityMsg::Context(0, point(px(200.0), px(200.0))), cx));
        let row = ask(&window, |_, cx| olo_kit::menu::shown(cx).map(|m| said(&m)).expect("the row's menu is shown"));
        ask(&window, |_, cx| cx.headless_key("escape")).recv_timeout(WAIT).unwrap();
        let more = olo_kit::lint::nodes(&window).into_iter().find(|n| n.role == "Button" && n.name.as_deref() == Some("More")).expect("More in the footer");
        let at = point(px(more.x + more.width / 2.0), px(more.y + more.height / 2.0));
        ask(&window, move |_, cx| cx.headless_move(at, None, Default::default())).recv_timeout(WAIT).unwrap();
        for pressed in [true, false] {
            ask(&window, move |_, cx| cx.headless_button(at, MouseButton::Left, pressed)).recv_timeout(WAIT).unwrap();
        }
        let under_more = ask(&window, |_, cx| olo_kit::menu::shown(cx).map(|m| said(&m)).expect("More's menu is shown"));
        ask(&window, |_, cx| cx.headless_key("escape")).recv_timeout(WAIT).unwrap();
        let not_saving: Vec<_> = bar.iter().filter(|(_, command, _)| command != "activity.stop").cloned().collect();
        assert_eq!(bar.iter().find(|e| e.1 == "activity.stop").map(|e| e.2), Some(false), "the bar's Stop Saving is there, off");
        assert_eq!(row, not_saving, "over a row");
        assert_eq!(under_more, not_saving, "under More");
        let commands: Vec<&str> = not_saving.iter().map(|e| e.1.as_str()).collect();
        assert_eq!(
            commands,
            ["activity.visit", "activity.save", "activity.save_all", "activity.open", "activity.show", "activity.read", "activity.copy_reference", "activity.archive", "activity.remove"]
        );
        window.close();
    }

    /// ⌥⌘W R (Mark as Read or Unread), pressed with each platform's keys, says and does
    /// what the selection asks: Mark as Unread on an item read, kept unread on the host,
    /// new again and counted; then Mark as Read, read on the host. What people did is never
    /// kept unread: with only theirs selected it is off. (Fault it catches: the chord doing
    /// the other of what the menu says, or reaching nothing in Activity's chord group, or
    /// marking a person's row unread, which the tab never counts.)
    #[test]
    fn mark_as_read_and_unread_says_and_does_what_the_selection_asks() {
        use crate::projects::test_host::{WAIT, ask};
        use olo_protocol::shortcuts::Platform;
        let Some(platform) = crate::command_keys::keys_of_run("activity_tab::tests::mark_as_read_and_unread_says_and_does_what_the_selection_asks") else { return };
        let _lint = olo_kit::lint::Lint::new();
        let items = vec![
            ActivityItem { by: Some("b-1".into()), line: "b-1 stopped".into(), seen: true, ..item(2) },
            ActivityItem { kind: ActivityKind::People, person: Some("dana".into()), line: "dana added deploy".into(), seen: true, ..item(1) },
        ];
        let (window, asked, _dir) = marking_window("activity-mark-read", items);
        let read_item = |window: &olo_kit::WindowHandle<ArmadaApp>| {
            ask(window, |app, cx| {
                let menu = app.menus(cx).into_iter().find(|m| m.title == "Item").unwrap();
                said(&menu).into_iter().find(|e| e.1 == "activity.read").map(|e| (e.0, e.2)).unwrap()
            })
        };
        // (⌥⌘W, as the platform's keys send it to a terminal-style window, the command key
        // with Shift; then R alone.)
        let press = |window: &olo_kit::WindowHandle<ArmadaApp>| {
            ask(window, move |_, cx| if platform == Platform::Windows { cx.headless_key("ctrl-alt-w") } else { cx.headless_command_key("ctrl-alt-shift-w") }).recv_timeout(WAIT).unwrap();
            ask(window, |_, cx| cx.headless_key("r")).recv_timeout(WAIT).unwrap();
            ask(window, |_, _| ());
        };
        ask(&window, |app, cx| {
            app.activity_select(2, cx);
            app.activity.list.focus(cx);
        });
        let _ = asked.try_iter().count();
        assert_eq!(read_item(&window), ("Mark as Unread".to_owned(), true), "a read item is offered unread");
        press(&window);
        assert_eq!(next_mark(&asked), (vec![2], Some(false), Some(true)), "Mark as Unread, asked of the host");
        let (new, unseen) = ask(&window, |app, _| (app.activity_drawn_new(&app.activity.items[0]), app.activity_unseen()));
        assert_eq!((new, unseen, read_item(&window).0.as_str()), (true, 1, "Mark as Read"));
        press(&window);
        assert_eq!(next_mark(&asked), (vec![2], Some(true), Some(false)), "Mark as Read, asked of the host");
        assert_eq!((ask(&window, |app, _| app.activity_unseen()), read_item(&window).0.as_str()), (0, "Mark as Unread"));
        // (What people did alone: never kept unread.)
        ask(&window, |app, cx| app.activity_select(1, cx));
        assert_eq!(read_item(&window), ("Mark as Unread".to_owned(), false));
        window.close();
    }

    /// An item kept unread stays new and counted in the tab's count as the person goes to
    /// another tab and comes back, and the host is told nothing that reads it: the marks
    /// put on what the person looks at leave it. (Fault it catches: coming back to the tab
    /// marked everything listed seen, so Mark as Unread lasted till the next look.)
    #[test]
    fn an_item_kept_unread_stays_new_and_counted_across_tabs() {
        use crate::projects::test_host::ask;
        let _lint = olo_kit::lint::Lint::new();
        let items = vec![ActivityItem { by: Some("b-1".into()), line: "b-1 stopped".into(), seen: true, ..item(2) }, ActivityItem { by: Some("b-2".into()), line: "b-2 stopped".into(), ..item(1) }];
        let (window, asked, _dir) = marking_window("activity-kept-unread", items);
        ask(&window, |app, cx| {
            app.activity_select(2, cx);
            app.command("activity.read", cx);
        });
        // (Kept unread on the host before the list is asked again; what was asked till then
        // let go: only what comes after counts.)
        assert_eq!(next_mark(&asked), (vec![2], Some(false), Some(true)));
        // (In front, as the window a person uses is: a look marks the other item, and it alone.)
        ask(&window, |_, cx| cx.headless_active(true));
        assert_eq!(next_mark(&asked), (vec![1], Some(true), None));
        let _ = asked.try_iter().count();
        for tab in [MainTab::Agent, MainTab::Activity, MainTab::Board, MainTab::Activity] {
            ask(&window, move |app, cx| app.message(Msg::SelectTab(tab.index()), cx));
            ask(&window, |app, cx| app.activity_ask(false, cx));
            olo_kit::lint::until_drawn(&window, "the list asked again", |app, _| !app.activity.asking);
        }
        let read_it = asked.try_iter().any(|r| matches!(r, Request::ActivityMark { seqs, seen: Some(true), .. } if seqs.contains(&2)));
        let (kept, new, unseen) = ask(&window, |app, _| {
            let item = app.activity.items.iter().find(|i| i.seq == 2).unwrap().clone();
            (item.kept_unread, app.activity_drawn_new(&item), app.activity_unseen())
        });
        assert!(!read_it, "a look at the tab marked the item kept unread seen");
        assert_eq!((kept, new), (true, true));
        assert!(unseen >= 1, "the tab's count left out the item kept unread");
        window.close();
    }

    /// View ▸ Show ▸ Files changes the search's `kind:` alone: the words and who stay, and
    /// the host is asked to search files for them; Show ▸ All takes `kind:` out. It does so
    /// while files are saved too, as the search field does, and while Remove File asks, whose
    /// question goes with nothing removed. (Fault it catches: choosing a kind cleared the
    /// search, left the list asked by the last kind, or did nothing during a save.)
    #[test]
    fn show_files_changes_only_the_searchs_kind() {
        use crate::projects::test_host::ask;
        let _lint = olo_kit::lint::Lint::new();
        let (window, asked, _dir) = marking_window("activity-show-kind", vec![ActivityItem { by: Some("b-1".into()), line: "b-1 stopped".into(), ..item(1) }]);
        ask(&window, |app, cx| app.activity_search_for("deploy by:b-1 kind:pins".into(), cx));
        olo_kit::lint::until_drawn(&window, "the search asked", |app, _| !app.activity.asking);
        let _ = asked.try_iter().count();
        let query = ask(&window, |app, cx| {
            app.command("activity.files", cx);
            app.activity.query.clone()
        });
        assert_eq!(query, "deploy by:b-1 kind:files");
        olo_kit::lint::until_drawn(&window, "the files searched", |app, _| !app.activity.asking);
        let find = asked.try_iter().find_map(|r| if let Request::ActivitySearch { find, .. } = r { Some(find) } else { None }).expect("the host searched again");
        let words: Vec<(Option<String>, Vec<String>)> = find.terms.iter().map(|t| (t.key.clone(), t.any.clone())).collect();
        assert_eq!((find.kinds, words), (vec![ActivityKind::File], vec![(None, vec!["deploy".to_owned()]), (Some("by".to_owned()), vec!["b-1".to_owned()])]));
        let (query, shown) = ask(&window, |app, cx| {
            app.command("activity.all", cx);
            (app.activity.query.clone(), app.activity.search.read(cx).text(cx).to_owned())
        });
        assert_eq!((query.as_str(), shown.as_str()), ("deploy by:b-1", "deploy by:b-1"));
        let on = |app: &ArmadaApp| said(&app.activity_show_menu()).iter().all(|(_, _, on)| *on);
        let saving = ask(&window, move |app, cx| {
            let progress = Progress { name: "a.txt".into(), index: 1, count: 2, done: 0, total: 2 };
            app.activity.saving.push(Saving { host: app.activity.host.clone(), picture: None, stop: Arc::default(), progress });
            let on = on(app);
            app.command("activity.files", cx);
            (on, app.activity.query.clone(), app.activity.saving.pop().is_some())
        });
        assert_eq!(saving, (true, "deploy by:b-1 kind:files".to_owned(), true), "while files are saved");
        let asking = ask(&window, move |app, cx| {
            app.activity.confirm = Some(vec!["a".into()]);
            let on = on(app);
            app.command("activity.pins", cx);
            (on, app.activity.query.clone(), app.activity.confirm.is_some())
        });
        assert_eq!(asking, (true, "deploy by:b-1 kind:pins".to_owned(), false), "while Remove File asks");
        olo_kit::lint::until_drawn(&window, "the pins searched", |app, _| !app.activity.asking);
        assert!(!asked.try_iter().any(|r| matches!(r, Request::DeliveryRemove { .. })), "a file was removed unasked");
        window.close();
    }

    /// Each row listed, once no list is asked for: its seq, and whether it is drawn new.
    fn rows_new(window: &olo_kit::WindowHandle<ArmadaApp>, what: &str) -> Vec<(u64, bool)> {
        no_list_asked(window, what);
        crate::projects::test_host::ask(window, |app, _| app.activity.items.iter().map(|i| (i.seq, app.activity_drawn_new(i))).collect())
    }

    /// `is:new` lists the rows drawn new, and keeps them as the list is asked again, though
    /// the tab marked them seen on the host as the person looked. An answer asked for before
    /// that look, and given after it, takes none of them away. A row read stays, drawn read,
    /// till the list is asked again; and coming back to the tab asks again, for what is new
    /// now. (Fault it catches: "No Matching Items" for `is:new` over rows drawn new, or rows
    /// going from under the person as the list refreshed.)
    #[test]
    fn is_new_keeps_the_rows_drawn_new_till_read_or_the_tab_is_left() {
        use crate::projects::test_host::ask;
        let _lint = olo_kit::lint::Lint::new();
        let stopped = |seq: u64| ActivityItem { by: Some(format!("b-{seq}")), line: format!("b-{seq} stopped"), ..item(seq) };
        let did = ActivityItem { kind: ActivityKind::People, person: Some("kim".into()), line: "kim added deploy".into(), ..item(3) };
        let items = vec![stopped(5), stopped(4), did, ActivityItem { kept_unread: true, ..stopped(2) }, ActivityItem { seen: true, ..stopped(1) }];
        let held = Held::default();
        let (window, asked, _dir) = marking_window_held("activity-is-new", items, held.clone());
        let new = vec![(5, true), (4, true), (3, true), (2, true)];
        ask(&window, |app, cx| app.activity_search_for("is:new".into(), cx));
        assert_eq!(rows_new(&window, "what is new"), new);
        // (Asked again, and held on the host till the person's look is marked there.)
        hold(&held, true);
        ask(&window, |app, cx| app.activity_ask(false, cx));
        ask(&window, |_, cx| cx.headless_active(true));
        assert_eq!(next_mark(&asked), (vec![5, 4, 3], Some(true), None));
        hold(&held, false);
        assert_eq!(rows_settled(&window, "the answer asked for before the look"), new);
        ask(&window, |app, cx| app.activity_ask(false, cx));
        assert_eq!(rows_new(&window, "the list asked again"), new);
        for seen in ["is:seen", "-is:new"] {
            ask(&window, move |app, cx| app.activity_search_for(seen.into(), cx));
            assert_eq!(rows_new(&window, "what is seen"), vec![(1, false)], "{seen}");
        }
        ask(&window, |app, cx| app.activity_search_for("is:new".into(), cx));
        assert_eq!(rows_new(&window, "what is new, after another search"), new);
        // Ask again while the window still awaits the reply to Mark as Read.
        hold(&held, true);
        ask(&window, |app, cx| {
            app.activity_select(4, cx);
            app.command("activity.read", cx);
        });
        let read = rows_new(&window, "the row read");
        ask(&window, |app, cx| app.activity_ask(false, cx));
        hold(&held, false);
        assert_eq!(next_mark(&asked), (vec![4], Some(true), Some(false)));
        assert_eq!(read, vec![(5, true), (4, false), (3, true), (2, true)]);
        assert_eq!(rows_settled(&window, "the list without it"), vec![(5, true), (3, true), (2, true)]);
        for tab in [MainTab::Board, MainTab::Activity] {
            ask(&window, move |app, cx| app.message(Msg::SelectTab(tab.index()), cx));
        }
        assert_eq!(rows_new(&window, "what is new, back on the tab"), vec![(2, true)]);
        window.close();
    }

    /// The next page of a sorted `is:new` list misses none, though rows of the first were
    /// marked seen as it came, and some read since; and its own rows are looked at in turn.
    /// (Faults it catches: the page asked for past as many rows as are listed, of a list the
    /// host has made shorter: as many rows were passed over, and listed nowhere; a page added
    /// below was never marked seen, and stayed on the tab's count.)
    #[test]
    fn the_next_page_of_a_sorted_is_new_list_misses_none_after_mark_as_read() {
        use crate::projects::test_host::ask;
        let _lint = olo_kit::lint::Lint::new();
        let most = PAGE as u64 + 30;
        let items: Vec<ActivityItem> = (1..=most).rev().map(|seq| ActivityItem { by: Some("b-1".into()), line: format!("b-1 stopped {seq}"), ..item(seq) }).collect();
        let (window, asked, _dir) = marking_window("activity-is-new-pages", items);
        ask(&window, |app, cx| {
            app.activity.sort = Some(ActivitySort { by: ActivitySortBy::Who, up: true });
            app.activity_search_for("is:new".into(), cx);
        });
        assert_eq!(rows_new(&window, "the first page").len(), PAGE as usize);
        ask(&window, |_, cx| cx.headless_active(true));
        assert_eq!(next_mark(&asked).0.len(), PAGE as usize);
        ask(&window, move |app, cx| {
            app.activity.selected = (most - 2..=most).collect();
            app.activity_sync_rows();
            app.command("activity.read", cx);
        });
        assert_eq!(next_mark(&asked), (vec![most, most - 1, most - 2], Some(true), Some(false)));
        // (Asked for before the mark is answered, a page is asked for after it, from the first.)
        olo_kit::lint::until_drawn(&window, "the mark put on", |app, _| app.activity_marks_settled(&app.activity.host, app.activity.tree_id.as_deref().unwrap_or_default()).is_some());
        ask(&window, |app, cx| app.activity_ask(true, cx));
        let listed: Vec<u64> = rows_new(&window, "the next page").into_iter().map(|(seq, _)| seq).collect();
        assert_eq!(listed, (1..=most).rev().collect::<Vec<_>>());
        // (Its rows are looked at as the first page's were: seen on the host, new here still.)
        assert_eq!(next_mark(&asked).0.len(), most as usize - PAGE as usize);
        ask(&window, |app, cx| app.activity_ask(false, cx));
        assert_eq!(rows_new(&window, "both pages asked for again"), (1..=most - 3).rev().map(|seq| (seq, true)).collect::<Vec<_>>());
        window.close();
    }

    /// An item of agent `b-SEQ`, stopped, not seen.
    fn stopped(seq: u64) -> ActivityItem {
        ActivityItem { by: Some(format!("b-{seq}")), line: format!("b-{seq} stopped"), ..item(seq) }
    }

    /// Whether `request` asks for the list, or a search of it.
    fn asks_list(request: &Request) -> bool {
        matches!(request, Request::ActivityList { .. } | Request::ActivitySearch { .. })
    }

    #[test]
    fn activity_pages_follow_the_scroll_and_update_the_unseen_badge() {
        use crate::projects::test_host::{WAIT, ask};
        let _lint = olo_kit::lint::Lint::new();
        let items = Mutex::new((1..=u64::from(PAGE) * 2 + 1).rev().map(|seq| ActivityItem { seen: true, ..stopped(seq) }).collect::<Vec<_>>());
        let (window, asked, _dir) = window_on_host("activity-scroll", move |request| {
            let mut items = items.lock().unwrap();
            // Another window marked an item on the second page as unread.
            if matches!(request, Request::ActivityList { before_seq: Some(_), .. } | Request::ActivitySearch { before_seq: Some(_), .. }) {
                items[PAGE as usize].seen = false;
                items[PAGE as usize].kept_unread = true;
            }
            Ok(activity_answer(request, &mut items).unwrap_or(ResponseData::Ok))
        });
        let before = asked.try_iter().filter(asks_list).count();
        ask(&window, |app, cx| {
            let at = app.activity.list.rows_bounds().center();
            cx.headless_wheel(at, olo_kit::point(px(0.), px(6000.)))
        })
        .recv_timeout(WAIT)
        .expect("the wheel reached the list");
        olo_kit::lint::until_drawn(&window, "the end of the first page", |app, _| app.activity.list.at_end() || app.activity.items.len() > PAGE as usize);
        no_list_asked(&window, "the page after scrolling to the end");
        let after = asked.try_iter().filter(asks_list).count();
        let unseen = ask(&window, |app, _| app.activity_unseen());
        window.close();
        assert_eq!((before, after, unseen), (1, 1, 1), "first draw, one scroll, unseen items");
    }

    /// A search given another space, or its case changed, asks for the same: the answer on its
    /// way is taken, and none asked for again. (Fault: the answer was let go as another
    /// search's with no other asked for, and the list stayed the last search's.)
    #[test]
    fn a_search_typed_with_a_space_more_takes_the_answer_on_its_way() {
        use crate::projects::test_host::ask;
        let _lint = olo_kit::lint::Lint::new();
        let held = Held::default();
        let (window, asked, _dir) = marking_window_held("activity-same-search", vec![stopped(2), ActivityItem { seen: true, ..stopped(1) }], held.clone());
        for (first, then, finds) in [("is:seen", "is:SEEN ", 1), ("is:new when:week", "is:new  when:week", 2)] {
            let _ = asked.try_iter().count();
            hold(&held, true);
            ask(&window, move |app, cx| app.activity_search_for(first.into(), cx));
            ask(&window, move |app, cx| app.activity_search_for(then.into(), cx));
            hold(&held, false);
            let rows: Vec<u64> = rows_new(&window, then).into_iter().map(|(seq, _)| seq).collect();
            assert_eq!((rows, asked.try_iter().filter(asks_list).count()), (vec![finds], 1), "“{first}”, then “{then}”");
        }
        window.close();
    }

    /// What a person marks holds. An answer the host made before the mark doesn't undo it;
    /// marks are put on the host one after another, as they were made; one the host refuses
    /// goes back to what the host has; and one still out keeps no other project's list
    /// waiting. (Faults: a list on its way made an item just marked unread read again, and
    /// took it off the tab's count; Mark as Read and Mark as Unread pressed one after the
    /// other reached the host in either order; a refused mark stayed drawn.)
    #[test]
    fn a_persons_marks_hold_over_answers_on_their_way_and_go_in_order() {
        use crate::projects::test_host::{WAIT, ask};
        use std::sync::atomic::AtomicBool;
        let _lint = olo_kit::lint::Lint::new();
        let (lists, marks, refuses) = (Held::default(), Held::default(), Arc::new(AtomicBool::new(false)));
        let (came, comes) = std::sync::mpsc::channel();
        let (came, host) = (Mutex::new(came), Mutex::new(vec![ActivityItem { seen: true, ..stopped(2) }]));
        let (window, asked, _dir) = window_on_host("activity-marks-in-order", {
            let (lists, marks, refuses) = (lists.clone(), marks.clone(), refuses.clone());
            move |request| {
                let mark = matches!(request, Request::ActivityMark { .. });
                if mark {
                    let _ = came.lock().unwrap().send(());
                    let_go(&marks);
                    if refuses.load(Ordering::SeqCst) {
                        return Err(("busy".into(), "the host is busy".into()));
                    }
                }
                let answer = activity_answer(request, &mut host.lock().unwrap()).unwrap_or(ResponseData::Ok);
                if matches!(request, Request::ActivityList { tree_id, .. } if tree_id == "t") {
                    let _ = came.lock().unwrap().send(());
                    let_go(&lists);
                }
                Ok(answer)
            }
        });
        let reaches = || comes.recv_timeout(WAIT).expect("the host is asked");
        reaches();
        ask(&window, |app, cx| app.activity_select(2, cx));
        // (The list asked for, and answered as the item was; then Mark as Unread.)
        hold(&lists, true);
        ask(&window, |app, cx| app.activity_ask(false, cx));
        reaches();
        ask(&window, |app, cx| app.command("activity.read", cx));
        assert_eq!(next_mark(&asked), (vec![2], Some(false), Some(true)));
        reaches();
        hold(&lists, false);
        assert_eq!((rows_new(&window, "the list asked for before the mark"), ask(&window, |app, _| app.activity_unseen())), (vec![(2, true)], 1));
        // (Mark as Read held on the host, and Mark as Unread after it.)
        let _ = (asked.try_iter().count(), comes.try_iter().count());
        hold(&marks, true);
        ask(&window, |app, cx| app.command("activity.read", cx));
        reaches();
        ask(&window, |app, cx| app.command("activity.read", cx));
        assert_eq!(ask(&window, |app, _| app.activity_unseen()), 1, "the pending mark was not shown");
        assert_eq!(comes.try_iter().count(), 0, "a mark was sent beside one the host hadn't answered");
        hold(&marks, false);
        assert_eq!((next_mark(&asked), next_mark(&asked)), ((vec![2], Some(true), Some(false)), (vec![2], Some(false), Some(true))));
        ask(&window, |app, cx| app.activity_ask(false, cx));
        assert_eq!(rows_new(&window, "read, then unread"), vec![(2, true)]);
        // (Refused.)
        refuses.store(true, Ordering::SeqCst);
        ask(&window, |app, cx| app.command("activity.read", cx));
        olo_kit::lint::until_drawn(&window, "the refusal said", |app, _| app.toast.is_some());
        assert_eq!((rows_new(&window, "a refused mark"), ask(&window, |app, _| app.activity_unseen())), (vec![(2, true)], 1));
        refuses.store(false, Ordering::SeqCst);
        // (Another project chosen while a mark is out.)
        hold(&marks, true);
        ask(&window, |app, cx| app.command("activity.read", cx));
        ask(&window, |app, cx| {
            app.active_tree = Some("u".into());
            app.activity_tree(cx);
        });
        olo_kit::lint::until_drawn(&window, "the other project's list", |app, _| app.activity.listed && !app.activity.asking);
        hold(&marks, false);
        window.close();
    }

    /// The rows drawn new after a look are the newest 5,000 looked at, the ones looked at
    /// longest ago drawn read first, and `is:new` finds the same ones: an old row looked at
    /// last among them. (Fault: past 5,000 the window drew one set new and named another to
    /// the host, so a row just looked at was drawn new and `is:new` left it out.)
    #[test]
    fn the_rows_drawn_new_are_the_last_five_thousand_looked_at() {
        use crate::projects::test_host::ask;
        let _lint = olo_kit::lint::Lint::new();
        let most = FIND_MOST as u64;
        let first = ActivityItem { line: "first".into(), ..stopped(most + 100) };
        let old = ActivityItem { line: "old".into(), ..stopped(1) };
        let between: Vec<ActivityItem> = (2..most + 2).rev().map(stopped).collect();
        let host: Vec<ActivityItem> = [first.clone()].into_iter().chain(between.clone()).chain([old]).collect();
        let (window, asked, _dir) = marking_window("activity-looked-at", host);
        let look = |items: Vec<ActivityItem>| {
            let n = items.len();
            ask(&window, move |app, cx| app.activity_took(ActivityPage { items, marked: true, ..ActivityPage::default() }, false, cx));
            ask(&window, |_, cx| cx.headless_active(true));
            assert_eq!(next_mark(&asked).0.len(), n);
        };
        look(vec![first]);
        look(between);
        ask(&window, |app, cx| app.activity_search_for("old".into(), cx));
        assert_eq!(next_mark(&asked).0, vec![1]);
        assert_eq!(rows_new(&window, "the old one"), vec![(1, true)]);
        for (search, finds) in [("old is:new", vec![(1, true)]), ("old is:seen", vec![]), ("first is:new", vec![]), ("first is:seen", vec![(most + 100, false)])] {
            ask(&window, move |app, cx| app.activity_search_for(search.into(), cx));
            assert_eq!(rows_new(&window, search), finds, "{search}");
        }
        // (3 is now the one looked at longest ago. Listed again and looked at, it is not: one
        // more takes the place of 4.)
        ask(&window, |app, cx| app.activity_search_for(String::new(), cx));
        rows_new(&window, "the list");
        ask(&window, |app, cx| {
            let items = vec![ActivityItem { seen: true, ..stopped(3) }];
            app.activity_took(ActivityPage { items, marked: true, ..ActivityPage::default() }, false, cx);
        });
        look(vec![stopped(most + 200)]);
        for (search, finds) in [("\"b-3 stopped\" is:new", vec![(3, true)]), ("\"b-4 stopped\" is:new", vec![])] {
            ask(&window, move |app, cx| app.activity_search_for(search.into(), cx));
            assert_eq!(rows_new(&window, search), finds, "{search}");
        }
        window.close();
    }

    /// A new item archived, then brought back with the tab still in front, is seen: `is:new`
    /// doesn't find it. (Fault: the window told the host it still drew the item new, and
    /// `is:new` listed it beside those that are.)
    #[test]
    fn an_item_brought_back_from_the_archive_is_new_no_longer() {
        use crate::projects::test_host::ask;
        let _lint = olo_kit::lint::Lint::new();
        let (window, asked, _dir) = marking_window("activity-brought-back", vec![stopped(2), stopped(1)]);
        ask(&window, |_, cx| cx.headless_active(true));
        assert_eq!(next_mark(&asked).0.len(), 2);
        let archive = |search: &'static str, what: &str| {
            ask(&window, move |app, cx| {
                app.activity_select(2, cx);
                assert!(app.command("activity.archive", cx));
                app.activity_search_for(search.into(), cx);
            });
            rows_settled(&window, what)
        };
        assert_eq!(archive("kind:archived", "the archive"), vec![(2, false)]);
        assert_eq!(archive("is:new", "what is new, one brought back"), vec![(1, true)]);
        ask(&window, |app, cx| app.activity_search_for(String::new(), cx));
        assert_eq!(rows_settled(&window, "the list, one brought back"), vec![(2, false), (1, true)]);
        window.close();
    }

    /// Archive or Unarchive is what the items selected can be, and only those are asked: with
    /// the archive asked for and not here yet, a live item kept unread is archived. (Fault: it
    /// was offered Unarchive, by the search typed, which marked it read and left it where it
    /// was.)
    #[test]
    fn an_item_is_archived_or_brought_back_by_what_it_is_not_by_the_search() {
        use crate::projects::test_host::{WAIT, ask};
        let _lint = olo_kit::lint::Lint::new();
        let held = Held::default();
        let items = vec![ActivityItem { kept_unread: true, ..stopped(2) }, ActivityItem { seen: true, archived: true, ..stopped(1) }];
        let (window, asked, _dir) = marking_window_held("activity-archive-by-item", items, held.clone());
        hold(&held, true);
        // The Item menu's word for `seq` once it is selected, and what choosing it asks.
        let choose = |seq: u64| {
            let word = ask(&window, move |app, cx| {
                app.activity_select(seq, cx);
                let item = app.menus(cx).into_iter().find(|m| m.title == "Item").expect("an Item menu");
                let word = said(&item).into_iter().find(|e| e.1 == "activity.archive").expect("Archive or Unarchive").0;
                assert!(app.command("activity.archive", cx));
                word
            });
            loop {
                if let Request::ActivityMark { seqs, archived, .. } = asked.recv_timeout(WAIT).expect("the mark reaches the host") {
                    break (word, seqs, archived);
                }
            }
        };
        ask(&window, |app, cx| app.activity_search_for("kind:archived".into(), cx));
        assert_eq!(choose(2), ("Archive".to_owned(), vec![2], Some(true)));
        hold(&held, false);
        assert_eq!(rows_settled(&window, "the archive"), vec![(2, false), (1, false)]);
        hold(&held, true);
        ask(&window, |app, cx| app.activity_search_for("is:seen".into(), cx));
        assert_eq!(choose(1), ("Unarchive".to_owned(), vec![1], Some(false)));
        hold(&held, false);
        window.close();
    }

    /// `is:new` sorted, at the most a search gives: one row of it read lets an older one in,
    /// which the next page brings, wherever it sorts, in place of the one read. (Fault: the
    /// next page was asked for past the rows left, so the older one, sorted before them, was
    /// in no page, and the one read stayed.)
    #[test]
    fn a_row_read_in_a_sorted_search_at_its_most_lets_an_older_one_in() {
        use crate::projects::test_host::ask;
        use olo_armada_proto::activity::ActivityFound;
        let _lint = olo_kit::lint::Lint::new();
        let newest = FIND_MOST as u64 + 1;
        let host = Mutex::new((1..=newest).rev().map(stopped).collect::<Vec<_>>());
        let (window, asked, _dir) = window_on_host("activity-search-full", move |request| {
            let mut host = host.lock().unwrap();
            let Request::ActivitySearch { fresh, .. } = request else { return Ok(activity_answer(request, &mut host).unwrap_or(ResponseData::Ok)) };
            // (The newest that are new, as many as a search gives, oldest first.)
            let mut found: Vec<ActivityItem> = host.iter().filter(|i| !i.seen || fresh.contains(&i.seq)).take(FIND_MOST).cloned().collect();
            found.reverse();
            let Some(ResponseData::Activity(page)) = activity_answer(request, &mut found) else { panic!("no page for {request:?}") };
            Ok(ResponseData::Activity(ActivityPage { found: Some(ActivityFound { capped: true, reading: None }), ..page }))
        });
        ask(&window, |app, cx| {
            app.activity.sort = Some(ActivitySort { by: ActivitySortBy::When, up: true });
            app.activity_search_for("is:new".into(), cx);
        });
        let page = u64::from(PAGE);
        assert_eq!(rows_new(&window, "the first page"), (2..page + 2).map(|seq| (seq, true)).collect::<Vec<_>>());
        ask(&window, |app, cx| {
            app.activity_select(2, cx);
            app.command("activity.read", cx);
        });
        assert_eq!(next_mark(&asked), (vec![2], Some(true), Some(false)));
        olo_kit::lint::until_drawn(&window, "the mark put on", |app, _| app.activity.marks.is_empty());
        ask(&window, |app, cx| app.activity_ask(true, cx));
        let listed = rows_new(&window, "a page more");
        assert_eq!(listed, [1].into_iter().chain(3..2 * page + 2).map(|seq| (seq, true)).collect::<Vec<_>>());
        window.close();
    }

    /// Changes of a pin the host has counted (`ServerPush::PinNews`) bring the pin to a search
    /// it wasn't in, whatever else of the pin is new in it; once its changes are listed as
    /// new, more of them ask nothing, but of a search by what the row says, which it may be
    /// in no more. (Fault: the list was asked for again only where the pin was in it, so
    /// `is:new` stayed empty; then not where another row of the pin was new; and a search by
    /// who kept a pin someone else had changed since.)
    #[test]
    fn a_pins_counted_changes_bring_it_to_a_search_it_was_not_in() {
        use crate::projects::test_host::{ask, calls_of};
        use olo_armada_proto::{ServerPush, activity::ActivityWording};
        let _lint = olo_kit::lint::Lint::new();
        // (New beside it: the pin's agent asks the person to look at it.)
        let of_pin = |seq: u64, wording: ActivityWording| ActivityItem { target: ActivityTarget::Pin { name: "build".into() }, wording: Some(Box::new(wording)), ..stopped(seq) };
        let asks = ActivityItem { kind: ActivityKind::WantsYou, ..of_pin(2, ActivityWording::PinAsked { title: "build".into(), waits: None, why: "It is done".into() }) };
        let pin = ActivityItem { kind: ActivityKind::Pin, seen: true, ..of_pin(1, ActivityWording::PinChanged { title: "build".into(), last: String::new(), multiple: false }) };
        let host = Arc::new(Mutex::new(vec![asks, pin]));
        let on_host = host.clone();
        let (window, asked, _dir) = window_on_host("activity-pin-news", move |request| Ok(activity_answer(request, &mut on_host.lock().unwrap()).unwrap_or(ResponseData::Ok)));
        ask(&window, |app, cx| app.activity_search_for("is:new".into(), cx));
        assert_eq!(rows_new(&window, "its changes seen"), vec![(2, true)]);
        let changed = || calls_of(&window, |app, cx| app.message(Msg::Push(Box::new(ServerPush::PinNews { tree_id: "t".into(), name: "build".into() })), cx));
        host.lock().unwrap()[1].seen = false;
        changed();
        olo_kit::lint::until_drawn(&window, "the pin changed", |app, _| app.activity.items.iter().any(|i| i.seq == 1));
        asked.try_iter().for_each(drop);
        changed();
        assert!(!asked.try_iter().any(|r| asks_list(&r)), "the pin already listed as new caused another search");
        assert!(!ask(&window, |app, _| app.activity.due), "listed as new, it was asked for again");
        host.lock().unwrap()[1].by = Some("b-1".into());
        ask(&window, |app, cx| app.activity_search_for("by:b-1".into(), cx));
        olo_kit::lint::until_drawn(&window, "found by who changed it", |app, _| app.activity.items.iter().map(|i| i.seq).eq([1]));
        host.lock().unwrap()[1].by = Some("b-2".into());
        changed();
        olo_kit::lint::until_drawn(&window, "b-2 changed it since", |app, _| app.activity.items.is_empty());
        window.close();
    }

    /// The By filter is what the search says by either of its names: `who:b-1` typed, its menu
    /// has b-1 chosen, and b-2 chosen there is found beside it. Typed by both, b-1 is one
    /// choice, and chosen again there it goes from both. (Fault: By said Anyone, and b-2
    /// chosen made `who:b-1 by:b-2`, which finds nothing; then By said "b-1 +1" of the one
    /// name, which chosen again stayed.)
    #[test]
    fn who_typed_in_a_search_is_the_by_filters_choice() {
        use crate::projects::test_host::{WAIT, ask};
        use olo_kit::{MouseButton, point, px};
        let _lint = olo_kit::lint::Lint::new();
        let (window, _asked, _dir) = marking_window("activity-by-who", vec![stopped(3), stopped(2), stopped(1)]);
        ask(&window, |app, cx| app.activity_search_for("stopped who:b-1".into(), cx));
        assert_eq!(rows_new(&window, "b-1's"), vec![(1, true)]);
        ask(&window, |_, _| ());
        let by = || olo_kit::lint::nodes(&window).into_iter().find(|n| n.role == "ComboBox" && n.name.as_deref() == Some("By")).expect("the By filter");
        assert!(by().value.is_some_and(|v| v.contains("b-1")), "{:?}", by().value);
        let choose = |command: &'static str| {
            let at = point(px(by().x + by().width / 2.0), px(by().y + by().height / 2.0));
            ask(&window, move |_, cx| cx.headless_move(at, None, Default::default())).recv_timeout(WAIT).unwrap();
            for pressed in [true, false] {
                ask(&window, move |_, cx| cx.headless_button(at, MouseButton::Left, pressed)).recv_timeout(WAIT).unwrap();
            }
            assert!(ask(&window, move |_, cx| olo_kit::menu::choose_shown(cx, command)), "{command} isn't in By's menu");
        };
        choose("v:b-2");
        olo_kit::lint::until_drawn(&window, "b-2 chosen", |app, _| app.activity.query.contains("b-2") && !app.activity.asking);
        assert_eq!(rows_new(&window, "b-1's and b-2's"), vec![(2, true), (1, true)]);
        ask(&window, |app, cx| app.activity_search_for("stopped who:b-1 by:B-1".into(), cx));
        assert_eq!(rows_new(&window, "b-1's, said twice"), vec![(1, true)]);
        assert_eq!(by().value.as_deref(), Some("By: b-1"));
        choose("v:b-1");
        olo_kit::lint::until_drawn(&window, "b-1 let go", |app, _| app.activity.query == "stopped" && !app.activity.asking);
        window.close();
    }

    /// While an upgrade replaces the app no mark is taken: what the person archives or looks
    /// at then stays as its host has it, for the new version to show. If it fails, marks are
    /// taken again. (Fault: made once the upgrade had seen nothing on its way, a mark was
    /// drawn as put on, and went with the process.)
    #[test]
    fn no_mark_is_taken_while_an_upgrade_replaces_the_app() {
        use crate::activity_marks::{self, tests::Reopens};
        use crate::projects::test_host::{WAIT, ask};
        let (_lint, _reopens) = (olo_kit::lint::Lint::new(), Reopens);
        assert!(activity_marks::finish(WAIT), "marks from a previous test are still pending");
        let (window, asked, _dir) = marking_window("activity-upgrading", vec![stopped(3), stopped(2), ActivityItem { seen: true, ..stopped(1) }]);
        let archives = || {
            ask(&window, |app, cx| {
                app.activity_select(1, cx);
                app.command("activity.archive", cx);
            })
        };
        let rows = || ask(&window, |app, _| app.activity.items.iter().map(|i| (i.seq, i.seen)).collect::<Vec<_>>());
        activity_marks::upgrade_due();
        assert!(!activity_marks::hold_upgrade(), "nothing is on its way");
        archives();
        ask(&window, |_, cx| cx.headless_active(true));
        olo_kit::lint::until_drawn(&window, "the window in front", |_, cx| cx.is_window_active());
        ask(&window, |app, cx| app.activity_looked(cx));
        assert_eq!(rows(), [(3, false), (2, false), (1, true)], "marked as the app is replaced");
        activity_marks::upgrade_failed();
        archives();
        ask(&window, |app, cx| app.activity_looked(cx));
        // (A look goes at once, beside what the person marks: either may come first.)
        let mut marks = [next_mark(&asked).0, next_mark(&asked).0];
        marks.sort();
        assert_eq!(marks, [vec![1], vec![3, 2]]);
        assert_eq!(rows(), [(3, true), (2, true)]);
        window.close();
    }

    /// Marks made one after another all reach the host though the window closes with the
    /// first still on its way. (Fault: the rest were the window's to send, and were lost with
    /// it: items archived and the window closed at once came back.)
    #[test]
    fn marks_reach_the_host_though_the_window_closes() {
        use crate::projects::test_host::{WAIT, ask};
        let _lint = olo_kit::lint::Lint::new();
        let marks = Held::default();
        let (came, comes) = std::sync::mpsc::channel();
        let (came, host) = (Mutex::new(came), Mutex::new(vec![stopped(3), stopped(2), stopped(1)]));
        let (window, _asked, _dir) = window_on_host("activity-marks-after-close", {
            let marks = marks.clone();
            move |request| {
                if let Request::ActivityMark { seqs, archived, .. } = request {
                    came.lock().unwrap().send((seqs.clone(), *archived)).unwrap();
                    let_go(&marks);
                }
                Ok(activity_answer(request, &mut host.lock().unwrap()).unwrap_or(ResponseData::Ok))
            }
        });
        hold(&marks, true);
        ask(&window, |app, cx| {
            for seq in [3, 2] {
                app.activity_select(seq, cx);
                app.command("activity.archive", cx);
            }
        });
        let next = || comes.recv_timeout(WAIT).expect("the mark reaches the host");
        assert_eq!(next(), (vec![3], Some(true)));
        window.close();
        let until = std::time::Instant::now() + WAIT;
        while window.is_open() {
            assert!(std::time::Instant::now() < until, "the window never closed");
            std::thread::sleep(Duration::from_millis(5));
        }
        hold(&marks, false);
        assert_eq!(next(), (vec![2], Some(true)));
    }

    /// A search too long to ask for (more than 32 words and filters, or one too long) asks the
    /// host nothing: the last search, its rows and what is selected stay, refreshes ask for
    /// that one, and the count beside the field gives way to "Search is too long" till the
    /// field holds one that can run. Show ▸ Files then puts the last search with that kind in
    /// the field. (Fault: the whole list was asked for in its place, and its rows marked seen.)
    #[test]
    fn a_search_too_long_keeps_the_last_one_and_says_so() {
        use crate::projects::test_host::{ask, calls_of, comes_to_show, shows, watch_calls};
        let _lint = olo_kit::lint::Lint::new();
        let (window, asked, _dir) = marking_window("activity-too-long", vec![stopped(2), ActivityItem { seen: true, ..stopped(1) }]);
        calls_of(&window, |app, cx| app.activity_search_for("is:new".into(), cx));
        assert_eq!(rows_new(&window, "what is new"), vec![(2, true)]);
        ask(&window, |app, cx| app.activity_select(2, cx));
        asked.try_iter().for_each(drop);
        let typed = |text: String| {
            let done = watch_calls(&window);
            ask(&window, move |app, cx| app.activity.search.update(cx, |s, cx| s.choose(text, cx)));
            ask(&window, |_, _| ());
            done();
        };
        let words = |n: usize| (1..=n).map(|n| format!("w{n}")).collect::<Vec<_>>().join(" ");
        let long = "x".repeat(olo_armada_proto::activity::FIND_VALUE_MOST + 1);
        for text in [words(33), format!("is:new {long}"), long, format!("{} kind:files", words(32))] {
            typed(text.clone());
            assert_eq!(asked.try_iter().filter(asks_list).count(), 0, "asked for {text}");
            let kept = ask(&window, |app, _| (app.activity.query.clone(), app.activity.selected.iter().copied().collect::<Vec<_>>()));
            assert_eq!((kept, rows_new(&window, "the last search's rows")), (("is:new".to_owned(), vec![2]), vec![(2, true)]), "{text}");
            assert!(comes_to_show(&window, olo_kit::words::tr("Search is too long")), "{text}");
        }
        ask(&window, |app, cx| app.activity_ask(false, cx));
        let refreshed = asked.recv_timeout(crate::projects::test_host::WAIT).unwrap();
        assert!(matches!(&refreshed, Request::ActivitySearch { find, .. } if find.asks_seen() && find.terms.len() == 1), "{refreshed:?}");
        calls_of(&window, |app, cx| app.command("activity.files", cx));
        assert_eq!(ask(&window, |app, cx| app.activity.search.read(cx).text(cx).to_owned()), "is:new kind:files");
        assert!(!shows(&window, olo_kit::words::tr("Search is too long")));
        // (The last search typed again asks for nothing; one short enough is asked for.)
        calls_of(&window, |app, cx| app.activity_search_for("is:new".into(), cx));
        rows_new(&window, "the first search again");
        asked.try_iter().for_each(drop);
        typed(words(33));
        typed("is:new".into());
        assert_eq!(asked.try_iter().filter(asks_list).count(), 0);
        ask(&window, |_, _| ());
        assert!(!shows(&window, olo_kit::words::tr("Search is too long")));
        typed(words(33));
        typed(words(32));
        let short = asked.recv_timeout(crate::projects::test_host::WAIT).unwrap();
        assert!(matches!(&short, Request::ActivitySearch { find, .. } if find.terms.len() == 32), "{short:?}");
        window.close();
    }

    /// A search the host answers while it still stores its older history's words says that
    /// what it found isn't all, and with none that there may be some yet; and as the host
    /// tells the apps it is done, the search is asked for again by itself, the counts of the
    /// filters with it. While the host counts again, more found than it last counted is of no
    /// number. (Faults: "No Matching Items" for what the host hadn't read, for good; "2 of 0"
    /// for old items just archived.)
    #[test]
    fn a_search_of_a_host_still_reading_says_so_and_is_asked_again_as_it_ends() {
        use crate::projects::test_host::{ask, comes_to_show, shows};
        use olo_armada_proto::activity::ActivityFound;
        let _lint = olo_kit::lint::Lint::new();
        let reads = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let host = Arc::new(Mutex::new(vec![stopped(2), stopped(1)]));
        let (window, asked, _dir) = window_on_host("activity-host-reads", {
            let (reads, host) = (reads.clone(), host.clone());
            move |request| {
                let mut answer = activity_answer(request, &mut host.lock().unwrap()).unwrap_or(ResponseData::Ok);
                if let (Request::ActivitySearch { find, .. }, ResponseData::Activity(page)) = (request, &mut answer) {
                    let part = reads.load(Ordering::SeqCst);
                    if part {
                        page.items.retain(|i| i.seq == 2);
                        page.total = page.items.len() as u32;
                    }
                    page.found = Some(ActivityFound { capped: false, reading: part.then_some(ActivityReading { read: 3, of: 9 }) });
                    page.counts = page.counts.take().filter(|_| !find.archived);
                }
                Ok(answer)
            }
        });
        ask(&window, |app, cx| app.activity_search_for("stopped".into(), cx));
        assert!(comes_to_show(&window, &olo_kit::tr!("{} found so far", "1")), "what it found was said to be all");
        ask(&window, |app, cx| app.activity_search_for("b-1".into(), cx));
        assert!(comes_to_show(&window, olo_kit::words::tr("No Matching Items Yet")), "none found was said to be all");
        let _ = asked.try_iter().count();
        reads.store(false, Ordering::SeqCst);
        ask(&window, |app, cx| app.message(Msg::Push(Box::new(olo_armada_proto::ServerPush::ActivityRead { read: 9, of: 9 })), cx));
        olo_kit::lint::until_drawn(&window, "the search asked for again", |app, _| app.activity.items.iter().map(|i| i.seq).eq([1]));
        assert!(!shows(&window, olo_kit::words::tr("No Matching Items Yet")));
        assert!(asked.try_iter().any(|r| matches!(r, Request::ActivitySearch { counts: true, .. })), "the filters' counts weren't asked for again");
        host.lock().unwrap().iter_mut().for_each(|i| i.archived = true);
        ask(&window, |app, cx| app.activity_search_for("stopped kind:archived".into(), cx));
        olo_kit::lint::until_drawn(&window, "the archived found", |app, _| app.activity.items.len() == 2);
        let said = ask(&window, |app, _| app.activity_count_said(2, &app.activity_shown()));
        assert_eq!(said, Some(CountSaid::Plain("2".into())), "of the archived counted before");
        window.close();
    }

    /// An item kept unread is read once the person opens it, whichever way: the preview's
    /// Show Agent and Show in Jobs, as a double click on its row; and Item ▸ Open File, for
    /// the files that did open. (Fault: opened from the preview or by Open File, it stayed
    /// new, and counted.)
    #[test]
    fn opening_an_item_any_way_reads_it() {
        use crate::projects::test_host::ask;
        let _lint = olo_kit::lint::Lint::new();
        let kept = |i: ActivityItem| ActivityItem { seen: false, kept_unread: true, ..i };
        let agent = kept(ActivityItem { target: ActivityTarget::Agent { handle: "b-4".into() }, ..stopped(4) });
        let job = kept(ActivityItem { kind: ActivityKind::Job, target: ActivityTarget::Job { job_id: "j-1".into() }, ..stopped(3) });
        let items = vec![agent.clone(), job.clone(), kept(file_control_row(2, "a", "a.txt", b"a")), kept(file_control_row(1, "gone", "gone.txt", b"b"))];
        let (window, asked, dir) = marking_window("activity-opened", items);
        for item in [agent, job] {
            let seq = item.seq;
            ask(&window, move |app, cx| app.activity_show_item(item, cx));
            assert_eq!(next_mark(&asked), (vec![seq], Some(true), Some(false)));
        }
        // (Two files saved here, one of them deleted since.)
        let (path, gone) = (dir.join("a.txt"), dir.join("gone.txt"));
        std::fs::write(&path, b"a").unwrap();
        let opened = crate::saving::test_open::watch(path.clone());
        ask(&window, move |app, cx| {
            app.message(Msg::SelectTab(MainTab::Activity.index()), cx);
            let (writer, host) = (app.activity.saved.writer(), app.activity.host.clone());
            for (id, at) in [("a", path), ("gone", gone)] {
                app.activity.saved.recorded(writer.record(SavedKey { host: host.clone(), tree: "t".into(), item: id.into() }, at));
            }
            app.activity.selected = BTreeSet::from([2, 1]);
            app.activity_sync_rows();
            app.command("activity.open", cx);
        });
        assert!(!opened.recv_timeout(crate::projects::test_host::WAIT).expect("the file is opened"));
        assert_eq!(next_mark(&asked), (vec![2], Some(true), Some(false)));
        ask(&window, |_, _| ());
        assert_eq!(ask(&window, |app, _| app.activity.items.iter().filter(|i| i.kept_unread).map(|i| i.seq).collect::<Vec<_>>()), [1]);
        window.close();
    }

    #[test]
    fn an_answered_activity_decision_can_only_dismiss_a_current_board_item() {
        use crate::projects::test_host::ask;
        let _lint = olo_kit::lint::Lint::new();
        let decision = ActivityItem { kind: ActivityKind::WantsYou, target: ActivityTarget::Decision { entry_id: "choice".into() }, state: ActivityState::Answered, seen: true, ..item(1) };
        let (window, _asked, _dir) = marking_window("activity-decision", vec![decision.clone()]);
        for present in [true, false] {
            let row = decision.clone();
            let dismiss = ask(&window, move |app, cx| {
                app.tab = MainTab::Activity;
                app.board.clear();
                if present {
                    app.board.push(olo_armada_proto::BoardEntry {
                        id: "choice".into(),
                        tree_id: "t".into(),
                        section: olo_armada_proto::BoardSection::Next,
                        text: "Ship on Tuesday".into(),
                        owner: None,
                        updated_by: "sam".into(),
                        updated_at: 1,
                        updated_by_person: Some(true),
                        updated_by_known: None,
                    });
                }
                app.activity_show_item(row, cx);
                app.menus(cx).iter().find_map(|menu| menu.find_action("board.dismiss")).map(|item| item.enabled)
            });
            assert_eq!(dismiss, Some(present), "Dismiss Item after opening the answered decision");
        }
        window.close();
    }

    /// The tab's count changes by the items that are in it: looking at an old one a search
    /// found, past those the count is of, or archiving it, leaves the count as it is; kept
    /// unread, it is counted, till it is read. (Fault: looking at an old hit took one off the
    /// count of the new items.)
    #[test]
    fn an_old_item_found_leaves_the_tabs_count_till_it_is_kept_unread() {
        use crate::projects::test_host::ask;
        let _lint = olo_kit::lint::Lint::new();
        let (window, asked, _dir) = marking_window("activity-old-hit", vec![stopped(1)]);
        ask(&window, |_, cx| cx.headless_active(true));
        assert_eq!(next_mark(&asked).0, vec![1]);
        let old = |seq: u64| -> ActivityItem {
            let mut said = serde_json::to_value(stopped(seq)).unwrap();
            said["uncounted"] = true.into();
            serde_json::from_value(said).unwrap()
        };
        let page = ActivityPage { items: vec![old(3), old(2)], unseen: 7, marked: true, ..ActivityPage::default() };
        ask(&window, move |app, cx| app.activity_took(page, false, cx));
        let count = || ask(&window, |app, _| app.activity_unseen());
        assert_eq!(count(), 7, "looked at");
        ask(&window, |app, cx| app.activity_select(2, cx));
        for (counts, what) in [(8, "Mark as Unread"), (7, "Mark as Read"), (8, "Mark as Unread")] {
            // (Drawn new since the look, it is offered read first.)
            if what == "Mark as Unread" && ask(&window, |app, _| app.activity_drawn_new(&app.activity.items[1])) {
                ask(&window, |app, cx| app.command("activity.read", cx));
            }
            ask(&window, |app, cx| app.command("activity.read", cx));
            assert_eq!(count(), counts, "{what}");
        }
        // (Both at once: the list is asked for again after, and this host has neither item.)
        let left = ask(&window, |app, cx| {
            [2, 3].map(|seq| {
                app.activity_select(seq, cx);
                app.command("activity.archive", cx);
                app.activity_unseen()
            })
        });
        assert_eq!(left, [7, 7], "Archive, then Archive of one it never counted");
        window.close();
    }

    /// Select All takes the 40 rows loaded, and the count says of how many while the list has
    /// more to load. Edit ▸ Select None lets go of them all; Escape, with the keyboard in the
    /// list, keeps them. (Fault it catches: 40 rows of 335 said as though they were the whole
    /// list, before an Archive of them; a stray Escape dropping a selection of many rows
    /// built up by hand; or Select None leaving one.)
    #[test]
    fn select_none_clears_forty_rows_and_escape_keeps_them() {
        use crate::projects::test_host::{WAIT, ask};
        let _lint = olo_kit::lint::Lint::new();
        let items: Vec<ActivityItem> = (1..=40).rev().map(|seq| ActivityItem { by: Some("b-1".into()), line: format!("b-1 stopped {seq}"), seen: true, ..item(seq) }).collect();
        let (window, _asked, _dir) = marking_window("activity-select-none", items);
        let edit = |window: &olo_kit::WindowHandle<ArmadaApp>| {
            ask(window, |app, cx| {
                let edit = app.menus(cx).into_iter().find(|m| m.title == "Edit").unwrap();
                edit.entries("olo.armada").entries.into_iter().find(|e| e.command == "activity.select_none").map(|e| e.enabled).unwrap()
            })
        };
        assert!(!edit(&window), "Select None is on with nothing selected");
        let selected = ask(&window, |app, cx| {
            app.command("terminal.select_all", cx);
            app.activity.list.focus(cx);
            app.activity.selected.len()
        });
        assert_eq!((selected, edit(&window)), (40, true));
        let said = ask(&window, |app, _| {
            let shown = app.activity_shown();
            let whole = app.activity_count_said(40, &shown);
            let (more, total) = (std::mem::replace(&mut app.activity.more, true), std::mem::replace(&mut app.activity.total, 335));
            let part = app.activity_count_said(40, &shown);
            (app.activity.more, app.activity.total) = (more, total);
            (whole, part)
        });
        let plain = |said: &str| Some(CountSaid::Plain(said.into()));
        assert_eq!(said, (plain("40 selected"), plain("40 of 335 selected")));
        ask(&window, |_, cx| cx.headless_key("escape")).recv_timeout(WAIT).unwrap();
        assert_eq!(ask(&window, |app, _| (app.activity.selected.len(), app.activity.list.state().selected.len())), (40, 40), "Escape let the selection go");
        let left = ask(&window, |app, cx| {
            app.command("activity.select_none", cx);
            (app.activity.selected.len(), app.activity.list.state().selected.len())
        });
        assert_eq!(left, (0, 0));
        window.close();
    }

    #[test]
    fn activity_preview_only_links_explicit_web_addresses() {
        use crate::projects::test_host::{ask, drawn_sized};
        const WEB: &str = "HTTPS://notes.example/agenda";
        let _lint = olo_kit::lint::Lint::new();
        let config = crate::config::ClientConfig { hosts: Vec::new(), active_host_id: None, ..Default::default() };
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Olo Agent Armada", 960.0, 700.0), move |cx| ArmadaApp::with_config(None, config, cx));
        ask(&window, |app, cx| {
            app.connecting = true;
            app.active_tree = Some("t".into());
            app.tab = MainTab::Activity;
            let suffix = concat!(
                r"https://notes.example/ok\bad https://notes.example\@other.example ",
                "www.example.test/report desk@example.test file:///fixture/report.txt tel:+15550100123 ",
                "https://@notes.example/empty https://name@notes.example/named ",
                "https://notes.example/zero\u{200b}width https://notes.example/bidi\u{202e}mark https://notes.example/control\u{0001}mark",
            );
            let line = format!("{WEB} {suffix}");
            app.activity.items = vec![ActivityItem { line, seen: true, ..item(1) }];
            app.activity.listed = true;
            app.activity.selected.insert(1);
            app.activity_sync_rows();
            cx.invalidate();
        });
        let (nodes, _) = drawn_sized(&window, 960.0, 700.0, |ns| ns.iter().any(|n| n.role == "Link" && n.value.as_deref() == Some(WEB)));
        let targets: Vec<_> = nodes.iter().filter(|n| n.role == "Link").filter_map(|n| n.value.as_deref()).collect();
        window.close();
        assert_eq!(targets, [WEB]);
    }

    /// Open File reads the items it was asked of once their files are open, wherever the list
    /// is by then; and nothing the person marks unread meanwhile, by it or by a double click.
    /// (Faults: a search typed as the file opened hid its item, which stayed unread; one
    /// opened by a double click, then marked unread, was marked read again as it opened.)
    #[test]
    fn a_file_opened_reads_what_it_was_asked_of_and_nothing_marked_since() {
        use crate::projects::test_host::{WAIT, ask};
        let _lint = olo_kit::lint::Lint::new();
        let kept = |seq: u64, id: &str| ActivityItem { seen: false, kept_unread: true, ..file_control_row(seq, id, &format!("{id}.txt"), b"a") };
        let (window, asked, dir) = marking_window("activity-opening", vec![kept(3, "c"), kept(2, "b"), kept(1, "a")]);
        let paths: Vec<(&str, PathBuf)> = ["a", "b", "c"].map(|id| (id, dir.join(format!("{id}.txt")))).into();
        let opened: Vec<_> = paths
            .iter()
            .map(|(_, path)| {
                std::fs::write(path, b"a").unwrap();
                crate::saving::test_open::watch(path.clone())
            })
            .collect();
        let hold = crate::saving::test_open::hold;
        let mark = |seq: u64, read: bool| {
            ask(&window, move |app, cx| {
                app.activity_select(seq, cx);
                app.command("activity.read", cx);
            });
            assert_eq!(next_mark(&asked), (vec![seq], Some(read), Some(!read)));
        };
        // (A double click on 1, marked unread as its file opens.)
        let opening = hold();
        ask(&window, move |app, cx| {
            app.message(Msg::SelectTab(MainTab::Activity.index()), cx);
            let (writer, host) = (app.activity.saved.writer(), app.activity.host.clone());
            for (id, at) in paths {
                app.activity.saved.recorded(writer.record(SavedKey { host: host.clone(), tree: "t".into(), item: id.into() }, at));
            }
            let first = app.activity.items.iter().find(|i| i.seq == 1).cloned().unwrap();
            app.activity_show_item(first, cx);
        });
        assert_eq!(next_mark(&asked), (vec![1], Some(true), Some(false)));
        mark(1, false);
        drop(opening);
        let opens = |file: &std::sync::mpsc::Receiver<bool>| assert!(!file.recv_timeout(WAIT).expect("the file is opened"));
        opens(&opened[0]);
        // (Open File on 3 and 2: 3 read and marked unread as they open, then both gone from
        // the list.)
        let opening = hold();
        ask(&window, |app, cx| {
            app.activity.selected = BTreeSet::from([3, 2]);
            app.activity_sync_rows();
            app.command("activity.open", cx);
        });
        mark(3, true);
        mark(3, false);
        ask(&window, |app, cx| app.activity_search_for("nothing of theirs".into(), cx));
        assert_eq!(rows_settled(&window, "a search with none of them"), vec![]);
        drop(opening);
        opened[1..].iter().for_each(opens);
        assert_eq!(next_mark(&asked), (vec![2], Some(true), Some(false)));
        ask(&window, |app, cx| app.activity_search_for(String::new(), cx));
        rows_settled(&window, "the list");
        assert_eq!(ask(&window, |app, _| app.activity.items.iter().map(|i| (i.seq, i.kept_unread)).collect::<Vec<_>>()), [(3, true), (2, false), (1, true)]);
        window.close();
    }

    /// A refresh asks the host no further than it gives: one that answers "more" with
    /// nothing older (nothing at all, or what the list has already) is asked once and the
    /// list then says there is no more, so its end in view asks nothing by itself (the
    /// scroll's page is taken by the same rule); one that gives an item a page is asked a
    /// page more than the list's length takes, and no more.
    #[test]
    fn a_refresh_ends_where_the_host_gives_nothing_older() {
        let first = ActivityPage { items: vec![item(1000), item(999)], more: true, ..ActivityPage::default() };
        for answer in [vec![], vec![item(1000), item(999)]] {
            let mut asked = Vec::new();
            let page = filled(first.clone(), 600, None, false, |listed, n| {
                asked.push((page_after(listed, false).0.unwrap_or_default(), n));
                Ok::<_, ()>(ActivityPage { items: answer.clone(), more: true, ..ActivityPage::default() })
            })
            .unwrap();
            assert_eq!((asked, page.items.len(), page.more), (vec![(999, 500)], 2, false));
        }
        let mut asked = 0;
        let page = filled(first, 600, None, false, |listed, _| {
            asked += 1;
            Ok::<_, ()>(ActivityPage { items: vec![item(listed.last().unwrap().seq - 1)], more: true, ..ActivityPage::default() })
        })
        .unwrap();
        assert_eq!((asked, page.items.len(), page.more), (3, 5, true));
    }

    /// Pins' changes are marked as seen, and archived, as far as the page that brought each row
    /// had counted them. Faults caught: a change a pin of the second page had before that page came left
    /// new, marked as far as the first page counted; one the person was never shown, marked as
    /// far as a later page counted.
    #[test]
    fn a_pins_changes_are_marked_as_far_as_their_own_page_counted() {
        use crate::projects::test_host::{WAIT, ask, serve};
        let _lint = olo_kit::lint::Lint::new();
        let row = |seq: u64, pin: &str, to: u64| ActivityItem {
            kind: ActivityKind::Pin,
            target: ActivityTarget::Pin { name: pin.into() },
            line: format!("{pin} changed"),
            counted_to: Some(to),
            ..item(seq)
        };
        let dir = crate::test_dir::TestDir::new("activity-counted");
        let sock = dir.join("d.sock");
        let asked = serve(&sock, move |request| {
            Ok(match request {
                Request::ActivityList { before_seq: None, .. } => {
                    ResponseData::Activity(ActivityPage { total: 4, unseen: 4, more: true, items: vec![row(10, "print", 3), row(9, "build", 9)], marked: true, ..ActivityPage::default() })
                }
                Request::ActivityList { .. } => {
                    ResponseData::Activity(ActivityPage { total: 4, unseen: 4, items: vec![row(5, "build", 4), row(2, "print", 7)], marked: true, ..ActivityPage::default() })
                }
                _ => ResponseData::Ok,
            })
        });
        let config = crate::config::ClientConfig { hosts: Vec::new(), active_host_id: None, ..Default::default() };
        let user = olo_armada_proto::UserIdentity { handle: "dana".into(), email: String::new(), display_name: String::new(), auth_level: olo_armada_proto::AuthLevel::LocalPeer { uid: 0 } };
        let conn = Arc::new(ArmadaConn::LocalUnix { sock_path: sock.clone(), user, next_id: Default::default(), wait: crate::transport::ANSWER_WAIT });
        let status: olo_armada_proto::DaemonStatus = serde_json::from_value(serde_json::json!({
            "version": "test", "protocol_version": olo_armada_proto::PROTOCOL_VERSION, "pid": 1, "user": "dana", "home": "/home/dana",
            "uptime_secs": 1, "trees": 1, "live_agents": 0, "connected_users": 1, "activity": true
        }))
        .unwrap();
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Olo Agent Armada", 900.0, 680.0), move |cx| ArmadaApp::with_config(None, config, cx));
        // (Both pages read behind another tab: none marked yet.)
        ask(&window, move |app, _| {
            (app.connecting, app.conn, app.status) = (false, Some(conn), Some(status));
            (app.active_tree, app.activity.tree_id, app.tab) = (Some("t".into()), Some("t".into()), MainTab::Board);
        });
        for (past, listed) in [(false, 2), (true, 4)] {
            ask(&window, move |app, cx| app.activity_ask(past, cx));
            let until = std::time::Instant::now() + WAIT;
            while ask(&window, |app, _| app.activity.items.len()) != listed {
                assert!(std::time::Instant::now() < until, "the page of {listed} never came");
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
        ask(&window, |app, cx| {
            app.tab = MainTab::Activity;
            cx.headless_active(true);
        });
        let marked = || loop {
            if let Request::ActivityMark { seqs, counted_to, .. } = asked.recv_timeout(WAIT).expect("the rows are marked") {
                break (seqs, counted_to.unwrap_or_default().into_iter().map(|c| (c.name, c.to)).collect::<Vec<_>>());
            }
        };
        let seen = marked();
        ask(&window, |app, cx| {
            app.activity.selected = [2, 5, 9, 10].into();
            assert!(app.command("activity.archive", cx));
        });
        let archived = marked();
        window.close();
        // One count per pin, as far as either page reached, in first appearance order.
        let both = (vec![10, 9, 5, 2], vec![("print".to_owned(), 7), ("build".to_owned(), 9)]);
        assert_eq!((seen, archived), (both.clone(), both));
    }

    /// A title of Activity's list clicked sorts it on the host, as the person chose: Who,
    /// up, is asked of the host and shown so, the arrow on Who; the row selected (the
    /// keyboard on it) is still selected in the new order, on its new row; the order is
    /// kept with the window and asked in again when it opens. The two narrow columns of
    /// marks take no press; and none does on a host that sorts nothing, which is asked for
    /// the list as it comes. (Fault: the titles took a click, drew their arrow and sorted
    /// nothing, activity-sort.)
    #[test]
    fn a_title_clicked_sorts_the_list_on_the_host_and_the_order_is_kept() {
        use crate::projects::test_host::{WAIT, ask, serve};
        use olo_kit::{MouseButton, point, px};
        let _lint = olo_kit::lint::Lint::new();
        let said = [
            (6, ActivityKind::Job, Some("c-1"), "job build-j-2 failed"),
            (5, ActivityKind::File, Some("b-1"), "b-1 sent notes.txt"),
            (4, ActivityKind::Job, None, "job build-j-1 failed"),
            (3, ActivityKind::Agent, Some("c-1"), "c-1 stopped"),
            (2, ActivityKind::File, Some("b-1"), "b-1 sent report.pdf"),
            (1, ActivityKind::Agent, Some("b-2"), "b-2 stopped"),
        ];
        let items: Vec<ActivityItem> = said.iter().map(|&(seq, kind, by, line)| ActivityItem { kind, by: by.map(Into::into), line: line.into(), seen: true, ..item(seq) }).collect();
        let dir = crate::test_dir::TestDir::new("activity-sort");
        let sock = dir.join("d.sock");
        // (The host: its list in the order asked, by the order's own rule, a page past `skip`.)
        let asked = serve(&sock, move |request| {
            Ok(match request {
                Request::ActivityList { sort, skip, .. } => {
                    let mut listed = items.clone();
                    if let Some(sort) = sort {
                        listed.sort_by(|a, b| sort.cmp(a, b));
                    }
                    ResponseData::Activity(ActivityPage { total: 6, items: listed.into_iter().skip(*skip as usize).collect(), marked: true, ..ActivityPage::default() })
                }
                _ => ResponseData::Ok,
            })
        });
        let orders = || asked.try_iter().filter_map(|r| if let Request::ActivityList { sort, .. } = r { Some(sort) } else { None }).collect::<Vec<_>>();
        let open = |saved: Option<crate::SavedWindowState>, sorts: bool| {
            let config = crate::config::ClientConfig { hosts: Vec::new(), active_host_id: None, ..Default::default() };
            let user = olo_armada_proto::UserIdentity { handle: "dana".into(), email: String::new(), display_name: String::new(), auth_level: olo_armada_proto::AuthLevel::LocalPeer { uid: 0 } };
            let conn = Arc::new(ArmadaConn::LocalUnix { sock_path: sock.clone(), user, next_id: Default::default(), wait: crate::transport::ANSWER_WAIT });
            let status: olo_armada_proto::DaemonStatus = serde_json::from_value(serde_json::json!({
                "version": "test", "protocol_version": olo_armada_proto::PROTOCOL_VERSION, "pid": 1, "user": "dana", "home": "/home/dana",
                "uptime_secs": 1, "trees": 1, "live_agents": 0, "connected_users": 1, "activity": true, "activity_sort": sorts
            }))
            .unwrap();
            let window = olo_kit::open_window(olo_kit::WindowOptions::new("Olo Agent Armada", 900.0, 680.0), move |cx| ArmadaApp::with_config(saved, config, cx));
            ask(&window, move |app, cx| {
                (app.connecting, app.conn, app.status) = (false, Some(conn), Some(status));
                (app.active_tree, app.activity.tree_id, app.tab) = (Some("t".into()), Some("t".into()), MainTab::Activity);
                app.activity_ask(false, cx);
            });
            window
        };
        // (The list as it shows, by its items, once it has come: in `order`.)
        let comes = |window: &olo_kit::WindowHandle<ArmadaApp>, order: [u64; 6]| {
            let until = std::time::Instant::now() + WAIT;
            while ask(window, |app, _| app.activity.items.iter().map(|i| i.seq).collect::<Vec<u64>>()) != order {
                assert!(std::time::Instant::now() < until, "the list never came in the order {order:?}");
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        };
        // (Each title: its name, whether it takes a click, the way it sorts where it does,
        // and its middle.)
        let titles = |window: &olo_kit::WindowHandle<ArmadaApp>| {
            ask(window, |_, _| ());
            olo_kit::lint::nodes(window)
                .into_iter()
                .filter(|n| n.role == "ColumnHeader")
                .map(|n| (n.name.unwrap_or_default(), n.clickable, n.value.filter(|_| n.selected == Some(true)), point(px(n.x + n.width / 2.0), px(n.y + n.height / 2.0))))
                .collect::<Vec<_>>()
        };
        let way = |titles: &[(String, bool, Option<String>, olo_kit::Point<olo_kit::Pixels>)]| titles.iter().map(|t| (t.0.clone(), t.1, t.2.clone())).collect::<Vec<_>>();
        let arrow = |on: &str, which: &str| ["", "", "What", "Who", "When"].map(|t| (t.to_owned(), !t.is_empty(), (t == on).then(|| which.to_owned()))).to_vec();
        let click = |window: &olo_kit::WindowHandle<ArmadaApp>, at| {
            let queued = |rx: std::sync::mpsc::Receiver<()>| rx.recv_timeout(WAIT).expect("the display thread takes it");
            queued(ask(window, move |_, cx| cx.headless_move(at, None, Default::default())));
            queued(ask(window, move |_, cx| cx.headless_button(at, MouseButton::Left, true)));
            queued(ask(window, move |_, cx| cx.headless_button(at, MouseButton::Left, false)));
        };

        let window = open(None, true);
        comes(&window, [6, 5, 4, 3, 2, 1]);
        let first = titles(&window);
        assert_eq!(way(&first), arrow("When", "descending"), "newest first, as it comes");
        // (b-2's, the last row, selected and the keyboard on it.)
        ask(&window, |app, cx| {
            app.activity.list.state_mut().select(5);
            app.message(Msg::Activity(ActivityMsg::Picked), cx);
        });
        click(&window, first.iter().find(|t| t.0.is_empty()).unwrap().3);
        assert_eq!(way(&titles(&window)), arrow("When", "descending"), "a column of marks sorted the list");
        click(&window, first.iter().find(|t| t.0 == "Who").unwrap().3);
        let who = ActivitySort { by: ActivitySortBy::Who, up: true };
        comes(&window, [5, 2, 1, 6, 3, 4]);
        assert_eq!(way(&titles(&window)), arrow("Who", "ascending"));
        assert_eq!(orders(), [None, Some(who)], "the host isn't asked for the list by Who");
        let (rows, chosen) = ask(&window, |app, _| (app.activity.list.state().clone(), app.activity.selected.clone()));
        assert_eq!((rows.selected.into_iter().collect::<Vec<_>>(), rows.cursor, chosen.into_iter().collect::<Vec<_>>()), (vec![2], Some(2), vec![1]), "b-2's isn't selected on its new row");
        let saved: crate::SavedWindowState = serde_json::from_str(&ask(&window, |app, cx| app.save_state(cx)).unwrap()).unwrap();
        window.close();

        // (Opened again, as after a restart: by Who still.)
        let window = open(Some(saved), true);
        comes(&window, [5, 2, 1, 6, 3, 4]);
        assert_eq!((orders(), way(&titles(&window))), (vec![Some(who)], arrow("Who", "ascending")));
        window.close();

        // (On a host that sorts nothing: as it comes, and no title to press.)
        let window = open(None, false);
        comes(&window, [6, 5, 4, 3, 2, 1]);
        let titles = titles(&window);
        assert_eq!(way(&titles), ["", "", "What", "Who", "When"].map(|t| (t.to_owned(), false, None)).to_vec());
        click(&window, titles.iter().find(|t| t.0 == "Who").unwrap().3);
        assert_eq!((ask(&window, |app, _| (app.activity.sort, app.activity.list.state().sort)), orders()), ((None, None), vec![None]));
        window.close();
    }

    /// The list's columns are laid out for the page's own width, its tabs folded into their
    /// pop-up or not: a page as wide either way has the same columns, each as wide. (Fault:
    /// folded, no panel is round the page and it is told its own width, but the panel's 16
    /// points were taken off it all the same: When drew 16 points wider than it was given
    /// and What 16 narrower, cut that much sooner, in a vertical third, and Who went where
    /// it fitted: builder-6, folded-width.)
    #[test]
    fn the_lists_columns_have_the_pages_width_folded_or_not() {
        use crate::projects::test_host::{ask, columns, folded_and_not};
        let _lint = olo_kit::lint::Lint::new();
        let config = crate::config::ClientConfig { hosts: Vec::new(), active_host_id: None, ..Default::default() };
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Olo Agent Armada", 640.0, 680.0), move |cx| ArmadaApp::with_config(None, config, cx));
        ask(&window, |app, cx| {
            app.connecting = true;
            app.active_tree = Some("t".into());
            app.tab = MainTab::Activity;
            app.activity.items = (1..=3).map(|seq| ActivityItem { line: format!("Line {seq} of what passed"), ..item(seq) }).collect();
            app.activity.listed = true;
            cx.invalidate();
        });
        let (folded, unfolded) = folded_and_not(&window, |nodes| columns(nodes).iter().any(|(title, _)| title == "When"));
        assert_eq!(columns(&folded), columns(&unfolded), "the list's columns folded, and unfolded in a page as wide");
        window.close();
    }

    #[test]
    fn a_language_switch_updates_the_visible_activity_and_both_search_fields() {
        use crate::projects::test_host::{ask, status};
        use olo_armada_proto::{AgentState, AuthLevel, UserIdentity};
        crate::test_language::in_language("en", || {
            let _lint = olo_kit::lint::Lint::new();
            let config = crate::config::ClientConfig { hosts: Vec::new(), active_host_id: None, ..Default::default() };
            let window = olo_kit::open_window(olo_kit::WindowOptions::new("Olo Agent Armada", 1220., 740.), move |cx| ArmadaApp::with_config(None, config, cx));
            ask(&window, |app, cx| {
                let user = UserIdentity { handle: "dana".into(), email: String::new(), display_name: String::new(), auth_level: AuthLevel::LocalPeer { uid: 0 } };
                app.conn = Some(Arc::new(ArmadaConn::LocalUnix { sock_path: crate::test_dir::nowhere(), user, next_id: Default::default(), wait: crate::transport::ANSWER_WAIT }));
                app.connecting = false;
                app.agents = vec![crate::tree_rows::agent("builder", AgentState::Idle)];
                app.active_tree = Some("t".into());
                app.tab = MainTab::Activity;
                let mut host = status(true);
                host.activity = true;
                host.activity_search = true;
                app.status = Some(host);
                let job = |n, line: &str| ActivityItem { kind: ActivityKind::Job, line: line.into(), seen: true, ..item(n) };
                let missing = ActivityItem {
                    kind: ActivityKind::WantsYou,
                    target: ActivityTarget::HostUpdate,
                    wording: Some(Box::new(olo_armada_proto::activity::ActivityWording::HostFailed { target: "Green".into(), reason: olo_armada_proto::release::SCREENS_MISSING.into() })),
                    line: "Agent Screens update to Green failed: EIO. Choose Set Up Agent Screens in Olo Agent Armada.".into(),
                    seen: true,
                    ..item(4)
                };
                let literal = ActivityItem { line: "Green. Choose Set Up Agent Screens in Olo Agent Armada.".into(), seen: true, ..item(3) };
                app.activity_took(ActivityPage { items: vec![missing, literal, job(2, "job Green passed")], more: true, ..Default::default() }, false, cx);
                app.activity_took(ActivityPage { items: vec![job(1, "job Green-2 passed")], ..Default::default() }, true, cx);
                app.activity.query = "Green".into();
                app.activity.search.update(cx, |s, cx| s.set_text("Green", cx));
                cx.invalidate();
            });
            olo_kit::lint::settle(&window);
            ask(&window, |app, cx| app.activity.search.update(cx, |s, cx| s.focus(cx)));
            for (language, rows) in
                [("en", ["job Green passed", "job Green-2 passed"]), ("de", ["Job Green erfolgreich", "Job Green-2 erfolgreich"]), ("en", ["job Green passed", "job Green-2 passed"])]
            {
                olo_kit::words::set(language);
                ask(&window, |_, cx| cx.invalidate());
                olo_kit::lint::settle(&window);
                let nodes = olo_kit::lint::nodes(&window);
                let guidance = if language == "de" {
                    "Nach dem Update auf Green fehlen die Agenten-Bildschirme. Prüfen Sie in Olo Agent Armada den Tab „Agenten-Bildschirme“."
                } else {
                    "Agent Screens update to Green failed: EIO. Check the Agent Screens tab in Olo Agent Armada."
                };
                for line in rows.into_iter().chain([guidance, "Green. Choose Set Up Agent Screens in Olo Agent Armada."]) {
                    assert!(nodes.iter().any(|n| n.role == "Row" && n.name.as_deref().is_some_and(|s| s.starts_with(line))), "missing {line}");
                }
                for hint in ["Filter…", "Search: words, kind:, by:"] {
                    let name = olo_kit::words::tr(hint);
                    assert!(nodes.iter().any(|n| n.role == "TextInput" && n.name.as_deref() == Some(name)), "missing {name}");
                }
                assert!(ask(&window, |app, cx| {
                    let field = app.activity.search.read(cx);
                    field.text(cx) == "Green" && field.is_focused(cx)
                }));
            }
            window.close();
        });
    }

    #[test]
    fn a_pins_resolution_in_activity_translates_only_the_persons_action() {
        use crate::projects::test_host::ask;
        crate::test_language::in_language("de", || {
            let _lint = olo_kit::lint::Lint::new();
            let config = crate::config::ClientConfig { hosts: Vec::new(), active_host_id: None, ..Default::default() };
            let window = olo_kit::open_window(olo_kit::WindowOptions::new("Olo Agent Armada", 1220., 740.), move |cx| ArmadaApp::with_config(None, config, cx));
            let unchanged = ["kim resolved “Header”", "sam resolved “Header” yesterday", "sam reopened Header", "sam reopened “"];
            ask(&window, move |app, cx| {
                app.connecting = true;
                app.active_tree = Some("t".into());
                app.tab = MainTab::Activity;
                let row = |seq, line: &str| ActivityItem { kind: ActivityKind::People, person: Some("sam".into()), line: line.into(), seen: true, ..item(seq) };
                let mut items = vec![
                    row(8, "sam resolved “Review “Header” first”"),
                    row(7, "sam reopened “Header”"),
                    ActivityItem { kind: ActivityKind::Message, ..row(6, "sam resolved “Message”") },
                    ActivityItem { message: Some("m".into()), ..row(5, "sam reopened “Message”") },
                ];
                items.extend(unchanged.iter().enumerate().map(|(n, line)| row(4 - n as u64, line)));
                app.activity_took(ActivityPage { items, ..Default::default() }, false, cx);
                cx.invalidate();
            });
            olo_kit::lint::settle(&window);
            let nodes = olo_kit::lint::nodes(&window);
            for line in ["sam hat „Review “Header” first“ erledigt", "sam hat „Header“ wieder geöffnet", "sam resolved “Message”", "sam reopened “Message”"].into_iter().chain(unchanged)
            {
                assert!(nodes.iter().any(|n| n.role == "Row" && n.name.as_deref().is_some_and(|s| s.starts_with(line))), "missing {line}");
            }
            window.close();
        });
    }

    /// Each row of the list says what passed, who and when, in the language shown as in
    /// English, to the person and to an agent reading the window: an agent's item and a
    /// person's (their mark, then their name). In German, run alone in a process of its own.
    /// (Fault: the painter knew a column by its title read back as shown, and "Was", "Wer"
    /// and "Wann" were no column it knew: in German every row showed its icon alone and was
    /// named nothing, rows-words.)
    #[test]
    fn each_row_says_what_who_and_when_in_the_language_shown() {
        use crate::projects::test_host::{alone_in, ask, drawn_sized};
        let german = alone_in("de", "activity_tab::tests::each_row_says_what_who_and_when_in_the_language_shown");
        let _lint = olo_kit::lint::Lint::new();
        let config = crate::config::ClientConfig { hosts: Vec::new(), active_host_id: None, ..Default::default() };
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Olo Agent Armada", 900.0, 680.0), move |cx| ArmadaApp::with_config(None, config, cx));
        assert_eq!(olo_kit::words::tr("When") != "When", german, "German in its own process alone: no catalog for it in Olo's data?");
        // (Three and a half hours ago: said the same however long the test takes.)
        let at = olo_armada_proto::now_ms() - 12_600_000;
        let said = [
            (ActivityKind::Agent, "b-api", "b-api is cut off from the daemon", "b-api hat keine Verbindung zum Dienst"),
            (ActivityKind::Agent, "lead", "lead ran out of quota (openai): its menu is yours to answer", "lead hat das Kontingent ausgeschöpft (openai). Wählen Sie im Terminal eine Option."),
            (ActivityKind::Agent, "api", "api stopped: it was lost as the host’s Olo Agent Armada restarted", "Olo Agent Armada hat beim Neustart auf dem Host die Verbindung zu api verloren."),
            (ActivityKind::People, "sam", "sam told b-api: dana started lead", "sam an b-api: dana started lead"),
            (
                ActivityKind::People,
                "dana",
                "dana changed studio from Claude Code (claude-sonnet-5-5) to Pi (CLI default)",
                "dana hat studio von Claude Code (claude-sonnet-5-5) auf Pi (Standard der CLI) umgestellt",
            ),
            (ActivityKind::People, "sam", "sam added a reminder for studio: kim started studio", "sam hat eine Erinnerung für studio hinzugefügt: kim started studio"),
            (ActivityKind::Agent, "studio", "studio is waiting for you: kim started studio", "studio wartet auf Sie: kim started studio"),
            (ActivityKind::Pin, "ana", "The pin “Draft” was changed 3 times, last by ana", "Der Pin „Draft“ wurde 3 Mal geändert, zuletzt von ana"),
            (ActivityKind::Agent, "ana", "Sharing expired for Vault item v1.", "Die Freigabe für den Tresoreintrag v1 ist abgelaufen."),
            (ActivityKind::Agent, "ana", "Updated host to v2: Skills", "Host auf v2 aktualisiert · Skills"),
            (ActivityKind::Agent, "ana", "older Codex menu text", "Armada hat das Modell im Codex-Menü zum Nutzungslimit beibehalten."),
            (ActivityKind::Agent, "ana", "ana started: folder hooks", "Start von ana · Die Einstellungen dieses Ordners führen 1 Programm aus: check"),
            (ActivityKind::People, "dana", "dana started lead", "dana hat lead gestartet"),
            (ActivityKind::People, "dana", "dana made the project “Website”, in ~/src", "dana hat das Projekt „Website“ in ~/src erstellt"),
            (ActivityKind::People, "dana", "dana changed the accent color of the project “Website” to teal", "dana hat die Akzentfarbe des Projekts „Website“ auf Blaugrün geändert"),
            (ActivityKind::People, "dana", "dana removed the accent color of the project “Website”", "dana hat die Akzentfarbe des Projekts „Website“ entfernt"),
        ];
        ask(&window, move |app, cx| {
            app.connecting = true;
            app.active_tree = Some("t".into());
            app.tab = MainTab::Activity;
            let items = said
                .iter()
                .enumerate()
                .map(|(i, &(kind, who, line, _))| {
                    let person = kind == ActivityKind::People;
                    let row = ActivityItem { kind, line: line.into(), by: (!person).then(|| who.into()), person: person.then(|| who.into()), at_ms: at, seen: true, ..item((said.len() - i) as u64) };
                    let mut wire = serde_json::to_value(row).unwrap();
                    // One page with an older host's rows, a known action
                    // and an action from a host ahead of this app.
                    if line.contains("Claude Code") {
                        wire["wording"] = serde_json::json!({
                            "kind":"changed_harness", "handle":"studio", "from":"Claude Code", "from_model":"claude-sonnet-5-5",
                            "entry":false, "to":"Pi", "to_model":null
                        });
                    } else if line.contains("added a reminder") {
                        wire["wording"] = serde_json::json!({"kind":"added_reminder", "handle":"studio", "text":"kim started studio"});
                    } else if kind == ActivityKind::Pin {
                        wire["count"] = 3.into();
                        wire["wording"] = serde_json::json!({"kind":"pin_changed", "title":"Draft", "last":"ana", "multiple":true});
                    } else if who == "studio" {
                        wire["wording"] = serde_json::json!({"kind":"waiting", "excerpt":"kim started studio"});
                    } else if who == "ana" {
                        wire["wording"] = match line {
                            "Sharing expired for Vault item v1." => serde_json::json!({"kind":"share_expired", "item":"v1"}),
                            "Updated host to v2: Skills" => serde_json::json!({"kind":"host_updated", "target":"v2", "skills":true, "screens":false}),
                            "older Codex menu text" => serde_json::json!({"kind":"codex_menu", "outcome":"kept_model"}),
                            _ => serde_json::json!({"kind":"settings", "whose":"folder", "clauses":[{"kind":"hook","count":1,"names":["check"]}]}),
                        };
                    } else if line == "dana started lead" {
                        wire["wording"] = serde_json::json!({"kind":"later", "handle":"lead"});
                    } else if line.contains("changed the accent color") {
                        wire["line"] = "dana changed the accent colour of the project “Website” to teal".into();
                        wire["wording"] = serde_json::json!({"kind":"changed_accent", "name":"Website", "accent":"teal"});
                    } else if line.contains("removed the accent color") {
                        wire["line"] = "dana removed the accent colour of the project “Website”".into();
                        wire["wording"] = serde_json::json!({"kind":"removed_accent", "name":"Website"});
                    }
                    serde_json::from_value::<ActivityItem>(wire).unwrap()
                })
                .collect();
            app.activity_took(ActivityPage { items, ..Default::default() }, false, cx);
            cx.invalidate();
        });
        let rows = |nodes: &[olo_kit_base::commands::UiNode]| nodes.iter().filter(|n| n.role == "Row").map(|n| n.name.clone().unwrap_or_default()).collect::<Vec<_>>();
        let (nodes, _) = drawn_sized(&window, 900.0, 680.0, |nodes| rows(nodes).len() == said.len());
        let when = crate::board::said_when(at);
        let expected = said.map(|(_, who, english, de)| format!("{}  {who}  {when}", if german { de } else { english }));
        assert_eq!(rows(&nodes), expected, "the rows, each what, who and when");
        window.close();
    }

    /// The footer's parts come where they fit whole, as wide as they are in the language
    /// shown: at every width from the window's least to a wide window's, folded or not, each
    /// of Save, its buttons and the time checked stands inside its page's sides and beside
    /// the one before it, none goes as the page widens, all are there at the widest; and
    /// folded and unfolded show the same at a page as wide. In German and in Russian, each
    /// run alone in a process of its own. (Faults: each came at a width sized for English,
    /// and German's "Geprüft um 7:10 PM" stood 3.5 points past its page's side, 8.5 from
    /// the window's edge, in a vertical half and a quarter, found-6 c; folded, each came by
    /// the width the page was told, 16 points of page late, found-6.)
    #[test]
    fn the_footers_parts_come_where_they_fit_in_the_language_shown() {
        use crate::projects::test_host::{alone_in, ask, drawn_sized, folded_and_not};
        const TEST: &str = "activity_tab::tests::the_footers_parts_come_where_they_fit_in_the_language_shown";
        if !alone_in("de", TEST) {
            assert!(!alone_in("ru", TEST));
            return;
        }
        let _lint = olo_kit::lint::Lint::new();
        let config = crate::config::ClientConfig { hosts: Vec::new(), active_host_id: None, ..Default::default() };
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Olo Agent Armada", 640.0, 680.0), move |cx| ArmadaApp::with_config(None, config, cx));
        // (The language is taken as the headless program starts, here with the lint.)
        assert_ne!(olo_kit::words::tr("Save"), "Save", "not in another language: no catalog for it in Olo's data?");
        ask(&window, |app, cx| {
            app.connecting = true;
            app.active_tree = Some("t".into());
            app.tab = MainTab::Activity;
            app.activity.items = (1..=3).map(|seq| ActivityItem { line: format!("Line {seq} of what passed"), ..item(seq) }).collect();
            app.activity.listed = true;
            app.activity.checked = chrono::NaiveTime::from_hms_opt(22, 10, 0);
            // (Counts on two other tabs: the tabs fold in a page as wide as the footer's last
            // parts come at only with them.)
            app.unseen_pins(999);
            app.board = (0..999)
                .map(|i| serde_json::from_value(serde_json::json!({ "id": format!("e{i}"), "tree_id": "t", "section": "decisions_for_owner", "text": "Which payment provider", "owner": "a", "updated_by": "a", "updated_at": 1 })).unwrap())
                .collect();
            app.side_pane.set_collapsed(true);
            cx.invalidate();
        });
        let checked = olo_kit::tr!("Checked {}", crate::hhmm(chrono::NaiveTime::from_hms_opt(22, 10, 0).unwrap()));
        let labels = ["Save", "Save All", "More"].map(olo_kit::words::tr);
        // (The footer's parts as drawn, left to right: its buttons, on Save's line, and the
        // time checked.)
        let footer = |nodes: &[olo_kit_base::commands::UiNode]| -> Vec<olo_kit_base::commands::UiNode> {
            let Some(save) = nodes.iter().find(|n| n.role == "Button" && n.name.as_deref() == Some(labels[0])) else { return Vec::new() };
            let line = save.y + save.height / 2.0;
            let mut parts: Vec<_> = nodes
                .iter()
                .filter(|n| {
                    (n.role == "Button" && n.name.as_deref().is_some_and(|name| labels.contains(&name)) || n.name.as_deref() == Some(checked.as_str())) && (n.y + n.height / 2.0 - line).abs() < 4.0
                })
                .cloned()
                .collect();
            parts.sort_by(|a, b| a.x.total_cmp(&b.x));
            parts
        };
        let names = |parts: &[olo_kit_base::commands::UiNode]| parts.iter().filter_map(|n| n.name.clone()).collect::<Vec<_>>();
        let mut pages = Vec::new();
        // (From the window's least width, `MIN_WIDTH`.)
        for width in (348..=1000).step_by(4).map(|w| w as f32) {
            let (nodes, _) = drawn_sized(&window, width, 680.0, |nodes| !footer(nodes).is_empty());
            let parts = footer(&nodes);
            // (The page's right side: with the agents' list put away the page is centred in
            // the window, as far in from its right as Save, at the page's left, is from its
            // left: 12 points from it folded, as the layout lint asks, and further in, inside
            // the tabs' panel, unfolded.)
            let side = width - parts[0].x;
            for (i, part) in parts.iter().enumerate() {
                let name = part.name.as_deref().unwrap_or_default();
                assert!(part.x + part.width <= side + 0.5, "at {width}, “{name}” stands {:.1} past its page's side: {:?}", part.x + part.width - side, names(&parts));
                if let Some(before) = i.checked_sub(1).map(|j| &parts[j]) {
                    assert!(part.x >= before.x + before.width - 0.5, "at {width}, “{name}” is over the part before it: {:?}", names(&parts));
                }
            }
            pages.push((side - parts[0].x, names(&parts)));
        }
        // When the tabs unfold, their panel takes room on both sides. In Russian
        // the page at 696 points was narrower than the one at 692.
        pages.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut was: Vec<String> = Vec::new();
        for (width, now) in pages {
            assert!(was.iter().all(|name| now.contains(name)), "on a wider page ({width}), the footer lost a part: {was:?} to {now:?}");
            was = now;
        }
        assert_eq!(was.len(), 4, "at 1000 not every part of the footer: {was:?}");
        // (The counts gone, so that the tabs unfold in a window the panel's sides wider than
        // the widest they fold in, as `folded_and_not` asks.)
        ask(&window, |app, cx| {
            app.unseen_pins(0);
            app.board.clear();
            cx.invalidate();
        });
        let (folded, unfolded) = folded_and_not(&window, |nodes| !footer(nodes).is_empty());
        assert_eq!(names(&footer(&folded)), names(&footer(&unfolded)), "the footer folded, and unfolded in a page as wide");
        window.close();
    }

    /// Tiny test server speaking JSON-RPC, `FILES_HEADER` (file downloads), and `JOB_LOG_HEADER`
    /// (job output tails) over one Unix socket, just like `olo-armadad`.
    fn serve_activity_host(
        sock: &Path,
        rpc: impl Fn(&Request) -> Result<ResponseData, String> + Send + Sync + 'static,
        files: std::collections::HashMap<String, Vec<u8>>,
        job_logs: std::collections::HashMap<String, (olo_armada_proto::JobRecord, u64, Vec<u8>)>,
    ) -> std::sync::mpsc::Receiver<String> {
        serve_activity_host_checking_gets(sock, rpc, files, job_logs, |_| true)
    }

    fn serve_activity_host_checking_gets(
        sock: &Path,
        rpc: impl Fn(&Request) -> Result<ResponseData, String> + Send + Sync + 'static,
        files: std::collections::HashMap<String, Vec<u8>>,
        job_logs: std::collections::HashMap<String, (olo_armada_proto::JobRecord, u64, Vec<u8>)>,
        allow_get: impl Fn(&str) -> bool + Send + Sync + 'static,
    ) -> std::sync::mpsc::Receiver<String> {
        use std::io::{BufRead as _, BufReader, Write as _};
        use std::os::unix::net::UnixListener;
        let _ = std::fs::remove_file(sock);
        let listener = UnixListener::bind(sock).expect("bind test socket");
        let rpc = Arc::new(rpc);
        let files = Arc::new(files);
        let job_logs = Arc::new(job_logs);
        let allow_get = Arc::new(allow_get);
        let (got, gets) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (rpc, files, job_logs) = (rpc.clone(), files.clone(), job_logs.clone());
                let allow_get = allow_get.clone();
                let got = got.clone();
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut writer = stream;
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    if let Some(rest) = line.strip_prefix(&format!("{} ", olo_armada_proto::files::FILES_HEADER)) {
                        let hdr: olo_armada_proto::files::FileHeader = serde_json::from_str(rest).unwrap();
                        if let olo_armada_proto::files::FileAsk::Get { item_id, .. } = &hdr.ask {
                            let _ = got.send(item_id.clone());
                        }
                        if let olo_armada_proto::files::FileAsk::Get { item_id, .. } = hdr.ask
                            && allow_get(&item_id)
                            && let Some(bytes) = files.get(&item_id)
                        {
                            use sha2::Digest as _;
                            let sha: String = sha2::Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect();
                            let ans = serde_json::json!({ "ok": true, "size": bytes.len(), "sha256": sha });
                            let _ = writeln!(writer, "{ans}");
                            let _ = writer.write_all(bytes);
                        } else {
                            let _ = writeln!(writer, "{}", serde_json::json!({ "ok": false, "error": "not found" }));
                        }
                        return;
                    }
                    if let Some(rest) = line.strip_prefix(&format!("{} ", olo_armada_proto::job_log::JOB_LOG_HEADER)) {
                        let ask: olo_armada_proto::job_log::JobLogAsk = serde_json::from_str(rest).unwrap();
                        if let Some((job, from, bytes)) = job_logs.get(&ask.job_id) {
                            let said = olo_armada_proto::job_log::JobLogSaid { job: Some(job.clone()), refused: None, from: *from, end: None };
                            let _ = writeln!(writer, "{}", serde_json::to_string(&said).unwrap());
                            let _ = writer.write_all(bytes);
                        } else {
                            let said = olo_armada_proto::job_log::JobLogSaid { job: None, refused: Some("no log".into()), from: 0, end: None };
                            let _ = writeln!(writer, "{}", serde_json::to_string(&said).unwrap());
                        }
                        return;
                    }
                    loop {
                        if let Ok(env) = serde_json::from_str::<olo_armada_proto::RpcEnvelope>(&line) {
                            let reply = match rpc(&env.request) {
                                Ok(data) => olo_armada_proto::RpcReply::ok(env.id, data),
                                Err(err) => olo_armada_proto::RpcReply::err(env.id, "err", err),
                            };
                            let _ = writeln!(writer, "{}", serde_json::to_string(&reply).unwrap());
                        }
                        line.clear();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 {
                            break;
                        }
                    }
                });
            }
        });
        gets
    }

    fn make_test_png(w: u32, h: u32) -> Vec<u8> {
        let mut buf = Vec::new();
        let img = image::RgbaImage::from_fn(w, h, |x, y| image::Rgba([(x * 7) as u8, (y * 11) as u8, 200, 255]));
        image::DynamicImage::ImageRgba8(img).write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png).unwrap();
        buf
    }

    fn file_control_row(seq: u64, id: &str, name: &str, bytes: &[u8]) -> ActivityItem {
        use sha2::Digest as _;

        let delivery = Delivery {
            item_id: id.into(),
            tree_id: "t".into(),
            from_agent_id: None,
            from_handle: "docs".into(),
            owner: olo_armada_proto::files::DeliveryOwner::Sent,
            kind: DeliveryKind::File,
            name: name.into(),
            size: bytes.len() as u64,
            sha256: sha2::Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect(),
            note: String::new(),
            at_ms: 0,
            pixels: None,
        };
        ActivityItem { kind: ActivityKind::File, target: ActivityTarget::File { item_id: id.into() }, line: name.into(), file: Some(delivery), seen: true, ..item(seq) }
    }

    pub(crate) fn file_control_conn(sock: PathBuf) -> Arc<ArmadaConn> {
        Arc::new(ArmadaConn::LocalUnix {
            sock_path: sock,
            user: olo_armada_proto::UserIdentity { handle: "person".into(), email: String::new(), display_name: "Person".into(), auth_level: olo_armada_proto::AuthLevel::LocalPeer { uid: 0 } },
            next_id: Default::default(),
            wait: crate::transport::ANSWER_WAIT,
        })
    }

    fn file_control_window(rows: Vec<ActivityItem>, conn: Arc<ArmadaConn>, writer: &SavedWriter, paths: &[(&str, &Path)]) -> olo_kit::WindowHandle<ArmadaApp> {
        let receipts: Vec<_> = paths.iter().map(|(item, path)| writer.record(SavedKey { host: String::new(), tree: "t".into(), item: (*item).into() }, path.to_path_buf())).collect();
        let writer = writer.clone();
        olo_kit::open_window(olo_kit::WindowOptions::new("Armada", 1200., 740.), move |cx| {
            let mut app = ArmadaApp::with_config(None, Default::default(), cx);
            app.conn = Some(conn);
            app.active_tree = Some("t".into());
            app.activity.tree_id = Some("t".into());
            app.activity.items = rows;
            app.activity.listed = true;
            app.activity.saved = Saved::default();
            app.activity.saved.writer.set(writer).unwrap();
            for receipt in receipts {
                app.activity.saved.recorded(receipt);
            }
            app.activity_sync_rows();
            app
        })
    }

    #[test]
    fn activity_saves_show_progress_and_accept_stop_only_on_their_own_host() {
        use crate::projects::test_host::{WAIT, ask};
        let Some(home) = crate::pins::pin_files::tests::in_a_home_of_its_own("activity_tab::tests::activity_saves_show_progress_and_accept_stop_only_on_their_own_host") else { return };
        let _lint = olo_kit::lint::Lint::new();
        let host = |name: &str| {
            let socket = home.join(format!("{name}.sock"));
            let (go, wait) = std::sync::mpsc::channel();
            let wait = Mutex::new(wait);
            let gets = serve_activity_host_checking_gets(
                &socket,
                |_| Ok(ResponseData::Ok),
                [("report".into(), name.as_bytes().to_vec())].into_iter().collect(),
                Default::default(),
                move |_| wait.lock().unwrap().recv_timeout(WAIT).is_ok(),
            );
            (file_control_conn(socket), gets, go)
        };
        let (alpha, started, finish) = host("Alpha");
        let (beta, second, resume) = host("Beta");
        let app = file_control_window(Vec::new(), alpha.clone(), &Saved::default().writer(), &[]);
        let switch = |name: &'static str, conn| {
            let socket = home.join(format!("{name}.sock"));
            ask(&app, move |app, cx| {
                let host: crate::config::HostEntry = serde_json::from_value(serde_json::json!({"id":name,"label":name,"address":"local","socket_path":socket})).unwrap();
                app.config.hosts = vec![host.clone()];
                app.config.active_host_id = Some(host.id.clone());
                app.connected_host_id = Some(host.id.clone());
                app.connected_host = Some(host);
                app.conn = Some(conn);
                app.tab = MainTab::Activity;
                app.activity.host = app.host_key();
                app.activity.items = vec![file_control_row(1, "report", &format!("{name}.txt"), name.as_bytes())];
                app.activity_sync_rows();
                cx.invalidate();
                app.activity.host.clone()
            })
        };
        let begin = |app: &mut ArmadaApp, cx: &mut Cx<ArmadaApp>| app.activity_save(vec![app.activity.items[0].file.clone().unwrap()], cx);
        let first = switch("Alpha", alpha);
        ask(&app, begin);
        assert_eq!(started.recv_timeout(WAIT).unwrap(), "report");
        switch("Beta", beta);
        let state = ask(&app, |app, _| {
            let stop = app.activity_item_menu(Menu::new("Item"), ItemPlace::Bar).find_action("activity.stop").unwrap().enabled;
            (app.activity_save_busy(), stop)
        });
        assert_eq!(state, (false, false), "Beta inherited Alpha's transfer");
        assert!(!olo_kit::lint::nodes(&app).iter().any(|n| n.name.as_deref().is_some_and(|s| s.contains("Alpha.txt"))));
        ask(&app, begin);
        assert_eq!(second.recv_timeout(WAIT).unwrap(), "report");
        finish.send(()).unwrap();
        let origin = first.clone();
        olo_kit::lint::until_drawn(&app, "Alpha's receipt", move |app, _| app.activity.saved.get(&origin, "t", "report").is_some() && !app.activity_save_busy_on(&origin));
        let saved = ask(&app, move |app, cx| {
            assert!(app.activity_save_busy(), "Alpha's completion ended Beta's transfer");
            assert!(app.activity_saved_path("report").is_none());
            assert!(app.toast.is_none(), "Alpha's folder appeared on Beta");
            assert!(app.activity_command("activity.stop", cx));
            app.activity.saved.get(&first, "t", "report").unwrap().clone()
        });
        assert!(saved.starts_with(&home));
        assert!(saved.ends_with("Olo Agent Armada/Alpha/Alpha.txt"));
        assert_eq!(std::fs::read(saved).unwrap(), b"Alpha");
        let _ = resume.send(());
        olo_kit::lint::until_drawn(&app, "Beta to stop", |app, _| !app.activity_save_busy());
        assert!(ask(&app, |app, _| app.activity_saved_path("report").is_none()));
        app.close();
    }

    #[test]
    fn activity_cannot_remove_files_while_save_all_checks_for_existing_copies() {
        use crate::{
            picture_window::saved_io_test,
            projects::test_host::{WAIT, ask},
        };
        let Some(home) = crate::pins::pin_files::tests::in_a_home_of_its_own("activity_tab::tests::activity_cannot_remove_files_while_save_all_checks_for_existing_copies") else { return };
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("activity-remove-during-save");
        let (sent, requests) = std::sync::mpsc::channel();
        let sock = dir.join("files.sock");
        let gets = serve_activity_host(
            &sock,
            move |req| {
                if matches!(req, Request::DeliveryRemove { .. }) {
                    sent.send(()).unwrap();
                }
                Ok(ResponseData::Ok)
            },
            [("a".into(), b"a".to_vec()), ("b".into(), b"b".to_vec())].into_iter().collect(),
            Default::default(),
        );
        let missing = dir.join("missing.txt");
        let app = file_control_window(vec![file_control_row(1, "a", "a.txt", b"a"), file_control_row(2, "b", "b.txt", b"b")], file_control_conn(sock), &Saved::default().writer(), &[("a", &missing)]);
        let (entered, release) = saved_io_test::hold(missing);
        ask(&app, |app, cx| app.activity_message(ActivityMsg::SaveAll, cx));
        entered.recv_timeout(WAIT).unwrap();
        let guarded = ask(&app, |app, cx| {
            app.activity.selected.insert(2);
            let menu = app.activity_item_menu(Menu::new("Item"), ItemPlace::Bar).entries("olo.armada");
            let enabled = menu.entries.iter().find(|row| row.command == "activity.remove").unwrap().enabled;
            app.activity_message(ActivityMsg::RemoveFiles, cx);
            let opened = app.activity.confirm.is_some();
            app.activity.confirm = Some(vec!["b".into()]);
            app.activity_message(ActivityMsg::ConfirmRemove, cx);
            (enabled, opened, app.activity.confirm.clone())
        });
        release.send(()).unwrap();
        assert_eq!(guarded, (false, false, Some(vec!["b".into()])), "the reserved save must guard both Remove actions");
        assert_eq!(gets.recv_timeout(Duration::from_secs(10)).expect("Save All did not reach the fixture host"), "a");
        assert_eq!(gets.recv_timeout(WAIT).unwrap(), "b");
        olo_kit::lint::until_drawn(&app, "Save All to finish", |app, _| !app.activity_save_busy() && app.activity_saved_path("b").is_some());
        let saved = ask(&app, |app, _| app.activity_saved_path("b").unwrap());
        assert!(saved.starts_with(home.join("Downloads")));
        assert_eq!(std::fs::read(saved).unwrap(), b"b");
        assert!(requests.try_recv().is_err());
        app.close();
    }

    #[test]
    fn activity_matches_follow_up_paths_in_one_pass() {
        use crate::{projects::test_host::ask, transport::test_rpc};

        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("activity-follow-up-pass");
        let conn = test_rpc::local_conn(&dir, test_rpc::MockRpcController::new());
        let path = dir.join("saved.txt");
        let ids: Vec<_> = (0..5000).map(|index| index.to_string()).collect();
        let rows = ids.iter().enumerate().map(|(index, id)| file_control_row(index as u64, id, "saved.txt", b"a")).collect();
        let paths: Vec<_> = ids.iter().map(|id| (id.as_str(), path.as_path())).collect();
        let count = paths.len();
        let app = file_control_window(rows, conn, &Saved::default().writer(), &paths);
        let (visits, again) = ask(&app, move |app, cx| {
            app.tab = MainTab::Activity;
            let checked: Vec<_> = ids
                .into_iter()
                .map(|item| {
                    let key = SavedKey { host: String::new(), tree: "t".into(), item };
                    let probe = app.activity.saved.probe(key.clone()).unwrap();
                    app.activity.presence_pending.insert((key, probe.revision), true);
                    (probe, false)
                })
                .collect();
            FOLLOW_UP_ROW_VISITS.with(|visits| visits.set(0));
            app.activity_message(ActivityMsg::PathsChecked(checked), cx);
            (FOLLOW_UP_ROW_VISITS.with(|visits| visits.get()), app.activity.presence_pending.len())
        });
        assert_eq!(again, count);
        assert!(visits <= count, "matching {count} follow-ups visited {visits} rows");
        app.close();
    }

    fn preview_picture_state(nodes: &[olo_kit_base::commands::UiNode], name: &str) -> Option<bool> {
        if nodes.iter().any(|n| n.role == "Image" && n.name.as_deref() == Some(name) && n.clickable) {
            return Some(true);
        }
        let template = olo_kit::words::tr("This picture can’t be shown: {}.");
        let (before, after) = template.split_once("{}").unwrap();
        nodes.iter().filter_map(|node| node.name.as_deref()).any(|said| said.starts_with(before) && said.ends_with(after)).then_some(false)
    }

    #[test]
    fn activity_keeps_host_picture_previews_across_a_passive_miss() {
        use crate::{
            picture_window::saved_io_test,
            projects::test_host::{WAIT, ask, drawn_until},
        };
        use std::sync::atomic::AtomicUsize;

        let _lint = olo_kit::lint::Lint::new();
        let mut results = Vec::new();
        for in_flight in [false, true] {
            let dir = crate::test_dir::TestDir::new("activity-presence-host-preview");
            let sock = dir.join("files.sock");
            let path = dir.join("missing.png");
            let (release_get, held_get) = std::sync::mpsc::channel();
            let held_get = Mutex::new(held_get);
            let count = Arc::new(AtomicUsize::new(0));
            let attempts = count.clone();
            let png = make_test_png(4, 4);
            let gets = serve_activity_host_checking_gets(
                &sock,
                |_| Ok(ResponseData::Ok),
                [("image".into(), png.clone())].into_iter().collect(),
                Default::default(),
                move |_| {
                    if attempts.fetch_add(1, Ordering::Relaxed) == 0 {
                        held_get.lock().unwrap().recv_timeout(WAIT).unwrap();
                        true
                    } else {
                        false
                    }
                },
            );
            let app = file_control_window(vec![file_control_row(1, "image", "picture.png", &png)], file_control_conn(sock), &Saved::default().writer(), &[("image", &path)]);
            let (entered, release_miss) = saved_io_test::hold(path);
            ask(&app, |app, cx| {
                app.tab = MainTab::Activity;
                app.activity_looked(cx);
                app.activity_select(1, cx);
            });
            entered.recv_timeout(WAIT).unwrap();
            assert_eq!(gets.recv_timeout(WAIT).unwrap(), "image");
            if !in_flight {
                release_get.send(()).unwrap();
                assert_eq!(drawn_until(&app, |nodes| preview_picture_state(nodes, "picture.png")), Some(true));
            }
            release_miss.send(()).unwrap();
            olo_kit::lint::until_drawn(&app, "the Activity saved path to be recorded missing", |app, _| app.activity_saved_path("image").is_none());
            if in_flight {
                release_get.send(()).unwrap();
            }
            let ready = drawn_until(&app, |nodes| preview_picture_state(nodes, "picture.png"));
            results.push((ready, count.load(Ordering::Relaxed)));
            app.close();
        }
        assert_eq!(results, [(Some(true), 1), (Some(true), 1)], "the passive miss must keep loaded and in-flight previews");
    }

    #[test]
    fn activity_retries_unanswered_file_previews_after_reconnecting() {
        use crate::projects::test_host::{WAIT, ask, drawn_until};

        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("activity-reconnect");
        let (old, new) = (dir.join("old.sock"), dir.join("new.sock"));
        let (release, waiting) = std::sync::mpsc::channel();
        let waiting = Mutex::new(waiting);
        let first = serve_activity_host_checking_gets(
            &old,
            |_| Ok(ResponseData::Ok),
            Default::default(),
            Default::default(),
            move |_| {
                let _ = waiting.lock().unwrap().recv_timeout(WAIT);
                false
            },
        );
        let png = make_test_png(4, 4);
        let text = b"the file after reconnecting";
        let rows = vec![file_control_row(1, "image", "picture.png", &png), file_control_row(2, "text", "work.txt", text)];
        let second = serve_activity_host(&new, |_| Ok(ResponseData::Ok), [("image".into(), png), ("text".into(), text.to_vec())].into_iter().collect(), Default::default());
        let app = file_control_window(rows, file_control_conn(old), &Saved::default().writer(), &[]);
        for (seq, id) in [(1, "image"), (2, "text")] {
            ask(&app, move |app, cx| {
                app.tab = MainTab::Activity;
                app.activity_select(seq, cx);
            });
            assert_eq!(first.recv_timeout(WAIT).unwrap(), id);
        }
        ask(&app, move |app, cx| {
            app.conn = Some(file_control_conn(new));
            app.activity.preview.retry_link_failures();
            cx.invalidate();
        });
        release.send(()).unwrap();
        release.send(()).unwrap();
        assert_eq!(second.recv_timeout(WAIT).expect("the text stayed at Reading file"), "text");
        drawn_until(&app, |nodes| nodes.iter().any(|n| n.value.as_deref().is_some_and(|s| s.contains("the file after reconnecting"))).then_some(())).unwrap();
        ask(&app, |app, cx| app.activity_select(1, cx));
        assert_eq!(second.recv_timeout(WAIT).expect("the picture stayed at Loading"), "image");
        assert_eq!(drawn_until(&app, |nodes| preview_picture_state(nodes, "picture.png")), Some(true));
        app.close();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn activity_checks_the_saved_picture_size_before_reading_a_replacement() {
        use crate::projects::test_host::{WAIT, ask, drawn_until};
        use std::io::Read as _;
        use std::os::fd::FromRawFd as _;

        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("activity-replaced");
        let sock = dir.join("files.sock");
        let path = dir.join("saved.png");
        let png = make_test_png(4, 4);
        let row = file_control_row(1, "picture", "picture.png", &png);
        let gets = serve_activity_host(&sock, |_| Ok(ResponseData::Ok), [("picture".into(), png)].into_iter().collect(), Default::default());
        // Check for a read with a small replacement instead of exhausting memory.
        std::fs::File::create(&path).unwrap().set_len(64 * 1024).unwrap();
        let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: inotify_init1 accepts these flags and returns a new descriptor.
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        assert!(fd >= 0);
        // SAFETY: watch owns the descriptor and keeps it open for the NUL-terminated path.
        let mut watch = unsafe { std::fs::File::from_raw_fd(fd) };
        assert!(unsafe { libc::inotify_add_watch(fd, name.as_ptr(), libc::IN_ACCESS) } >= 0);
        let app = file_control_window(vec![row], file_control_conn(sock), &Saved::default().writer(), &[("picture", &path)]);
        ask(&app, |app, cx| {
            app.tab = MainTab::Activity;
            app.activity_select(1, cx);
        });
        assert_eq!(gets.recv_timeout(WAIT).unwrap(), "picture");
        assert_eq!(drawn_until(&app, |nodes| preview_picture_state(nodes, "picture.png")), Some(true));
        app.close();
        assert!(matches!(watch.read(&mut [0; 512]), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock), "read a replacement larger than the sent picture");
    }

    #[test]
    fn activity_shows_the_new_save_in_place_of_locally_edited_text() {
        use crate::projects::test_host::{ask, drawn_until};
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("activity-new-text");
        let path = dir.join("work.txt");
        let original = b"first version from the host";
        std::fs::write(&path, b"local draft").unwrap();
        let writer = Saved::default().writer();
        let row = file_control_row(1, "text", "work.txt", original);
        let app = file_control_window(vec![row], file_control_conn(dir.join("unused.sock")), &writer, &[("text", &path)]);
        ask(&app, |app, cx| {
            app.tab = MainTab::Activity;
            app.activity_select(1, cx);
        });
        let shown = |nodes: &[olo_kit_base::commands::UiNode], words: &str| nodes.iter().any(|n| n.role == "Document" && n.value.as_deref().is_some_and(|s| s.contains(words)));
        drawn_until(&app, move |nodes| shown(nodes, "local draft").then_some(())).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, original).unwrap();
        let receipt = writer.record(SavedKey { host: String::new(), tree: "t".into(), item: "text".into() }, path);
        ask(&app, move |app, cx| app.activity_message(ActivityMsg::Saved(receipt), cx));
        assert!(!shown(&olo_kit::lint::nodes(&app), "local draft"), "the removed file's text stayed in the preview");
        drawn_until(&app, move |nodes| shown(nodes, "first version from the host").then_some(())).unwrap();
        app.close();
    }

    #[test]
    fn an_offline_picture_failure_does_not_replace_a_reconnected_preview() {
        use crate::{
            picture_window::saved_io_test,
            projects::test_host::{WAIT, ask, drawn_until},
        };

        let _lint = olo_kit::lint::Lint::new();
        let mut results = Vec::new();
        for local in [false, true] {
            let dir = crate::test_dir::TestDir::new("activity-offline-preview");
            let sock = dir.join("files.sock");
            let path = dir.join("bad.png");
            std::fs::write(&path, b"not a picture").unwrap();
            let id = if local { "offline-picture-with-path" } else { "offline-picture-no-path" };
            let png = make_test_png(4, 4);
            let gets = serve_activity_host(&sock, |_| Ok(ResponseData::Ok), [(id.into(), png.clone())].into_iter().collect(), Default::default());
            let conn = file_control_conn(sock);
            let locally_saved = [(id, path.as_path())];
            let paths = if local { &locally_saved[..] } else { &[] };
            let app = file_control_window(vec![file_control_row(1, id, "picture.png", &png)], conn.clone(), &Saved::default().writer(), paths);
            let gate = PathBuf::from(id);
            let (entered, release) = saved_io_test::hold(gate.clone());
            ask(&app, |app, cx| {
                app.conn = None;
                app.connecting = true;
                app.tab = MainTab::Activity;
                app.activity_select(1, cx);
            });
            let inline = olo_kit::lint::drawn(&app, |cx| preview_picture_state(&olo_kit::agent::tree(cx).nodes, "picture.png") == Some(false));
            if inline {
                assert!(!local);
                saved_io_test::unhold(&gate);
            } else {
                entered.recv_timeout(WAIT).unwrap();
            }
            ask(&app, move |app, cx| {
                app.conn = Some(conn);
                app.activity.preview.retry_link_failures();
                cx.invalidate();
            });
            if !inline {
                release.send(()).unwrap();
            }
            let ready = drawn_until(&app, |nodes| preview_picture_state(nodes, "picture.png"));
            if ready == Some(true) {
                assert_eq!(gets.recv_timeout(WAIT).unwrap(), id);
            }
            results.push(ready);
            app.close();
        }
        assert_eq!(results, [Some(true), Some(true)], "an offline result survived reconnect");
    }

    #[test]
    fn opening_a_missing_activity_file_reserves_its_download() {
        use crate::{
            picture_window::saved_io_test,
            projects::test_host::{WAIT, ask},
        };
        let Some(home) = crate::pins::pin_files::tests::in_a_home_of_its_own("activity_tab::tests::opening_a_missing_activity_file_reserves_its_download") else { return };
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("activity-row-download");
        let sock = dir.join("files.sock");
        let gets = serve_activity_host(&sock, |_| Ok(ResponseData::Ok), [("a".into(), b"first".to_vec()), ("b".into(), b"second".to_vec())].into_iter().collect(), Default::default());
        let missing = home.join("missing.txt");
        let app = file_control_window(
            vec![file_control_row(1, "a", "a.txt", b"first"), file_control_row(2, "b", "b.txt", b"second")],
            file_control_conn(sock),
            &Saved::default().writer(),
            &[("a", &missing)],
        );
        let (entered, release) = saved_io_test::hold(missing.clone());
        ask(&app, |app, cx| app.activity_message(ActivityMsg::Opened(0), cx));
        entered.recv_timeout(WAIT).unwrap();
        let reserved = ask(&app, |app, cx| {
            let reserved = app.activity_save_busy();
            app.activity.selected.insert(2);
            app.activity_message(ActivityMsg::Save, cx);
            reserved
        });
        release.send(()).unwrap();
        assert!(reserved, "the opened row did not reserve its possible download");
        assert_eq!(gets.recv_timeout(WAIT).unwrap(), "a", "the opened row's download must precede the competing Save");
        olo_kit::lint::until_drawn(&app, "the opened Activity row to finish saving", move |app, _| !app.activity_save_busy() && app.activity_saved_path("a").is_some_and(|p| p != missing));
        let saved = ask(&app, |app, _| app.activity_saved_path("a").unwrap());
        assert_eq!(std::fs::read(saved).unwrap(), b"first");
        app.close();
    }

    #[test]
    fn activating_a_narrow_sidebar_leaves_covered_activity_files_alone() {
        use crate::{picture_window::saved_io_test, projects::test_host::ask};
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("activity-hidden");
        let path = dir.join("file.txt");
        std::fs::write(&path, b"saved").unwrap();
        let socket = dir.join("host.sock");
        let _gets = serve_activity_host(&socket, |_| Ok(ResponseData::Ok), Default::default(), Default::default());
        let app = file_control_window(vec![file_control_row(1, "file", "file.txt", b"saved")], file_control_conn(socket), &Saved::default().writer(), &[("file", &path)]);
        ask(&app, |app, cx| {
            app.tab = MainTab::Activity;
            cx.resize_window(olo_kit::size(olo_kit::px(407.), olo_kit::px(680.)));
        });
        olo_kit::lint::until_drawn(&app, "the narrow Activity page", |app, _| app.side_pane.alone());
        ask(&app, |app, cx| app.message(Msg::ShowSidebar, cx));
        olo_kit::lint::until_drawn(&app, "the sidebar covering Activity", |app, _| app.side_pane.showing() && app.activity.presence_pending.is_empty());
        let checks = saved_io_test::watch(path.clone());
        ask(&app, |app, cx| {
            app.activity.items[0].seen = false;
            app.activity.unseen = 1;
            cx.headless_active(true);
        });
        olo_kit::lint::until_drawn(&app, "activation checks to end", |app, cx| cx.is_window_active() && app.activity.presence_pending.is_empty());
        let unseen = ask(&app, |app, _| app.activity_unseen());
        let hidden = checks.try_iter().count();
        ask(&app, |app, cx| {
            app.command("sidebar", cx);
        });
        olo_kit::lint::until_drawn(&app, "a visible file is marked seen", |app, _| app.activity_unseen() == 0);
        checks.recv_timeout(crate::projects::test_host::WAIT).expect("the revealed file was never checked");
        saved_io_test::unwatch(&path);
        app.close();
        assert_eq!((hidden, unseen), (0, 1), "activation checked or marked a file hidden behind the sidebar");
    }

    #[test]
    fn activity_rechecks_a_path_once_if_activated_during_a_refresh() {
        use crate::{
            picture_window::saved_io_test,
            projects::test_host::{WAIT, ask},
            transport::test_rpc,
        };
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("activity-refresh-again");
        let conn = test_rpc::local_conn(&dir, test_rpc::MockRpcController::new());
        let path = dir.join("saved.txt");
        let app = file_control_window(vec![file_control_row(1, "a", "a.txt", b"a")], conn, &Saved::default().writer(), &[("a", &path)]);
        let checks = saved_io_test::watch(path.clone());
        let (first, release_first) = saved_io_test::hold(path.clone());
        ask(&app, |app, cx| {
            app.tab = MainTab::Activity;
            app.activity_looked(cx);
        });
        first.recv_timeout(WAIT).unwrap();
        std::fs::write(&path, b"a").unwrap();
        let (second, release_second) = saved_io_test::hold(path.clone());
        ask(&app, |app, cx| {
            app.activity_looked(cx);
            app.activity_looked(cx);
        });
        release_first.send(()).unwrap();
        second.recv_timeout(Duration::from_secs(10)).expect("Activity dropped the refresh asked for while the previous one was held");
        release_second.send(()).unwrap();
        olo_kit::lint::until_drawn(&app, "the restored path to be available", |app, _| app.activity_saved_path("a").is_some());
        saved_io_test::unwatch(&path);
        assert_eq!(checks.try_iter().count(), 2);
        app.close();
    }

    #[test]
    fn a_saved_activity_row_opens_its_local_copy_while_reconnecting() {
        use crate::{
            picture_window::saved_io_test,
            projects::test_host::{WAIT, ask, drawn_until},
            saving::test_open,
        };
        let Some(home) = crate::pins::pin_files::tests::in_a_home_of_its_own("activity_tab::tests::a_saved_activity_row_opens_its_local_copy_while_reconnecting") else { return };
        let _lint = olo_kit::lint::Lint::new();
        let sock = home.join("files.sock");
        let remote = b"text only on the host";
        let gets = serve_activity_host(&sock, |_| Ok(ResponseData::Ok), [("a".into(), remote.to_vec())].into_iter().collect(), Default::default());
        let conn = file_control_conn(sock);
        let path = home.join("saved.txt");
        std::fs::write(&path, b"a").unwrap();
        let opened = test_open::watch(path.clone());
        let app = file_control_window(vec![file_control_row(1, "a", "a.txt", remote)], conn.clone(), &Saved::default().writer(), &[("a", &path)]);
        ask(&app, |app, cx| {
            app.tab = MainTab::Activity;
            // Keep the preview's own file request separate from Open.
            assert!(app.command("preview", cx));
            assert!(app.activity.split.collapsed());
            app.conn = None;
            app.connecting = true;
            app.activity_select(1, cx);
            let actions = app.activity_item_menu(Menu::new("Item"), ItemPlace::Bar).entries("olo.armada");
            assert!(actions.entries.iter().any(|row| row.command == "activity.visit" && row.enabled));
            app.activity_message(ActivityMsg::Opened(0), cx);
        });
        assert!(!opened.recv_timeout(WAIT).expect("the retained row did not reach the local opener during reconnect"));

        std::fs::remove_file(&path).unwrap();
        let folder = save_folder(&ask(&app, |app, _| app.saves_under()));
        assert!(folder.starts_with(&home));
        let download = folder.join("a.txt");
        let opens = [test_open::watch(path.clone()), test_open::watch(download.clone())];
        let (entered, release) = saved_io_test::hold(path.clone());
        ask(&app, |app, cx| app.activity_message(ActivityMsg::Opened(0), cx));
        entered.recv_timeout(WAIT).unwrap();
        ask(&app, move |app, _| {
            app.conn = Some(conn);
            app.connecting = false;
        });
        release.send(()).unwrap();
        olo_kit::lint::until_drawn(&app, "the local-only open to report the missing file", |app, _| app.activity_saved_path("a").is_none());
        let no_save_or_open = || {
            assert!(ask(&app, |app, _| !app.activity_save_busy() && app.activity_saved_path("a").is_none()));
            assert!(!path.exists() && !folder.exists());
            assert!(opens.iter().all(|o| o.try_recv().is_err()), "opened a file after its local copy went away");
        };
        no_save_or_open();
        assert!(gets.try_recv().is_err(), "reconnecting granted a host download to a local-only open");

        // Show Preview reads the host's text without saving or opening it.
        ask(&app, |app, cx| assert!(app.command("preview", cx)));
        drawn_until(&app, |nodes| nodes.iter().any(|n| n.value.as_deref().is_some_and(|s| s.contains("text only on the host"))).then_some(())).unwrap();
        assert_eq!(gets.try_iter().collect::<Vec<_>>(), ["a"]);
        no_save_or_open();
        app.close();
        test_open::unwatch(&path);
        test_open::unwatch(&download);
    }

    fn preview_fifo(path: &Path) {
        use std::os::unix::ffi::OsStrExt as _;
        let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: name points to a NUL-terminated pathname in this test's private folder.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    }

    #[test]
    fn opening_activity_keeps_earlier_saves_and_accepts_a_save_while_reading_them() {
        use crate::{
            config::{AppFiles, Settings},
            picture_window::saved_io_test,
            projects::test_host::{WAIT, ask},
        };
        use std::{sync::mpsc, thread};

        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("activity-startup");
        let index = dir.join("saved.json");
        let mut files = AppFiles::of_a_test();
        files.activity_saved = index.clone();
        let prior = dir.join("first.png");
        std::fs::write(&index, serde_json::to_vec(&serde_json::json!({"hosts":{"h":{"t":{"one":prior, "two":prior}}}})).unwrap()).unwrap();
        let (reading, release) = saved_io_test::hold(index.clone());
        let (started, ready) = mpsc::channel();
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Armada", 1060., 680.), move |cx| {
            started.send(thread::current().id()).unwrap();
            ArmadaApp::with_files(None, Settings { config: Default::default(), unread: None }, files, cx)
        });
        let looper = ready.recv_timeout(WAIT).unwrap();
        let reader = reading.recv_timeout(WAIT).unwrap();
        if reader == looper {
            release.send(()).unwrap();
            window.close();
            panic!("the Armada window read saved.json on its own looper");
        }

        let second = dir.join("second.png");
        let path = second.clone();
        let saving = saved_io_test::watch(path.clone());
        ask(&window, move |app, cx| {
            let writer = app.activity.saved.writer();
            cx.work(move || writer.record(SavedKey { host: "h".into(), tree: "t".into(), item: "two".into() }, path), |receipt| Msg::Activity(ActivityMsg::Saved(receipt)));
        });
        saving.recv_timeout(WAIT).unwrap();
        saved_io_test::unwatch(&second);
        release.send(()).unwrap();
        olo_kit::lint::until_drawn(&window, "both saved paths in Activity", move |app, _| {
            app.activity.saved.get("h", "t", "one").is_some() && app.activity.saved.get("h", "t", "two") == Some(&second)
        });
        let disk = Saved::load_at(index);
        assert_eq!(disk.get("h", "t", "one"), Some(&prior));
        assert_eq!(disk.get("h", "t", "two"), Some(&dir.join("second.png")));
        window.close();
    }

    #[test]
    fn a_save_keeps_an_unreadable_index_for_recovery() {
        let dir = crate::test_dir::TestDir::new("saved-unreadable");
        let index = dir.join("saved.json");
        let incomplete = br#"{"hosts":{"h":{"t":{"old":"/saved/first""#;
        std::fs::write(&index, incomplete).unwrap();
        let mut saved = Saved::load_at(index.clone());
        let path = dir.join("new.png");
        let receipt = saved.writer().record(SavedKey { host: "h".into(), tree: "t".into(), item: "new".into() }, path.clone());
        saved.recorded(receipt);
        assert_eq!(saved.get("h", "t", "new"), Some(&path));
        assert_eq!(std::fs::read(index).unwrap(), incomplete);
    }

    #[test]
    fn saved_files_keep_non_utf8_paths_across_restarts() {
        use std::os::unix::ffi::OsStringExt as _;
        let dir = crate::test_dir::TestDir::new("saved-byte-path");
        let file = dir.join("saved.json");
        std::fs::write(&file, br#"{"hosts":{"h":{"t":{"first":"/saved/first"}}}}"#).unwrap();
        let writer = Saved::load_at(file.clone()).writer();
        let name = dir.join(std::ffi::OsString::from_vec(b"downloads-\xff".to_vec())).join("photo.png");
        for (item, path) in [("second", name.clone()), ("third", dir.join("third"))] {
            writer.record(SavedKey { host: "h".into(), tree: "t".into(), item: item.into() }, path);
        }
        let saved = Saved::load_at(file);
        assert_eq!(saved.get("h", "t", "first"), Some(&PathBuf::from("/saved/first")));
        assert_eq!(saved.get("h", "t", "second"), Some(&name));
        assert_eq!(saved.get("h", "t", "third"), Some(&dir.join("third")));
    }

    #[test]
    fn saving_a_file_leaves_a_fifo_beside_the_index_untouched() {
        use std::os::unix::fs::{FileTypeExt as _, OpenOptionsExt as _, PermissionsExt as _};
        let dir = crate::test_dir::TestDir::new("saved-fifo");
        let file = dir.join("saved.json");
        let fifo = dir.join("saved.json.part");
        preview_fifo(&fifo);
        // A reader keeps a broken writer from hanging the test.
        let _reader = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(&fifo).unwrap();
        let writer = Saved::load_at(file.clone()).writer();
        let name = dir.join("photo.png");
        writer.record(SavedKey { host: "h".into(), tree: "t".into(), item: "photo".into() }, name.clone());
        assert!(std::fs::symlink_metadata(&fifo).is_ok_and(|m| m.file_type().is_fifo()));
        assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(Saved::load_at(file).get("h", "t", "photo"), Some(&name));
    }

    #[test]
    fn activity_previews_fall_back_to_the_host_when_the_saved_paths_are_fifos() {
        use crate::projects::test_host::{ask, drawn_until};
        if olo_kit::lint::own_program("activity_tab::tests::activity_previews_fall_back_to_the_host_when_the_saved_paths_are_fifos").is_some() {
            return;
        }
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("activity-fifo-previews");
        let sock = dir.join("files.sock");
        let png = make_test_png(4, 4);
        let txt = b"the content from the host";
        let gets = serve_activity_host(&sock, |_| Ok(ResponseData::Ok), [("image".into(), png.clone()), ("text".into(), txt.to_vec())].into_iter().collect(), Default::default());
        let picture = dir.join("picture.png");
        let text = dir.join("text.txt");
        for path in [&picture, &text] {
            preview_fifo(path);
        }
        let app = file_control_window(
            vec![file_control_row(1, "image", "picture.png", &png), file_control_row(2, "text", "text.txt", txt)],
            file_control_conn(sock),
            &Saved::default().writer(),
            &[("image", &picture), ("text", &text)],
        );
        for seq in [1, 2] {
            ask(&app, move |app, cx| {
                app.tab = MainTab::Activity;
                app.activity_select(seq, cx);
            });
            olo_kit::lint::drawn(&app, |_| ());
        }
        let fetched: BTreeSet<_> = (0..2).map(|_| gets.recv_timeout(Duration::from_secs(10)).expect("a FIFO prevented an Activity preview from reaching the host")).collect();
        assert_eq!(fetched, BTreeSet::from(["image".to_owned(), "text".to_owned()]));
        drawn_until(&app, |nodes| nodes.iter().any(|n| n.value.as_deref().is_some_and(|s| s.contains("the content from the host"))).then_some(())).unwrap();
        app.close();
    }

    #[test]
    fn an_oversized_activity_picture_can_preview_after_a_new_save() {
        use crate::{
            picture_window::saved_io_test,
            projects::test_host::{WAIT, ask, drawn_until},
        };

        if olo_kit::lint::own_program("activity_tab::tests::an_oversized_activity_picture_can_preview_after_a_new_save").is_some() {
            return;
        }
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("activity-large-preview");
        let sock = dir.join("files.sock");
        let path = dir.join("saved.bmp");
        let mut bytes = std::io::Cursor::new(Vec::new());
        image::RgbImage::new(2500, 2500).write_to(&mut bytes, image::ImageFormat::Bmp).unwrap();
        let bytes = bytes.into_inner();
        assert!(bytes.len() > 16 * 1024 * 1024);
        let row = file_control_row(1, "large", "large.bmp", &bytes);
        let file = row.file.as_ref().unwrap().clone();
        let gets = serve_activity_host(&sock, |_| Ok(ResponseData::Ok), [("large".into(), bytes.clone())].into_iter().collect(), Default::default());
        let conn = file_control_conn(sock);
        let from = Arc::downgrade(&conn);
        let writer = Saved::default().writer();
        let app = file_control_window(vec![row], conn, &writer, &[("large", &path)]);
        let large_card = olo_kit::tr!("This picture is {} (too large to preview here). Save it to open it.", format_size(file.size));
        let preview = move |nodes: &[olo_kit_base::commands::UiNode]| {
            preview_picture_state(nodes, "large.bmp")
                .map(|ready| if ready { "picture" } else { "error" })
                .or_else(|| nodes.iter().any(|node| node.name.as_deref().is_some_and(|name| name.contains(&large_card))).then_some("save"))
        };
        let (entered, release) = saved_io_test::hold(PathBuf::from("large"));
        let old_key = ask(&app, move |app, cx| {
            app.tab = MainTab::Activity;
            app.activity_select(1, cx);
            app.activity_picture_key(&file)
        });
        entered.recv_timeout(WAIT).unwrap();
        let initial = old_key.clone();
        let old_load = ask(&app, move |app, _| app.activity.preview.picture_loading(&initial)).unwrap();
        release.send(()).unwrap();
        let before = drawn_until(&app, preview.clone()).expect("the large picture preview did not settle");
        let automatic = gets.try_recv().ok();
        std::fs::write(&path, bytes).unwrap();
        let receipt = writer.record(SavedKey { host: String::new(), tree: "t".into(), item: "large".into() }, path);
        ask(&app, move |app, cx| app.activity_message(ActivityMsg::Saved(receipt), cx));
        let saved = drawn_until(&app, preview.clone()).expect("the saved picture did not appear");
        ask(&app, move |app, cx| {
            app.activity_preview_message(
                crate::activity_preview::PreviewMsg::PictureFetched(Some(from), old_key, old_load, Err(crate::pin_pictures::Failure { why: "old local preview failed".into(), link: false })),
                cx,
            );
        });
        let after = drawn_until(&app, preview.clone()).unwrap();
        assert_eq!((before, automatic, saved, after), ("save", None, "picture", "picture"), "an oversized picture must stay local and show the newly saved copy");

        let fifo = dir.join("pipe.bmp");
        preview_fifo(&fifo);
        let receipt = writer.record(SavedKey { host: String::new(), tree: "t".into(), item: "large".into() }, fifo);
        ask(&app, move |app, cx| app.activity_message(ActivityMsg::Saved(receipt), cx));
        assert_eq!(drawn_until(&app, preview), Some("save"), "a non-regular large copy must return to the Save card");
        assert!(gets.try_recv().is_err(), "a large preview tried to fetch the file after seeing a FIFO");
        app.close();
    }

    /// Activity's preview pane renders each item kind whole instead of repeating the row:
    /// empty well when nothing is selected; a sent PNG drawn as an Image with full >240-char
    /// note; a sent text file shown whole; a non-text archive showing its name, size, kind and
    /// full >240-char note; a live pin drawn as Agent Pins draws it and a removed pin marked
    /// removed; an approval and a question with full words and answers; a failed job with how
    /// it ended, its last ANSI-stripped lines, and `Show in Jobs` jumping to Status ▸ Jobs;
    /// a person's action whole; and several selected showing the count and file count.
    #[test]
    fn preview_shows_each_kind_whole_and_jumps_to_jobs() {
        use crate::projects::test_host::{WAIT, ask};
        use olo_armada_proto::activity::{ActivityDetail, DetailAnswer, DetailAnsweredBy, DetailTool};
        use sha2::Digest as _;

        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("activity-preview-kinds");
        let sock = dir.join("d.sock");

        let png_bytes = make_test_png(32, 20);
        let png_sha: String = sha2::Sha256::digest(&png_bytes).iter().map(|b| format!("{b:02x}")).collect();
        let rs_text = format!("// Full source preview past 240 characters\npub fn check_refund() -> bool {{\n    let note = \"{}\";\n    !note.is_empty()\n}}\n", "verified-chunk-".repeat(20));
        assert!(rs_text.len() > 260);
        let rs_sha: String = sha2::Sha256::digest(rs_text.as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
        let long_note = format!("Full delivery note that must never be cut at 240 characters: {}TAIL_NOTE_MARKER", "alpha beta gamma delta ".repeat(12));
        assert!(long_note.len() > 260);
        let long_question = format!("Which deployment window should we lock for billing? {}TAIL_QUESTION_MARKER", "Compare traffic dips across regions. ".repeat(8));
        let long_answer = format!("Use Sunday 03:00 UTC after canary checks clear. {}TAIL_ANSWER_MARKER", "Notify ops 30 minutes prior. ".repeat(8));
        let long_person = format!("Please double check the migration rollback script before tagging: {}TAIL_PERSON_MARKER", "Ensure idempotent down migrations. ".repeat(8));

        let mut files = std::collections::HashMap::new();
        files.insert("f-pic".into(), png_bytes.clone());
        files.insert("f-txt".into(), rs_text.as_bytes().to_vec());

        let failed_job: olo_armada_proto::JobRecord = serde_json::from_value(serde_json::json!({
            "job_id": "j-1", "tree_id": "t", "name": "verify", "command": ["jato", "test", "-p", "olo-armada"],
            "cwd": "/srv/t", "status": "failed", "exit_code": 2, "requested_by": "b-1",
            "created_at": 1_700_000_000_000_i64, "started_at": 1_700_000_001_000_i64, "finished_at": 1_700_000_009_000_i64
        }))
        .unwrap();

        let mut job_logs = std::collections::HashMap::new();
        job_logs.insert("j-1".into(), (failed_job.clone(), 64, b"\x1b[31merror[E0425]\x1b[0m: cannot find value `x`\nfinal failed job line\n".to_vec()));

        let detail_q = ActivityDetail {
            body: long_question.clone(),
            choices: vec!["Sunday 03:00 UTC".into(), "Monday 05:00 UTC".into()],
            answer: Some(DetailAnswer::Text { text: long_answer.clone() }),
            answered_by: Some(DetailAnsweredBy::Person { name: "sam".into(), known_by: None }),
            answered_at_ms: Some(1_700_000_100_000),
            ..Default::default()
        };
        let detail_ap = ActivityDetail {
            body: "Run database schema verification".into(),
            tool: Some(DetailTool::Named { name: "Bash".into() }),
            command: Some("jato test -p olo-armada-core -- activity_detail".into()),
            choices: vec!["1. Yes".into(), "2. No".into()],
            answer: Some(DetailAnswer::Yes),
            answered_by: Some(DetailAnsweredBy::AutoApprove),
            ..Default::default()
        };
        let detail_people = ActivityDetail { body: long_person.clone(), ..Default::default() };

        serve_activity_host(
            &sock,
            move |req| match req {
                Request::ActivityDetail { seq: 5, .. } => Ok(ResponseData::ActivityDetail(detail_q.clone())),
                Request::ActivityDetail { seq: 4, .. } => Ok(ResponseData::ActivityDetail(detail_ap.clone())),
                Request::ActivityDetail { seq: 2, .. } => Ok(ResponseData::ActivityDetail(detail_people.clone())),
                Request::ActivityDetail { .. } => Ok(ResponseData::ActivityDetail(ActivityDetail::default())),
                _ => Ok(ResponseData::Ok),
            },
            files,
            job_logs,
        );

        let user = olo_armada_proto::UserIdentity { handle: "dana".into(), email: String::new(), display_name: "dana".into(), auth_level: olo_armada_proto::AuthLevel::LocalPeer { uid: 0 } };
        let conn = Arc::new(ArmadaConn::LocalUnix { sock_path: sock, user, next_id: Default::default(), wait: crate::transport::ANSWER_WAIT });
        let status: olo_armada_proto::DaemonStatus = serde_json::from_value(serde_json::json!({
            "version": "test", "protocol_version": olo_armada_proto::PROTOCOL_VERSION, "pid": 1, "user": "dana", "home": "/home/dana",
            "uptime_secs": 1, "trees": 1, "live_agents": 1, "connected_users": 1, "activity": true, "activity_sort": true, "activity_detail": true
        }))
        .unwrap();

        let mk_delivery = |id: &str, name: &str, size: u64, sha: &str, pixels: Option<(u32, u32)>| Delivery {
            item_id: id.into(),
            tree_id: "t".into(),
            from_agent_id: Some("a-b1".into()),
            from_handle: "b-1".into(),
            owner: olo_armada_proto::files::DeliveryOwner::Sent,
            kind: DeliveryKind::File,
            name: name.into(),
            size,
            sha256: sha.into(),
            note: long_note.clone(),
            at_ms: 1_700_000_000_000,
            pixels,
        };

        let items = vec![
            ActivityItem {
                kind: ActivityKind::File,
                by: Some("b-1".into()),
                line: "b-1 sent shot.png".into(),
                target: ActivityTarget::File { item_id: "f-pic".into() },
                file: Some(mk_delivery("f-pic", "shot.png", png_bytes.len() as u64, &png_sha, Some((32, 20)))),
                seen: true,
                ..item(9)
            },
            ActivityItem {
                kind: ActivityKind::File,
                by: Some("b-1".into()),
                line: "b-1 sent report.rs".into(),
                target: ActivityTarget::File { item_id: "f-txt".into() },
                file: Some(mk_delivery("f-txt", "report.rs", rs_text.len() as u64, &rs_sha, None)),
                seen: true,
                ..item(8)
            },
            ActivityItem {
                kind: ActivityKind::File,
                by: Some("b-1".into()),
                line: "b-1 sent bundle.zip".into(),
                target: ActivityTarget::File { item_id: "f-zip".into() },
                file: Some(mk_delivery("f-zip", "bundle.zip", 4096, "", None)),
                seen: true,
                ..item(7)
            },
            ActivityItem {
                kind: ActivityKind::Pin, by: Some("b-1".into()), line: "b-1 pinned “Build Status”".into(), target: ActivityTarget::Pin { name: "build-pin".into() }, seen: true, ..item(6)
            },
            ActivityItem {
                kind: ActivityKind::WantsYou,
                by: Some("c-1".into()),
                line: "c-1 asks: Which deployment window?".into(),
                target: ActivityTarget::Question { handle: "c-1".into(), question_id: "q-1".into() },
                state: ActivityState::Answered,
                seen: true,
                ..item(5)
            },
            ActivityItem {
                kind: ActivityKind::WantsYou,
                by: Some("b-1".into()),
                line: "b-1 asks approval".into(),
                target: ActivityTarget::Approval { handle: "b-1".into(), approval_id: "ap-1".into() },
                state: ActivityState::Answered,
                seen: true,
                ..item(4)
            },
            ActivityItem { kind: ActivityKind::Job, by: Some("b-1".into()), line: "job verify failed (exit 2)".into(), target: ActivityTarget::Job { job_id: "j-1".into() }, seen: true, ..item(3) },
            ActivityItem {
                kind: ActivityKind::People,
                person: Some("sam".into()),
                line: "sam told b-1: Please double check...".into(),
                target: ActivityTarget::Agent { handle: "b-1".into() },
                seen: true,
                ..item(2)
            },
            ActivityItem {
                kind: ActivityKind::Pin,
                by: Some("b-1".into()),
                line: "b-1 removed the pin “Old Notes”".into(),
                target: ActivityTarget::Pin { name: "gone-pin".into() },
                state: ActivityState::Removed,
                seen: true,
                ..item(1)
            },
        ];

        let live_pin: olo_armada_proto::PinInfo = serde_json::from_value(serde_json::json!({
            "tree_id": "t", "name": "build-pin", "title": "Build Status", "owner": "b-1",
            "view": { "type": "column", "children": [{ "type": "stat", "label": "Passing Suites", "value": "{{passing}}" }] },
            "data": { "passing": "18 of 18" },
            "created_at": 1_700_000_000_000_i64, "updated_at": 1_700_000_000_000_i64, "data_updated_at": 1_700_000_000_000_i64
        }))
        .unwrap();

        let config = crate::config::ClientConfig { hosts: Vec::new(), active_host_id: None, ..Default::default() };
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Olo Agent Armada", 960.0, 700.0), move |cx| ArmadaApp::with_config(None, config, cx));
        ask(&window, move |app, cx| {
            (app.connecting, app.conn, app.status) = (false, Some(conn), Some(status));
            (app.active_tree, app.activity.tree_id, app.tab) = (Some("t".into()), Some("t".into()), MainTab::Activity);
            app.activity.preview.rest = Duration::from_millis(1);
            app.pins = vec![live_pin];
            app.jobs = vec![failed_job];
            app.activity.items = items;
            app.activity.listed = true;
            app.activity_sync_rows();
            cx.invalidate();
        });

        let wait_nodes = |pred: &dyn Fn(&[olo_kit_base::commands::UiNode]) -> bool, what: &str| {
            let until = std::time::Instant::now() + WAIT;
            loop {
                ask(&window, |_, _| ());
                let nodes = olo_kit::lint::nodes(&window);
                if pred(&nodes) {
                    return nodes;
                }
                assert!(std::time::Instant::now() < until, "timed out waiting for {what}");
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        let has_label = |nodes: &[olo_kit_base::commands::UiNode], needle: &str| nodes.iter().any(|n| n.name.as_deref().is_some_and(|s| s.contains(needle)));
        let has_doc = |nodes: &[olo_kit_base::commands::UiNode], needle: &str| nodes.iter().any(|n| n.role == "Document" && n.value.as_deref().is_some_and(|s| s.contains(needle)));
        let pick_seqs = |seqs: &[u64]| {
            let set: BTreeSet<u64> = seqs.iter().copied().collect();
            ask(&window, move |app, cx| {
                app.activity.selected = set;
                app.activity_sync_rows();
                cx.invalidate();
            });
        };

        // 0. Nothing selected -> "No Item Selected" empty well + Splitter present.
        let nodes = wait_nodes(&|ns| has_label(ns, "No Item Selected"), "empty preview well");
        assert!(nodes.iter().any(|n| n.role == "Splitter" && n.name.as_deref() == Some("Activity Preview")));

        // 1. Picture file -> rendered as Image node with full >240-char note.
        pick_seqs(&[9]);
        let nodes = wait_nodes(&|ns| ns.iter().any(|n| n.role == "Image" && n.name.as_deref() == Some("shot.png") && n.clickable), "rendered picture preview");
        assert!(has_label(&nodes, "TAIL_NOTE_MARKER"), "picture file note was cut");

        // 2. Text file -> note rendered above in body face, file text alone in mono Document.
        pick_seqs(&[8]);
        let nodes = wait_nodes(&|ns| has_doc(ns, "pub fn check_refund()"), "text file preview");
        assert!(has_label(&nodes, "TAIL_NOTE_MARKER"), "text file note missing above reader");
        assert!(!has_doc(&nodes, "TAIL_NOTE_MARKER"), "code file note must stay out of mono reader");
        assert!(has_doc(&nodes, "!note.is_empty()"), "text file body was cut");

        // 3. Archive/other file -> name, size, kind, saved status, and full >240-char note.
        pick_seqs(&[7]);
        let nodes = wait_nodes(&|ns| has_label(ns, "bundle.zip") && has_label(ns, "TAIL_NOTE_MARKER"), "other file card preview");
        assert!(has_label(&nodes, &format_size(4096)), "missing file size");
        assert!(has_label(&nodes, olo_kit::files::kind_for_name("bundle.zip", false, 0).name()), "missing file kind");

        // 4. Live pin -> rendered via Agent Pins box ("Build Status", "18 of 18") + jump button.
        pick_seqs(&[6]);
        let nodes = wait_nodes(&|ns| has_label(ns, "18 of 18") && has_label(ns, "Passing Suites"), "live pin preview");
        assert!(nodes.iter().any(|n| n.role == "Button" && n.name.as_deref() == Some("Show in Agent Pins")));

        // 5. Removed pin -> removed notice.
        pick_seqs(&[1]);
        wait_nodes(&|ns| has_label(ns, "Pin Removed") || has_label(ns, "gone-pin"), "removed pin preview");

        // 6. Answered question -> full >240-char question + options + full answer whole.
        pick_seqs(&[5]);
        let nodes = wait_nodes(&|ns| has_doc(ns, "TAIL_QUESTION_MARKER") && has_doc(ns, "TAIL_ANSWER_MARKER"), "question preview");
        assert!(has_doc(&nodes, "Sunday 03:00 UTC"), "question options missing");

        // 7. Approval -> tool, command, choices, and Auto Approve answer.
        pick_seqs(&[4]);
        let nodes = wait_nodes(&|ns| has_doc(ns, "jato test -p olo-armada-core") && has_doc(ns, "Auto Approve"), "approval preview");
        assert!(has_doc(&nodes, "1. Yes"), "approval choices missing");

        // 8. Person's action -> full >240-char message whole.
        pick_seqs(&[2]);
        wait_nodes(&|ns| has_doc(ns, "TAIL_PERSON_MARKER"), "person action full words");

        // 9. Several selected -> count + file count.
        pick_seqs(&[9, 7, 2]);
        let nodes = wait_nodes(&|ns| has_label(ns, "3 Items Selected"), "multi-selection count");
        assert!(has_label(&nodes, "2 files"), "multi-selection file count missing");

        // 10. Job -> ended status, ANSI-stripped last lines, and clicking Show in Jobs jumps to Status ▸ Jobs.
        pick_seqs(&[3]);
        let nodes = wait_nodes(&|ns| has_doc(ns, "error[E0425]: cannot find value") && has_doc(ns, "final failed job line"), "job log preview");
        assert!(has_label(&nodes, "exit 2") || has_label(&nodes, "Failed"), "job ended status missing");
        let btn = nodes.iter().find(|n| n.role == "Button" && n.name.as_deref() == Some("Show in Jobs")).expect("Show in Jobs button");
        let at = olo_kit::point(px(btn.x + btn.width / 2.0), px(btn.y + btn.height / 2.0));
        ask(&window, move |_, cx| cx.headless_move(at, None, Default::default())).recv_timeout(WAIT).unwrap();
        ask(&window, move |_, cx| cx.headless_button(at, olo_kit::MouseButton::Left, true)).recv_timeout(WAIT).unwrap();
        ask(&window, move |_, cx| cx.headless_button(at, olo_kit::MouseButton::Left, false)).recv_timeout(WAIT).unwrap();
        let (tab, view) = ask(&window, |app, _| (app.tab, app.board_pane.view));
        assert_eq!((tab, view), (MainTab::Board, crate::board::BoardView::Jobs), "Show in Jobs didn't jump to Status ▸ Jobs");
        window.close();
    }

    /// Activity's split height and collapsed state save and restore independently from Status's
    /// split, and View ▸ Hide/Show Preview toggles only the active tab's split.
    #[test]
    fn preview_split_height_and_collapse_save_apart_from_status() {
        use crate::projects::test_host::{ask, drawn_sized};
        let _lint = olo_kit::lint::Lint::new();
        let open = |saved: Option<crate::SavedWindowState>| {
            let config = crate::config::ClientConfig { hosts: Vec::new(), active_host_id: None, ..Default::default() };
            let window = olo_kit::open_window(olo_kit::WindowOptions::new("Olo Agent Armada", 900.0, 680.0), move |cx| ArmadaApp::with_config(saved, config, cx));
            ask(&window, |app, cx| {
                app.connecting = true;
                app.active_tree = Some("t".into());
                app.tab = MainTab::Activity;
                app.activity.items = vec![ActivityItem { line: "b-1 stopped".into(), seen: true, ..item(1) }];
                app.activity.listed = true;
                app.activity_sync_rows();
                cx.invalidate();
            });
            window
        };

        let window = open(None);
        let (nodes, _) = drawn_sized(&window, 900.0, 680.0, |ns| ns.iter().any(|n| n.role == "Splitter" && n.name.as_deref() == Some("Activity Preview")));
        assert_eq!(nodes.iter().find(|n| n.role == "Splitter" && n.name.as_deref() == Some("Activity Preview")).and_then(|n| n.value.as_deref()), Some("220"));

        // Resize Activity split to 275 and collapse it via View ▸ Hide Preview; leave Status open at default height.
        let saved_json = ask(&window, |app, cx| {
            app.activity.split = olo_kit::widgets::Split::new(crate::activity_preview::PREVIEW_HEIGHT, crate::activity_preview::PREVIEW_LEAST).restored(Some(275.0), false);
            assert!(app.command("preview", cx), "View ▸ Hide Preview failed");
            assert!(app.activity.split.collapsed(), "Activity split didn't collapse");
            assert!(!app.status_split.collapsed(), "Status split collapsed when Activity's was toggled");
            app.save_state(cx).expect("save_state")
        });
        window.close();

        // Reopen: Activity is still 275 & collapsed, while Status is still open at its own default height.
        let saved: crate::SavedWindowState = serde_json::from_str(&saved_json).unwrap();
        let window = open(Some(saved));
        let (act_h, act_c, st_h, st_c) = ask(&window, |app, _| (app.activity.split.height(), app.activity.split.collapsed(), app.status_split.height(), app.status_split.collapsed()));
        assert_eq!((act_h, act_c), (275.0, true), "Activity split wasn't restored");
        assert_eq!((st_h, st_c), (crate::board::READER_HEIGHT, false), "Status split wasn't kept apart from Activity's");
        let (nodes, _) = drawn_sized(&window, 900.0, 680.0, |ns| ns.iter().any(|n| n.role == "Splitter" && n.name.as_deref() == Some("Activity Preview")));
        assert_eq!(nodes.iter().find(|n| n.role == "Splitter" && n.name.as_deref() == Some("Activity Preview")).and_then(|n| n.value.as_deref()), Some("hidden"));
        window.close();
    }

    /// Activity's preview split gives way cleanly in a short window (horizontal third) so the
    /// list keeps its rows, and returns automatically when the window grows taller again.
    #[test]
    fn preview_split_gives_way_in_a_short_window_and_returns() {
        use crate::projects::test_host::{ask, drawn_sized};
        let _lint = olo_kit::lint::Lint::new();
        let config = crate::config::ClientConfig { hosts: Vec::new(), active_host_id: None, ..Default::default() };
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Olo Agent Armada", 900.0, 680.0), move |cx| ArmadaApp::with_config(None, config, cx));
        ask(&window, |app, cx| {
            app.connecting = true;
            app.active_tree = Some("t".into());
            app.tab = MainTab::Activity;
            app.activity.items = (1..=4).map(|seq| ActivityItem { line: format!("Event {seq}"), seen: true, ..item(seq) }).collect();
            app.activity.listed = true;
            app.activity_sync_rows();
            cx.invalidate();
        });
        let has_split = |ns: &[olo_kit_base::commands::UiNode]| ns.iter().any(|n| n.role == "Splitter" && n.name.as_deref() == Some("Activity Preview"));
        let (tall, _) = drawn_sized(&window, 900.0, 680.0, has_split);
        assert!(has_split(&tall) && !ask(&window, |app, _| app.activity.split.gave_way()));

        // Short window (horizontal third): preview gives way, divider is absent, rows stay visible.
        let (short, _) = drawn_sized(&window, 900.0, 240.0, |ns| !has_split(ns) && ns.iter().any(|n| n.role == "Row"));
        assert!(!has_split(&short), "Splitter stayed in a short window");
        assert!(ask(&window, |app, _| app.activity.split.gave_way()), "gave_way wasn't set");
        assert!(!short.iter().any(|n| n.name.as_deref() == Some("No Item Selected")), "preview still rendered when gave_way");

        // Tall again: preview and divider return as before.
        let (back, _) = drawn_sized(&window, 900.0, 680.0, has_split);
        assert!(has_split(&back) && !ask(&window, |app, _| app.activity.split.gave_way()));
        window.close();
    }

    /// Moving selection with keyboard Up/Down moves the preview pane, and sorting the list
    /// through a column header keeps the preview locked onto the selected item at its new row.
    #[test]
    fn keyboard_selection_and_sorting_move_the_preview() {
        use crate::projects::test_host::{WAIT, ask};
        use olo_armada_proto::activity::ActivityDetail;
        use olo_kit::{MouseButton, point, px};
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("activity-preview-keys-sort");
        let sock = dir.join("d.sock");

        let items = vec![
            ActivityItem { kind: ActivityKind::People, person: Some("zoe".into()), line: "zoe told b-1: first".into(), seen: true, ..item(3) },
            ActivityItem { kind: ActivityKind::People, person: Some("ana".into()), line: "ana told b-1: second".into(), seen: true, ..item(2) },
            ActivityItem { kind: ActivityKind::People, person: Some("kim".into()), line: "kim told b-1: third".into(), seen: true, ..item(1) },
        ];
        let items_srv = items.clone();
        serve_activity_host(
            &sock,
            move |req| match req {
                Request::ActivityList { sort, skip, .. } => {
                    let mut listed = items_srv.clone();
                    if let Some(sort) = sort {
                        listed.sort_by(|a, b| sort.cmp(a, b));
                    }
                    Ok(ResponseData::Activity(ActivityPage { total: 3, items: listed.into_iter().skip(*skip as usize).collect(), marked: true, ..ActivityPage::default() }))
                }
                Request::ActivityDetail { seq, .. } => {
                    let body = match seq {
                        3 => "PREVIEW_BODY_ZOE_3",
                        2 => "PREVIEW_BODY_ANA_2",
                        _ => "PREVIEW_BODY_KIM_1",
                    };
                    Ok(ResponseData::ActivityDetail(ActivityDetail { body: body.into(), ..Default::default() }))
                }
                _ => Ok(ResponseData::Ok),
            },
            Default::default(),
            Default::default(),
        );

        let user = olo_armada_proto::UserIdentity { handle: "dana".into(), email: String::new(), display_name: "dana".into(), auth_level: olo_armada_proto::AuthLevel::LocalPeer { uid: 0 } };
        let conn = Arc::new(ArmadaConn::LocalUnix { sock_path: sock, user, next_id: Default::default(), wait: crate::transport::ANSWER_WAIT });
        let status: olo_armada_proto::DaemonStatus = serde_json::from_value(serde_json::json!({
            "version": "test", "protocol_version": olo_armada_proto::PROTOCOL_VERSION, "pid": 1, "user": "dana", "home": "/home/dana",
            "uptime_secs": 1, "trees": 1, "live_agents": 0, "connected_users": 1, "activity": true, "activity_sort": true, "activity_detail": true
        }))
        .unwrap();
        let config = crate::config::ClientConfig { hosts: Vec::new(), active_host_id: None, ..Default::default() };
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Olo Agent Armada", 900.0, 680.0), move |cx| ArmadaApp::with_config(None, config, cx));
        ask(&window, move |app, cx| {
            (app.connecting, app.conn, app.status) = (false, Some(conn), Some(status));
            (app.active_tree, app.activity.tree_id, app.tab) = (Some("t".into()), Some("t".into()), MainTab::Activity);
            app.activity_ask(false, cx);
        });

        let wait_doc = |needle: &str| {
            let until = std::time::Instant::now() + WAIT;
            loop {
                ask(&window, |_, _| ());
                let nodes = olo_kit::lint::nodes(&window);
                if nodes.iter().any(|n| n.role == "Document" && n.value.as_deref().is_some_and(|v| v.contains(needle))) {
                    return nodes;
                }
                assert!(std::time::Instant::now() < until, "preview never showed {needle}");
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        let click = |at| {
            ask(&window, move |_, cx| cx.headless_move(at, None, Default::default())).recv_timeout(WAIT).unwrap();
            ask(&window, move |_, cx| cx.headless_button(at, MouseButton::Left, true)).recv_timeout(WAIT).unwrap();
            ask(&window, move |_, cx| cx.headless_button(at, MouseButton::Left, false)).recv_timeout(WAIT).unwrap();
        };

        // Wait for rows, then click the first row (zoe, seq 3) to focus the list and select it.
        let until = std::time::Instant::now() + WAIT;
        let first_row = loop {
            ask(&window, |_, _| ());
            if let Some(row) = olo_kit::lint::nodes(&window).into_iter().find(|n| n.role == "Row" && n.name.as_deref().is_some_and(|s| s.contains("zoe"))) {
                break row;
            }
            assert!(std::time::Instant::now() < until, "rows never appeared");
            std::thread::sleep(Duration::from_millis(20));
        };
        click(point(px(first_row.x + 40.0), px(first_row.y + first_row.height / 2.0)));
        wait_doc("PREVIEW_BODY_ZOE_3");

        // Down arrow moves selection to row 1 (ana, seq 2) and updates preview.
        ask(&window, |_, cx| cx.headless_key("down")).recv_timeout(WAIT).unwrap();
        wait_doc("PREVIEW_BODY_ANA_2");

        // Down arrow again moves selection to row 2 (kim, seq 1) and updates preview.
        ask(&window, |_, cx| cx.headless_key("down")).recv_timeout(WAIT).unwrap();
        wait_doc("PREVIEW_BODY_KIM_1");

        // Up arrow moves back to row 1 (ana, seq 2) and updates preview.
        ask(&window, |_, cx| cx.headless_key("up")).recv_timeout(WAIT).unwrap();
        let nodes = wait_doc("PREVIEW_BODY_ANA_2");

        // Sort by Who ascending: ana (seq 2) moves from row 1 to row 0, and preview stays on ana.
        let who = nodes.iter().find(|n| n.role == "ColumnHeader" && n.name.as_deref() == Some("Who")).expect("Who header");
        click(point(px(who.x + who.width / 2.0), px(who.y + who.height / 2.0)));
        let until = std::time::Instant::now() + WAIT;
        while ask(&window, |app, _| app.activity.items.iter().map(|i| i.seq).collect::<Vec<u64>>()) != [2, 1, 3] {
            assert!(std::time::Instant::now() < until, "list never sorted by Who");
            std::thread::sleep(Duration::from_millis(20));
        }
        wait_doc("PREVIEW_BODY_ANA_2");
        let sel: Vec<u64> = ask(&window, |app, _| app.activity.selected.iter().copied().collect());
        assert_eq!(sel, vec![2], "selection didn't stay on ana through sort");
        window.close();
    }

    /// Activity's preview words typed `ActivityDetail` values through the language catalogs:
    /// in German, an approval answered by Auto Approve uses the quoted whole sentence
    /// ("Von „Automatisch genehmigen“ beantwortet" / "von „Automatisch genehmigen“ beantwortet"),
    /// an allow rule uses its own sentence ("Durch eine Erlaubnisregel beantwortet"), a decision
    /// moved to Next says "Nach „Als Nächstes“ verschoben", a pin press builds its heading in
    /// German, and unknown-screen stalls word kept counts, headings, and blank screens in German.
    #[test]
    fn preview_words_auto_approve_and_board_decision_in_german() {
        use crate::projects::test_host::{WAIT, alone_in, ask};
        use olo_armada_proto::BoardSection;
        use olo_armada_proto::activity::{ActivityDetail, DetailAnswer, DetailAnsweredBy, DetailNote, DetailPinPress, DetailTool, DetailUnknownScreen};
        if !alone_in("de", "activity_tab::tests::preview_words_auto_approve_and_board_decision_in_german") {
            return;
        }
        let _lint = olo_kit::lint::Lint::new();
        assert_ne!(olo_kit::words::tr("Auto Approve"), "Auto Approve", "German catalog wasn't loaded");
        let dir = crate::test_dir::TestDir::new("activity-preview-de");
        let sock = dir.join("d.sock");

        let d_ap = ActivityDetail {
            body: "Trust /srv/shop?".into(),
            tool: Some(DetailTool::FolderTrust),
            answer: Some(DetailAnswer::Yes),
            answered_by: Some(DetailAnsweredBy::AutoApprove),
            answered_at_ms: Some(1_700_000_100_000),
            notes: vec![DetailNote::BoxTaller, DetailNote::ReadFromScreen],
            ..Default::default()
        };
        let d_rule = ActivityDetail {
            body: "Run jato test".into(),
            tool: Some(DetailTool::Named { name: "Bash".into() }),
            answer: Some(DetailAnswer::Yes),
            answered_by: Some(DetailAnsweredBy::AllowRule),
            answered_at_ms: Some(1_700_000_150_000),
            ..Default::default()
        };
        let d_dec = ActivityDetail {
            body: "Choose EU billing window".into(),
            answer: Some(DetailAnswer::MovedTo { section: BoardSection::Next }),
            answered_by: Some(DetailAnsweredBy::Person { name: "sam".into(), known_by: None }),
            answered_at_ms: Some(1_700_000_200_000),
            notes: vec![DetailNote::BoardSection { section: BoardSection::Next }],
            ..Default::default()
        };
        let d_press = ActivityDetail {
            pin_press: Some(DetailPinPress { title: "Release Checks".into(), action: "deploy".into(), fields: vec![("env".into(), "staging".into())] }),
            notes: vec![DetailNote::Agent { handle: "b-1".into() }],
            ..Default::default()
        };
        let d_stall = ActivityDetail {
            unknown_screen: Some(DetailUnknownScreen {
                handle: "solo".into(),
                kept: 2,
                screen_tail: "Workspace sign-in required\nPress Esc to cancel".into(),
                screen_blank: false,
                first_words: "Check the staging rollout log".into(),
            }),
            ..Default::default()
        };
        let d_stall_blank = ActivityDetail {
            unknown_screen: Some(DetailUnknownScreen { handle: "solo".into(), kept: 1, screen_tail: String::new(), screen_blank: true, first_words: String::new() }),
            ..Default::default()
        };

        serve_activity_host(
            &sock,
            move |req| match req {
                Request::ActivityDetail { seq: 6, .. } => Ok(ResponseData::ActivityDetail(d_stall_blank.clone())),
                Request::ActivityDetail { seq: 5, .. } => Ok(ResponseData::ActivityDetail(d_stall.clone())),
                Request::ActivityDetail { seq: 4, .. } => Ok(ResponseData::ActivityDetail(d_rule.clone())),
                Request::ActivityDetail { seq: 3, .. } => Ok(ResponseData::ActivityDetail(d_ap.clone())),
                Request::ActivityDetail { seq: 2, .. } => Ok(ResponseData::ActivityDetail(d_dec.clone())),
                Request::ActivityDetail { seq: 1, .. } => Ok(ResponseData::ActivityDetail(d_press.clone())),
                _ => Ok(ResponseData::Ok),
            },
            Default::default(),
            Default::default(),
        );

        let user = olo_armada_proto::UserIdentity { handle: "dana".into(), email: String::new(), display_name: "dana".into(), auth_level: olo_armada_proto::AuthLevel::LocalPeer { uid: 0 } };
        let conn = Arc::new(ArmadaConn::LocalUnix { sock_path: sock, user, next_id: Default::default(), wait: crate::transport::ANSWER_WAIT });
        let status: olo_armada_proto::DaemonStatus = serde_json::from_value(serde_json::json!({
            "version": "test", "protocol_version": olo_armada_proto::PROTOCOL_VERSION, "pid": 1, "user": "dana", "home": "/home/dana",
            "uptime_secs": 1, "trees": 1, "live_agents": 1, "connected_users": 1, "activity": true, "activity_sort": true, "activity_detail": true
        }))
        .unwrap();
        let items = vec![
            ActivityItem {
                kind: ActivityKind::Agent,
                by: Some("solo".into()),
                line: "solo: 1 message kept behind an unknown screen".into(),
                target: ActivityTarget::Agent { handle: "solo".into() },
                state: ActivityState::AsItStood,
                seen: true,
                ..item(6)
            },
            ActivityItem {
                kind: ActivityKind::Agent,
                by: Some("solo".into()),
                line: "solo: 2 messages kept behind an unknown screen".into(),
                target: ActivityTarget::Agent { handle: "solo".into() },
                state: ActivityState::Open,
                seen: true,
                ..item(5)
            },
            ActivityItem {
                kind: ActivityKind::WantsYou,
                by: Some("b-1".into()),
                line: "b-1 asks Bash".into(),
                target: ActivityTarget::Approval { handle: "b-1".into(), approval_id: "ap-rule".into() },
                state: ActivityState::Answered,
                seen: true,
                ..item(4)
            },
            ActivityItem {
                kind: ActivityKind::WantsYou,
                by: Some("b-1".into()),
                line: "b-1 asks folder trust".into(),
                target: ActivityTarget::Approval { handle: "b-1".into(), approval_id: "ap-de".into() },
                state: ActivityState::Answered,
                seen: true,
                ..item(3)
            },
            ActivityItem {
                kind: ActivityKind::WantsYou,
                by: Some("b-1".into()),
                line: "b-1 asks a decision".into(),
                target: ActivityTarget::Decision { entry_id: "dec-de".into() },
                state: ActivityState::Answered,
                seen: true,
                ..item(2)
            },
            ActivityItem {
                kind: ActivityKind::People,
                person: Some("sam".into()),
                line: "sam pressed pin".into(),
                target: ActivityTarget::Agent { handle: "b-1".into() },
                seen: true,
                ..item(1)
            },
        ];

        let config = crate::config::ClientConfig { hosts: Vec::new(), active_host_id: None, ..Default::default() };
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Olo Agent Armada", 960.0, 700.0), move |cx| ArmadaApp::with_config(None, config, cx));
        ask(&window, move |app, cx| {
            (app.connecting, app.conn, app.status) = (false, Some(conn), Some(status));
            (app.active_tree, app.activity.tree_id, app.tab) = (Some("t".into()), Some("t".into()), MainTab::Activity);
            app.activity.items = items;
            app.activity.listed = true;
            app.activity_sync_rows();
            cx.invalidate();
        });

        let wait_doc_text = |needle: &str| {
            let until = std::time::Instant::now() + WAIT;
            loop {
                ask(&window, |_, _| ());
                let nodes = olo_kit::lint::nodes(&window);
                if let Some(val) = nodes.iter().find(|n| n.role == "Document" && n.value.as_deref().is_some_and(|v| v.contains(needle))).and_then(|n| n.value.clone()) {
                    return (nodes, val);
                }
                assert!(std::time::Instant::now() < until, "timed out waiting for German preview containing {needle:?}");
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        let pick = |seq: u64| {
            ask(&window, move |app, cx| {
                app.activity.selected = std::iter::once(seq).collect();
                app.activity_sync_rows();
                cx.invalidate();
            });
        };

        // 1. Auto Approve approval in German uses the quoted whole-sentence catalog entries.
        pick(3);
        let (nodes, doc) = wait_doc_text("Automatisch genehmigen");
        assert!(doc.contains("Ordnervertrauen"), "FolderTrust not translated: {doc}");
        assert!(doc.contains("Ja"), "Yes answer not translated: {doc}");
        assert!(doc.contains("Von „Automatisch genehmigen“ beantwortet"), "Auto Approve attribution didn't use quoted German sentence: {doc}");
        assert!(!doc.contains("Beantwortet von Automatisch genehmigen"), "old unquoted Auto Approve wording leaked: {doc}");
        assert!(doc.contains("Antwort"), "Response heading not translated: {doc}");
        assert!(!doc.contains("Auto Approve") && !doc.contains("Folder trust") && !doc.contains("Answered by") && !doc.contains("Annehmen"), "English or phone-call wording leaked: {doc}");
        assert!(
            nodes.iter().any(|n| n.name.as_deref().is_some_and(|s| s.contains("von „Automatisch genehmigen“ beantwortet"))),
            "header status didn't use quoted German Auto Approve sentence"
        );
        assert!(
            !nodes.iter().any(|n| n.name.as_deref().is_some_and(|s| s.contains("beantwortet von Automatisch genehmigen"))),
            "old unquoted German Auto Approve status leaked in header"
        );

        // 2. Allow rule approval in German uses its own whole-sentence catalog entries.
        pick(4);
        let (nodes, doc) = wait_doc_text("Erlaubnisregel");
        assert!(doc.contains("Durch eine Erlaubnisregel beantwortet"), "AllowRule attribution didn't use whole German sentence: {doc}");
        assert!(!doc.contains("Allow rule") && !doc.contains("Answered by"), "English allow-rule wording leaked: {doc}");
        assert!(
            nodes.iter().any(|n| n.name.as_deref().is_some_and(|s| s.contains("durch eine Erlaubnisregel beantwortet"))),
            "header status didn't use whole German allow-rule sentence"
        );

        // 3. Decision moved to Next in German (uses Status's German section name "Als Nächstes").
        pick(2);
        let (_nodes, doc) = wait_doc_text("Als Nächstes");
        assert!(doc.contains("Nach „Als Nächstes“ verschoben"), "MovedTo(Next) not translated: {doc}");
        assert!(doc.contains("Bereich: Als Nächstes"), "BoardSection note not translated: {doc}");
        assert!(doc.contains("Beantwortet von sam"), "person attribution not translated: {doc}");
        assert!(!doc.contains("Moved to ") && !doc.contains("Section: ") && !doc.contains("Weiter"), "wrong section or English leaked: {doc}");

        // 4. Pin press heading in German with fields from inbox.
        pick(1);
        let (_nodes, doc) = wait_doc_text("„deploy“ auf dem Pin „Release Checks“ gedrückt");
        assert!(doc.contains("env: staging"), "pin press field missing: {doc}");
        assert!(!doc.contains("Pressed “"), "English pin press heading leaked: {doc}");

        // 5. Standing unknown-screen stall in German: kept count, oldest kept message, screen tail.
        pick(5);
        let (_nodes, doc) = wait_doc_text("unbekannten Bildschirm");
        assert!(doc.contains("2 Nachrichten werden hinter einem unbekannten Bildschirm zurückgehalten."), "standing stall headline not translated: {doc}");
        assert!(doc.contains("Älteste zurückgehaltene Nachricht"), "oldest kept message label not translated: {doc}");
        assert!(doc.contains("Check the staging rollout log"), "oldest kept message missing: {doc}");
        assert!(doc.contains("Letzte Zeilen auf dem Bildschirm"), "screen tail heading not translated: {doc}");
        assert!(doc.contains("Workspace sign-in required"), "screen tail missing: {doc}");
        assert!(!doc.contains("messages are held") && !doc.contains("Oldest kept message") && !doc.contains("Last lines on screen"), "English stall wording leaked: {doc}");

        // 6. Cleared unknown-screen stall with blank screen in German.
        pick(6);
        let (_nodes, doc) = wait_doc_text("Der Bildschirm ist leer.");
        assert!(doc.contains("1 Nachricht wurde hinter einem unbekannten Bildschirm zurückgehalten."), "past singular stall headline not translated: {doc}");
        assert!(!doc.contains("Screen is blank") && !doc.contains("was held"), "English blank-screen wording leaked: {doc}");
        window.close();
    }

    /// Picture previews fit the room left by a three-line note without clipping or vertical
    /// scroll overflow at default split height; code file notes render in the body face above
    /// the mono reader; non-text file cards state name/size/kind/saved once; and the job
    /// preview cache is bounded to `JOBS_CACHE_MAX`.
    #[test]
    fn preview_picture_fits_three_line_note_code_note_outside_mono_card_once_and_jobs_bounded() {
        use crate::projects::test_host::{WAIT, ask};
        use sha2::Digest as _;

        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("activity-preview-polish");
        let sock = dir.join("d.sock");

        let png_bytes = make_test_png(480, 260);
        let png_sha: String = sha2::Sha256::digest(&png_bytes).iter().map(|b| format!("{b:02x}")).collect();
        let three_line_note = "Visual diff of the EU checkout summary against last week's baseline after moving totals to currency minor units. Both VAT breakdown rows and promotional discounts line up to the pixel across 1x, 1.5x and 2x scales; the darker bars show this branch's latency distribution across six staging regions with zero regressions.";
        let rs_text = "pub fn reconcile(cents: i64) -> i64 {\n    cents * 2\n}\n";
        let rs_sha: String = sha2::Sha256::digest(rs_text.as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
        let rs_note = "Updated minor-unit reconciliation module ready for review.";

        let mut files = std::collections::HashMap::new();
        files.insert("f-pic".into(), png_bytes.clone());
        files.insert("f-rs".into(), rs_text.as_bytes().to_vec());

        serve_activity_host(&sock, |_| Ok(ResponseData::Ok), files, Default::default());

        let user = olo_armada_proto::UserIdentity { handle: "dana".into(), email: String::new(), display_name: "dana".into(), auth_level: olo_armada_proto::AuthLevel::LocalPeer { uid: 0 } };
        let conn = Arc::new(ArmadaConn::LocalUnix { sock_path: sock, user, next_id: Default::default(), wait: crate::transport::ANSWER_WAIT });
        let status: olo_armada_proto::DaemonStatus = serde_json::from_value(serde_json::json!({
            "version": "test", "protocol_version": olo_armada_proto::PROTOCOL_VERSION, "pid": 1, "user": "dana", "home": "/home/dana",
            "uptime_secs": 1, "trees": 1, "live_agents": 1, "connected_users": 1, "activity": true, "activity_sort": true, "activity_detail": true
        }))
        .unwrap();

        let mk_delivery = |id: &str, name: &str, size: u64, sha: &str, note: &str, pixels: Option<(u32, u32)>| Delivery {
            item_id: id.into(),
            tree_id: "t".into(),
            from_agent_id: Some("a-b1".into()),
            from_handle: "b-1".into(),
            owner: olo_armada_proto::files::DeliveryOwner::Sent,
            kind: DeliveryKind::File,
            name: name.into(),
            size,
            sha256: sha.into(),
            note: note.into(),
            at_ms: 1_700_000_000_000,
            pixels,
        };
        let items = vec![
            ActivityItem {
                kind: ActivityKind::File,
                by: Some("b-1".into()),
                line: "b-1 sent checkout-diff.png".into(),
                target: ActivityTarget::File { item_id: "f-pic".into() },
                file: Some(mk_delivery("f-pic", "checkout-diff.png", png_bytes.len() as u64, &png_sha, three_line_note, Some((480, 260)))),
                seen: true,
                ..item(3)
            },
            ActivityItem {
                kind: ActivityKind::File,
                by: Some("b-1".into()),
                line: "b-1 sent ledger.rs".into(),
                target: ActivityTarget::File { item_id: "f-rs".into() },
                file: Some(mk_delivery("f-rs", "ledger.rs", rs_text.len() as u64, &rs_sha, rs_note, None)),
                seen: true,
                ..item(2)
            },
            ActivityItem {
                kind: ActivityKind::File,
                by: Some("b-1".into()),
                line: "b-1 sent billing-export.zip".into(),
                target: ActivityTarget::File { item_id: "f-zip".into() },
                file: Some(mk_delivery("f-zip", "billing-export.zip", 2048, "", "Export note", None)),
                seen: true,
                ..item(1)
            },
        ];

        let config = crate::config::ClientConfig { hosts: Vec::new(), active_host_id: None, ..Default::default() };
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Olo Agent Armada", 1088.0, 686.0), move |cx| ArmadaApp::with_config(None, config, cx));
        ask(&window, move |app, cx| {
            (app.connecting, app.conn, app.status) = (false, Some(conn), Some(status));
            (app.active_tree, app.activity.tree_id, app.tab) = (Some("t".into()), Some("t".into()), MainTab::Activity);
            app.activity.preview.rest = Duration::from_millis(1);
            app.activity.items = items;
            app.activity.listed = true;
            app.activity_sync_rows();
            cx.invalidate();
        });

        let wait_nodes = |pred: &dyn Fn(&[olo_kit_base::commands::UiNode]) -> bool, what: &str| {
            let until = std::time::Instant::now() + WAIT;
            loop {
                ask(&window, |_, _| ());
                let nodes = olo_kit::lint::nodes(&window);
                if pred(&nodes) {
                    return nodes;
                }
                assert!(std::time::Instant::now() < until, "timed out waiting for {what}");
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        let pick = |seq: u64| {
            ask(&window, move |app, cx| {
                app.activity.selected = std::iter::once(seq).collect();
                app.activity_sync_rows();
                cx.invalidate();
            });
        };

        // 1. Picture with three-line note at default split height: fits whole with no scroll overflow.
        pick(3);
        let nodes = wait_nodes(&|ns| ns.iter().any(|n| n.role == "Image" && n.name.as_deref() == Some("checkout-diff.png") && n.clickable), "picture with three-line note");
        let img = nodes.iter().find(|n| n.role == "Image" && n.name.as_deref() == Some("checkout-diff.png")).unwrap();
        let max_scroll = ask(&window, |app, _| f32::from(app.activity.preview.scroll.max_offset().height));
        assert!(max_scroll <= 0.5, "picture preview overflowed and scrolled by {max_scroll:.1} pt (image height {:.1})", img.height);

        // 2. Code file: note is a Label above the Document, never inside the mono Document.
        pick(2);
        let nodes = wait_nodes(&|ns| ns.iter().any(|n| n.role == "Document" && n.value.as_deref().is_some_and(|v| v.contains("pub fn reconcile"))), "code file preview");
        let doc = nodes.iter().find(|n| n.role == "Document").unwrap();
        let note_label = nodes.iter().find(|n| n.role != "Document" && n.name.as_deref().is_some_and(|s| s.contains(rs_note))).expect("body-face note label above mono reader");
        assert!(note_label.y + note_label.height <= doc.y + 1.0, "note label should sit above mono reader");
        assert!(!doc.value.as_deref().unwrap_or_default().contains(rs_note), "code note leaked into mono Document");

        // 3. Other file card: name, size, kind and "Not saved on this computer" each appear once (not in head).
        pick(1);
        let nodes = wait_nodes(&|ns| ns.iter().any(|n| n.name.as_deref() == Some("billing-export.zip")), "zip card preview");
        let preview_labels: Vec<&str> = nodes.iter().filter(|n| !matches!(n.role.as_str(), "Row" | "Button")).filter_map(|n| n.name.as_deref()).collect();
        let size_str = format_size(2048);
        for once in ["billing-export.zip", size_str.as_str(), "Not saved on this computer", "Archive"] {
            let count = preview_labels.iter().filter(|s| s.contains(once)).count();
            assert_eq!(count, 1, "expected {once:?} exactly once in preview labels, got {count}: {preview_labels:?}");
        }

        // 4. Jobs cache is bounded to JOBS_CACHE_MAX and evicts the oldest entries.
        let (len, has_old, has_new) = ask(&window, |app, cx| {
            let weak = Arc::downgrade(app.conn.as_ref().unwrap());
            let total = crate::activity_preview::JOBS_CACHE_MAX + 6;
            for i in 0..total {
                let rec: olo_armada_proto::JobRecord = serde_json::from_value(serde_json::json!({
                    "job_id": format!("job-{i}"), "tree_id": "t", "name": format!("j{i}"), "command": ["true"],
                    "cwd": "/srv/t", "status": "succeeded", "exit_code": 0, "requested_by": "b-1",
                    "created_at": 1_i64, "started_at": 2_i64, "finished_at": 3_i64
                }))
                .unwrap();
                app.activity_preview_message(crate::activity_preview::PreviewMsg::JobFetched(weak.clone(), format!("job-{i}"), Ok(Box::new(rec))), cx);
            }
            let keys = app.activity.preview.job_cache_keys();
            (keys.len(), keys.iter().any(|k| k == "job-0"), keys.iter().any(|k| k == &format!("job-{}", total - 1)))
        });
        assert_eq!(len, crate::activity_preview::JOBS_CACHE_MAX, "jobs cache exceeded bound");
        assert!(!has_old, "oldest job wasn't evicted from jobs cache");
        assert!(has_new, "newest job missing from jobs cache");
        window.close();
    }
}

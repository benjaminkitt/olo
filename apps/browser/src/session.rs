//! Browser owns the durable history. The Hub reports navigation metadata
//! without form bodies, frame trees or script state. Each profile has a
//! writer. A private window has no handle to it.

use olo_browser::profiles::{Folder, Id};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    fs::{DirBuilder, File, TryLockError},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::Path,
    sync::{Arc, Condvar, Mutex, OnceLock},
    thread,
    time::{Duration, Instant},
};
use url::Url;

const MAX_TABS: usize = 512;
const MAX_ENTRIES: usize = 32;
const MAX_RECENT: usize = 256;
const WRITE_WAIT: Duration = Duration::from_secs(2);

/// A web address. Pages and notifications may name only these.
/// Saved tabs and library entries use `SavedUrl` instead. Only the address
/// field can turn a person's words into a search.
pub fn address(input: &str) -> Option<Url> {
    let input = input.trim();
    if input.is_empty() || input.len() > olo_browser_engine::MAX_ADDRESS || input.contains(['\\', '\n', '\r', '\t']) {
        return None;
    }
    let url = if input.get(..8).is_some_and(|s| s.eq_ignore_ascii_case("https://")) || input.get(..7).is_some_and(|s| s.eq_ignore_ascii_case("http://")) {
        Url::parse(input).ok()?
    } else {
        let authority = input.split(['/', '?', '#']).next()?;
        if !authority.contains('.') && !authority.starts_with('[') && !matches!(authority.split(':').next(), Some("localhost")) {
            return None;
        }
        let mut url = Url::parse(&format!("https://{input}")).ok()?;
        if matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")) {
            url.set_scheme("http").ok()?;
        }
        url
    };
    (url.as_str().len() <= olo_browser_engine::MAX_ADDRESS && url.has_host() && url.username().is_empty() && url.password().is_none()).then_some(url)
}

fn is_file_uri(input: &str) -> bool {
    input.get(..5).is_some_and(|s| s.eq_ignore_ascii_case("file:"))
}

// Someone's home folder has an account name after the `~`. A search can
// start with one too: `~1/2 cup in grams`.
fn is_local(input: &str) -> bool {
    let account = |user: &str| user.is_empty() || (user.starts_with(|c: char| c.is_alphabetic() || c == '_') && !user.contains(char::is_whitespace));
    let home = input.strip_prefix('~').is_some_and(|rest| rest.is_empty() || rest.split_once('/').is_some_and(|(user, _)| account(user)));
    home || input.starts_with('/') || input.starts_with("./") || input.starts_with("../") || (is_file_uri(input) && input[5..].starts_with(|c: char| !c.is_whitespace()))
}

// A path copied from a shell or a document can keep its quotes.
fn unquoted(input: &str) -> &str {
    let input = input.trim();
    ['"', '\''].iter().find_map(|q| input.strip_prefix(*q)?.strip_suffix(*q)).unwrap_or(input)
}

/// Whether the person wrote a local path or a `file:` address. Browser
/// never sends one to a search provider or looks it up as a host name,
/// even if it cannot open the file or the path lost its closing quote.
pub fn names_file(input: &str) -> bool {
    let input = unquoted(input);
    is_local(input.strip_prefix(['"', '\'']).unwrap_or(input))
}

/// After a failed address parse, keep unsupported schemes, malformed
/// hosts and credentials local unless the person explicitly chooses Search.
pub fn search_terms(input: &str) -> bool {
    let input = unquoted(input);
    if input.is_empty() || names_file(input) || input.contains(['\\', '\n', '\r', '\t']) {
        return false;
    }
    let authority = input.split(['/', '?', '#']).next().unwrap_or_default();
    if !authority.contains(char::is_whitespace) && (authority.starts_with('[') || authority.contains(['.', '@'])) {
        return false;
    }
    // “file: address syntax” is a phrase. “about:settings” is an address.
    if let Some((scheme, rest)) = input.split_once(':')
        && scheme.starts_with(|c: char| c.is_ascii_alphabetic())
        && scheme.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
        && (!rest.starts_with(char::is_whitespace) || rest.trim_start().starts_with('/'))
    {
        return false;
    }
    true
}

/// The files Browser opens as pages. Their names decide it, so a drag
/// over the window never waits for a disk.
pub fn is_page(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ["html", "htm", "xhtml"].iter().any(|s| ext.eq_ignore_ascii_case(s)))
}

/// The address of the HTML file at an absolute path.
pub fn page_at(path: &Path) -> Option<Url> {
    is_page(path).then(|| Url::from_file_path(path).ok()).flatten().filter(|url| url.as_str().len() <= olo_browser_engine::MAX_ADDRESS)
}

// `tail` is empty, or starts at the `?` or `#` that ended the file's name.
fn page_with(path: &Path, tail: &str) -> Option<Url> {
    let mut url = page_at(path)?;
    let (query, fragment) = tail.split_once('#').map_or((tail, None), |(query, fragment)| (query, Some(fragment)));
    url.set_query(query.strip_prefix('?'));
    url.set_fragment(fragment);
    (url.as_str().len() <= olo_browser_engine::MAX_ADDRESS).then_some(url)
}

/// The HTML file a `file:` URI of this computer names, with the URI's
/// query and fragment. A URI that names another computer has no page here.
pub fn page_of(uri: &str) -> Option<Url> {
    use olo_xdg::open::Target;

    if !is_file_uri(uri) {
        return None;
    }
    let Target::Path(path) = Target::parse(uri) else { return None };
    page_with(&path, &uri[uri.find(['?', '#']).unwrap_or(uri.len())..])
}

/// The page named in the address field: a web address, or an HTML file
/// on this computer. Only a person or an agent working for them writes
/// there. Use `address` for anything a page supplied.
pub fn typed(input: &str) -> Option<Url> {
    if !names_file(input) {
        return address(input);
    }
    let input = unquoted(input);
    if is_file_uri(input) {
        return page_of(input);
    }
    // A file's name can hold `#` and `?`. They start a query or a fragment
    // only after the name of an HTML file: the field shows a page's
    // address as `~/notes.html#south`, and that has to open too. The first
    // such name counts, since a fragment can end in `.html` itself.
    let end = input.match_indices(['?', '#']).map(|(at, _)| at).chain(std::iter::once(input.len())).find(|end| is_page(Path::new(&input[..*end])))?;
    let (path, tail) = input.split_at(end);
    match path.strip_prefix("~/") {
        Some(rest) => page_with(&olo_xdg::home_dir()?.join(rest.trim_start_matches('/')), tail),
        None => page_with(Path::new(path), tail),
    }
}

/// Load a tab's own address again after its page stopped or failed. A
/// local page can link to a folder or a text file, so any local file
/// already open in the tab will do.
pub fn reopen(input: &str) -> Option<Url> {
    address(input).or_else(|| Url::parse(input).ok().filter(|url| url.scheme() == "file" && url.host().is_none() && input.len() <= olo_browser_engine::MAX_ADDRESS))
}

/// Tracker opens a local URI. A second invocation can instead pass a path
/// relative to its own working directory. Keep both out of web navigation.
pub fn launch_address(input: &str, cwd: Option<&Path>) -> Option<String> {
    if is_file_uri(input) {
        return page_of(input).map(String::from);
    }
    let path = Path::new(input);
    if is_page(path) && (path.is_absolute() || !input.split('/').next()?.contains(':')) {
        return page_at(&if path.is_absolute() { path.to_owned() } else { cwd?.join(path) }).map(String::from);
    }
    if names_file(input) {
        return None;
    }
    address(input).map(String::from)
}

/// Never copy a signed query, bearer fragment or credentials into a tab
/// record. A page whose address cannot be reopened safely stays live.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct SavedUrl(String);

impl From<SavedUrl> for String {
    fn from(url: SavedUrl) -> String {
        url.0
    }
}

impl TryFrom<String> for SavedUrl {
    type Error = &'static str;

    fn try_from(url: String) -> Result<Self, Self::Error> {
        Self::new(&url).ok_or("Browser cannot restore this address")
    }
}

impl SavedUrl {
    pub fn new(input: &str) -> Option<Self> {
        if input.len() > 2048 {
            return None;
        }
        let url = reopen(input)?;
        if url.as_str() != input || url.query().is_some() || url.fragment().is_some() {
            return None;
        }
        let sensitive = |segment: &str| {
            segment.len() > 64
                || segment.contains(['=', ';', '@'])
                || (segment.len() > 24 && segment.chars().any(|c| c.is_ascii_digit()) && segment.chars().any(|c| c.is_ascii_alphabetic()))
                || matches!(segment.to_ascii_lowercase().as_str(), "auth" | "oauth" | "oauth2" | "sso" | "token" | "verify" | "reset" | "invite" | "callback" | "activate")
        };
        if url.scheme() == "file" {
            // Validate escapes and check the name as written. The digits
            // in %20 and %23 belong to a space and a number sign.
            let path = olo_xdg::open::file_uri_path(input)?;
            if path.iter().any(|name| sensitive(&name.to_string_lossy())) {
                return None;
            }
        } else if url.path_segments()?.any(sensitive) {
            return None;
        }
        Some(Self(url.into()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn origin(&self) -> String {
        if self.0.starts_with("file:") {
            return LOCAL_HISTORY.to_owned();
        }
        Url::parse(&self.0).expect("validated saved address").origin().ascii_serialization()
    }
}

/// Clear History groups local visits together. A file has no site
/// origin for permissions, cookies or passwords.
pub const LOCAL_HISTORY: &str = "file://";

#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct Entry {
    pub url: SavedUrl,
    pub x: i32,
    pub y: i32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Typeface {
    #[default]
    Page,
    Serif,
    Sans,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reading {
    pub font: Typeface,
    pub larger: bool,
    pub spacing: bool,
}

impl Reading {
    /// WebContent builds the user style from these choices. No page can
    /// supply a style sheet or request a font by name through this command.
    pub fn flags(self) -> u8 {
        let font = match self.font {
            Typeface::Page => 0,
            Typeface::Serif => 1,
            Typeface::Sans => 2,
        };
        font | (u8::from(self.larger) << 2) | (u8::from(self.spacing) << 3)
    }
}

#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct Record {
    pub tab: u64,
    pub title: String,
    pub pinned: bool,
    pub keep_awake: bool,
    pub zoom: f64,
    #[serde(default)]
    pub reading: Reading,
    pub entries: Vec<Entry>,
    pub at: usize,
}

impl Record {
    pub fn blank(tab: u64) -> Self {
        Self { tab, title: String::new(), pinned: false, keep_awake: false, zoom: 1., reading: Reading::default(), entries: Vec::new(), at: 0 }
    }

    pub fn address(&self) -> Option<&str> {
        self.entries.get(self.at).map(|entry| entry.url.as_str())
    }

    pub fn set_history(&mut self, entries: Vec<olo_browser_engine::HistoryEntry>, at: usize) {
        self.entries.clear();
        self.at = 0;
        if at >= entries.len() {
            return;
        }
        for (i, entry) in entries.into_iter().enumerate() {
            let Some(url) = entry.url.as_deref().and_then(SavedUrl::new) else {
                if i == at {
                    self.entries.clear();
                    self.at = 0;
                    return;
                }
                continue;
            };
            if i == at {
                self.at = self.entries.len();
            }
            self.entries.push(Entry { url, x: entry.x.max(0), y: entry.y.max(0) });
        }
        if self.entries.len() > MAX_ENTRIES {
            let start = self.at.saturating_sub(MAX_ENTRIES - 1);
            self.entries.drain(..start);
            self.at -= start;
            self.entries.truncate(MAX_ENTRIES);
        }
    }

    pub fn durable(&self) -> Self {
        if self.address().is_none() {
            return Self { pinned: self.pinned, ..Self::blank(self.tab) };
        }
        let mut record = self.clone();
        record.title = clean_title(&self.title);
        record
    }
}

pub fn clean_title(title: &str) -> String {
    title.chars().filter(|ch| !ch.is_control() && !matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')).take(240).collect()
}

#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct Window {
    pub window: u64,
    pub selected: usize,
    pub tabs: Vec<Record>,
}

impl Window {
    fn empty_start_page(&self) -> bool {
        matches!(self.tabs.as_slice(), [tab] if !tab.pinned && tab.entries.is_empty())
    }

    pub fn valid(&self) -> bool {
        let mut unique = HashSet::new();
        self.window > 0
            && self.window <= i64::MAX as u64
            && self.tabs.len() <= MAX_TABS
            && self.selected < self.tabs.len()
            && self.tabs.iter().all(|t| {
                t.tab > 0
                    && unique.insert(t.tab)
                    && t.title.len() <= 1024
                    && t.title == clean_title(&t.title)
                    && t.entries.len() <= MAX_ENTRIES
                    && t.at < t.entries.len().max(1)
                    && t.entries.iter().all(|e| e.x >= 0 && e.y >= 0)
                    && (0.25..=5.).contains(&t.zoom)
            })
    }
}

#[derive(Clone)]
pub struct Place {
    pub url: SavedUrl,
    pub title: String,
    pub folder: String,
    pub visited: i64,
}

#[derive(Default)]
pub struct Library {
    pub bookmarks: Vec<Place>,
    pub username_fields: std::collections::HashSet<(String, Vec<u8>)>,
    pub recent: Vec<Place>,
    pub previous: Vec<Window>,
    pub interrupted: bool,
}

pub enum Edit {
    LearnUsername { origin: String, digest: Vec<u8> },
    Visit { url: SavedUrl, title: String },
    Title { url: SavedUrl, title: String },
    Bookmark { url: SavedUrl, title: String, folder: Option<String> },
    Forget { origin: Option<String>, since: i64 },
    Remove(SavedUrl),
    Dismiss,
    Resumed(u64),
}

#[derive(Default)]
struct Pending {
    windows: HashMap<u64, Option<Window>>,
    edits: Vec<Edit>,
    done: bool,
}

#[derive(Default)]
struct Queue {
    pending: Mutex<Pending>,
    wake: Condvar,
    failure: OnceLock<String>,
}

impl Queue {
    fn push(&self, change: impl FnOnce(&mut Pending)) {
        let mut pending = self.pending.lock().unwrap();
        if self.failure.get().is_some() {
            return;
        }
        change(&mut pending);
        drop(pending);
        self.wake.notify_one();
    }

    fn fail(&self, error: String) {
        // The worker has stopped. Keep the reason for the next edit and
        // release visits and snapshots that arrived during the failed write.
        let _ = self.failure.set(error);
        let abandoned = std::mem::take(&mut *self.pending.lock().unwrap());
        drop(abandoned);
    }

    fn finish(&self) {
        self.pending.lock().unwrap().done = true;
        self.wake.notify_one();
    }

    fn next(&self) -> Pending {
        let lock = self.pending.lock().unwrap();
        let mut lock = self.wake.wait_while(lock, |p| p.windows.is_empty() && p.edits.is_empty() && !p.done).unwrap();
        let mut batch = std::mem::take(&mut *lock);
        drop(lock);
        // A Start Page can replace a saved page under the same window ID.
        // Keep the deletion in the batch so that page won't return on launch.
        for window in batch.windows.values_mut() {
            window.take_if(|w| w.empty_start_page());
        }
        batch
    }
}

struct Owner {
    queue: Arc<Queue>,
}

impl Drop for Owner {
    fn drop(&mut self) {
        self.queue.finish();
    }
}

/// Checkpoints replace older pending checkpoints for the same window.
/// History and bookmark edits retain the order in which the user made them.
#[derive(Clone)]
pub struct Store(Arc<Owner>);

/// Closing the last window of one profile must not stall the others
/// during a SQLite checkpoint. Only a new writer for that same profile
/// and the application on exit need to wait for it.
#[derive(Default)]
pub struct Writers(HashMap<Id, (Arc<Queue>, thread::JoinHandle<()>)>);

impl Writers {
    pub fn open(&mut self, folder: Arc<Folder>, notify: impl Fn(Option<Library>) + Send + 'static) -> Store {
        self.0.retain(|_, (_, worker)| !worker.is_finished());
        let id = folder.id.clone();
        let previous = self.0.remove(&id);
        let queue = Arc::new(Queue::default());
        let rx = queue.clone();
        let worker = thread::Builder::new().name("Browser history".into()).spawn(move || {
            if let Some((_, previous)) = previous {
                let _ = previous.join();
            }
            if let Err(error) = run(&folder.root, &rx, |library| notify(Some(library))) {
                rx.fail(error.to_string());
                notify(None);
            }
        });
        match worker {
            Ok(worker) => {
                self.0.insert(id, (queue.clone(), worker));
            }
            Err(error) => queue.fail(error.to_string()),
        }
        Store(Arc::new(Owner { queue }))
    }
}

impl Drop for Writers {
    fn drop(&mut self) {
        for (_, (queue, worker)) in self.0.drain() {
            queue.finish();
            let _ = worker.join();
        }
    }
}

impl Store {
    pub fn failure(&self) -> Option<&str> {
        self.0.queue.failure.get().map(String::as_str)
    }

    pub fn checkpoint(&self, id: u64, window: Option<Window>) {
        self.0.queue.push(|pending| {
            pending.windows.insert(id, window);
        });
    }

    pub fn edit(&self, action: Edit) {
        self.0.queue.push(|pending| pending.edits.push(action));
    }
}

/// Ask before joining the writers or after leaving them. Every copy holds
/// SQLite's write transaction across the check and the change to the run
/// record. Each writer keeps a shared lock until its final transaction.
fn no_writers(file: &File) -> std::io::Result<bool> {
    match file.try_lock() {
        Ok(()) => {
            file.unlock()?;
            Ok(true)
        }
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

// On a new database, switching to WAL upgrades a read lock. If another
// opener has already reserved the writer slot, SQLite returns BUSY without
// calling its busy handler. Wait for that slot in a fresh transaction,
// then retry the mode change outside it, all within the usual write limit.
fn enable_wal(db: &mut Connection) -> rusqlite::Result<()> {
    let deadline = Instant::now() + WRITE_WAIT;
    while let Err(error) = db.execute_batch("PRAGMA journal_mode=WAL;") {
        if error.sqlite_error_code() != Some(rusqlite::ErrorCode::DatabaseBusy) || Instant::now() >= deadline {
            return Err(error);
        }
        db.busy_timeout(deadline.saturating_duration_since(Instant::now()))?;
        db.transaction_with_behavior(TransactionBehavior::Immediate)?.rollback()?;
        db.busy_timeout(deadline.saturating_duration_since(Instant::now()))?;
    }
    db.busy_timeout(WRITE_WAIT)
}

fn run(root: &Path, queue: &Queue, mut notify: impl FnMut(Library)) -> Result<(), Box<dyn std::error::Error>> {
    let path = root.join("Library.sqlite");
    let mut initial = path.try_exists()?;
    let mut pending = if initial {
        Pending::default()
    } else {
        notify(Library::default());
        // Opening and closing a Start Page needs no database or journal.
        loop {
            let batch = queue.next();
            if !batch.edits.is_empty() || batch.windows.values().any(Option::is_some) {
                break batch;
            }
            if batch.done {
                return Ok(());
            }
        }
    };
    DirBuilder::new().recursive(true).mode(0o700).create(root)?;
    let mut db = Connection::open(path)?;
    db.busy_timeout(WRITE_WAIT)?;
    let version: i64 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if version > 1 {
        return Err(olo_kit::words::tr("This library needs a newer version of Browser.").into());
    }
    enable_wal(&mut db)?;
    db.execute_batch(
        "PRAGMA secure_delete=ON;
         PRAGMA trusted_schema=OFF;
         PRAGMA cache_size=-4096;
         PRAGMA journal_size_limit=8388608;",
    )?;
    let size: i64 = db.pragma_query_value(None, "page_size", |row| row.get(0))?;
    db.pragma_update(None, "wal_autocheckpoint", (8 * 1024 * 1024 / size).max(1))?;
    // Lock a separate file. Closing a second descriptor for the database
    // itself would release SQLite's process locks.
    let flags = rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK | rustix::fs::OFlags::NOCTTY;
    let writers = File::options().read(true).write(true).create(true).truncate(false).mode(0o600).custom_flags(flags.bits() as i32).open(root.join("Library.writers"))?;
    if !writers.metadata()?.is_file() {
        return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput).into());
    }
    let setup = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let first = no_writers(&writers)?;
    writers.try_lock_shared()?;
    setup.execute_batch(
        "CREATE TABLE IF NOT EXISTS visits(url TEXT PRIMARY KEY, origin TEXT NOT NULL, title TEXT NOT NULL, visited INTEGER NOT NULL);
         CREATE INDEX IF NOT EXISTS by_time ON visits(visited DESC);
         CREATE TABLE IF NOT EXISTS usernames(origin TEXT NOT NULL, digest BLOB NOT NULL, learned INTEGER NOT NULL, PRIMARY KEY(origin,digest));
         CREATE TABLE IF NOT EXISTS marks(url TEXT PRIMARY KEY, title TEXT NOT NULL, folder TEXT NOT NULL);
         CREATE TABLE IF NOT EXISTS windows(id INTEGER PRIMARY KEY, state TEXT NOT NULL);
         CREATE TABLE IF NOT EXISTS current_windows(id INTEGER PRIMARY KEY, held INTEGER NOT NULL);
         CREATE TABLE IF NOT EXISTS run(only_row INTEGER PRIMARY KEY CHECK(only_row=1), running INTEGER NOT NULL);
         PRAGMA user_version=1;",
    )?;
    let mut interrupted = false;
    let mut previous = Vec::new();
    if first {
        setup.execute("DELETE FROM current_windows", [])?;
        interrupted = setup.query_row("SELECT running FROM run", [], |row| row.get(0)).optional()?.unwrap_or(false);
        setup.execute("INSERT OR REPLACE INTO run VALUES(1,1)", [])?;
        previous = setup
            .prepare("SELECT state FROM windows ORDER BY id LIMIT 64")?
            .query_map([], |row| row.get::<_, String>(0))?
            .filter_map(Result::ok)
            .filter_map(|text| serde_json::from_str::<Window>(&text).ok())
            .filter(|w| w.valid() && !w.empty_start_page())
            .collect();
    }
    setup.commit()?;
    let mut owned = HashMap::new();
    let mut replaced = false;
    loop {
        let refresh = initial || !pending.edits.is_empty();
        let txn = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Whichever copy saves first replaces the previous session.
        // Keep this run's windows even if their writer has already quit.
        if !replaced && (pending.windows.values().any(Option::is_some) || pending.edits.iter().any(|e| matches!(e, Edit::Resumed(_) | Edit::Dismiss))) {
            txn.execute("DELETE FROM windows WHERE id NOT IN (SELECT id FROM current_windows)", [])?;
            replaced = true;
        }
        for edit in pending.edits {
            match edit {
                Edit::LearnUsername { origin, digest } => {
                    txn.execute("INSERT OR REPLACE INTO usernames VALUES(?1,?2,unixepoch())", params![origin, digest])?;
                    txn.execute("DELETE FROM usernames WHERE rowid IN (SELECT rowid FROM usernames ORDER BY learned DESC, rowid DESC LIMIT -1 OFFSET 1024)", [])?;
                }
                Edit::Visit { url, title } => {
                    txn.execute("INSERT OR REPLACE INTO visits VALUES(?1,?2,?3,unixepoch())", params![url.as_str(), url.origin(), clean_title(&title)])?;
                }
                Edit::Title { url, title } => {
                    // A tab that changes its title after Clear History
                    // must not recreate the visit or change its date.
                    txn.execute("UPDATE visits SET title=?2 WHERE url=?1", params![url.as_str(), clean_title(&title)])?;
                }
                Edit::Bookmark { url, title, folder } => match folder {
                    Some(folder) => {
                        txn.execute("INSERT OR REPLACE INTO marks VALUES(?1,?2,?3)", params![url.as_str(), clean_title(&title), clean_title(&folder)])?;
                    }
                    None => {
                        txn.execute("DELETE FROM marks WHERE url=?1", [url.as_str()])?;
                    }
                },
                Edit::Forget { origin, since } => {
                    txn.execute("DELETE FROM usernames WHERE (?1 IS NULL OR origin=?1) AND learned>=?2", params![origin, since])?;
                    txn.execute("DELETE FROM visits WHERE (?1 IS NULL OR origin=?1) AND visited>=?2", params![origin, since])?;
                }
                Edit::Remove(url) => {
                    txn.execute("DELETE FROM visits WHERE url=?1", [url.as_str()])?;
                }
                Edit::Resumed(id) => {
                    if let Some(index) = previous.iter().position(|w| w.window == id) {
                        let window = previous.remove(index);
                        pending.windows.entry(id).or_insert(Some(window));
                    }
                    interrupted &= !previous.is_empty();
                }
                Edit::Dismiss => {
                    previous.clear();
                    interrupted = false;
                }
            }
        }
        for (id, window) in pending.windows {
            if let Some(mut window) = window {
                // A window ID can come back through an upgrade. If another
                // live copy still owns it, give this window a fresh row.
                let row = if let Some(&row) = owned.get(&id) {
                    row
                } else {
                    let mut row = i64::try_from(id)?;
                    if txn.execute("INSERT INTO current_windows VALUES(?1,1) ON CONFLICT(id) DO UPDATE SET held=1 WHERE held=0", [row])? == 0 {
                        row = txn.query_row("INSERT INTO current_windows(held) VALUES(1) RETURNING id", [], |r| r.get(0))?;
                    }
                    owned.insert(id, row);
                    row
                };
                window.window = row as u64;
                txn.execute("INSERT OR REPLACE INTO windows VALUES(?1,?2)", params![row, serde_json::to_string(&window)?])?;
            } else if let Some(row) = owned.remove(&id) {
                txn.execute("DELETE FROM current_windows WHERE id=?1", [row])?;
                txn.execute("DELETE FROM windows WHERE id=?1", [row])?;
            } else {
                txn.execute("DELETE FROM windows WHERE id=?1 AND id NOT IN (SELECT id FROM current_windows WHERE held=1)", [i64::try_from(id)?])?;
            }
        }
        if pending.done {
            for row in owned.values() {
                txn.execute("UPDATE current_windows SET held=0 WHERE id=?1", [row])?;
            }
            writers.unlock()?;
            if no_writers(&writers)? {
                // A writer that left a window held never reached its last
                // checkpoint. Keep the crash notice for the next launch.
                txn.execute("UPDATE run SET running=0 WHERE NOT EXISTS(SELECT 1 FROM current_windows WHERE held=1)", [])?;
            }
        }
        txn.commit()?;
        if pending.done {
            db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
            return Ok(());
        }
        if refresh {
            let load = |sql: &str| -> rusqlite::Result<Vec<Place>> {
                let mut stmt = db.prepare(sql)?;
                let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
                let mut places = Vec::new();
                for row in rows {
                    let (url, title, folder, visited) = row?;
                    if let Some(url) = SavedUrl::new(&url) {
                        places.push(Place { url, title, folder, visited });
                    }
                }
                Ok(places)
            };
            notify(Library {
                username_fields: db.prepare("SELECT origin,digest FROM usernames LIMIT 1024")?.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?.collect::<rusqlite::Result<_>>()?,
                bookmarks: load("SELECT url,title,folder,0 FROM marks ORDER BY folder,title")?,
                recent: load(&format!("SELECT url,title,'',visited FROM visits ORDER BY visited DESC LIMIT {MAX_RECENT}"))?,
                previous: previous.clone(),
                interrupted,
            });
        }
        initial = false;
        pending = queue.next();
    }
}

#[cfg(test)]
#[path = "../../../tools/dev/test_invocation.rs"]
mod test_invocation;

#[cfg(test)]
mod tests {
    use super::*;
    use olo_browser_engine::HistoryEntry;

    fn visit(url: &str, y: i32) -> HistoryEntry {
        HistoryEntry { url: Some(url.into()), x: 0, y }
    }

    fn open(root: &Path, pending: Pending) -> Vec<Library> {
        let queue = Arc::new(Queue::default());
        let mut events = Vec::new();
        let mut pending = Some(pending);
        run(root, &queue, |library| {
            events.push(library);
            *queue.pending.lock().unwrap() = pending.take().unwrap_or(Pending { done: true, ..Pending::default() });
        })
        .unwrap();
        events
    }

    #[test]
    fn the_start_page_saves_a_pin_and_removes_it_when_unpinned() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let save = |pinned| {
            let tab = Record { pinned, ..Record::blank(7) };
            let window = Window { window: 2, selected: 0, tabs: vec![tab] };
            open(root, Pending { windows: HashMap::from([(2, Some(window))]), done: true, ..Pending::default() })
        };
        save(false);
        assert!(!root.join("Library.sqlite").exists());
        save(true);
        let reopened = save(false);
        assert!(reopened[0].previous[0].tabs[0].pinned);
        assert!(open(root, Pending { done: true, ..Pending::default() })[0].previous.is_empty());
    }

    #[test]
    fn reopening_after_a_crash_keeps_the_selected_get_and_omits_private_metadata() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let article = "https://example.org/article";
        let token = "https://example.org/callback?code=fixture-code";
        let mut tab = Record::blank(7);
        tab.set_history(vec![visit("https://example.org/", 0), visit(token, 0), visit(article, 87)], 2);
        let mut post = Record::blank(8);
        post.title = "Unsaved order".into();
        post.set_history(vec![visit(article, 0), HistoryEntry { url: None, x: 0, y: 0 }], 1);
        let window = Window { window: 2, selected: 1, tabs: vec![post.durable(), tab.durable()] };
        open(root, Pending { windows: HashMap::from([(2, Some(window))]), done: true, ..Pending::default() });
        let db = Connection::open(root.join("Library.sqlite")).unwrap();
        let state: String = db.query_row("SELECT state FROM windows", [], |r| r.get(0)).unwrap();
        assert!(!state.contains("fixture-code") && !state.contains("Unsaved order"));
        db.execute("UPDATE run SET running=1", []).unwrap();
        drop(db);
        let events = open(root, Pending { edits: vec![Edit::Resumed(2)], ..Pending::default() });
        assert!(events[0].interrupted);
        let window = &events[0].previous[0];
        assert!(window.tabs[0].address().is_none());
        let tab = &window.tabs[window.selected];
        assert_eq!(tab.address(), Some(article));
        assert_eq!(tab.entries[tab.at].y, 87);
        assert_eq!(tab.at, 1);
        assert!(events[1].previous.is_empty());
        let clean = open(root, Pending { done: true, ..Pending::default() });
        assert!(!clean[0].interrupted);
        assert_eq!(clean[0].previous.len(), 1);
    }

    #[test]
    fn a_second_opener_during_library_creation_keeps_its_first_bookmark() {
        use std::{sync::mpsc, time::Duration};
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        // A new SQLite file uses a rollback journal. Hold the writer slot
        // that another Browser needs to switch this library to WAL.
        let first = Connection::open(root.join("Library.sqlite")).unwrap();
        first.execute_batch("BEGIN IMMEDIATE").unwrap();
        let queue = Queue::default();
        queue.push(|pending| {
            pending.edits.push(Edit::Bookmark { url: SavedUrl::new("https://example.org/ridge").unwrap(), title: "Ridge".into(), folder: Some(String::new()) });
            pending.done = true;
        });
        let (started, start) = mpsc::sync_channel(0);
        let (done, result) = mpsc::channel();
        let folder = root.to_owned();
        thread::spawn(move || {
            started.send(()).unwrap();
            let _ = done.send(run(&folder, &queue, |_| {}).map_err(|e| e.to_string()));
        });
        start.recv_timeout(olo_kit::lint::HANG_GUARD).unwrap();
        let early = result.recv_timeout(Duration::from_millis(250));
        first.execute_batch("COMMIT").unwrap();
        early.or_else(|_| result.recv_timeout(olo_kit::lint::HANG_GUARD)).expect("waiting for the new library").unwrap();
        let reopened = open(root, Pending { done: true, ..Pending::default() });
        assert_eq!(reopened[0].bookmarks[0].url.as_str(), "https://example.org/ridge");
    }

    #[test]
    fn a_second_browser_keeps_the_running_copys_windows_out_of_recovery() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let window = |id| {
            let mut tab = Record::blank(id);
            tab.set_history(vec![visit(&format!("https://example.org/{id}"), 0)], 0);
            (id, Some(Window { window: id, selected: 0, tabs: vec![tab] }))
        };
        let first = Queue::default();
        let mut next = None;
        run(root, &first, |library| {
            if library.recent.is_empty() {
                first.push(|batch| {
                    batch.windows.extend([window(1), window(2)]);
                    batch.edits.push(Edit::Visit { url: SavedUrl::new("https://example.org/1").unwrap(), title: "Ridge".into() });
                });
                return;
            }
            // Both windows are on disk and the first writer is still running.
            let second = open(root, Pending { windows: HashMap::from([window(3)]), done: true, ..Pending::default() });
            next = Some((second[0].interrupted, second[0].previous.len()));
            let db = Connection::open(root.join("Library.sqlite")).unwrap();
            let running: bool = db.query_row("SELECT running FROM run", [], |row| row.get(0)).unwrap();
            assert!(running, "a crash now would be mistaken for a clean exit");
            first.finish();
        })
        .unwrap();
        let again = open(root, Pending { done: true, ..Pending::default() });
        let kept: Vec<_> = again[0].previous.iter().map(|w| w.window).collect();
        assert_eq!((next, kept), (Some((false, 0)), vec![1, 2, 3]));
        assert!(!again[0].interrupted);
    }

    #[test]
    fn restoring_an_older_session_after_another_copy_saves_keeps_both_windows() {
        use std::{sync::mpsc, time::Duration};
        const GUARD: Duration = Duration::from_secs(15);
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        // The original version 1 tables, left by a Browser that stopped.
        let db = Connection::open(root.join("Library.sqlite")).unwrap();
        db.execute_batch(
            r#"PRAGMA user_version=1;
               CREATE TABLE windows(id INTEGER PRIMARY KEY, state TEXT NOT NULL);
               CREATE TABLE run(only_row INTEGER PRIMARY KEY CHECK(only_row=1), running INTEGER NOT NULL);
               INSERT INTO run VALUES(1,1);
               INSERT INTO windows VALUES(1,'{"window":1,"selected":0,"tabs":[{"tab":8,"title":"North","pinned":true,"keep_awake":false,"zoom":1.0,"entries":[{"url":"https://example.org/north","x":0,"y":53}],"at":0}]}');"#,
        ).unwrap();
        drop(db);
        let start = || {
            let queue = Arc::new(Queue::default());
            let store = Store(Arc::new(Owner { queue: queue.clone() }));
            let (send, updates) = mpsc::channel();
            let (end, ended) = mpsc::channel();
            let path = root.to_owned();
            thread::spawn(move || {
                let result = run(&path, &queue, |library| {
                    let _ = send.send(library);
                });
                let _ = end.send(result.map_err(|e| e.to_string()));
            });
            let initial = updates.recv_timeout(GUARD).expect("waiting for Browser to read the library");
            (store, initial, updates, ended)
        };
        let (one, recovery, refreshed, first_done) = start();
        assert!(recovery.interrupted);
        assert_eq!(recovery.previous[0].tabs[0].entries[0].y, 53);
        let (two, fresh, saved, second_done) = start();
        assert!(!fresh.interrupted && fresh.previous.is_empty());
        // The second copy saves first and uses the same window ID.
        let mut tab = Record::blank(9);
        tab.set_history(vec![visit("https://example.org/south", 0)], 0);
        two.checkpoint(1, Some(Window { window: 1, selected: 0, tabs: vec![tab] }));
        two.edit(Edit::Bookmark { url: SavedUrl::new("https://example.org/south").unwrap(), title: "South".into(), folder: Some(String::new()) });
        saved.recv_timeout(GUARD).expect("waiting for the second copy to save");
        one.edit(Edit::Resumed(1));
        let restored = refreshed.recv_timeout(GUARD).expect("waiting for the first copy to restore");
        assert!(restored.previous.is_empty());
        assert_eq!(restored.bookmarks[0].title, "South");
        drop(one);
        drop(two);
        for ended in [first_done, second_done] {
            ended.recv_timeout(GUARD).expect("waiting for both copies to shut down").unwrap();
        }
        let previous = open(root, Pending { done: true, ..Pending::default() }).remove(0);
        assert!(!previous.interrupted);
        assert_eq!(previous.previous.len(), 2);
        assert_ne!(previous.previous[0].window, previous.previous[1].window);
        let mut pages: Vec<_> = previous.previous.iter().map(|window| window.tabs[0].address().unwrap()).collect();
        pages.sort_unstable();
        assert_eq!(pages, ["https://example.org/north", "https://example.org/south"]);
    }

    #[test]
    fn a_clean_exit_does_not_hide_another_browsers_crash() {
        use std::process::{Command, Stdio};
        const TEST: &str = "session::tests::a_clean_exit_does_not_hide_another_browsers_crash";
        let invocation = test_invocation::Invocation { marker: "OLO_BROWSER_TEST_WRITER", test: TEST, args: &["--exact", TEST, "--nocapture"] };
        let queue = Queue::default();
        if invocation.is_child() {
            run(Path::new("."), &queue, |library| {
                if !library.recent.is_empty() {
                    // Exit after SQLite commits, before the writer can close the session.
                    std::process::exit(42);
                }
                let page = "https://example.org/field";
                let mut tab = Record::blank(9);
                tab.set_history(vec![visit(page, 81)], 0);
                queue.push(|pending| {
                    pending.windows.insert(7, Some(Window { window: 7, selected: 0, tabs: vec![tab] }));
                    pending.edits.push(Edit::Visit { url: SavedUrl::new(page).unwrap(), title: "Field".into() });
                });
            })
            .unwrap();
            panic!("the writer did not reach its checkpoint");
        }
        let root = tempfile::tempdir().unwrap();
        open(root.path(), Pending { edits: vec![Edit::Dismiss], done: true, ..Pending::default() });
        run(root.path(), &queue, |_| {
            let mut cmd = Command::new(std::env::current_exe().unwrap());
            invocation.prepare(cmd.env_clear()).current_dir(root.path()).env("HOME", root.path()).env("TMPDIR", root.path()).env("XDG_RUNTIME_DIR", root.path());
            let child = cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
            let ended = olo_kit::lint::follow(child, olo_kit::lint::HANG_GUARD, |_| {}).unwrap();
            assert_eq!(ended.status.code(), Some(42), "{ended:?}");
            queue.finish();
        })
        .unwrap();
        let recovered = open(root.path(), Pending { edits: vec![Edit::Resumed(7)], done: true, ..Pending::default() });
        assert!(recovered[0].interrupted);
        assert_eq!(recovered[0].previous[0].tabs[0].entries[0].y, 81);
        assert!(!open(root.path(), Pending { done: true, ..Pending::default() })[0].interrupted);
    }

    #[test]
    fn a_new_session_replaces_older_windows_beyond_the_recovery_list() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let window = |id| (id, Some(Window { window: id, selected: 0, tabs: vec![Record { pinned: true, ..Record::blank(id) }] }));
        let old = || Pending { windows: (1..=70).map(window).collect(), done: true, ..Pending::default() };
        let quit = || Pending { done: true, ..Pending::default() };
        open(root, old());
        assert_eq!(open(root, quit())[0].previous.len(), 64);
        open(root, Pending { windows: HashMap::from([window(99)]), ..quit() });
        let reopened = open(root, quit());
        assert_eq!(reopened[0].previous.iter().map(|w| w.window).collect::<Vec<_>>(), [99]);

        open(root, old());
        open(root, Pending { windows: HashMap::from([window(99)]), edits: vec![Edit::Resumed(2)], ..quit() });
        let reopened = open(root, quit());
        assert_eq!(reopened[0].previous.iter().map(|w| w.window).collect::<Vec<_>>(), [2, 99]);

        open(root, old());
        open(root, Pending { edits: vec![Edit::Dismiss], ..quit() });
        assert!(open(root, quit())[0].previous.is_empty());
    }

    #[test]
    fn clearing_recent_visits_at_one_origin_keeps_older_visits_bookmarks_and_other_sites() {
        let temp = tempfile::tempdir().unwrap();
        let a = SavedUrl::new("https://example.org/").unwrap();
        let b = SavedUrl::new("https://else.example/").unwrap();
        let earlier = SavedUrl::new("https://example.org/earlier").unwrap();
        let saved = vec![Edit::Visit { url: earlier.clone(), title: "Before".into() }, Edit::LearnUsername { origin: earlier.origin(), digest: vec![1; 32] }];
        open(temp.path(), Pending { edits: saved, done: true, ..Pending::default() });
        let db = Connection::open(temp.path().join("Library.sqlite")).unwrap();
        db.execute_batch("UPDATE visits SET visited=1; UPDATE usernames SET learned=1;").unwrap();
        drop(db);
        let edit = vec![
            Edit::Visit { url: a.clone(), title: "One".into() },
            Edit::LearnUsername { origin: a.origin(), digest: vec![2; 32] },
            Edit::Visit { url: b.clone(), title: "Two".into() },
            Edit::Bookmark { url: a.clone(), title: "Keep".into(), folder: Some("Research".into()) },
            Edit::Title { url: earlier.clone(), title: "Still here".into() },
            Edit::Forget { origin: Some(a.origin()), since: 2 },
            Edit::Title { url: a.clone(), title: "Updated after clearing".into() },
        ];
        open(temp.path(), Pending { edits: edit, done: true, ..Pending::default() });
        let library = open(temp.path(), Pending { done: true, ..Pending::default() }).pop().unwrap();
        assert_eq!(library.bookmarks.len(), 1);
        assert_eq!(library.bookmarks[0].url, a);
        assert_eq!(library.recent.len(), 2);
        assert_eq!(library.recent[0].url, b);
        assert_eq!(library.recent[1].url, earlier);
        assert_eq!(library.recent[1].title, "Still here");
        assert_eq!(library.username_fields, HashSet::from([(a.origin(), vec![1; 32])]));
        open(temp.path(), Pending { edits: vec![Edit::Forget { origin: None, since: 0 }], done: true, ..Pending::default() });
        let cleared = open(temp.path(), Pending { done: true, ..Pending::default() }).pop().unwrap();
        assert!(cleared.recent.is_empty() && cleared.username_fields.is_empty());
        assert_eq!(cleared.bookmarks[0].url, a);
    }

    #[test]
    fn an_older_library_keeps_local_pages_in_tabs_history_and_bookmarks_after_restart() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        // A profile from before the reading preferences and writer table.
        let db = Connection::open(root.join("Library.sqlite")).unwrap();
        db.execute_batch(r#"CREATE TABLE windows(id INTEGER PRIMARY KEY, state TEXT NOT NULL);
            INSERT INTO windows VALUES(1,'{"window":1,"selected":0,"tabs":[{"tab":7,"title":"Charts","pinned":true,"keep_awake":false,"zoom":1.25,"entries":[{"url":"https://example.org/charts","x":0,"y":9}],"at":0}]}');
            PRAGMA user_version=1;"#).unwrap();
        drop(db);
        let quit = || Pending { done: true, ..Default::default() };
        let mut window = open(root, quit())[0].previous[0].clone();
        let old = "https://example.org/charts";
        let page = "file:///srv/Field%20notes/Ridge%20%231%3F.html";
        let next = "file:///srv/field.xhtml";
        let tab = &mut window.tabs[0];
        assert_eq!(tab.address(), Some(old));
        let mut entries = vec![visit(old, 9), visit(page, 147)];
        for refused in ["file://elsewhere/ridge.html", "file:///srv/%00.html", "file:///srv/bad%zz.html", "file:///srv/a.html?token=secret", "file:///srv/a.html#secret", "about:blank"] {
            entries.push(visit(refused, 0));
        }
        entries.push(visit(next, 30));
        tab.set_history(entries, 1);
        assert_eq!(tab.address(), Some(page));
        let url = tab.entries[tab.at].url.clone();
        let edits = vec![
            Edit::Visit { url: SavedUrl::new(old).unwrap(), title: "Charts".into() },
            Edit::Visit { url: url.clone(), title: "Ridge".into() },
            Edit::Bookmark { url: url.clone(), title: "Ridge".into(), folder: Some("Reports".into()) },
        ];
        open(root, Pending { windows: HashMap::from([(1, Some(window))]), edits, ..quit() });
        let reopened = open(root, Pending { edits: vec![Edit::Forget { origin: Some(url.origin()), since: 0 }], ..quit() });
        let tab = &reopened[0].previous[0].tabs[0];
        assert!(tab.pinned && tab.zoom == 1.25);
        assert_eq!(tab.address(), Some(page));
        assert_eq!(tab.entries.iter().map(|e| (e.url.as_str(), e.y)).collect::<Vec<_>>(), [(old, 9), (page, 147), (next, 30)]);
        assert!(reopened[0].recent.iter().any(|p| p.url == url));
        let clean = open(root, quit());
        assert_eq!(clean[0].recent.iter().map(|p| p.url.as_str()).collect::<Vec<_>>(), [old]);
        assert_eq!(clean[0].bookmarks[0].url.as_str(), page);
        assert_eq!(clean[0].bookmarks[0].folder, "Reports");
    }

    #[test]
    fn a_launch_keeps_the_place_in_a_local_page() {
        let opens = |input: &str| launch_address(input, Some(Path::new("/srv/reports")));
        for (input, address) in [
            ("file:///srv/ridge.html?q=1#south", "file:///srv/ridge.html?q=1#south"),
            ("file://localhost/srv/Field%20notes/ridge.HTM#south", "file:///srv/Field%20notes/ridge.HTM#south"),
            // A path has no fragment. `#` and `?` belong to the name.
            ("/srv/Meteor #1?.html", "file:///srv/Meteor%20%231%3F.html"),
            ("ridge.html", "file:///srv/reports/ridge.html"),
            ("http://example.org/ridge.html#south", "http://example.org/ridge.html#south"),
        ] {
            assert_eq!(opens(input).as_deref(), Some(address), "{input}");
        }
        for input in ["file://other-host/srv/ridge.html", "file:///srv/notes.txt", "file:///srv/bad%zz.html", "/srv/notes.txt", "./notes.txt", "../notes.txt"] {
            assert_eq!(opens(input), None, "{input}");
        }
    }
}

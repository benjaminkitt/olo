//! Native providers for the otalk pilot. The host constructs the adapters
//! and runs each call on a worker. The interpreter sees only [Projection]
//! rows. Neither these rows nor preview edits go into the record store.
//!
//! See the [contract](../README.md) for scopes, identities and recovery.

use std::{
    collections::BTreeMap,
    fmt::Write as _,
    path::PathBuf,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use serde_json::Value;
use sha2::{Digest, Sha256};

mod fixture;
mod host;
#[cfg(test)]
mod recovery;
mod schema;
pub use fixture::{DEMO_CLOCK_MS, FREE_SOURCE, PLANNER_SOURCE, demo};
pub use host::{NativeHost, PreviewHost};
pub use schema::{Field, Schema, schemas};

pub mod calendar;
pub mod files;
pub mod mail;
pub mod tasks;

pub const API_VERSION: u16 = 1;
const MAX_ROWS: usize = 10_000;
const MAX_BYTES: usize = 8 << 20;

/// Server replies and file names can contain private text. Only these
/// errors cross the boundary to an app.
#[derive(Debug, thiserror::Error, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    #[error("The provider needs API version {API_VERSION}.")]
    Version,
    #[error("The app does not have access to this request.")]
    Denied,
    #[error("The source is unavailable. Reconnect and refresh.")]
    Unavailable,
    #[error("Open the original in its app to make that change.")]
    ReadOnly,
    #[error("The record changed. Review the current version before saving.")]
    Conflict,
    #[error("The record moved. Check the new location before continuing.")]
    Moved,
    #[error("A different record now occupies that location.")]
    Replaced,
    #[error("The record is missing.")]
    Missing,
    #[error("The provider cannot represent that value.")]
    Invalid,
    #[error("Narrow the selection and try again.")]
    Limit,
    #[error("The request was cancelled.")]
    Cancelled,
    #[error("The request timed out.")]
    Timeout,
    #[error("Wait before asking the provider again.")]
    RateLimited,
    #[error("The provider did not confirm the change. Check the original before trying again.")]
    Uncertain,
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        match e.kind() {
            std::io::ErrorKind::PermissionDenied => Self::Denied,
            std::io::ErrorKind::NotFound => Self::Missing,
            std::io::ErrorKind::AlreadyExists => Self::Conflict,
            _ => Self::Unavailable,
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// The broker supplies the authenticated caller and the active source
/// revision. Editable source cannot choose this identity.
#[derive(Clone, PartialEq, Eq)]
pub struct Principal {
    pub app: String,
    pub revision: String,
    pub layer: Option<String>,
    pub caller: String,
}

/// One approval per adapter. The adapter constructor consumes it.
pub struct Approval {
    pub principal: Principal,
    /// The host approves these field names in the source schema.
    /// None includes all fields available to this adapter.
    pub fields: Option<Vec<String>>,
    pub expires: Option<Instant>,
    pub calls_per_minute: u32,
}

#[derive(Clone)]
pub struct Request {
    principal: Principal,
    deadline: Instant,
    cancelled: Arc<AtomicBool>,
    progress: Option<Arc<dyn Fn(usize) + Send + Sync>>,
}

impl Request {
    pub fn new(principal: &Principal, timeout: Duration) -> Self {
        let now = Instant::now();
        Self { principal: principal.clone(), deadline: now.checked_add(timeout).unwrap_or(now), cancelled: Arc::default(), progress: None }
    }

    /// The callback runs on the worker. It receives a count of authorized
    /// entries to post to the window, without any field values.
    pub fn with_progress(mut self, post: impl Fn(usize) + Send + Sync + 'static) -> Self {
        self.progress = Some(Arc::new(post));
        self
    }

    fn progress(&self, count: usize) {
        if let Some(post) = &self.progress
            && count != 0
            && (count == 1 || count.is_multiple_of(128))
        {
            post(count);
        }
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    fn check(&self) -> Result<()> {
        if self.cancelled.load(Ordering::Acquire) {
            Err(Error::Cancelled)
        } else if Instant::now() >= self.deadline {
            Err(Error::Timeout)
        } else {
            Ok(())
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Task,
    Document,
    Meeting,
    Busy,
    Message,
    Draft,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::Task => "ToDo",
            Self::Document => "Document",
            Self::Meeting => "Meeting",
            Self::Busy => "Busy",
            Self::Message => "Message",
            Self::Draft => "Draft",
        }
    }

    fn fields(self) -> &'static [&'static str] {
        match self {
            Self::Task => &["title", "list", "section", "order", "notes", "status", "due", "reminder", "attachments"],
            Self::Document => &["name", "bytes"],
            Self::Meeting => &["title", "start", "end", "timeKind", "startsAt", "endsAt"],
            Self::Busy => &["start", "end"],
            Self::Message => &["subject", "date", "sender", "mailbox", "conversation", "read", "offline", "partial"],
            Self::Draft => &[],
        }
    }
}

struct Listener(Box<dyn Fn(&'static str) + Send + Sync>);

/// Keep this handle while a window needs updates. Each callback carries
/// only a kind name. Query the projection again to read current values.
pub struct Subscription {
    _listener: Arc<Listener>,
}

#[derive(Clone, Default)]
struct Snapshot {
    rows: Arc<Vec<Row>>,
    bytes: usize,
    moves: Option<Arc<calendar::Moves>>,
}

struct State {
    window: Instant,
    calls: u32,
    current: Snapshot,
    copies: BTreeMap<u64, Snapshot>,
    next: u64,
    expiry: Option<olo_app::Task<()>>,
    watch: Option<olo_watch::Watch>,
    listeners: Vec<Weak<Listener>>,
}

struct Permission {
    approval: Approval,
    kind: Kind,
    writable: bool,
    valid: bool,
    running: AtomicBool,
    state: Mutex<Option<State>>,
}

/// The only copy of an adapter's published rows lives behind its grant.
/// Revocation clears every projection and stops the watch.
#[derive(Clone)]
pub struct Grant(Arc<Permission>);

impl Grant {
    fn new(approval: Approval, kind: Kind, writable: bool) -> Self {
        let state = State { window: Instant::now(), calls: 0, current: Snapshot::default(), copies: BTreeMap::new(), next: 0, watch: None, expiry: None, listeners: Vec::new() };
        let deadline = approval.expires;
        let valid = approval.fields.as_ref().is_none_or(|fields| fields.iter().all(|field| kind.fields().contains(&field.as_str())));
        let grant = Self(Arc::new(Permission { approval, kind, writable, valid, running: AtomicBool::new(false), state: Mutex::new(Some(state)) }));
        if let Some(at) = deadline {
            let weak = Arc::downgrade(&grant.0);
            let expiry = olo_app::pool::spawn(async move {
                async_io::Timer::at(at).await;
                if let Some(owner) = weak.upgrade() {
                    Grant(owner).revoke();
                }
            });
            let _ = grant.access(|s| s.expiry = Some(expiry));
        }
        grant
    }

    /// Run one operation at a time per source. A window can cancel the
    /// request while its worker is waiting for the native engine. Delivery
    /// runs on the worker so the callback can post a message to the looper.
    pub fn dispatch<T: Send + 'static>(&self, request: &Request, work: impl FnOnce(&Request) -> Result<T> + Send + 'static, deliver: impl FnOnce(Result<T>) + Send + 'static) -> Result<()> {
        self.check(request)?;
        if self.0.running.swap(true, Ordering::AcqRel) {
            return Err(Error::RateLimited);
        }
        let grant = self.clone();
        let request = request.clone();
        olo_app::pool::run(move || {
            let result = grant.check(&request).and_then(|_| work(&request));
            grant.0.running.store(false, Ordering::Release);
            // A receipt contains no message data. After submission a
            // cancellation cannot turn an SMTP outcome into a safe retry.
            let receipt = grant.0.kind == Kind::Draft && std::any::TypeId::of::<T>() == std::any::TypeId::of::<mail::Delivery>();
            match result {
                Ok(_) if receipt => deliver(result),
                Err(Error::Uncertain) => deliver(result),
                _ => deliver(grant.check(&request).and(result)),
            }
        })
        .detach();
        Ok(())
    }

    pub fn revoke(&self) {
        let old = self.0.state.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(state) = old {
            let State { listeners, .. } = state;
            self.notify(listeners);
        }
    }

    fn notify(&self, listeners: Vec<Weak<Listener>>) {
        for listener in listeners.into_iter().filter_map(|listener| listener.upgrade()) {
            (listener.0)(self.0.kind.name());
        }
    }

    fn allows(&self, field: &str) -> bool {
        self.0.kind.fields().contains(&field) && self.0.approval.fields.as_ref().is_none_or(|names| names.iter().any(|name| name == field))
    }

    fn access<T>(&self, f: impl FnOnce(&mut State) -> T) -> Result<T> {
        if self.0.approval.expires.is_some_and(|t| Instant::now() >= t) {
            self.revoke();
        }
        let mut state = self.0.state.lock().map_err(|_| Error::Unavailable)?;
        state.as_mut().map(f).ok_or(Error::Denied)
    }

    fn check(&self, request: &Request) -> Result<()> {
        request.check()?;
        if request.principal != self.0.approval.principal || !self.0.valid {
            return Err(Error::Denied);
        }
        self.access(|_| ())
    }

    fn begin(&self, request: &Request) -> Result<()> {
        self.check(request)?;
        self.access(|state| {
            let now = Instant::now();
            if now.duration_since(state.window) >= Duration::from_secs(60) {
                state.calls = 0;
                state.window = now;
            }
            if state.calls >= self.0.approval.calls_per_minute {
                return Err(Error::RateLimited);
            }
            state.calls += 1;
            Ok(())
        })?
    }

    fn writing(&self, request: &Request) -> Result<()> {
        self.begin(request)?;
        if !self.0.writable {
            return Err(Error::ReadOnly);
        }
        Ok(())
    }

    fn refresh<T>(&self, request: &Request, load: impl FnOnce() -> Result<T>) -> Result<T> {
        self.begin(request)?;
        load().inspect_err(|_| self.invalidate())
    }

    fn restrict(&self, row: &mut Row) -> Result<()> {
        row.body.as_object_mut().ok_or(Error::Invalid)?.retain(|field, _| self.allows(field));
        Ok(())
    }

    fn prepare(&self, mut rows: Vec<Row>) -> Result<Snapshot> {
        if self.0.approval.fields.is_some() {
            for row in &mut rows {
                self.restrict(row)?;
            }
            // The original order may reveal a withheld date or title.
            rows.sort_by(|a, b| a.id.cmp(&b.id));
        }
        let bytes = bound(&rows)?;
        Ok(Snapshot { rows: Arc::new(rows), bytes, moves: None })
    }

    fn publish(&self, request: &Request, rows: Vec<Row>) -> Result<()> {
        self.publish_snapshot(request, self.prepare(rows)?)
    }

    fn publish_snapshot(&self, request: &Request, next: Snapshot) -> Result<()> {
        self.check(request)?;
        self.replace(next)?;
        self.check(request)
    }

    fn replace(&self, next: Snapshot) -> Result<()> {
        self.revise(|current| {
            if current.rows == next.rows {
                current.moves = next.moves;
                return Ok(false);
            }
            *current = next;
            Ok(true)
        })
    }

    /// Publish one change under the grant lock. Wake observers only
    /// after releasing it so a callback can safely read the new rows.
    fn revise(&self, change: impl FnOnce(&mut Snapshot) -> Result<bool>) -> Result<()> {
        let listeners = self.access(|s| -> Result<_> {
            if !change(&mut s.current)? {
                return Ok(Vec::new());
            }
            s.listeners.retain(|w| w.strong_count() > 0);
            Ok(s.listeners.clone())
        })??;
        self.notify(listeners);
        Ok(())
    }

    fn invalidate(&self) {
        let _ = self.replace(Snapshot::default());
    }

    fn watch(&self, request: &Request, paths: Vec<PathBuf>, notify: impl Fn(&[PathBuf]) + Send + Sync + 'static) -> Result<()> {
        self.begin(request)?;
        let weak = Arc::downgrade(&self.0);
        let watch = olo_watch::watch(paths.iter().cloned(), move |changed| {
            if let Some(grant) = weak.upgrade()
                && Grant(grant).access(|_| ()).is_ok()
            {
                notify(changed);
            }
        })
        .ok_or(Error::Unavailable)?;
        if paths.iter().any(|path| !watch.covers(path)) {
            return Err(Error::Unavailable);
        }
        self.check(request)?;
        self.access(|s| s.watch = Some(watch))
    }
}

/// IDs have no paths or account names. Busy intervals use only their
/// visible boundaries, so a title change cannot change the ID.
fn id(parts: impl serde::Serialize) -> String {
    let bytes = serde_json::to_vec(&parts).expect("a native provider record is serializable");
    let mut digest = String::with_capacity(64);
    for byte in Sha256::digest(bytes) {
        write!(digest, "{byte:02x}").expect("writing to a string");
    }
    digest
}

#[derive(Clone, PartialEq, Eq)]
pub struct Row {
    pub id: String,
    pub body: Value,
}

impl Row {
    fn bytes(&self) -> usize {
        self.id.len() + self.body.to_string().len()
    }
}

fn bound(rows: &[Row]) -> Result<usize> {
    if rows.len() > MAX_ROWS {
        return Err(Error::Limit);
    }
    let mut bytes = 0;
    let mut ids = std::collections::HashSet::with_capacity(rows.len());
    for r in rows {
        if !ids.insert(&r.id) {
            return Err(Error::Conflict);
        }
        bytes += r.bytes();
        if bytes > MAX_BYTES {
            return Err(Error::Limit);
        }
    }
    Ok(bytes)
}

/// A projection only answers queries about kinds explicitly attached by
/// the broker. The host applies value predicates to the returned fields.
#[derive(Clone)]
pub struct Projection {
    principal: Principal,
    sources: BTreeMap<&'static str, Grant>,
}

impl Projection {
    pub fn new(version: u16, principal: &Principal) -> Result<Self> {
        if version != API_VERSION {
            return Err(Error::Version);
        }
        Ok(Self { principal: principal.clone(), sources: BTreeMap::new() })
    }

    pub fn attach(&mut self, grant: &Grant) -> Result<()> {
        if grant.0.approval.principal != self.principal || grant.0.kind == Kind::Draft || !grant.0.valid {
            return Err(Error::Denied);
        }
        grant.access(|_| ())?;
        if self.sources.contains_key(grant.0.kind.name()) {
            return Err(Error::Conflict);
        }
        self.sources.insert(grant.0.kind.name(), grant.clone());
        Ok(())
    }

    pub fn revoke(&self, kind: &str) -> Result<()> {
        self.sources.get(kind).ok_or(Error::Denied)?.revoke();
        Ok(())
    }

    pub fn subscribe(&self, changed: impl Fn(&'static str) + Send + Sync + 'static) -> Result<Subscription> {
        let listener = Arc::new(Listener(Box::new(changed)));
        for grant in self.sources.values() {
            grant.access(|state| {
                state.listeners.retain(|w| w.strong_count() > 0);
                state.listeners.push(Arc::downgrade(&listener));
            })?;
        }
        Ok(Subscription { _listener: listener })
    }

    pub fn read(&self, kind: &str, id: Option<&str>, between: Option<(i64, i64)>, fields: &[&str]) -> Result<Vec<Row>> {
        self.select(kind, id, between, fields, None)
    }

    fn select(&self, kind: &str, id: Option<&str>, between: Option<(i64, i64)>, fields: &[&str], preview: Option<&Preview>) -> Result<Vec<Row>> {
        let grant = self.sources.get(kind).ok_or(Error::Denied)?;
        let schema = grant.0.kind;
        if fields.iter().any(|f| !grant.allows(f)) || (between.is_some() && (!matches!(schema, Kind::Meeting | Kind::Busy) || !grant.allows("start") || !grant.allows("end"))) {
            return Err(Error::Denied);
        }
        if between.is_some_and(|(start, end)| start >= end) {
            return Err(Error::Invalid);
        }
        let selected =
            |r: &&Row| id.is_none_or(|wanted| wanted == r.id) && between.is_none_or(|(from, to)| r.body["start"].as_i64().is_some_and(|s| s < to) && r.body["end"].as_i64().is_some_and(|e| e > from));
        let rows = match preview {
            Some(copy) => copy.0.get(kind).ok_or(Error::Denied).and_then(Slot::get).map(|s| s.rows),
            None => grant.access(|s| s.current.rows.clone()),
        };
        let result = rows.and_then(|rows| {
            let selected = rows.iter().filter(selected).cloned().collect();
            grant.access(|_| selected)
        });
        match result {
            Err(Error::Denied) => Ok(Vec::new()),
            other => other,
        }
    }

    /// The copy stays under the grant. Revocation drops its data even
    /// while an isolated preview window is still open.
    pub fn preview(&self) -> Result<Preview> {
        let mut slots = BTreeMap::new();
        for (&kind, grant) in &self.sources {
            match Slot::new(grant, None) {
                Ok(slot) => {
                    slots.insert(kind, slot);
                }
                Err(Error::Denied) => continue,
                Err(other) => return Err(other),
            }
        }
        Ok(Preview(slots))
    }
}

struct Slot {
    grant: Grant,
    key: u64,
}

impl Slot {
    fn new(grant: &Grant, from: Option<u64>) -> Result<Self> {
        grant.access(|s| {
            if s.copies.len() >= 64 {
                return Err(Error::Limit);
            }
            let copy = match from {
                Some(key) => s.copies.get(&key).ok_or(Error::Denied)?.clone(),
                None => s.current.clone(),
            };
            s.next = s.next.checked_add(1).ok_or(Error::Limit)?;
            s.copies.insert(s.next, copy);
            Ok(Self { grant: grant.clone(), key: s.next })
        })?
    }

    fn get(&self) -> Result<Snapshot> {
        self.grant.access(|s| s.copies.get(&self.key).cloned())?.ok_or(Error::Denied)
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let _ = self.grant.access(|s| s.copies.remove(&self.key));
    }
}

/// A preview can change its own copy of a task or meeting interval.
/// It holds no folder handle, calendar connection or mail transport.
pub struct Preview(BTreeMap<&'static str, Slot>);

impl Preview {
    fn fork(&self) -> Result<Self> {
        let mut copies = BTreeMap::new();
        for (&kind, slot) in &self.0 {
            match Slot::new(&slot.grant, Some(slot.key)) {
                Ok(copy) => {
                    copies.insert(kind, copy);
                }
                Err(Error::Denied) => continue,
                Err(other) => return Err(other),
            }
        }
        Ok(Self(copies))
    }

    pub fn read(&self, kind: &str) -> Result<Vec<Row>> {
        let slot = self.0.get(kind).ok_or(Error::Denied)?;
        let copy = slot.get()?.rows.as_ref().clone();
        slot.grant.access(|_| copy)
    }

    pub fn simulate(&mut self, kind: &str, id: &str, changes: &Value) -> Result<()> {
        let slot = self.0.get(kind).ok_or(Error::Denied)?;
        let grant = &slot.grant;
        let before = slot.get()?;
        let rows = &before.rows;
        if !grant.0.writable {
            return Err(Error::ReadOnly);
        }
        let index = rows.iter().position(|r| r.id == id).ok_or(Error::Missing)?;
        let mut row = rows[index].clone();
        let patch = changes.as_object().ok_or(Error::Invalid)?;
        match grant.0.kind {
            Kind::Task if !patch.is_empty() => {
                for (name, value) in patch {
                    if !matches!(name.as_str(), "title" | "notes") || !grant.allows(name) {
                        return Err(Error::ReadOnly);
                    }
                    let text = value.as_str().ok_or(Error::Invalid)?;
                    if text.contains(['\0', '\r']) || text.len() > MAX_BYTES {
                        return Err(Error::Invalid);
                    }
                    row.body[name] = value.clone();
                }
            }
            Kind::Meeting if patch.len() == 2 && patch.contains_key("start") && patch.contains_key("end") => {
                before.moves.as_ref().ok_or(Error::ReadOnly)?.simulate(&mut row, changes)?;
            }
            _ => return Err(Error::ReadOnly),
        }
        let bytes = before.bytes - rows[index].bytes() + row.bytes();
        if bytes > MAX_BYTES {
            return Err(Error::Limit);
        }
        drop(before);
        grant.access(|s| {
            let copy = s.copies.get_mut(&slot.key).ok_or(Error::Denied)?;
            Arc::make_mut(&mut copy.rows)[index] = row;
            copy.bytes = bytes;
            Ok(())
        })?
    }
}

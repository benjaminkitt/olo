//! Permissions a person chose to keep for one installed app. Windows share
//! the current choices. A host can follow changes from another process.

use std::{
    collections::BTreeMap,
    fs::{self, File, Metadata},
    io::{self, Write as _},
    os::{
        fd::AsRawFd as _,
        unix::fs::{MetadataExt as _, OpenOptionsExt as _},
    },
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, RwLock, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::SystemTime,
};

use serde::{Deserialize, Serialize};

const NAME: &str = ".remembered-access.json";
const MAX_FILE: u64 = 256 * 1024;
const MAX_KEYS: usize = 256;

fn save_error() -> String {
    crate::tr!("Couldn’t save this permission.").to_owned()
}

fn changed() -> String {
    crate::tr!("This permission changed. Review it again.").to_owned()
}

fn text(s: &str) -> bool {
    bounded_text(s, 256)
}

fn bounded_text(s: &str, limit: usize) -> bool {
    !s.is_empty() && s.len() <= limit && s.trim() == s && !s.chars().any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}' | '\u{202a}'..='\u{202e}'))
}

fn valid_grant(label: &str, receipt: Option<&str>) -> bool {
    let Some(receipt) = receipt else { return text(label) };
    // A translated label can include the full verified remote account.
    bounded_text(label, 1024) && (1..=128).contains(&receipt.len()) && receipt.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

// Match the package manifest's publisher limits. The permission book
// compares the exact publisher name and never displays it as a grant label.
fn valid_publisher(s: &str) -> bool {
    s.len() <= 256 && !s.trim().is_empty() && !s.contains(char::is_control)
}

fn key(s: &str) -> bool {
    !s.is_empty() && s.len() <= 128 && s.split(':').all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)))
}

fn require(ok: bool) -> io::Result<()> {
    if ok { Ok(()) } else { Err(io::ErrorKind::InvalidData.into()) }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Identity {
    device: u64,
    inode: u64,
    created: Option<SystemTime>,
}

impl Identity {
    fn of(meta: &Metadata) -> Self {
        Self { device: meta.dev(), inode: meta.ino(), created: meta.created().ok() }
    }
}

fn owned(meta: &Metadata, mode: u32) -> bool {
    // SAFETY: geteuid reads the effective user ID without taking arguments.
    meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o7777 == mode
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Scope {
    directory: Identity,
    profile: String,
    app: String,
    publisher: String,
    installation: [u8; 16],
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Permission {
    // Keep the epoch after revocation. A reply to an earlier prompt must
    // never authorize a later operation, even across a restart.
    epoch: u64,
    label: Option<String>,
    // Omit absent receipts to preserve the canonical bytes of older files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    receipt: Option<String>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Choices {
    scope: Scope,
    sequence: u64,
    #[serde(default, skip_serializing_if = "zero")]
    unlisted_epoch: u64,
    keys: BTreeMap<String, Permission>,
}

fn zero(n: &u64) -> bool {
    *n == 0
}

impl Choices {
    fn epoch(&self, key: &str) -> u64 {
        self.keys.get(key).map_or(self.unlisted_epoch, |p| p.epoch)
    }

    // Another process may have compacted revoked keys. No key can go
    // backwards, and replacing an active choice must advance its epoch.
    fn follows(&self, old: &Self) -> bool {
        self == old
            || (self.scope == old.scope
                && self.sequence > old.sequence
                && self.unlisted_epoch >= old.unlisted_epoch
                && self.keys.iter().all(|(name, p)| p.epoch >= old.epoch(name))
                && old.keys.iter().all(|(name, p)| self.epoch(name) > p.epoch || self.keys.get(name).is_some_and(|next| p.label.is_none() || next == p)))
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Saved {
    format: u8,
    file: Identity,
    choices: Choices,
}

// Keep the opened directory pinned for the whole transaction, including
// the final rename. Never follow a link at the store's name.
struct Folder {
    file: File,
    id: Identity,
    pinned: PathBuf,
}

impl Folder {
    fn lock(directory: &Path) -> io::Result<Self> {
        require(directory.is_absolute() && directory.canonicalize()? == directory)?;
        let file = File::options().read(true).custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW).open(directory)?;
        file.lock()?;
        let meta = file.metadata()?;
        // A private profile can pass its group ID on to new directories.
        // Neither mode lets the group enter or list the app directory.
        require(owned(&meta, 0o700) || owned(&meta, 0o2700))?;
        let id = Identity::of(&meta);
        require(id == Identity::of(&directory.symlink_metadata()?))?;
        let pinned = PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()));
        Ok(Self { file, id, pinned })
    }

    fn read(&self) -> io::Result<Option<Choices>> {
        let source = match File::options().read(true).custom_flags(libc::O_PATH | libc::O_NOFOLLOW).open(self.pinned.join(NAME)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            result => result?,
        };
        let meta = source.metadata()?;
        require(meta.is_file() && owned(&meta, 0o600) && meta.nlink() == 1)?;
        let bytes = olo_files::file::read_bounded(File::open(format!("/proc/self/fd/{}", source.as_raw_fd()))?, MAX_FILE)?;
        let saved: Saved = serde_json::from_slice(&bytes)?;
        let choices = &saved.choices;
        require(saved.format == 1 && text(&choices.scope.profile) && text(&choices.scope.app) && valid_publisher(&choices.scope.publisher))?;
        // A restored installation has both a new directory and a new
        // file. A replacement file inside the original directory is
        // suspect, as is the original file moved to another directory.
        require((saved.file == Identity::of(&meta)) == (choices.scope.directory == self.id))?;
        require(choices.unlisted_epoch <= choices.sequence && choices.sequence < u64::MAX)?;
        require(
            choices.keys.len() <= MAX_KEYS
                && choices.keys.iter().all(|(name, p)| {
                    key(name)
                        && p.epoch <= choices.sequence
                        && match &p.label {
                            Some(label) => valid_grant(label, p.receipt.as_deref()),
                            None => p.epoch != 0 && p.receipt.is_none(),
                        }
                }),
        )?;
        // The writer emits one canonical encoding. Duplicate keys, missing
        // fields and trailing data cannot change the meaning on a reload.
        require(serde_json::to_vec(&saved)? == bytes)?;
        Ok(Some(saved.choices))
    }

    fn current(&self, cached: &Choices) -> io::Result<Choices> {
        require(self.id == cached.scope.directory)?;
        let choices = self.read()?.ok_or(io::ErrorKind::InvalidData)?;
        require(choices.follows(cached))?;
        Ok(choices)
    }

    fn write(&self, choices: Choices) -> io::Result<Choices> {
        let random = getrandom::u64().map_err(|_| io::ErrorKind::Other)?;
        let temp = self.pinned.join(format!(".app-access-{random:016x}.tmp"));
        let mut file = File::options().write(true).create_new(true).mode(0o600).open(&temp)?;
        let target = self.pinned.join(NAME);
        let result = (|| {
            let meta = file.metadata()?;
            require(owned(&meta, 0o600))?;
            let saved = Saved { format: 1, file: Identity::of(&meta), choices };
            let bytes = serde_json::to_vec(&saved)?;
            if bytes.len() as u64 > MAX_FILE {
                return Err(io::ErrorKind::FileTooLarge.into());
            }
            file.write_all(&bytes)?;
            file.sync_all()?;
            fs::rename(&temp, &target)?;
            if let Err(error) = self.file.sync_all() {
                let _ = fs::remove_file(&target);
                return Err(error);
            }
            Ok(saved.choices)
        })();
        if result.is_err() {
            let _ = fs::remove_file(temp);
        }
        result
    }
}

type Notify = Arc<dyn Fn() + Send + Sync>;

#[derive(Default, Clone)]
struct Observers {
    primary: Option<Notify>,
    others: Vec<Notify>,
    controls: Vec<Weak<dyn Fn() + Send + Sync>>,
}

#[derive(Default)]
struct External {
    watch: Option<crate::watch::Watch>,
    reading: bool,
    again: bool,
}

struct Store {
    path: PathBuf,
    current: RwLock<Option<Arc<Choices>>>,
    observers: Mutex<Observers>,
    external: Mutex<External>,
}

// A later open in the same process sees and revokes the very same grants.
// Weak references keep neither the app nor its observer alive.
static STORES: Mutex<BTreeMap<PathBuf, Weak<Store>>> = Mutex::new(BTreeMap::new());

impl Store {
    fn snapshot(&self) -> Option<Arc<Choices>> {
        self.current.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn replace(&self, next: Option<Choices>) -> bool {
        let mut current = self.current.write().unwrap_or_else(|e| e.into_inner());
        if current.is_none() || current.as_deref() == next.as_ref() {
            return false;
        }
        *current = next.map(Arc::new);
        if current.is_none() {
            drop(current);
            let watch = self.external.lock().unwrap_or_else(|e| e.into_inner()).watch.take();
            drop(watch);
        }
        true
    }

    fn notify(&self) {
        let observers = self.observers.lock().unwrap_or_else(|e| e.into_inner()).clone();
        for notify in observers.primary.into_iter().chain(observers.others).chain(observers.controls.into_iter().filter_map(|notify| notify.upgrade())) {
            notify();
        }
    }

    fn refresh(&self) -> bool {
        let read = (|| -> io::Result<bool> {
            let folder = Folder::lock(&self.path)?;
            let cached = self.snapshot().ok_or(io::ErrorKind::InvalidData)?;
            let next = folder.current(&cached)?;
            Ok(self.replace(Some(next)))
        })();
        if read.unwrap_or_else(|_| self.replace(None)) {
            self.notify();
        }
        self.snapshot().is_some()
    }

    // Registration and disk reads run on the worker pool. A change
    // during a read needs one more pass, even on a busy installation.
    fn schedule(self: &Arc<Self>, start: bool) {
        let mut external = self.external.lock().unwrap_or_else(|e| e.into_inner());
        if self.snapshot().is_none() || (start && (external.reading || external.watch.is_some())) {
            return;
        }
        if external.reading {
            external.again = true;
            return;
        }
        external.reading = true;
        drop(external);
        let weak = Arc::downgrade(self);
        olo_app::pool::run(move || {
            let Some(store) = weak.upgrade() else { return };
            if start {
                // Follow the folder as well as the file so that moving
                // the installation retires this handle. Register before
                // the first read to catch a change since open.
                let paths = [store.path.clone(), store.path.join(NAME)];
                let watch = crate::watch::watch_dir_entries(paths.clone(), &[NAME], move |_| {
                    if let Some(store) = weak.upgrade() {
                        store.schedule(false);
                    }
                });
                let Some(watch) = watch.filter(|w| paths.iter().all(|p| w.covers(p))) else {
                    if store.replace(None) {
                        store.notify();
                    }
                    return;
                };
                let mut external = store.external.lock().unwrap_or_else(|e| e.into_inner());
                if store.snapshot().is_none() {
                    return;
                }
                external.watch = Some(watch);
            }
            while store.refresh() {
                let mut external = store.external.lock().unwrap_or_else(|e| e.into_inner());
                if !std::mem::take(&mut external.again) {
                    external.reading = false;
                    break;
                }
            }
        })
        .detach();
    }
}

struct Validity {
    valid: Box<dyn Fn() -> bool + Send + Sync>,
    retired: AtomicBool,
}

/// The default is inert. Private windows and previews use it even when the
/// ordinary host remembers choices for the same app.
#[derive(Clone, Default)]
pub struct RememberedAccess {
    store: Option<Arc<Store>>,
    validity: Option<Arc<Validity>>,
}

/// Identity for a native control in one installation. Passwords makes
/// the access decision separately, for each login and destination.
#[derive(Clone)]
pub struct InstalledApp {
    access: RememberedAccess,
    installation: [u8; 16],
    app_id: Arc<str>,
    app: Arc<str>,
    epoch: u64,
    live: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    observers: Arc<Mutex<Vec<Notify>>>,
}

impl InstalledApp {
    /// The trusted launcher supplies the published name and revision.
    pub fn new(access: RememberedAccess, app_id: &str, app: &str, epoch: u64) -> Option<Self> {
        let choices = access.active()?.snapshot()?;
        if choices.scope.app != app_id || !text(app) || epoch == u64::MAX {
            return None;
        }
        Some(Self { access, installation: choices.scope.installation, app_id: app_id.into(), app: app.into(), epoch, live: None, observers: Default::default() })
    }

    /// Limit an existing identity to the lifetime of a native control.
    /// Only a worker runs the second check, which can read the app receipt.
    pub fn for_control(&self, epoch: u64, live: impl Fn() -> bool + Send + Sync + 'static, check: impl Fn() -> bool + Send + Sync + 'static) -> Option<Self> {
        if epoch == u64::MAX || !self.current() {
            return None;
        }
        let previous = self.live.clone();
        let live = Arc::new(move || previous.as_ref().is_none_or(|f| f()) && live());
        Some(Self { access: self.access.clone().while_current(check), live: Some(live), epoch, observers: Default::default(), ..self.clone() })
    }

    pub fn installation(&self) -> [u8; 16] {
        self.installation
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn app_id(&self) -> &str {
        &self.app_id
    }

    pub fn app(&self) -> &str {
        &self.app
    }

    /// A looper can reject a stale control without touching the disk.
    pub fn current(&self) -> bool {
        self.access.installation() == Some(self.installation) && self.live.as_ref().is_none_or(|f| f())
    }

    /// On the worker, check again before asking and before using a reply.
    pub fn refresh(&self) -> bool {
        self.current() && self.access.refresh() && self.current()
    }

    /// An installation change can cancel a pending request. The callback
    /// must hold only weak references to the request.
    pub fn add_observer(&self, notify: impl Fn() + Send + Sync + 'static) {
        let Some(store) = self.access.active() else { return };
        let callback: Notify = Arc::new(notify);
        let mut observers = store.observers.lock().unwrap_or_else(|e| e.into_inner());
        observers.controls.retain(|weak| weak.strong_count() > 0);
        observers.controls.push(Arc::downgrade(&callback));
        self.observers.lock().unwrap_or_else(|e| e.into_inner()).push(callback);
    }
}

impl RememberedAccess {
    /// Open an existing private installation from a trusted host.
    pub fn open(directory: &Path, profile: &str, app: &str, publisher: &str) -> Self {
        if !text(profile) || !text(app) || !valid_publisher(publisher) {
            return Self::default();
        }
        let mut notify = None;
        let result = (|| -> io::Result<Self> {
            let folder = Folder::lock(directory)?;
            let stored = folder.read()?;
            if stored.as_ref().is_some_and(|saved| saved.scope.app != app || saved.scope.publisher != publisher) {
                return Ok(Self::default());
            }
            let choices = if let Some(saved) = stored.filter(|s| s.scope.directory == folder.id) {
                if saved.scope.profile != profile {
                    return Ok(Self::default());
                }
                saved
            } else {
                // A copy starts with its own token and no access. Never
                // write over a valid original for another profile.
                let mut installation = [0; 16];
                getrandom::fill(&mut installation).map_err(|_| io::ErrorKind::Other)?;
                let scope = Scope { directory: folder.id.clone(), profile: profile.into(), app: app.into(), publisher: publisher.into(), installation };
                folder.write(Choices { scope, sequence: 0, unlisted_epoch: 0, keys: BTreeMap::new() })?
            };
            let mut stores = STORES.lock().unwrap_or_else(|e| e.into_inner());
            stores.retain(|_, weak| weak.strong_count() != 0);
            if let Some(store) = stores.get(directory).and_then(Weak::upgrade) {
                if let Some(old) = store.snapshot()
                    && old.scope == choices.scope
                {
                    require(choices.follows(&old))?;
                    if store.replace(Some(choices)) {
                        notify = Some(store.clone());
                    }
                    return Ok(Self { store: Some(store), validity: None });
                }
                if store.replace(None) {
                    notify = Some(store);
                }
            }
            let store = Arc::new(Store { path: directory.into(), current: RwLock::new(Some(Arc::new(choices))), observers: Mutex::default(), external: Mutex::default() });
            stores.insert(directory.into(), Arc::downgrade(&store));
            Ok(Self { store: Some(store), validity: None })
        })();
        if result.is_err() {
            notify = Self::forget(directory);
        }
        if let Some(store) = notify {
            store.notify();
        }
        result.unwrap_or_default()
    }

    fn forget(directory: &Path) -> Option<Arc<Store>> {
        let store = STORES.lock().unwrap_or_else(|e| e.into_inner()).remove(directory)?.upgrade()?;
        store.replace(None).then_some(store)
    }

    /// Retire this handle and its descendants when their owner goes away.
    /// Only workers evaluating a refresh or committing a receipt call
    /// the predicate. It must not lock this permission store.
    pub fn while_current(mut self, valid: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        let previous = self.validity.take();
        let valid = move || previous.as_ref().is_none_or(|v| !v.retired.load(Ordering::Acquire) && (v.valid)()) && valid();
        self.validity = Some(Arc::new(Validity { valid: Box::new(valid), retired: AtomicBool::new(false) }));
        self
    }

    fn active(&self) -> Option<&Arc<Store>> {
        self.store.as_ref().filter(|_| self.validity.as_ref().is_none_or(|v| !v.retired.load(Ordering::Acquire)))
    }

    // Notify once and only after the caller has released the folder lock.
    fn retire_if_invalid(&self) -> bool {
        self.validity.as_ref().is_some_and(|v| !v.retired.load(Ordering::Acquire) && !(v.valid)() && !v.retired.swap(true, Ordering::AcqRel))
    }

    pub fn enabled(&self) -> bool {
        self.active().is_some_and(|s| s.snapshot().is_some())
    }

    /// On a worker, check the installation and reread its choices. True
    /// means this handle is current, even if no permission changed.
    pub fn refresh(&self) -> bool {
        let Some(store) = self.active() else { return false };
        if self.retire_if_invalid() {
            store.notify();
            return false;
        }
        store.refresh() && self.enabled()
    }

    /// Follow grants and revocations from other processes. All handles
    /// for this installation share one watch until the last one goes away.
    pub fn watch_external(&self) {
        if let Some(store) = self.active() {
            store.schedule(true);
        }
    }

    /// Bind a native service receipt to this installation. A copy or a
    /// reinstall must ask again, even if the app and publisher match.
    pub fn installation(&self) -> Option<[u8; 16]> {
        self.active()?.snapshot().map(|choices| choices.scope.installation)
    }

    pub fn allows(&self, key: &str) -> bool {
        self.active().and_then(|s| s.snapshot()).is_some_and(|choices| choices.keys.get(key).is_some_and(|p| p.label.is_some()))
    }

    pub fn epoch(&self, key: &str) -> u64 {
        if self.store.is_none() {
            return 0;
        }
        self.active().and_then(|s| s.snapshot()).map_or(u64::MAX, |choices| choices.epoch(key))
    }

    pub fn list(&self) -> Vec<(String, String)> {
        let Some(choices) = self.active().and_then(|s| s.snapshot()) else { return Vec::new() };
        choices.keys.iter().filter_map(|(key, p)| p.label.as_ref().map(|label| (key.clone(), label.clone()))).collect()
    }

    /// Opaque to the kit. Only the issuing service can validate a receipt.
    pub fn receipt(&self, key: &str) -> Option<String> {
        self.active()?.snapshot()?.keys.get(key)?.receipt.clone()
    }

    /// Compare a native grant against a single in-memory snapshot.
    pub fn matches_receipt(&self, key: &str, label: &str, epoch: u64, receipt: &str) -> bool {
        let Some(choices) = self.active().and_then(|s| s.snapshot()) else { return false };
        choices.keys.get(key).is_some_and(|p| p.epoch == epoch && p.label.as_deref() == Some(label) && p.receipt.as_deref() == Some(receipt))
    }

    pub fn on_change(&self, notify: impl Fn() + Send + Sync + 'static) {
        if let Some(store) = &self.store {
            store.observers.lock().unwrap_or_else(|e| e.into_inner()).primary = Some(Arc::new(notify));
        }
    }

    /// Keep another observer alongside the host's callback. Hold only
    /// weak references to anything that owns this store.
    pub fn add_observer(&self, notify: impl Fn() + Send + Sync + 'static) {
        if let Some(store) = &self.store {
            store.observers.lock().unwrap_or_else(|e| e.into_inner()).others.push(Arc::new(notify));
        }
    }

    pub fn remember(&self, key: &str, label: &str) -> Result<(), String> {
        self.remember_at(key, label, self.epoch(key))
    }

    pub fn remember_at(&self, key: &str, label: &str, epoch: u64) -> Result<(), String> {
        self.change(key, Some(label), Some(epoch), None)
    }

    /// Save the grant and service receipt in one transaction. The
    /// service issued the receipt for this exact epoch.
    pub fn remember_with_receipt_at(&self, key: &str, label: &str, epoch: u64, receipt: &str) -> Result<(), String> {
        self.change(key, Some(label), Some(epoch), Some(receipt))
    }

    pub fn revoke(&self, key: &str) -> Result<(), String> {
        self.change(key, None, None, None)
    }

    pub fn revoke_at(&self, key: &str, epoch: u64) -> Result<(), String> {
        self.change(key, None, Some(epoch), None)
    }

    fn change(&self, name: &str, label: Option<&str>, expected: Option<u64>, receipt: Option<&str>) -> Result<(), String> {
        let store = self.active().ok_or_else(save_error)?;
        if !key(name) || label.is_some_and(|label| !valid_grant(label, receipt)) {
            return Err(save_error());
        }
        let mut notify = false;
        let mut full = false;
        let result = (|| -> io::Result<bool> {
            let folder = Folder::lock(&store.path)?;
            let cached = store.snapshot().ok_or(io::ErrorKind::InvalidData)?;
            let mut choices = folder.current(&cached)?;
            if receipt.is_some() {
                notify = self.retire_if_invalid();
                if self.active().is_none() {
                    notify |= store.replace(Some(choices));
                    return Ok(false);
                }
            }
            let epoch = choices.epoch(name);
            if expected.is_some_and(|e| e != epoch) {
                notify = store.replace(Some(choices));
                return Ok(false);
            }
            if choices.keys.len() == MAX_KEYS && !choices.keys.contains_key(name) {
                // Old certificate keys can fill the store. Keep every
                // active choice, and move unlisted keys beyond any epoch
                // a waiting question could have captured.
                choices.keys.retain(|_, p| p.label.is_some());
                if choices.keys.len() == MAX_KEYS {
                    full = true;
                    notify = store.replace(Some(choices));
                    return Err(io::ErrorKind::StorageFull.into());
                }
                choices.unlisted_epoch = choices.sequence + 1;
            }
            let permission = choices.keys.entry(name.to_owned()).or_insert(Permission { epoch, label: None, receipt: None });
            if label.is_some() && permission.label.is_some() {
                let same = permission.label.as_deref() == label && permission.receipt.as_deref() == receipt;
                // Two replies can name the same epoch. A different
                // receipt needs a new approval after revocation.
                if same || receipt.is_some() || permission.receipt.is_some() {
                    notify = store.replace(Some(choices));
                    return Ok(same);
                }
            }
            // A confirmation naming an earlier choice cannot revoke a
            // replacement with a different label.
            if label.is_none() || permission.label.is_some() {
                permission.epoch = epoch.checked_add(1).filter(|n| *n != u64::MAX).ok_or(io::ErrorKind::InvalidData)?;
            }
            permission.label = label.map(str::to_owned);
            permission.receipt = receipt.map(str::to_owned);
            choices.sequence += 1;
            require(choices.sequence < u64::MAX)?;
            match folder.write(choices) {
                // Large account labels can reach the byte limit before
                // the key limit. Keep the other grants available.
                Err(e) if label.is_some() && e.kind() == io::ErrorKind::FileTooLarge => {
                    notify = store.replace(Some(folder.current(&cached)?));
                    full = true;
                    return Err(e);
                }
                result => notify = store.replace(Some(result?)),
            }
            Ok(true)
        })();
        if result.is_err() && !full {
            notify = store.replace(None);
        }
        if notify {
            store.notify();
        }
        match result {
            Ok(true) => Ok(()),
            Ok(false) => Err(changed()),
            Err(_) => Err(save_error()),
        }
    }

    /// Uninstalling retires every open handle, even if another copy of the
    /// app will shortly occupy the same folder.
    pub fn clear(directory: &Path) -> Result<(), String> {
        let mut notify = None;
        let result = (|| -> io::Result<()> {
            let folder = Folder::lock(directory)?;
            notify = Self::forget(directory);
            match fs::remove_file(folder.pinned.join(NAME)) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e),
                Ok(()) => folder.file.sync_all(),
            }
        })();
        if result.is_err() && notify.is_none() {
            notify = Self::forget(directory);
        }
        if let Some(store) = notify {
            store.notify();
        }
        match result {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(save_error()),
            _ => Ok(()),
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
#[path = "../../../tools/dev/test_child.rs"]
mod test_child;

#[cfg(test)]
mod tests {
    use super::{NAME, RememberedAccess};
    use std::{
        fs,
        os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink},
        path::Path,
        sync::mpsc,
    };

    fn open(dir: &Path) -> RememberedAccess {
        RememberedAccess::open(dir, "art", "reports", "olo")
    }

    #[test]
    fn a_native_login_stays_with_its_installed_app_and_live_control() {
        let dir = crate::test_dir::new("app-login");
        let access = open(dir.path());
        assert!(super::InstalledApp::new(access.clone(), "another", "Reports", 3).is_none());
        let owner = super::InstalledApp::new(access.clone(), "reports", "Reports", 3).unwrap();
        let key = "model:databases";
        access.remember(key, "Databases").unwrap();
        let epoch = access.epoch(key);
        let seen = access.clone();
        let child = owner.for_control(7, move || seen.epoch(key) == epoch, || true).unwrap();
        assert!(child.current() && child.refresh());
        assert_eq!(child.installation(), owner.installation());
        assert_eq!(child.epoch(), 7);
        let (changed, heard) = mpsc::channel();
        child.add_observer(move || changed.send(()).unwrap());
        access.revoke(key).unwrap();
        heard.try_recv().unwrap();
        assert!(!child.current() && !child.refresh());
        drop(child);
        assert_eq!(heard.try_recv(), Err(mpsc::TryRecvError::Disconnected));
        assert!(owner.refresh());
        RememberedAccess::clear(dir.path()).unwrap();
        let replacement = open(dir.path());
        assert_ne!(replacement.installation(), Some(owner.installation()));
        assert!(!owner.current() && !owner.refresh());
    }

    #[test]
    fn a_receipt_stays_with_its_grant_and_never_appears_in_review_access() {
        let folder = crate::test_dir::new("access-receipt");
        let dir = folder.path();
        let key = "ssh:forward:example";
        let proof = "proof_1-".repeat(16);
        let label = format!("{}abcd", "試験".repeat(170));
        let access = open(dir);
        access.remember("model:tables", "Tables").unwrap();
        assert!(!fs::read_to_string(dir.join(NAME)).unwrap().contains("receipt"));
        for invalid in ["", "not padded=", "hello/world", "á", &"x".repeat(129)] {
            assert!(access.remember_with_receipt_at(key, &label, 0, invalid).is_err());
        }
        assert!(access.remember_with_receipt_at(key, &"x".repeat(1025), 0, &proof).is_err());
        assert!(!access.allows(key));
        access.remember_with_receipt_at(key, &label, 0, &proof).unwrap();
        drop(access);

        let reopened = open(dir);
        assert_eq!(reopened.list(), [("model:tables".to_owned(), "Tables".to_owned()), (key.to_owned(), label.clone())]);
        assert!(reopened.matches_receipt(key, &label, 0, &proof));
        assert!(!reopened.matches_receipt(key, "another account", 0, &proof));
        assert!(reopened.remember_with_receipt_at(key, &label, 0, "other").is_err());
        assert!(reopened.remember_at(key, "A different service", 0).is_err());
        assert!(reopened.receipt(key).as_ref() == Some(&proof));
        reopened.revoke_at(key, 0).unwrap();
        assert!(!fs::read_to_string(dir.join(NAME)).unwrap().contains(&proof));
        drop(reopened);
        let revoked = open(dir);
        assert!(revoked.receipt(key).is_none() && !revoked.allows(key));
        assert!(revoked.remember_with_receipt_at(key, &label, 0, &proof).is_err());
        assert!(revoked.allows("model:tables"));
    }

    #[test]
    fn a_disabled_owner_retires_only_its_handles_and_cannot_save_a_late_reply() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        let folder = crate::test_dir::new("access-owner");
        let original = open(folder.path());
        let key = "ssh:forward:example";
        original.remember_with_receipt_at(key, "Account", 0, "first").unwrap();
        let enabled = Arc::new(AtomicBool::new(true));
        let live = enabled.clone();
        let tool = original.clone().while_current(move || live.load(Ordering::Acquire));
        let other = tool.clone();
        assert!(tool.refresh() && tool.matches_receipt(key, "Account", 0, "first"));
        enabled.store(false, Ordering::Release);
        assert!(other.remember_with_receipt_at("ssh:forward:elsewhere", "Another account", 0, "late").is_err());
        enabled.store(true, Ordering::Release);
        assert!(!tool.refresh() && !other.enabled() && tool.receipt(key).is_none());
        assert!(original.refresh() && original.matches_receipt(key, "Account", 0, "first"));
        assert!(!original.allows("ssh:forward:elsewhere"));
        assert!(!original.clone().while_current(|| false).refresh());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn processes_merge_grants_and_observe_revocation_and_removal() {
        use std::{
            process::Command,
            time::{Duration, Instant},
        };

        const KEY: &str = "ssh:forward:example";
        const WAIT: Duration = Duration::from_secs(15);
        let thread = std::thread::current();
        let test = thread.name().unwrap();
        let invocation = crate::test_invocation::Invocation { marker: "OLO_ACCESS_PARENT", test, args: &["--exact", test, "--nocapture"] };
        if invocation.is_child() {
            let dir = std::env::var_os("HOME").unwrap();
            let access = open(Path::new(&dir));
            match std::env::var("CHANGE").unwrap().as_str() {
                "grant" => access.remember_with_receipt_at(KEY, "Account", 0, "proof").unwrap(),
                "revoke" => access.revoke_at(KEY, 0).unwrap(),
                "remove" => RememberedAccess::clear(Path::new(&dir)).unwrap(),
                _ => unreachable!(),
            }
            return;
        }
        let folder = crate::test_dir::new("access-process");
        let dir = folder.path();
        let start = |change: &str| {
            let mut command = Command::new(std::env::current_exe().unwrap());
            invocation.prepare(command.env_clear()).env("HOME", dir).env("TMPDIR", dir).env("CHANGE", change).spawn().unwrap()
        };
        let finish = |mut child| assert!(super::test_child::wait(&mut child, Instant::now() + WAIT).success());
        let access = open(dir);
        let granting = start("grant");
        access.remember("model:tables", "Tables").unwrap();
        finish(granting);
        assert!(access.refresh() && access.matches_receipt(KEY, "Account", 0, "proof") && access.allows("model:tables"));

        let (host, updates) = mpsc::channel();
        let (tool, changes) = mpsc::channel();
        access.add_observer(move || tool.send(()).unwrap());
        access.on_change(move || host.send(()).unwrap());
        access.watch_external();
        access.watch_external();
        finish(start("revoke"));
        updates.recv_timeout(WAIT).unwrap();
        changes.recv_timeout(WAIT).unwrap();
        assert!(access.receipt(KEY).is_none() && access.epoch(KEY) > 0 && access.allows("model:tables"));
        assert!(access.remember_with_receipt_at(KEY, "Account", 0, "late").is_err());
        assert!(access.refresh());
        assert!(updates.try_recv().is_err() && changes.try_recv().is_err());
        finish(start("remove"));
        updates.recv_timeout(WAIT).unwrap();
        changes.recv_timeout(WAIT).unwrap();
        assert!(!access.enabled() && !access.allows("model:tables"));
        assert!(open(dir).enabled() && !access.refresh());
    }

    #[test]
    fn refresh_rejects_a_rollback_or_a_replaced_installation() {
        let folder = crate::test_dir::new("access-refresh");
        let dir = &folder.path().join("app");
        fs::create_dir(dir).unwrap();
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
        let access = open(dir);
        access.remember("model:tables", "Tables").unwrap();
        let file = dir.join(NAME);
        let older = fs::read_to_string(&file).unwrap().replace("\"sequence\":1", "\"sequence\":0");
        fs::write(&file, older).unwrap();
        assert!(!access.refresh() && !access.allows("model:tables"));
        RememberedAccess::clear(dir).unwrap();
        let reopened = open(dir);
        assert!(reopened.enabled() && !access.refresh());
        fs::rename(dir, folder.path().join("old")).unwrap();
        fs::create_dir(dir).unwrap();
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(!reopened.refresh());
        assert!(open(dir).enabled());
    }

    #[test]
    fn existing_windows_and_restarts_see_revocation_before_any_late_answers() {
        let folder = crate::test_dir::new("app-access");
        let dir = folder.path();
        let access = open(dir);
        let other = open(dir);
        let key = "agent:edit:set-range";
        let before = access.epoch(key);
        let (send, notices) = mpsc::channel();
        let window = access.clone();
        access.on_change(move || send.send(window.list()).unwrap());
        other.remember_at(key, "Edit cells", before).unwrap();
        assert_eq!(notices.try_recv().unwrap(), [(key.to_owned(), "Edit cells".to_owned())]);
        assert!(access.allows(key));
        other.remember(key, "Edit cells").unwrap();
        assert!(notices.try_recv().is_err());
        access.revoke_at(key, before).unwrap();
        assert!(notices.try_recv().unwrap().is_empty());
        assert!(!other.allows(key));
        let revoked = other.epoch(key);
        assert_ne!(revoked, before);
        assert!(other.remember_at(key, "Edit cells", before).is_err());
        assert_eq!(other.epoch("agent:inspect"), 0);
        access.on_change(|| {});
        drop((access, other));

        let fresh = open(dir);
        assert_eq!(fresh.epoch(key), revoked);
        assert!(!fresh.allows(key));
        fresh.remember_at(key, "Edit cells", revoked).unwrap();
        fresh.remember(key, "Edit a selected range").unwrap();
        assert!(fresh.revoke_at(key, revoked).is_err());
        assert_eq!(fresh.list(), [(key.to_owned(), "Edit a selected range".to_owned())]);
        let private = RememberedAccess::default();
        assert!(!private.enabled() && !private.allows(key) && private.list().is_empty());
        assert!(private.remember(key, "Edit cells").is_err());
    }

    #[test]
    fn remembered_choices_require_the_exact_publisher_after_reopening() {
        for (publisher, other) in [("Studio ", "Studio"), ("Studio", "Studio "), ("East\u{2028}Studio", "East Studio")] {
            let folder = crate::test_dir::new("access-publisher");
            let open = |app: &str, name: &str| RememberedAccess::open(folder.path(), "art", app, name);
            for invalid in ["", "   ", "Studio\n"] {
                assert!(!open("reports", invalid).enabled());
            }
            let key = "model:tables";
            open("reports", publisher).remember(key, "Tables").unwrap();
            assert!(!open("reports", other).enabled());
            assert!(!open("invoices", publisher).enabled());
            assert!(open("reports", publisher).allows(key));
        }
    }

    #[test]
    fn concurrent_grants_merge_and_revocation_wins_a_race_with_a_waiting_prompt() {
        let folder = crate::test_dir::new("access-overlap");
        let dir = folder.path();
        let window = open(dir);
        let delayed = open(dir);
        let permit = delayed.epoch("activity:live");
        std::thread::scope(|scope| {
            scope.spawn(|| window.remember("model:tables", "Edit tables").unwrap());
            scope.spawn(|| delayed.remember("agent:inspect", "Inspect records").unwrap());
            scope.spawn(|| window.revoke("activity:live").unwrap());
            scope.spawn(|| {
                let _ = delayed.remember_at("activity:live", "Live readings", permit);
            });
        });
        assert!(!delayed.allows("activity:live"));
        drop((window, delayed));
        let reopened = open(dir);
        assert!(reopened.allows("agent:inspect") && reopened.allows("model:tables"));
        assert!(!reopened.allows("activity:live"));
        assert_ne!(reopened.epoch("activity:live"), permit);
    }

    #[test]
    fn permissions_stay_with_the_private_installation_and_clear_retires_old_handles() {
        let original = crate::test_dir::new("access-original");
        let copy = crate::test_dir::new("access-copy");
        let dir = original.path();
        let access = open(dir);
        let key = "capture:preview";
        let installation = access.installation().unwrap();
        access.remember(key, "Capture a preview").unwrap();
        let file = dir.join(NAME);
        assert_eq!(file.metadata().unwrap().mode() & 0o777, 0o600);
        fs::copy(&file, copy.path().join(NAME)).unwrap();
        let copied = RememberedAccess::open(copy.path(), "office", "reports", "olo");
        assert!(copied.enabled() && !copied.allows(key));
        assert_ne!(copied.installation().unwrap(), installation);
        copied.remember("agent:inspect", "Read cells").unwrap();
        drop(copied);
        let reopened = RememberedAccess::open(copy.path(), "office", "reports", "olo");
        assert!(reopened.allows("agent:inspect") && !reopened.allows(key));
        assert!(!access.allows("agent:inspect"));
        for (profile, app, publisher) in [("home", "reports", "olo"), ("art", "other", "olo"), ("art", "reports", "local")] {
            assert!(!RememberedAccess::open(dir, profile, app, publisher).allows(key));
        }
        assert!(open(dir).allows(key) && access.allows(key));
        assert_eq!(open(dir).installation(), Some(installation));
        RememberedAccess::clear(dir).unwrap();
        assert_eq!(access.installation(), None);
        let replacement = open(dir);
        assert_ne!(replacement.installation().unwrap(), installation);
        assert!(replacement.enabled() && !replacement.allows(key));
        assert!(!access.allows(key));
        assert!(access.remember_at(key, "Capture a preview", 0).is_err());
        assert!(!replacement.allows(key));
    }

    #[test]
    fn retired_certificate_keys_make_room_without_reviving_old_prompts() {
        let folder = crate::test_dir::new("access-rotation");
        let dir = folder.path();
        let access = open(dir);
        let host = |n: usize| format!("rdp:v1:view:{n:064x}");
        for n in 0..super::MAX_KEYS {
            access.remember(&host(n), "View a remote desktop").unwrap();
        }
        let fresh = host(super::MAX_KEYS);
        assert!(access.remember(&fresh, "View the new desktop").is_err());
        let original = access.epoch(&host(0));
        let retained = access.epoch(&host(1));
        access.revoke(&host(0)).unwrap();
        let revoked = access.epoch(&host(0));
        access.remember(&fresh, "View the new desktop").unwrap();
        drop(access);

        let reopened = open(dir);
        assert!(reopened.allows(&fresh) && reopened.allows(&host(1)));
        assert_eq!(reopened.epoch(&host(1)), retained);
        assert!(reopened.epoch(&host(0)) > revoked);
        reopened.revoke(&host(1)).unwrap();
        for stale in [original, revoked] {
            assert!(reopened.remember_at(&host(0), "View the old desktop", stale).is_err());
        }
        assert!(!reopened.allows(&host(0)));
        reopened.remember(&host(0), "View the old desktop").unwrap();
        assert!(reopened.allows(&host(0)));
    }

    #[test]
    fn a_private_app_directory_can_inherit_its_group_but_must_deny_group_access() {
        let root = crate::test_dir::new("inherited-group");
        let dir = root.path();
        fs::set_permissions(dir, fs::Permissions::from_mode(0o2700)).unwrap();
        let key = "model:tables";
        open(dir).remember(key, "Tables").unwrap();
        assert!(open(dir).allows(key));
        fs::set_permissions(dir, fs::Permissions::from_mode(0o2710)).unwrap();
        assert!(!open(dir).enabled());
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(dir.join(NAME), fs::Permissions::from_mode(0o640)).unwrap();
        assert!(!open(dir).enabled());
    }

    #[test]
    fn corrupt_replaced_and_linked_stores_fail_closed_without_changing_the_target() {
        let folder = crate::test_dir::new("invalid-access");
        let dir = folder.path();
        let file = dir.join(NAME);
        let access = open(dir);
        access.remember("agent:inspect", "Read cells").unwrap();
        assert!(access.remember("agent:inspect", "Read\ncells").is_err());
        assert!(access.remember("model:/tmp", "Read cells").is_err());
        assert!(access.remember("agent:edit", &"x".repeat(257)).is_err());
        fs::write(&file, b"{").unwrap();
        assert!(!open(dir).enabled());
        assert!(!access.allows("agent:inspect"));
        assert!(access.remember("agent:edit", "Edit cells").is_err());
        assert_eq!(fs::read(&file).unwrap(), b"{");
        RememberedAccess::clear(dir).unwrap();
        let replacement = open(dir);
        replacement.remember("model:tables", "Edit tables").unwrap();
        fs::remove_file(&file).unwrap();
        assert!(replacement.revoke("model:tables").is_err());
        assert!(!replacement.allows("model:tables"));
        let owner = open(dir);
        owner.remember("agent:edit", "Allow edits").unwrap();
        let swapped = dir.join("copy");
        fs::copy(&file, &swapped).unwrap();
        fs::rename(&swapped, &file).unwrap();
        assert!(!open(dir).enabled() && !owner.allows("agent:edit"));
        RememberedAccess::clear(dir).unwrap();
        let next = open(dir);
        let other = dir.join("private-note");
        fs::write(&other, b"Keep this note").unwrap();
        fs::remove_file(&file).unwrap();
        symlink(&other, &file).unwrap();
        assert!(next.remember("model:tables", "Edit tables").is_err());
        assert!(!open(dir).enabled());
        assert_eq!(fs::read(&other).unwrap(), b"Keep this note");
        fs::remove_file(&file).unwrap();
        assert!(open(dir).enabled());
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!open(dir).enabled());
    }
}

//! Files owned by a native document host. The VM never receives this
//! directory, its paths or an autosave. A committed copy consists of a
//! small record pointing to an immutable directory. The worker replaces
//! the record last, after any binary parts and the JSON are complete.

use crate::{Options, access::Denied};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::HashMap,
    ffi::OsString,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::SystemTime,
};

const LIMIT: u64 = 64 * 1024 * 1024;
const RECENT: usize = 12;
const KIND: u32 = 1;

pub(crate) type Capture = Box<dyn FnOnce(&Path, Option<&Path>) -> Value + Send>;

pub(crate) fn key() -> String {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).expect("the system random source");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn valid(key: &str) -> bool {
    key.len() == 32 && key.bytes().all(|b| b.is_ascii_hexdigit())
}

#[derive(Default)]
pub(crate) struct Files {
    // Only workers hold this lock. Menu builders read the small published
    // catalog, which is never locked for a filesystem operation.
    io: Mutex<()>,
    catalog: Mutex<Catalog>,
    prompted: AtomicBool,
    order: AtomicU64,
}

#[derive(Default)]
struct Catalog {
    loaded: bool,
    layout: Option<Value>,
    layout_dirty: bool,
    // None is a mounted tab or an active review. A window number
    // reserves an interrupted handoff until its editor may reopen.
    live: HashMap<String, Option<u64>>,
    cards: Vec<Card>,
    recent: Vec<Recent>,
    forgotten_through: u64,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Recent {
    pub(crate) key: String,
    paths: Vec<Vec<u8>>,
    order: u64,
}

impl Recent {
    pub(crate) fn paths(&self) -> Vec<PathBuf> {
        self.paths.iter().map(|bytes| PathBuf::from(OsString::from_vec(bytes.clone()))).collect()
    }

    fn valid(&self) -> bool {
        valid(&self.key) && (1..=3).contains(&self.paths.len()) && self.paths.iter().all(|p| p.len() <= 4096 && p.first() == Some(&b'/') && !p.contains(&0))
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Card {
    version: u32,
    kind: String,
    pub(crate) key: String,
    object: String,
    pub(crate) name: String,
    pub(crate) saved: u64,
}

impl Card {
    fn object(&self, root: &Path) -> PathBuf {
        root.join(format!("{}-{}", self.key, self.object))
    }

    fn read(root: &Path, key: &str, kind: &str) -> Result<Self> {
        ensure!(valid(key));
        let card: Card = serde_json::from_reader(reader(&root.join(format!("{key}.json")), 16 * 1024)?)?;
        ensure!(card.version == KIND && card.kind == kind && card.key == key && valid(&card.object) && !card.name.chars().any(char::is_control));
        private_dir(&card.object(root), false)?;
        Ok(card)
    }
}

impl Files {
    pub(crate) fn layout(&self) -> Option<Value> {
        self.catalog.lock().unwrap().layout.clone()
    }

    pub(crate) fn remember_layout(&self, state: &Value) {
        if !valid_layout(state) {
            return;
        }
        let mut c = self.catalog.lock().unwrap();
        if c.layout.as_ref() != Some(state) {
            c.layout = Some(state.clone());
            c.layout_dirty = true;
        }
    }

    pub(crate) fn list(&self) -> (Vec<Recent>, Vec<Card>) {
        let c = self.catalog.lock().unwrap();
        (c.recent.clone(), c.cards.iter().filter(|d| !c.live.contains_key(&d.key)).cloned().collect())
    }

    pub(crate) fn prompt(&self) -> bool {
        !self.prompted.swap(true, Ordering::AcqRel)
    }

    // A live tab can be waiting for a new permission. It must not
    // appear in another window's list of abandoned crash copies.
    pub(crate) fn reserve_tabs(&self, window: u64, kind: &str, native: &Value) {
        let state = if native.get(kind).is_some() {
            native
        } else {
            let Some(key) = native["modelKey"].as_str() else { return };
            let record = &native["models"][key];
            if record["unsaved"] != true || record["provider"].as_str().and_then(otalk_lang::library::document_kind) != Some(kind) {
                return;
            }
            &record["state"]
        };
        let mut catalog = self.catalog.lock().unwrap();
        for tab in std::iter::once(state).chain(state["tabs"].as_array().into_iter().flatten()).take(32) {
            if let Some(key) = tab["copy"].as_str().filter(|k| valid(k)) {
                catalog.live.entry(key.into()).or_insert(Some(window));
            }
        }
    }

    pub(crate) fn release_window(&self, window: u64) {
        self.catalog.lock().unwrap().live.retain(|_, owner| *owner != Some(window));
    }

    /// Only a resumed tab can take its own reservation. Recovery
    /// questions pass no window and must find the copy unclaimed.
    pub(crate) fn claim(&self, key: &str, window: Option<u64>) -> bool {
        let mut catalog = self.catalog.lock().unwrap();
        if let Some(owner) = catalog.live.get(key)
            && (window.is_none() || *owner != window)
        {
            return false;
        }
        catalog.live.insert(key.to_owned(), None);
        true
    }

    pub(crate) fn release(&self, key: &str) {
        self.catalog.lock().unwrap().live.remove(key);
    }

    pub(crate) fn sequence(&self) -> u64 {
        self.order.fetch_add(1, Ordering::Relaxed) + 1
    }
}

// Layout preferences describe pane widths, switches and named sections.
// They cannot contain a path, a draft, a long label or a recovery record.
fn valid_layout(state: &Value) -> bool {
    fn word(s: &str) -> bool {
        (1..=32).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    }
    fn field(value: &Value) -> bool {
        match value {
            Value::Null | Value::Bool(_) | Value::Number(_) => true,
            Value::String(s) => word(s),
            _ => false,
        }
    }
    let array = |a: &[Value]| a.len() <= 8 && a.iter().all(field);
    match state {
        Value::Array(a) => array(a),
        Value::Object(o) => o.len() <= 8 && o.iter().all(|(k, v)| word(k) && (field(v) || v.as_array().is_some_and(|a| array(a)))),
        _ => false,
    }
}

fn private_dir(dir: &Path, create: bool) -> Result<()> {
    if create {
        fs::DirBuilder::new().mode(0o700).recursive(true).create(dir)?;
    }
    let m = dir.symlink_metadata()?;
    ensure!(m.is_dir() && m.uid() == rustix::process::getuid().as_raw() && m.mode() & 0o077 == 0, "The document recovery folder must be private.");
    Ok(())
}

fn reader(path: &Path, limit: u64) -> Result<impl Read> {
    let file = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path)?;
    let m = file.metadata()?;
    ensure!(m.is_file() && m.uid() == rustix::process::getuid().as_raw() && m.mode() & 0o077 == 0 && m.nlink() == 1 && m.len() <= limit);
    Ok(io::BufReader::new(file.take(limit + 1)))
}

fn publish(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().unwrap();
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path)?;
    File::open(parent)?.sync_all()?;
    Ok(())
}

// Reject a large crash copy before it can grow in a buffer on the UI
// looper. Binary recording files are written by Sound Recorder itself.
struct Limited<'a> {
    file: &'a mut File,
    left: u64,
}
impl Write for Limited<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.len() as u64 > self.left {
            return Err(io::Error::other("The document exceeds the recovery size limit."));
        }
        let n = self.file.write(buf)?;
        self.left -= n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

#[derive(Clone)]
pub(crate) struct Permit {
    pub(crate) options: Arc<Options>,
    pub(crate) window: u64,
    pub(crate) epoch: u64,
    pub(crate) revision: String,
}

impl Permit {
    pub(crate) fn files(&self) -> &Files {
        &self.options.document_files
    }
    fn kind(&self) -> Result<&'static str> {
        self.options.foundation.workspace().ok_or_else(|| anyhow::anyhow!("This window cannot open native documents."))
    }

    pub(crate) fn current(&self) -> bool {
        let o = &self.options;
        !o.preview && !o.private && !o.embedded && o.foundation.workspace().is_some() && o.protection.permits(self.window, self.epoch)
    }

    // This check can contact the broker. It runs on the worker, both
    // before reading a copy and before publishing one.
    pub(crate) fn check(&self) -> Result<()> {
        ensure!(self.current());
        let o = &self.options;
        if let Some((registry, id)) = &o.installation {
            ensure!(registry.status(id)?.revision == self.revision);
            if let Some(base) = &o.native_base {
                let installed = registry.base(id)?.base;
                ensure!(installed == *base || o.releases.as_ref().is_some_and(|r| r.recognizes(id, &installed)));
            }
        } else {
            ensure!(!o.document_models && o.native_base.is_none(), "The native app is not installed.");
        }
        ensure!(Denied::check(o.access.as_deref(), &self.revision).is_none() && self.current());
        Ok(())
    }

    fn root(&self, create: bool) -> Result<PathBuf> {
        let folder = self.options.drafts.as_deref().and_then(Path::parent).filter(|p| p.is_absolute()).ok_or_else(|| anyhow::anyhow!("No document profile."))?;
        if create {
            fs::DirBuilder::new().mode(0o700).recursive(true).create(folder)?;
        }
        let m = folder.symlink_metadata()?;
        ensure!(m.is_dir() && m.uid() == rustix::process::getuid().as_raw() && m.mode() & 0o022 == 0);
        let root = folder.join("native-documents");
        private_dir(&root, create)?;
        let root = root.join(self.kind()?);
        private_dir(&root, create)?;
        Ok(root)
    }

    // The opening worker has checked the grant. Read before the child
    // mounts so a late preference can never undo a resize or a handoff.
    pub(crate) fn load_layout(&self) {
        if !self.current() || self.files().layout().is_some() {
            return;
        }
        let Ok(root) = self.root(false) else { return };
        let path = root.join("layout.json");
        let Ok(data) = reader(&path, 4096) else { return };
        let Ok(layout) = serde_json::from_reader::<_, Value>(data) else { return };
        if valid_layout(&layout) && self.current() {
            self.files().catalog.lock().unwrap().layout.get_or_insert(layout);
        }
    }

    pub(crate) fn save_layout(&self) -> Result<()> {
        if !self.files().catalog.lock().unwrap().layout_dirty {
            return Ok(());
        }
        self.check()?;
        let _io = self.files().io.lock().unwrap();
        let layout = {
            let c = self.files().catalog.lock().unwrap();
            if !c.layout_dirty {
                return Ok(());
            }
            c.layout.clone().unwrap()
        };
        let bytes = serde_json::to_vec(&layout)?;
        ensure!(bytes.len() <= 4096 && self.current());
        publish(&self.root(true)?.join("layout.json"), &bytes)?;
        let mut c = self.files().catalog.lock().unwrap();
        if c.layout.as_ref() == Some(&layout) {
            c.layout_dirty = false;
        }
        Ok(())
    }

    pub(crate) fn load(&self) -> Result<bool> {
        self.check()?;
        let files = self.files();
        let _io = files.io.lock().unwrap();
        if files.catalog.lock().unwrap().loaded {
            return Ok(false);
        }
        let root = self.root(true)?;
        let recent = root.join("recent.json");
        // A damaged or inaccessible recent list must not hide unrelated
        // recovery records. Each record still has to pass its own checks.
        let mut history = reader(&recent, 1024 * 1024).ok().and_then(|data| serde_json::from_reader::<_, Vec<Recent>>(data).ok()).unwrap_or_default();
        history.retain(Recent::valid);
        history.truncate(RECENT);
        for entry in &mut history {
            entry.order = 0;
        }
        let mut cards = Vec::new();
        for entry in fs::read_dir(&root)?.take(4096).flatten() {
            let name = entry.file_name();
            if let Some(key) = name.to_str().and_then(|n| n.strip_suffix(".json"))
                && valid(key)
                && let Ok(card) = Card::read(&root, key, self.kind()?)
            {
                cards.push(card);
            }
        }
        cards.sort_by_key(|c| std::cmp::Reverse(c.saved));
        self.check()?;
        let mut catalog = files.catalog.lock().unwrap();
        catalog.recent = history;
        catalog.cards = cards;
        catalog.loaded = true;
        Ok(true)
    }

    pub(crate) fn recent(&self, order: u64, paths: Option<Vec<PathBuf>>) -> Result<()> {
        self.load()?;
        let files = self.files();
        let _io = files.io.lock().unwrap();
        let (mut recent, cleared) = {
            let c = files.catalog.lock().unwrap();
            (c.recent.clone(), c.forgotten_through)
        };
        if order <= cleared {
            return Ok(());
        }
        if let Some(paths) = &paths {
            let entry = Recent { key: key(), paths: paths.iter().map(|p| p.as_os_str().as_bytes().to_vec()).collect(), order };
            ensure!(entry.valid());
            if recent.iter().any(|e| e.paths == entry.paths && e.order >= order) {
                return Ok(());
            }
            recent.retain(|e| e.paths != entry.paths);
            let at = recent.partition_point(|e| e.order > order);
            recent.insert(at, entry);
            recent.truncate(RECENT);
        } else {
            recent.retain(|e| e.order > order);
        }
        self.check()?;
        publish(&self.root(true)?.join("recent.json"), &serde_json::to_vec(&recent)?)?;
        let mut c = files.catalog.lock().unwrap();
        c.recent = recent;
        if paths.is_none() {
            c.forgotten_through = order;
        }
        Ok(())
    }

    pub(crate) fn reopen(&self, entry: &Recent) -> Result<Vec<PathBuf>> {
        self.check()?;
        ensure!(entry.valid() && self.files().catalog.lock().unwrap().recent.iter().any(|item| item.key == entry.key));
        Ok(entry.paths())
    }

    pub(crate) fn save(&self, key: &str, name: &str, live: &AtomicBool, capture: Capture) -> Result<()> {
        ensure!(valid(key) && live.load(Ordering::Acquire));
        self.check()?;
        let root = self.root(true)?;
        let tmp = tempfile::Builder::new().permissions(fs::Permissions::from_mode(0o700)).prefix(".copy-").tempdir_in(&root)?;
        // A recorder can link sealed audio chunks from the preceding
        // committed copy, leaving only the changing tail to write.
        let previous = if self.options.foundation == crate::Foundation::WaveEditor { Card::read(&root, key, self.kind()?).ok().map(|card| card.object(&root)) } else { None };
        let state = capture(tmp.path(), previous.as_deref());
        ensure!(state.is_object() && live.load(Ordering::Acquire));
        let mut file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(tmp.path().join("document.json"))?;
        {
            let mut data = io::BufWriter::new(Limited { file: &mut file, left: LIMIT });
            serde_json::to_writer(&mut data, &state)?;
            data.flush()?;
        }
        file.sync_all()?;
        File::open(tmp.path())?.sync_all()?;
        let card = Card {
            version: KIND,
            kind: self.kind()?.into(),
            key: key.into(),
            object: self::key(),
            name: name.chars().filter(|c| !c.is_control()).take(256).collect(),
            saved: SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default().as_secs(),
        };
        let object = card.object(&root);
        let record = root.join(format!("{key}.json"));
        self.check()?;
        let _io = self.files().io.lock().unwrap();
        ensure!(self.current() && live.load(Ordering::Acquire));
        let old = Card::read(&root, key, self.kind()?).ok();
        fs::rename(tmp.path(), &object)?;
        // Renaming the directory alone doesn't commit a new version.
        // If publishing fails the old record still points to its files.
        if let Err(e) = publish(&record, &serde_json::to_vec(&card)?) {
            if Card::read(&root, key, self.kind()?).is_ok_and(|c| c.object != card.object) {
                let _ = fs::remove_dir_all(&object);
            }
            return Err(e);
        }
        if let Some(old) = old {
            let _ = fs::remove_dir_all(old.object(&root));
        }
        Ok(())
    }

    pub(crate) fn read(&self, card: &Card) -> Result<(PathBuf, Value)> {
        self.check()?;
        let root = self.root(false)?;
        let current = Card::read(&root, &card.key, self.kind()?)?;
        ensure!(current.object == card.object);
        let folder = current.object(&root);
        let state = serde_json::from_reader::<_, Value>(reader(&folder.join("document.json"), LIMIT)?)?;
        ensure!(state.is_object());
        self.check()?;
        Ok((folder, state))
    }

    // Only explicit decisions remove abandoned copies. A stale recovery
    // panel cannot delete a later copy of the same tab.
    pub(crate) fn discard(&self, card: &Card) -> Result<()> {
        self.check()?;
        let _io = self.files().io.lock().unwrap();
        let root = self.root(false)?;
        let current = Card::read(&root, &card.key, self.kind()?)?;
        ensure!(current.object == card.object && self.current());
        self.remove(&root, &current)?;
        self.files().catalog.lock().unwrap().cards.retain(|c| c.key != card.key);
        Ok(())
    }

    fn remove(&self, root: &Path, card: &Card) -> Result<()> {
        fs::remove_file(root.join(format!("{}.json", card.key)))?;
        File::open(root)?.sync_all()?;
        fs::remove_dir_all(card.object(root))?;
        Ok(())
    }

    pub(crate) fn retire(&self, key: &str) -> Result<()> {
        ensure!(valid(key));
        let _io = self.files().io.lock().unwrap();
        let root = self.root(false)?;
        match Card::read(&root, key, self.kind()?) {
            Ok(card) => self.remove(&root, &card)?,
            Err(error) if error.downcast_ref::<io::Error>().is_some_and(|e| e.kind() == io::ErrorKind::NotFound) => {}
            Err(error) => return Err(error),
        }
        self.files().catalog.lock().unwrap().cards.retain(|c| c.key != key);
        Ok(())
    }

    pub(crate) fn discard_waiting(&self) {
        let reserved: Vec<_> = self.files().catalog.lock().unwrap().live.iter().filter(|(_, owner)| **owner == Some(self.window)).map(|(key, _)| key.clone()).collect();
        for key in reserved {
            if self.current() {
                let _ = self.retire(&key);
            }
        }
    }
}

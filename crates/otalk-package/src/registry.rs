//! Every candidate names immutable source objects. The rename of active.json
//! is the one decision a reader needs after a crash.

mod activation;
mod navigation;
mod offers;
pub use offers::Consumer;
mod repair;
mod saves;
mod storage;
pub use repair::{Comparison, Diagnosis, Issue, SourcePreview};

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail, ensure};
use otalk_lang::Program;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use uuid::Uuid;

use crate::{Effective, HOST, Layer, Package, archive, label, slug};

const REVISION_FORMAT: u32 = 1;
const MAX_METADATA: usize = 4 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct LiveInputs {
    pub schema: String,
    pub records: String,
    pub grants: String,
}

/// A visible receipt may still be waiting for the windows' decision.
/// An error here prevents the editor from reporting success too early.
pub type Finish = Box<dyn FnOnce(bool) -> Result<()> + Send>;
type Coordinator = fn(&Path, &Candidate) -> Result<Finish>;
static COORDINATOR: OnceLock<Coordinator> = OnceLock::new();

/// Install the process's window coordinator at startup. It runs on the
/// committing worker while windows reach a message boundary. Its returned
/// callback learns the outcome after the registry releases the lock.
pub fn coordinate_activation(hook: Coordinator) {
    let _ = COORDINATOR.set(hook);
}

type Observer = fn(&Path, &str) -> Result<LiveInputs>;
static OBSERVER: OnceLock<Observer> = OnceLock::new();

/// Install the host's record and grant reader once at process startup.
/// When present, the host supplies both snapshots. The broker can take
/// its own locks because the registry holds none while calling it.
pub fn observe_live_inputs(read: fn(&Path, &str) -> Result<LiveInputs>) {
    let _ = OBSERVER.set(read);
}

impl Registry {
    /// Read the broker's current versions for a preview. Standalone
    /// callers without an observer receive `None`.
    pub fn observe(&self, app: &str) -> Result<Option<LiveInputs>> {
        crate::app_id(app)?;
        if self.staging {
            return Ok(None);
        }
        OBSERVER.get().map(|read| read(&self.root, app)).transpose().context("Cannot read the live schema, record versions and grants. Try the preview again.")
    }

    fn coordinator(&self) -> Option<&'static Coordinator> {
        COORDINATOR.get().filter(|_| !self.staging)
    }
}

/// A host supplies this only after checking code, settings and access in
/// isolation. Its revision pins both the source and the compiler output.
#[derive(Clone, Debug)]
pub struct Proof {
    pub inputs: LiveInputs,
    source: Arc<str>,
    ends: usize,
    compiled: String,
    source_name: String,
    offers: BTreeMap<String, String>,
    imports: BTreeMap<String, BTreeMap<String, String>>,
}

impl Proof {
    pub fn new(program: &Program) -> Self {
        use sha2::{Digest, Sha256};
        use std::fmt::{self, Write};
        struct Hash(Sha256);
        impl Write for Hash {
            fn write_str(&mut self, value: &str) -> fmt::Result {
                self.0.update(value.as_bytes());
                Ok(())
            }
        }
        let mut hash = Hash(Sha256::new());
        // Debug formatting streams the instruction and operand tables into
        // the hash. This key expires with the host, like cached bytecode.
        write!(hash, "{HOST} {:?} {:?}", program.funcs, program.tables).expect("writing to a digest");
        let imports = program.import_signatures();
        let offers = if program.offers.is_empty() { BTreeMap::new() } else { program.interface().offer_signatures() };
        Self { inputs: LiveInputs::default(), source: program.source.clone(), ends: program.ends, compiled: hex::encode(hash.0.finalize()), source_name: program.name.to_string(), offers, imports }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Receipt {
    pub format: u32,
    pub id: String,
    pub name: String,
    pub version: u32,
    pub publisher: String,
    pub revision: String,
    pub previous: Option<String>,
    pub working: Option<String>,
    pub enabled: bool,
    pub installed: bool,
    pub layers: Vec<String>,
    pub disabled: BTreeSet<String>,
    pub versions: Vec<u32>,
    pub base_sha256: String,
    pub layer_sha256: BTreeMap<String, String>,
    pub dependencies: BTreeMap<String, u32>,
    pub generation: u64,
    pub retired: BTreeSet<String>,
    /// An uninstalled layer may still have private state in this profile.
    #[serde(default)]
    pub layer_origins: BTreeMap<String, String>,
    pub trusted: bool,
    pub source_name: String,
    pub offers: BTreeMap<String, String>,
    pub imports: BTreeMap<String, BTreeSet<String>>,
    /// The durable decision also survives a lost write to the draft history.
    pub decision: Event,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Draft,
    Checking,
    Ready,
    Waiting,
    Active,
    Rejected,
    Cancelled,
    Reverted,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Event {
    pub draft: String,
    pub actor: String,
    pub at: u64,
    pub phase: Phase,
    pub revision: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Registry {
    root: PathBuf,
    staging: bool,
}

/// Saving advances only the editor that made the save. A cloned editor
/// keeps its own precondition even if it shares the draft ID.
#[derive(Default, Debug)]
struct Observed(std::sync::Mutex<String>);

impl Observed {
    fn token(&self) -> String {
        self.0.lock().unwrap().clone()
    }

    fn set(&self, token: &str) {
        token.clone_into(&mut self.0.lock().unwrap());
    }
}

impl Clone for Observed {
    fn clone(&self) -> Self {
        Self(std::sync::Mutex::new(self.token()))
    }
}

#[derive(Clone, Debug)]
pub struct Draft {
    pub id: String,
    pub expected: Option<String>,
    pub base: Package,
    pub layers: Vec<Layer>,
    pub disabled: BTreeSet<String>,
    pub settings: BTreeMap<String, Value>,
    pub(crate) accepted: BTreeMap<String, Layer>,
    pub(crate) skipped: BTreeMap<String, BTreeSet<String>>,
    generation: u64,
    published: String,
    rollback: bool,
    safe: bool,
    // Only an activation taken directly from read_layers follows the
    // working files. Reopening a saved draft is a separate edit.
    from_editor: bool,
    movement: Option<navigation::Movement>,
    observed: Observed,
    pub(crate) layer_origins: BTreeMap<String, String>,
    pub(crate) shipped: Arc<BTreeMap<String, String>>,
}

// Approval compares source, settings and revision. The draft file's
// save token, editor watch and Undo or Redo request belong to the caller.
impl PartialEq for Draft {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
            && self.expected == other.expected
            && self.base == other.base
            && self.layers == other.layers
            && self.disabled == other.disabled
            && self.settings == other.settings
            && self.accepted == other.accepted
            && self.skipped == other.skipped
            && self.generation == other.generation
            && self.published == other.published
            && self.rollback == other.rollback
            && self.safe == other.safe
    }
}
impl Eq for Draft {}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Snapshot {
    base: String,
    published: String,
    layers: Vec<String>,
    disabled: BTreeSet<String>,
    settings: BTreeMap<String, Value>,
    accepted: BTreeMap<String, String>,
    skipped: BTreeMap<String, BTreeSet<String>>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Pending {
    #[serde(default)]
    stamp: String,
    #[serde(default)]
    attempt: String,
    format: u32,
    expected: Option<String>,
    generation: u64,
    snapshot: Snapshot,
    rollback: bool,
    events: Vec<Event>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Revision {
    format: u32,
    parent: Option<String>,
    draft: String,
    actor: String,
    at: u64,
    snapshot: Snapshot,
    host: u32,
    compiled: String,
    source_name: String,
    offers: BTreeMap<String, String>,
    imports: BTreeMap<String, BTreeMap<String, String>>,
    inputs: LiveInputs,
    dependencies: BTreeMap<String, (String, u64)>,
    // Preserve the editor's files even if a later process has to roll
    // this revision back before its first successful frame.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    from_editor: bool,
    // These links participate in the ID of a new Undo or Redo. Omitting
    // them keeps the serialized bytes of ordinary and older revisions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    navigation: Option<navigation::Links>,
}

impl Revision {
    fn operations(&self) -> BTreeMap<String, BTreeSet<String>> {
        self.imports.iter().map(|(provider, calls)| (provider.clone(), calls.keys().cloned().collect())).collect()
    }
}

#[derive(Clone, Debug)]
pub struct Candidate {
    app: String,
    attempt: String,
    revision: Revision,
    receipt: Receipt,
}

impl Candidate {
    pub fn draft_id(&self) -> &str {
        &self.revision.draft
    }

    pub fn inputs(&self) -> &LiveInputs {
        &self.revision.inputs
    }

    pub fn receipt(&self) -> &Receipt {
        &self.receipt
    }
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos() as u64
}

impl Draft {
    /// Only a draft read directly from the editor files follows later saves.
    pub fn is_editor_save(&self) -> bool {
        self.from_editor
    }

    /// An ordinary edit without imports has all its code in this draft.
    /// Installs, rollbacks and safe starts use the registry's normal order.
    pub fn can_check_during_save(&self) -> bool {
        self.expected.is_some() && !self.safe && !self.rollback && self.base.manifest.dependencies.is_empty()
    }

    /// Identifies the last save this editor made or loaded, including
    /// disabled layers. A new draft has an empty stamp until its first save.
    pub fn saved_stamp(&self) -> String {
        self.observed.token()
    }

    pub fn effective(&self) -> Result<Effective> {
        self.validate_layers()?;
        let enabled: Vec<_> = self.layers.iter().filter(|l| !self.disabled.contains(&l.info.id)).collect();
        let mut out = self.base.compose(&enabled)?;
        out.settings.extend(self.settings.clone());
        if !self.disabled.is_empty() && !out.settings.is_empty() {
            let active: BTreeSet<_> = enabled.iter().flat_map(|layer| layer.added_settings()).collect();
            for layer in &self.layers {
                if self.disabled.contains(&layer.info.id) {
                    for name in layer.added_settings() {
                        if !active.contains(&name) {
                            out.settings.remove(&name);
                        }
                    }
                }
            }
        }
        Ok(out)
    }

    fn validate_layers(&self) -> Result<()> {
        let mut ids = BTreeSet::new();
        let mut size = 0;
        for layer in &self.layers {
            self.check_origin(&layer.info)?;
            ensure!(ids.insert(&layer.info.id), "Duplicate layer ID {}.", layer.info.id);
            ensure!(layer.info.app == self.base.manifest.id, "The layer {} belongs to {}.", layer.info.id, layer.info.app);
            size += layer.source().len() + layer.assets.values().map(Vec::len).sum::<usize>();
        }
        ensure!(ids.len() <= crate::MAX_FILES && size <= crate::MAX_BYTES, "The personal layers exceed the package size limit.");
        ensure!(self.disabled.iter().all(|id| ids.contains(id)), "A disabled layer is missing.");
        Ok(())
    }

    fn check_origin(&self, info: &crate::LayerInfo) -> Result<()> {
        ensure!(self.layer_origins.get(&info.id).is_none_or(|old| *old == info.origin), "The origin of {} changed. Install it under a new ID.", info.id);
        Ok(())
    }

    pub fn put(&mut self, layer: Layer) -> Result<()> {
        let info = &layer.info;
        self.check_origin(info)?;
        ensure!(info.app == self.base.manifest.id, "This layer belongs to {}.", info.app);
        if let Some(old) = self.layers.iter_mut().find(|l| l.info.id == info.id) {
            ensure!(old.info.origin == info.origin, "The origin of {} changed. Install it under a new ID.", info.id);
            if old.info.version != info.version {
                let conflicts = self.adopt(layer, &BTreeMap::new())?;
                ensure!(conflicts.is_empty(), "Resolve the conflicting operations before updating this layer. {}", conflicts.iter().map(|c| c.key.as_str()).collect::<Vec<_>>().join(", "));
                return Ok(());
            }
            *old = layer;
        } else {
            self.accepted.insert(layer.info.id.clone(), layer.clone());
            self.layers.push(layer);
        }
        Ok(())
    }

    pub fn dependents(&self, id: &str) -> Vec<String> {
        let mut found = BTreeSet::from([id.to_owned()]);
        loop {
            let count = found.len();
            for layer in &self.layers {
                if !self.disabled.contains(&layer.info.id) && layer.info.requires.iter().any(|id| found.contains(id)) {
                    found.insert(layer.info.id.clone());
                }
            }
            if found.len() == count {
                found.remove(id);
                return found.into_iter().collect();
            }
        }
    }

    pub fn toggle(&mut self, id: &str, enabled: bool) -> Result<()> {
        ensure!(self.layers.iter().any(|l| l.info.id == id), "No layer has the ID {id}.");
        if enabled {
            self.disabled.remove(id);
        } else {
            let users = self.dependents(id);
            ensure!(users.is_empty(), "Disable these layers first. {}", users.join(", "));
            self.disabled.insert(id.into());
        }
        Ok(())
    }

    pub fn remove(&mut self, id: &str) -> Result<()> {
        self.toggle(id, false)?;
        self.disabled.remove(id);
        if let Some(layer) = self.layers.iter().find(|l| l.info.id == id) {
            for name in layer.added_settings() {
                if !self.layers.iter().filter(|l| l.info.id != id).any(|l| l.added_settings().any(|s| s == name)) {
                    self.settings.remove(&name);
                }
            }
        }
        self.layers.retain(|l| l.info.id != id);
        self.accepted.remove(id);
        self.skipped.remove(id);
        Ok(())
    }

    pub fn reorder(&mut self, ids: &[String]) -> Result<()> {
        let order: BTreeMap<_, _> = ids.iter().enumerate().map(|(i, id)| (id, i)).collect();
        ensure!(order.len() == ids.len() && ids.len() == self.layers.len() && self.layers.iter().all(|l| order.contains_key(&l.info.id)), "List each layer ID once.");
        self.layers.sort_by_key(|l| order[&l.info.id]);
        Ok(())
    }
}

impl Registry {
    pub fn new(profile_root: impl AsRef<Path>) -> Self {
        Self { root: profile_root.as_ref().to_owned(), staging: false }
    }

    /// Build a new profile before the host publishes its directory. The
    /// installer owns the record store here. No window can vote on it yet.
    pub fn in_staging(folder: &tempfile::TempDir) -> Result<Self> {
        ensure!(fs::read_dir(folder.path())?.next().is_none(), "Start the installation in an empty folder.");
        Ok(Self { root: folder.path().canonicalize()?, staging: true })
    }

    pub fn user() -> Result<Self> {
        Ok(Self::new(olo_xdg::user_data_home().context("Set an absolute XDG data directory.")?.join("olo/otalk")))
    }

    fn app(&self, id: &str) -> Result<PathBuf> {
        crate::app_id(id)?;
        let path = self.root.join(id);
        if path.try_exists()? {
            ensure!(path.symlink_metadata()?.is_dir(), "Use a real directory for {id}.");
        }
        Ok(path)
    }

    pub fn active_path(&self, id: &str) -> Result<PathBuf> {
        Ok(self.app(id)?.join("active.json"))
    }

    pub fn layer_path(&self, app: &str, layer: &str) -> Result<PathBuf> {
        slug(layer)?;
        Ok(self.app(app)?.join("layers").join(format!("{layer}.otalk")))
    }

    pub fn watch_layers(&self, app: &str, changed: impl Fn() + Send + Sync + 'static) -> Result<olo_watch::Watch> {
        let path = std::path::absolute(self.app(app)?.join("layers"))?;
        olo_watch::watch([path], move |_| changed()).context("Cannot watch the personal layer directory.")
    }

    /// Read a complete batch of editor saves into a fresh draft. An
    /// incomplete save stays in layers/ and cannot change the live source.
    /// Activation rechecks the working files and never writes back to them.
    pub fn read_layers(&self, app: &str) -> Result<Draft> {
        let mut draft = self.edit(app)?;
        draft.from_editor = true;
        let mut files = Vec::new();
        for entry in fs::read_dir(self.app(app)?.join("layers"))? {
            let entry = entry?;
            let path = entry.path();
            if saves::layer_name(&entry.file_name()) {
                ensure!(entry.file_type()?.is_file(), "Use a regular file for {}.", path.display());
                ensure!(files.len() < crate::MAX_FILES, "Too many layer files.");
                files.push(path);
            }
        }
        files.sort();
        for path in files {
            let mut layer = Layer::parse(str::from_utf8(&archive::read(&path, archive::MAX_SOURCE)?)?)?;
            ensure!(path.file_stem().is_some_and(|stem| stem == layer.info.id.as_str()), "Name the layer file {}.otalk.", layer.info.id);
            if let Some(existing) = draft.layers.iter().find(|l| l.info.id == layer.info.id) {
                layer.assets.clone_from(&existing.assets);
            } else if draft.layer_origins.contains_key(&layer.info.id) {
                // A repair can recover an editor file after its saved
                // object was lost. Only an explicit enable may run it.
                draft.disabled.insert(layer.info.id.clone());
            }
            draft.put(layer)?;
        }
        Ok(draft)
    }

    pub fn list(&self) -> Result<Vec<Receipt>> {
        let mut out = vec![];
        if self.root.try_exists()? {
            for item in fs::read_dir(&self.root)? {
                let item = item?;
                let Some(id) = item.file_name().to_str().map(str::to_owned) else { continue };
                if crate::app_id(&id).is_ok() && item.file_type()?.is_dir() && self.active_path(&id)?.try_exists()? {
                    let receipt = self.status(&id)?;
                    if receipt.installed {
                        out.push(receipt);
                    }
                }
            }
        }
        out.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(out)
    }

    pub fn status(&self, id: &str) -> Result<Receipt> {
        let receipt: Receipt = read_json(&self.active_path(id)?).with_context(|| format!("Cannot read the installation of {id}"))?;
        ensure!(receipt.format == REVISION_FORMAT && receipt.id == id, "Unsupported or misplaced receipt for {id}.");
        check_digest(&receipt.revision)?;
        Ok(receipt)
    }

    fn current(&self, app: &str) -> Result<Option<Receipt>> {
        self.active_path(app)?.try_exists()?.then(|| self.status(app)).transpose()
    }

    pub fn launch(&self, id: &str, safe: bool) -> Result<Effective> {
        let status = self.status(id)?;
        ensure!(status.installed && status.enabled, "Enable {id} before opening it.");
        let draft = self.restore(&status, &status.revision, safe)?;
        self.dependencies(&draft.base)?;
        draft.effective()
    }

    pub fn edit(&self, id: &str) -> Result<Draft> {
        let status = self.status(id)?;
        ensure!(status.installed, "Install {id} before editing it.");
        self.restore(&status, &status.revision, false)
    }

    /// Return the publisher's original package for the active installation
    /// that produced this draft. An edited source may have the same app
    /// ID as a bundled app without ever having installed that release.
    pub fn installed_base(&self, draft: &Draft) -> Result<Package> {
        let id = &draft.base.manifest.id;
        let live = self.check_current(id, draft.expected.as_deref(), draft.generation)?.context("Install the app before opening it.")?;
        ensure!(live.installed && live.enabled, "Enable {id} before opening it.");
        let revision = self.read_revision(id, &live.revision)?;
        ensure!(draft.published == revision.snapshot.published, "The installed release changed. Reopen {id}.");
        self.published(id, &revision.snapshot.published)
    }

    /// A repair session must still open if a personal source object is lost.
    pub fn base(&self, id: &str) -> Result<Draft> {
        let status = self.status(id)?;
        ensure!(status.installed, "Install {id} before opening it.");
        self.restore(&status, &status.revision, true)
    }

    pub fn revision(&self, id: &str, revision: &str) -> Result<Draft> {
        let status = self.status(id)?;
        let mut draft = self.restore(&status, revision, false)?;
        draft.rollback = true;
        Ok(draft)
    }

    /// The publication immediately before a saved revision, including an
    /// Undo or Redo. Older drafts can refer to declarations in that source.
    pub fn parent_revision(&self, id: &str, revision: &str) -> Result<Option<String>> {
        Ok(self.read_revision(id, revision)?.parent)
    }

    /// Return the prior revision only if turning off this one layer
    /// was the whole change. Compare stored package and layer digests
    /// so a renamed layer or a replacement asset counts as an edit.
    pub fn before_disabling(&self, app: &str, revision: &str, layer: &str) -> Result<Option<(String, LiveInputs)>> {
        let mut current = self.read_revision(app, revision)?;
        let Some(parent) = current.parent else { return Ok(None) };
        if !current.snapshot.disabled.remove(layer) {
            return Ok(None);
        }
        let previous = self.read_revision(app, &parent)?;
        Ok((current.snapshot == previous.snapshot && current.host == previous.host && current.dependencies == previous.dependencies).then_some((parent, previous.inputs)))
    }

    pub fn rollback(&self, id: &str) -> Result<Draft> {
        let status = self.status(id)?;
        let previous = status.previous.as_deref().context("This app has no earlier revision.")?;
        let mut draft = self.restore(&status, previous, false)?;
        draft.rollback = true;
        Ok(draft)
    }
}

fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T> {
    ensure!(path.symlink_metadata()?.is_file(), "Expected a regular file at {}.", path.display());
    Ok(serde_json::from_slice(&archive::read(path, MAX_METADATA)?)?)
}

fn encode_json<T: Serialize>(value: &T) -> Result<Vec<u8>> {
    let body = serde_json::to_vec(value)?;
    ensure!(body.len() <= MAX_METADATA, "This revision exceeds the metadata limit.");
    Ok(body)
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    archive::atomic(path, &encode_json(value)?)
}

fn check_digest(hash: &str) -> Result<()> {
    ensure!(hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()), "Invalid revision or source object ID.");
    Ok(())
}

fn directory(path: &Path) -> Result<()> {
    if !path.try_exists()? {
        fs::DirBuilder::new().recursive(true).mode(0o700).create(path)?;
        File::open(archive::parent(path))?.sync_all()?;
    }
    ensure!(path.symlink_metadata()?.is_dir(), "Expected a directory at {}.", path.display());
    Ok(())
}

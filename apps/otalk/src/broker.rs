//! A single owner serializes schema changes and keeps the record service alive
//! while at least one window or command holds a shared lease.

use std::collections::BTreeSet;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use anyhow::{Context, Result, bail, ensure};
use otalk_package::{Draft, Effective, Registry};
use otalk_store::{Long, Parts, Ready, Scope, Store};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::profile::{self, Profile, now};
use crate::wire;

const PROTOCOL: u32 = 1;

fn hello(profile: &Profile) -> Value {
    json!({"profile":profile.key,"protocol":PROTOCOL,"permission_labels":true})
}

fn compatible(profile: &Profile, greeting: &Value) -> Result<()> {
    ensure!(greeting["protocol"] == PROTOCOL, "Incompatible otalk data protocol. Close the other otalk windows and reopen them with the same host version.");
    ensure!(greeting["profile"] == profile.key, "The owner serves a different profile.");
    Ok(())
}

pub fn initialize(path: &Path, name: &str) -> Result<Value> {
    use otalk_examples::Profile as Sample;
    let sample = match name {
        "atlas" => Sample::Atlas,
        "rae" => Sample::Rae,
        "blank" | "large" => Sample::Blank,
        _ => bail!("Choose atlas, rae, blank or large."),
    };
    new_fixture(path, name, |p, registry, store| {
        // Only these three embedded programs receive sample access. A marker
        // file, publisher string or launch cannot grant it.
        for package in otalk_examples::embedded()? {
            let ready = install_sample(p, registry, store, package)?;
            for n in &ready.program.needs {
                store.grant(&ready, &n.access, Long::Always, now())?;
            }
        }
        let hours = store.bound("hours")?;
        let billing = Scope { caller: caller_key("billing", &p.registry().status("billing")?.revision), ..Default::default() };
        store.grant_read(&hours, "Entry", &billing, Long::Always, now(), &["deleted", "start"])?;
        if name == "large" { otalk_examples::seed_large(store) } else { otalk_examples::seed(store, sample) }
    })
}

pub fn initialize_demo(path: &Path, id: &str) -> Result<Value> {
    let package = otalk_examples::demo(id)?;
    new_fixture(path, id, |p, registry, store| {
        let ready = install_sample(p, registry, store, package)?;
        ensure!(ready.program.needs.is_empty(), "The {id} demo requests access.");
        Ok(())
    })
}

fn install_sample(profile: &Profile, registry: &Registry, store: &Store, package: otalk_package::Package) -> Result<Arc<Ready>> {
    let draft = registry.propose(package)?;
    let installed = otalk_tools::activate(registry, &draft, "sample")?;
    bind(profile, store, &installed.id, false, &installed.revision)
}

fn new_fixture(path: &Path, name: &str, setup: impl FnOnce(&Profile, &Registry, &Store) -> Result<()>) -> Result<Value> {
    ensure!(path.is_absolute() && !path.try_exists()?, "Choose a new, absolute path for the sample profile.");
    let parent = path.parent().context("Choose a new directory.")?;
    let staging = tempfile::Builder::new().permissions(std::fs::Permissions::from_mode(0o700)).prefix(".otalk-").tempdir_in(parent)?;
    let registry = Registry::in_staging(&staging)?;
    let p = Profile::new(Some(staging.path()))?;
    profile::export(&p.root.join(".fixture"), name.as_bytes())?;
    let store = Store::open(&p.records()?)?;
    setup(&p, &registry, &store)?;
    drop(store);
    let installed = p.registry().list()?;
    // Reserve the destination atomically. A concurrent init must not replace it.
    let src = std::ffi::CString::new(staging.path().as_os_str().as_encoded_bytes())?;
    let dst = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())?;
    // SAFETY: the C strings above live through the call and both paths are absolute.
    if unsafe { libc::renameat2(libc::AT_FDCWD, src.as_ptr(), libc::AT_FDCWD, dst.as_ptr(), libc::RENAME_NOREPLACE) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    let _ = staging.keep();
    File::open(parent)?.sync_all()?;
    Ok(json!({"sample":name, "installed":installed}))
}

pub fn caller_key(app: &str, revision: &str) -> String {
    format!("{app}@{revision}")
}

pub fn load(profile: &Profile, id: &str, safe: bool) -> Result<Draft> {
    let reg = profile.registry();
    let status = reg.status(id)?;
    ensure!(status.enabled && status.installed, "{id} is disabled or no longer installed.");
    let draft = if safe { reg.base(id)? } else { reg.edit(id)? };
    ensure!(draft.expected.as_deref() == Some(&status.revision), "{id} changed. Retry with the new revision.");
    Ok(draft)
}

pub(super) fn parts(draft: &Draft, mut app: Effective) -> Parts {
    let metadata = take_metadata(draft, &mut app);
    Parts { code: app.source, checks: app.checks, ..metadata }
}

// Keep the code, checks and source owners together for layer verification.
fn take_metadata(draft: &Draft, app: &mut Effective) -> Parts {
    use std::mem::take;
    let mut extra = serde_json::Map::new();
    extra.insert("otalk_base".into(), Value::String(take(&mut app.base_sha256)));
    extra.insert("otalk_revision".into(), json!(draft.expected));
    extra.insert("otalk_layers".into(), json!(app.grant_sha256));
    Parts { title: draft.base.manifest.name.clone(), spec: take(&mut app.spec), settings: take(&mut app.settings).into_iter().collect(), extra, ..Default::default() }
}

// Store the resolved owners with the binding. A changed layer cannot
// inherit a base read through a helper or through an omitted argument.
fn bound_parts(profile: &Profile, draft: &Draft, source: Effective) -> Result<Parts> {
    if source.order.is_empty() {
        return Ok(parts(draft, source));
    }
    let program = source.compile(&otalk_tools::interfaces(&profile.registry(), draft)?)?;
    let (reads, offers) = read_scopes(&source, &program)?;
    let mut result = parts(draft, source);
    result.extra.insert("otalk_reads".into(), reads);
    result.extra.insert("otalk_offer_reads".into(), offers);
    Ok(result)
}

fn read_scopes(source: &Effective, program: &otalk_lang::Program) -> Result<(Value, Value)> {
    let mut reads = std::collections::BTreeMap::<&str, BTreeSet<&str>>::new();
    let mut offers = std::collections::BTreeMap::<&str, BTreeSet<(String, String)>>::new();
    reads.entry("").or_default();
    offers.entry("").or_default();
    for layer in &source.order {
        reads.entry(layer).or_default();
        offers.entry(layer).or_default();
    }
    let read_offer = |access: &otalk_lang::access::Access| match access {
        otalk_lang::access::Access::App(app, name) if program.from_others.iter().any(|(other, offer)| other == app && offer.name == *name && !offer.acts) => Some((app.to_string(), name.to_string())),
        _ => None,
    };
    for need in &program.needs {
        let owner = source.layer_at(need.at.start as usize).unwrap_or_default();
        if let otalk_lang::access::Access::Read(kind) = &need.access {
            reads.entry(owner).or_default().insert(kind);
        } else if let Some(key) = read_offer(&need.access) {
            offers.entry(owner).or_default().insert(key);
        }
    }
    for (layer, operation) in source.layer_uses(program) {
        if let otalk_lang::access::Access::Read(kind) = operation {
            reads.entry(layer).or_default().insert(kind);
        } else if let Some(key) = read_offer(operation) {
            offers.entry(layer).or_default().insert(key);
        }
    }
    Ok((serde_json::to_value(reads)?, serde_json::to_value(offers)?))
}

pub fn bind(profile: &Profile, store: &Store, id: &str, safe: bool, expected: &str) -> Result<Arc<Ready>> {
    fn inner(profile: &Profile, store: &Store, id: &str, safe: bool, expected: &str, stack: &mut BTreeSet<String>) -> Result<Arc<Ready>> {
        ensure!(stack.len() < 32 && stack.insert(id.to_owned()), "Dependency cycle or excessive depth at {id}.");
        let draft = load(profile, id, safe)?;
        let guard = profile.lock(&format!("app-{id}"))?;
        if !safe {
            guard.try_lock_shared().map_err(|_| anyhow::anyhow!("Close the safe window of {id} before switching its data."))?;
        }
        ensure!(draft.expected.as_deref() == Some(expected), "{id} changed. Reopen its current revision.");
        for (dep, version) in &draft.base.manifest.dependencies {
            let status = profile.registry().status(dep)?;
            ensure!(status.version >= *version, "Update {dep} to version {version} before launching {id}.");
            inner(profile, store, dep, false, &status.revision, stack)?;
        }
        stack.remove(id);
        let mut effective = draft.effective()?;
        let previous = store.bound(id).ok();
        // Other windows may have already bound these exact inputs. A
        // safe launch uses the same receipt but skips the personal layers.
        if let Some(old) = &previous {
            let p = &old.version.parts;
            if p.extra.get("otalk_revision").and_then(Value::as_str) == Some(expected)
                && p.extra.get("otalk_base").and_then(Value::as_str) == Some(effective.base_sha256.as_str())
                && p.extra.get("otalk_layers") == Some(&json!(effective.grant_sha256))
                && p.code == effective.source
                && p.checks == effective.checks
                && p.spec == effective.spec
                && p.title == draft.base.manifest.name
                && p.settings.len() == effective.settings.len()
                && effective.settings.iter().all(|(k, v)| p.settings.get(k) == Some(v))
                && p.extra.contains_key("otalk_reads") != effective.order.is_empty()
                && p.extra.contains_key("otalk_offer_reads") != effective.order.is_empty()
            {
                return Ok(old.clone());
            }
        }
        let ready = if !effective.order.is_empty() && draft.base.manifest.dependencies.is_empty() {
            let parts = Parts { code: effective.source.clone(), checks: effective.checks.clone(), ..take_metadata(&draft, &mut effective) };
            store.bind_local_layers(id, parts, now(), |program| {
                effective.verify(program)?;
                read_scopes(&effective, program)
            })?
        } else {
            store.bind(id, bound_parts(profile, &draft, effective)?, now())?
        };
        if let Some(old) = previous
            && old.version.id != ready.version.id
        {
            let active = profile.registry().status(id)?;
            let current = &ready.version.parts.extra;
            let last = &old.version.parts.extra;
            // The failed program already bound a new schema when a later
            // window refused its state. Restore only the exact prior code.
            if !safe
                && active.decision.phase == otalk_package::Phase::Reverted
                && active.decision.revision.as_deref() == last.get("otalk_revision").and_then(Value::as_str)
                && let Some(prior) = store.previous_version(&old)?
                && store.version(prior)?.parts == ready.version.parts
            {
                store.restore_grants(&store.ready(prior)?, &old, &ready, now())?;
            } else if last.get("otalk_base").is_some() && last.get("otalk_base") == current.get("otalk_base") {
                let mut scopes = vec![Scope::default()];
                for caller in profile.registry().consumers(id)? {
                    let key = caller_key(&caller.id, &profile.registry().status(&caller.id)?.revision);
                    scopes.push(Scope { caller: key, ..Default::default() });
                }
                if let (Some(before), Some(after)) = (last.get("otalk_layers").and_then(Value::as_object), current.get("otalk_layers").and_then(Value::as_object)) {
                    for (layer, digest) in before {
                        if after.get(layer) == Some(digest) {
                            scopes.push(Scope { layer: layer.clone(), ..Default::default() });
                        }
                    }
                }
                store.carry_grants_for(&old, &ready, &scopes, now())?;
            }
        }
        Ok(ready)
    }
    inner(profile, store, id, safe, expected, &mut BTreeSet::new())
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
enum Request {
    Hello,
    Inputs(String),
    MissingRead(String),
    AlwaysAllowed { id: String, revision: String },
    PreviousBases(String, i64),
    Context { app: String, base: String, draft: String, kinds: Vec<String> },
    Migration { id: String, draft: String },
    Bind { id: String, revision: String, safe: bool },
    Deactivate { id: String, remove: bool },
    Inspect,
    Inspector(otalk_inspector::Request),
    Review(crate::permission::Review),
    WindowReview(crate::permission::Review, String),
    Undo(i64),
}

fn handle(p: &Profile, store: &Store, request: Request) -> Result<Value> {
    match request {
        Request::Hello => Ok(hello(p)),
        Request::AlwaysAllowed { id, revision } => {
            let ready = store.bound(&id)?;
            ensure!(ready.version.parts.extra.get("otalk_revision").and_then(Value::as_str) == Some(&revision), "The app changed. Reload its permissions.");
            Ok(serde_json::to_value(store.always_allowed(&ready)?)?)
        }
        Request::MissingRead(id) => crate::permission::missing_read(p, store, &id),
        Request::Context { app, base, draft, kinds } => {
            crate::context::verify(store, p, &app, &base, &draft, &kinds)?;
            Ok(Value::Null)
        }
        Request::PreviousBases(id, version) => {
            let ready = store.bound(&id)?;
            ensure!(ready.version.id == version, "The app changed while looking up its previous packages.");
            Ok(serde_json::to_value(store.previous_bases(&ready.version)?)?)
        }
        Request::Migration { id, draft } => {
            let registry = p.registry();
            let current = registry.status(&id)?;
            let proposal = otalk_tools::candidate(&registry, &id, &draft, &current.revision)?;
            let previous = store.apps()?.into_iter().find(|app| app.origin == id).context("Open the app once before checking a change to its records.")?;
            let parts = bound_parts(p, &proposal, proposal.effective()?)?;
            let change = otalk_store::Change {
                apps: vec![otalk_store::To::Parts { app: previous.id, from: previous.version.id, parts }],
                who: "host".into(),
                sort: "preview".into(),
                at: now(),
                ..Default::default()
            };
            let preview = store.preview_change(&change).map_err(|_| anyhow::anyhow!("The change does not fit the installed records. Review its rules and mappings in the inspector."))?;
            ensure!(registry.status(&id)?.revision == current.revision, "The app changed. Check this draft again.");
            Ok(serde_json::to_value(preview)?)
        }
        Request::Inputs(id) => {
            let (schema, records, grants) = store.activation_inputs(&id, now())?;
            Ok(serde_json::to_value(otalk_package::LiveInputs { schema: schema.to_string(), records: records.to_string(), grants })?)
        }
        Request::Bind { id, revision, safe } => Ok(json!(bind(p, store, &id, safe, &revision)?.version.id)),
        Request::Review(_) | Request::WindowReview(..) => bail!("The permission worker must handle this request."),
        Request::Deactivate { id, remove } => {
            let reg = p.registry();
            let status = reg.status(&id)?;
            ensure!(status.installed, "{id} is already removed.");
            // Reserve the installation until its receipt is retired.
            // A running host can still hold unsaved work and cached grants.
            let lease;
            if remove {
                reg.can_remove(&id)?;
                lease = p.lock(&format!("app-{id}"))?;
                lease.try_lock().with_context(|| format!("Close all windows of {id} before removing it."))?;
                // Personal source and history can survive an uninstall.
                // A later installation must ask for native access again.
                olo_kit::app_access::RememberedAccess::clear(&p.root.join(&id)).map_err(anyhow::Error::msg)?;
            } else {
                reg.can_disable(&id)?;
            }
            // Close data access before changing registration. This invalidates
            // open connections and keeps every shared row and its history.
            if let Some(app) = store.apps()?.into_iter().find(|a| a.origin == id) {
                store.switch_in(&otalk_store::Change { apps: vec![otalk_store::To::Remove { app: app.id }], who: "owner".into(), sort: "removed".into(), at: now(), ..Default::default() })?;
            }
            let changed = if remove { reg.remove(&id)? } else { reg.enable(&id, false)? };
            Ok(serde_json::to_value(changed)?)
        }
        Request::Inspector(request) => Ok(serde_json::to_value(otalk_inspector::handle(request, store)?)?),
        Request::Inspect => Ok(serde_json::to_value(store.inspect(now())?)?),
        Request::Undo(sequence) => {
            let plan = store.plan_inverse(sequence)?;
            Ok(serde_json::to_value(otalk_inspector::undo(store, &plan, now(), [])?)?)
        }
    }
}

type Reply = std::result::Result<Value, String>;

pub struct Broker {
    _lease: File,
    permission_labels: bool,
    control: PathBuf,
    pub socket: PathBuf,
}

impl Broker {
    pub fn acquire(profile: &Profile) -> Result<Self> {
        let start = profile.lock("startup")?;
        start.lock()?;
        let lease = profile.lock("lease")?;
        lease.lock_shared()?;
        let dir = profile.run()?;
        let mut broker = Self { _lease: lease, permission_labels: false, control: dir.join("control"), socket: dir.join("data") };
        match UnixStream::connect(&broker.control) {
            Ok(connection) => {
                wire::configure(&connection)?;
                wire::send(&connection, &Request::Hello)?;
                let hello = wire::receive::<Reply>(&connection)?.map_err(anyhow::Error::msg)?;
                compatible(profile, &hello)?;
                broker.permission_labels = hello["permission_labels"] == true;
            }
            Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused) => {
                let (reader, writer) = UnixStream::pair()?;
                wire::configure(&reader)?;
                let mut child = Command::new(std::env::current_exe()?)
                    .env_remove("OLO_RESTORE")
                    .env_remove("OLO_RESTARTED")
                    .arg("--profile")
                    .arg(&profile.root)
                    .arg("_owner")
                    .stdin(Stdio::null())
                    .stdout(Stdio::from(OwnedFd::from(writer)))
                    .stderr(Stdio::null())
                    .spawn()?;
                std::thread::spawn(move || {
                    let _ = child.wait();
                });
                let greeting = wire::receive::<Reply>(&reader).context("The data owner stopped during startup.")?.map_err(anyhow::Error::msg)?;
                compatible(profile, &greeting)?;
                broker.permission_labels = greeting["permission_labels"] == true;
            }
            Err(e) => return Err(e.into()),
        }
        Ok(broker)
    }

    pub fn deactivate(&self, id: &str, remove: bool) -> Result<Value> {
        self.request(Request::Deactivate { id: id.to_owned(), remove })
    }

    pub fn review(&self, request: crate::permission::Review) -> Result<Value> {
        self.request(Request::Review(request))
    }

    pub fn review_over(&self, request: crate::permission::Review, window: otalk_kit::ReviewWindow) -> Result<Value> {
        let (stream, handle) = window.connect(&self.control)?;
        Self::send(stream, Request::WindowReview(request, handle))
    }

    pub fn migration(&self, id: &str, draft: &str) -> Result<Value> {
        self.request(Request::Migration { id: id.into(), draft: draft.into() })
    }

    pub fn previous_bases(&self, id: &str, version: i64) -> Result<Vec<String>> {
        Ok(serde_json::from_value(self.request(Request::PreviousBases(id.into(), version))?)?)
    }

    pub fn verify_context(&self, id: &str, base: &str, draft_id: &str, kinds: &[String]) -> Result<()> {
        self.request(Request::Context { app: id.into(), base: base.into(), draft: draft_id.into(), kinds: kinds.to_vec() })?;
        Ok(())
    }

    pub fn always_allowed(&self, id: &str, revision: &str) -> Result<BTreeSet<(String, String)>> {
        // An owner from before the upgrade can still serve other windows.
        // Keep its original picker until the owner restarts.
        if !self.permission_labels {
            return Ok(BTreeSet::new());
        }
        let approved = self.request(Request::AlwaysAllowed { id: id.into(), revision: revision.into() })?;
        Ok(serde_json::from_value(approved)?)
    }

    pub fn missing_read(&self, id: &str) -> Result<Option<otalk_kit::AccessRequest>> {
        let reply = self.request(Request::MissingRead(id.to_owned()))?;
        if reply.is_null() {
            return Ok(None);
        }
        Ok(Some(otalk_kit::AccessRequest {
            operation: reply["operation"].as_str().context("Unknown permission.")?.to_owned(),
            reason: reply["reason"].as_str().context("Missing permission details.")?.to_owned(),
        }))
    }

    fn request(&self, request: Request) -> Result<Value> {
        Self::send(UnixStream::connect(&self.control)?, request)
    }

    fn send(stream: UnixStream, request: Request) -> Result<Value> {
        wire::configure(&stream)?;
        if matches!(request, Request::Review(_) | Request::WindowReview(..) | Request::Inspector(_)) {
            stream.set_read_timeout(Some(std::time::Duration::from_secs(190)))?;
        }
        wire::send(&stream, &request)?;
        wire::receive::<Reply>(&stream)?.map_err(anyhow::Error::msg)
    }

    pub fn connect(&self, draft: &Draft, safe: bool) -> Result<otalk_data::Client> {
        let revision = draft.expected.clone().context("Install the package before opening it.")?;
        let id = &draft.base.manifest.id;
        let version = self.request(Request::Bind { id: id.clone(), revision, safe })?;
        let client = otalk_data::Client::connect(&self.socket, id)?;
        ensure!(version == client.version.id, "The active revision changed while this window opened.");
        Ok(client)
    }
}

pub fn live_inputs(root: &Path, id: &str) -> Result<otalk_package::LiveInputs> {
    let profile = Profile::new(Some(root))?;
    let owner = Broker::acquire(&profile)?;
    Ok(serde_json::from_value(owner.request(Request::Inputs(id.to_owned()))?)?)
}

pub fn inspector(profile: &Profile) -> Result<()> {
    let broker = Broker::acquire(profile)?;
    // Another process can hold the profile's startup lock across a reload.
    crate::reserve_launch()?;
    otalk_inspector::run(move |request| {
        let reply = broker.request(Request::Inspector(request))?;
        Ok(serde_json::from_value(reply)?)
    })
}

pub fn records(profile: &Profile, args: &[&str]) -> Result<()> {
    let owner = Broker::acquire(profile)?;
    match args {
        ["records"] => crate::output(&owner.request(Request::Inspect)?),
        ["backup" | "restore", path] => {
            let message = otalk_inspector::archive(
                |request| {
                    let reply = owner.request(Request::Inspector(request))?;
                    Ok(serde_json::from_value(reply)?)
                },
                Path::new(path),
                args[0] == "restore",
            )?;
            crate::output(&json!({"done":true,"message":message}))
        }
        ["undo-record", text] => crate::output(&owner.request(Request::Undo(text.parse()?))?),
        _ => bail!("Check the records command."),
    }
}

fn start(profile: &Profile) -> Result<(Store, otalk_data::Service, UnixListener)> {
    let dir = profile.run()?;
    let store = Store::open(&profile.records()?)?;
    if profile.fixture()? {
        store.set_zone(jiff::tz::TimeZone::get(otalk_examples::ZONE)?);
    }
    let service = otalk_data::Service::start(&store, &dir.join("data"))?;
    let path = dir.join("control");
    crate::profile::remove_socket(&path)?;
    Ok((store, service, UnixListener::bind(path)?))
}

pub fn serve(profile: &Profile) -> Result<()> {
    let mut stdout = io::stdout();
    let lease = profile.lock("lease")?;
    let owner = profile.lock("owner")?;
    let started = owner.try_lock().map_err(anyhow::Error::from).and_then(|_| start(profile));
    let reply: Reply = started.as_ref().map(|_| hello(profile)).map_err(|e| format!("{e:#}"));
    wire::write_packet(&mut stdout, &reply)?;
    let (store, service, listener) = started?;
    let p = profile.clone();
    let (stop, closing) = UnixStream::pair()?;
    listener.set_nonblocking(true)?;
    let control = profile.run()?.join("control");
    let thread = std::thread::spawn(move || {
        let reviewing = Arc::new(std::sync::Mutex::new(()));
        let mut workers: Vec<std::thread::JoinHandle<()>> = vec![];
        loop {
            let mut fds = [&closing as &dyn AsRawFd, &listener as &dyn AsRawFd].map(|fd| libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 });
            // SAFETY: both descriptors live in this thread through poll,
            // and fds is writable for the two elements passed here.
            if unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) } < 0 {
                if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            if fds[0].revents != 0 {
                break;
            }
            let socket = match listener.accept() {
                Ok((socket, _)) => socket,
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => continue,
                Err(_) => break,
            };
            let request = wire::configure(&socket).and_then(|_| wire::receive(&socket));
            if matches!(request, Ok(Request::Review(_) | Request::WindowReview(..) | Request::Inspector(_) | Request::Migration { .. } | Request::Context { .. })) {
                workers.retain(|job| !job.is_finished());
                if workers.len() >= 4 {
                    answer(&socket, Err("Wait for an inspection or transfer to finish.".into()));
                    continue;
                }
                let (profile, store, gate) = (p.clone(), store.clone(), reviewing.clone());
                workers.push(std::thread::spawn(move || {
                    let review = |check: crate::permission::Review, parent| {
                        let _guard = gate.try_lock().map_err(|_| anyhow::anyhow!("Finish reviewing the previous request first."))?;
                        check.ask(&profile, &store, parent)
                    };
                    let response = match request {
                        Ok(Request::Review(check)) => review(check, None),
                        Ok(Request::WindowReview(check, handle)) => review(check, Some((&socket, handle))),
                        other => other.and_then(|req| handle(&profile, &store, req)),
                    };
                    answer(&socket, response.map_err(|e| format!("{e:#}")));
                }));
                continue;
            }
            answer(&socket, request.and_then(|req| handle(&p, &store, req)).map_err(|e| format!("{e:#}")));
        }
        for job in workers {
            let _ = job.join();
        }
    });
    // The last client releases the shared lock. Keep the exclusive lock
    // through shutdown, including the last Arc<Store> in a transfer worker.
    lease.lock()?;
    drop(stop);
    thread.join().map_err(|_| anyhow::anyhow!("The control listener stopped unexpectedly."))?;
    drop(service);
    let _ = profile::remove_socket(&control);
    drop(owner);
    Ok(())
}

fn answer(socket: &UnixStream, reply: Reply) {
    if wire::send(socket, &reply).is_err() {
        let _ = wire::send(socket, &Reply::Err("The reply exceeds the local message limit.".into()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use otalk_lang::access::Access;

    #[test]
    fn uninstall_waits_for_open_documents_and_retires_saved_permissions() -> Result<()> {
        let parent = tempfile::tempdir()?;
        let path = parent.path().join("p");
        initialize_demo(&path, "tables")?;
        let profile = Profile::new(Some(&path))?;
        let store = Store::open(&profile.records()?)?;
        let dir = path.join("tables");
        let package = otalk_examples::demo("tables")?;
        let open = || olo_kit::app_access::RememberedAccess::open(&dir, &profile.key, "tables", &package.manifest.publisher);
        let access = open();
        access.remember("agent:inspect", "Read a document").unwrap();
        let window = crate::desktop::lease(&profile, "tables", false)?;
        let remove = || handle(&profile, &store, Request::Deactivate { id: "tables".into(), remove: true });
        assert!(remove().is_err());
        assert!(load(&profile, "tables", false).is_ok());
        assert!(open().allows("agent:inspect"));
        drop(window);
        remove()?;
        assert!(!access.allows("agent:inspect"));
        install_sample(&profile, &profile.registry(), &store, package.clone())?;
        let installed = open();
        assert!(installed.enabled());
        assert!(!installed.allows("agent:inspect"));
        assert!(access.remember("agent:inspect", "Read a document").is_err());
        Ok(())
    }

    #[test]
    fn each_demo_gets_a_new_profile_with_one_app() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let other = dir.path().join("other");
        assert!(initialize_demo(&other, "hours").is_err());
        assert!(initialize(&other, "mixer").is_err());
        assert!(!other.try_exists()?);
        for &id in otalk_examples::DEMOS {
            let path = dir.path().join(id);
            let result = initialize_demo(&path, id)?;
            let profile = Profile::new(Some(&path))?;
            assert!(!profile.fixture()?, "{id} must use the system clock");
            assert_eq!(profile::read(&path.join(".fixture"), 16)?, id.as_bytes());
            assert_eq!(result["sample"], id);
            let installed = profile.registry().list()?;
            assert_eq!(result["installed"], json!(installed));
            assert_eq!(installed.len(), 1);
            assert_eq!(installed[0].id, id);
            assert!(load(&profile, id, false)?.base.manifest.access.is_empty());
            let store = Store::open(&profile.records()?)?;
            let at = now();
            let (_, _, no_grants) = store.activation_inputs("uninstalled", at)?;
            assert_eq!(store.activation_inputs(id, at)?.2, no_grants, "{id}");
            assert!(initialize_demo(&path, id).is_err());
            assert_eq!(profile.registry().list()?, installed);
        }
        Ok(())
    }

    #[test]
    fn a_local_layer_read_through_a_base_helper_still_needs_its_own_grant() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let profile = Profile::new(Some(&dir.path().join("profile")))?;
        let store = Store::open(&profile.records()?)?;
        let registry = profile.registry();
        let mut draft = registry.propose(otalk_examples::hours_release(3)?)?;
        draft.put(otalk_package::Layer::parse(
            r#"// @layer {"id":"latest","name":"Latest project","app":"hours","origin":"test","version":1,"host":[1,1],"base":[3,3]}
// @after summary
if let last = rows.last {
    if let entry = Entry.get(last.entry) {
        Text(fields(entry).project)
    }
}
"#,
        )?)?;
        let installed = registry.activate(&draft, "test", |source| Ok(otalk_package::Proof::new(&source.compile(&[])?)))?;
        let active = registry.edit("hours")?;
        let preview = bound_parts(&profile, &active, active.effective()?)?;
        let ready = bind(&profile, &store, "hours", false, &installed.revision)?;
        assert!(!ready.version.parts.extra.contains_key("kinds"));
        assert_eq!(*ready.version.parts, preview);
        assert_eq!(preview.extra["otalk_reads"]["latest"], json!(["Entry", "Project"]));
        let door = otalk_store::Door::new(&store, ready.clone());
        for kind in ["Entry", "Project"] {
            store.grant(&ready, &Access::Read(kind.into()), Long::Always, now())?;
        }
        assert!(door.window_reads().is_err());
        let layer = Scope { layer: "latest".into(), ..Default::default() };
        store.grant_scoped(&ready, &Access::Read("Entry".into()), &layer, Long::Always, now())?;
        assert!(door.window_reads().is_err());
        store.grant_scoped(&ready, &Access::Read("Project".into()), &layer, Long::Always, now())?;
        assert!(door.window_reads().is_ok());
        assert!(bind(&profile, &store, "hours", false, "stale").is_err());
        Ok(())
    }
}

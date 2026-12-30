use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Write;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, atomic::Ordering, mpsc};

use anyhow::{Context, Result, bail, ensure};
use olo_files::file::{open_regular, read_bounded};
use otalk_check::{Fixture, PreviewStepError, Step, StopFlag, preview_with};
use otalk_package::{Draft, Receipt, Registry};
use serde_json::{Value, json};

use crate::{
    Event, Operation, PreviewList, PreviewPosition, PreviewSide, Problem, Request, Response, VERSION,
    changes::{self, Changes},
    inspect::{self, Inspection},
    mapping::{self, Catalog},
    requests::{CheckedReply, ReviewToken},
    reviews::Reviews,
    trial::Trial,
    validation::{self, Imports},
};

pub(crate) const MAX_REQUEST: usize = 4 * 1024 * 1024;
pub(crate) const MAX_REPLY: u64 = 32 * 1024 * 1024;

pub(crate) fn read(path: &Path) -> Result<Vec<u8>> {
    ensure!(path.symlink_metadata()?.is_file(), "Use a regular file.");
    Ok(read_bounded(open_regular(path)?, MAX_REPLY)?)
}

pub(crate) fn save(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = path.parent().context("Choose an authoring directory.")?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    File::open(dir)?.sync_all()?;
    Ok(())
}

pub(crate) fn private(path: &Path) -> Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => File::open(path.parent().context("Choose a private directory.")?)?.sync_all()?,
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => (),
        Err(err) => return Err(err.into()),
    }
    ensure!(path.symlink_metadata()?.is_dir(), "Choose a real directory for authoring.");
    Ok(())
}

#[derive(Default)]
struct Activity {
    pending: BTreeMap<String, (String, StopFlag, Event)>,
    subscribers: Vec<mpsc::SyncSender<Event>>,
}

enum Script<'a> {
    Preview { steps: &'a [Step], draft_steps: &'a [Step] },
    Example(&'a [Step]),
}

/// Clones share cancellation and events. One-shot clients in the same profile
/// also share saved drafts and receipts for completed write requests.
#[derive(Clone)]
pub struct Client {
    root: PathBuf,
    registry: Registry,
    activity: Arc<Mutex<Activity>>,
    catalog: Arc<Catalog>,
}

impl Client {
    pub fn new(root: impl AsRef<Path>) -> Self {
        Self { root: root.as_ref().to_owned(), registry: Registry::new(root), activity: Default::default(), catalog: Default::default() }
    }

    /// Accept the host's static type descriptions or a projection's
    /// approved subset. No account, grant or record handle is required.
    pub fn with_provider_schemas(mut self, schemas: impl serde::Serialize) -> Result<Self> {
        self.catalog = Arc::new(Catalog::new(schemas)?);
        Ok(self)
    }

    /// A slow observer can miss intermediate events. Request progress for
    /// the current rule or use the final response for complete evidence.
    pub fn subscribe(&self) -> mpsc::Receiver<Event> {
        let (sender, receiver) = mpsc::sync_channel(128);
        self.activity.lock().unwrap().subscribers.push(sender);
        receiver
    }

    fn notify(&self, event: Event) {
        let mut active = self.activity.lock().unwrap();
        if let Some((_, _, latest)) = active.pending.get_mut(&event.request) {
            *latest = event.clone();
        }
        active.subscribers.retain(|tx| !matches!(tx.try_send(event.clone()), Err(mpsc::TrySendError::Disconnected(_))));
    }

    fn folder(&self, name: &str) -> Result<PathBuf> {
        fs::create_dir_all(&self.root)?;
        let dir = self.root.join(".authoring");
        private(&dir)?;
        let path = dir.join(name);
        private(&path)?;
        Ok(path)
    }

    fn path(&self, app: &str, id: &str) -> Result<PathBuf> {
        self.registry.active_path(app)?;
        ensure!(id.len() == 36 && id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-'), "Choose a valid draft ID.");
        Ok(self.folder("edits")?.join(format!("{app}-{id}.json")))
    }

    fn changes(&self, app: &str, id: &str) -> Result<Changes> {
        self.read_edits(app, id).map(|(changes, _, _)| changes)
    }

    fn read_draft(&self, app: &str, id: &str, path: &str) -> Result<String> {
        let changes = self.changes(app, id)?;
        // Another editor may have saved newer text under this draft ID.
        let [_, source] = self.review_paths(app, id)?;
        if source.try_exists()? {
            let saved = self.registry.load(app, id)?;
            ensure!(saved.expected.as_ref() == Some(&changes.base), "This draft belongs to a different revision.");
            return changes::read(&saved, path);
        }
        // An unfinished layer can have an edit log without a saved package.
        changes.read(&self.registry.revision(app, &changes.base)?, path)
    }

    fn read_edits(&self, app: &str, id: &str) -> Result<(Changes, PathBuf, Vec<u8>)> {
        let file = self.path(app, id)?;
        let bytes = read(&file).context("This draft is unavailable.")?;
        Ok((serde_json::from_slice(&bytes)?, file, bytes))
    }

    fn saved(&self, live: &Draft, id: &str, changes: &Changes) -> Result<Draft> {
        let mut proposed = changes.apply(live.clone())?;
        proposed.id = id.into();
        let saved = self.registry.load(&live.base.manifest.id, id)?;
        ensure!(proposed == saved, "The saved draft changed. Review a new draft before applying it.");
        Ok(saved)
    }

    fn current_save(&self, live: &Draft, id: &str, changes: &Changes) -> Result<Option<Draft>> {
        ensure!(Some(&changes.base) == live.expected.as_ref(), "This draft belongs to an older revision.");
        let [_, source] = self.review_paths(&live.base.manifest.id, id)?;
        source.try_exists()?.then(|| self.registry.replay_saved(live, id, |base| changes.apply(base))).transpose()
    }

    /// Recheck a saved answer on a worker without writing a new draft.
    pub fn describe_draft(&self, app: &str, draft: &str, base: &str) -> Result<Value> {
        let live = self.registry.edit(app)?;
        ensure!(live.expected.as_deref() == Some(base), "The app changed. Read its current revision.");
        let trial = Trial { id: draft, registry: &self.registry, cancel: StopFlag::default(), notify: &|_| {}, catalog: &self.catalog };
        let (_, _, checked) = self.inspect_saved(&live, draft, &trial)?;
        let mut result = checked.result;
        ensure!(self.registry.status(app)?.revision == base, "The app changed during the check. Read its current revision.");
        result["draft"] = json!(draft);
        Ok(result)
    }

    pub fn question_paths(&self, app: &str, question: &str) -> Result<[PathBuf; 2]> {
        Ok([crate::requests::path(&self.registry, app, question)?, self.registry.active_path(app)?])
    }

    /// Check the short gap between posting a request and installing
    /// its file watch. An unanswered request needs no extra UI refresh.
    pub fn still_waiting(&self, app: &str, id: &str, base: &str) -> Result<bool> {
        let path = crate::requests::path(&self.registry, app, id)?;
        let item: Value = serde_json::from_slice(&read(&path)?)?;
        Ok(item["id"] == id && item["base"] == base && item["reply"].is_null() && self.registry.status(app)?.revision == base)
    }

    /// Subscribe before reading the answer. The source and the edits used
    /// to reproduce it live in separate files.
    pub fn review_paths(&self, app: &str, draft: &str) -> Result<[PathBuf; 2]> {
        let edits = self.path(app, draft)?;
        let source = self.registry.active_path(app)?.with_file_name("drafts").join(format!("{draft}.json"));
        Ok([edits, source])
    }

    pub fn review_reply(&self, app: &str, draft: &str, base: &str, example: &Fixture, cancel: StopFlag) -> Result<crate::requests::Review> {
        self.review_saved(app, draft, base, None, example, cancel)
    }

    /// Render a submitted example again on the checked versions. A reply
    /// without steps shows the usual example that opens in Compare.
    pub fn review_proposal(&self, app: &str, request: &str, reply: &CheckedReply, base: &str, opening: &Fixture, cancel: StopFlag) -> Result<crate::requests::Review> {
        reply.check()?;
        self.review_saved(app, &reply.draft, base, Some((request, reply)), opening, cancel)
    }

    /// Bind an interactive comparison to the exact answer the editor showed.
    /// Recheck around screen startup without holding a file lock while
    /// opening the windows. A withdrawal must also retire an opening screen.
    pub fn preview_guard<'a>(&'a self, draft: &'a Draft, reply: &'a CheckedReply, review: &'a ReviewToken) -> Result<impl Fn() -> Result<()> + 'a> {
        let app = &draft.base.manifest.id;
        let (request, _) = review.question.as_ref().context("Open the checked reply before comparing it.")?;
        let (changes, path, bytes) = self.read_edits(app, &draft.id)?;
        let mut current = ReviewToken::new(draft, &changes)?;
        current.bind(&self.registry, draft, request, reply)?;
        ensure!(&current == review, "The reply changed. Refresh the review.");
        let verify = move || {
            self.registry.with_saved(draft, || {
                ensure!(read(&path)? == bytes, "The reply changed. Refresh the review.");
                review.check_question(&self.registry, app)
            })
        };
        verify()?;
        Ok(verify)
    }

    fn review_saved(&self, app: &str, draft: &str, base: &str, answer: Option<(&str, &CheckedReply)>, opening: &Fixture, cancel: StopFlag) -> Result<crate::requests::Review> {
        let live = self.registry.edit(app)?;
        ensure!(live.expected.as_deref() == Some(base), "The app changed. Read its current revision.");
        let trial = Trial { id: draft, registry: &self.registry, cancel: cancel.clone(), notify: &|_| {}, catalog: &self.catalog };
        let (candidate, changes, checked) = self.inspect_saved(&live, draft, &trial)?;
        let mut token = ReviewToken::new(&candidate, &changes)?;
        if let Some((request, reply)) = answer {
            token.bind(&self.registry, &candidate, request, reply)?;
        }
        let preview = if checked.verified.is_none() {
            None
        } else if let Some(example) = answer.and_then(|(_, reply)| reply.example.as_ref()) {
            Some(self.reply_example(&live, &candidate, example, cancel)?)
        } else {
            Some(self.preview(&live, Some(&candidate), opening, Script::Preview { steps: &[], draft_steps: &[] }, cancel)?)
        };
        let files = crate::requests::changed_files(&live, &candidate);
        token.check_question(&self.registry, app)?;
        self.registry.with_saved(&candidate, || Ok(()))?;
        Ok(crate::requests::Review { checked: checked.result, preview, files, token })
    }

    fn inspect_saved(&self, live: &Draft, draft: &str, trial: &Trial<'_>) -> Result<(Draft, Changes, crate::trial::ResultSet)> {
        let app = &live.base.manifest.id;
        let changes = self.changes(app, draft)?;
        let candidate = self.saved(live, draft, &changes)?;
        let checked = trial.evaluate(live, &candidate, &candidate.effective()?, &changes.expect, self.registry.observe(app)?.as_ref())?;
        Ok((candidate, changes, checked))
    }

    /// The returned string is one complete JSON object, even for a malformed request.
    pub fn json(&self, line: &str) -> String {
        let response = if line.len() > MAX_REQUEST {
            Response::empty(String::new()).fail("too_large", "A request can contain up to 4 MiB.")
        } else {
            match serde_json::from_str::<Request>(line) {
                Ok(request) => self.request(request),
                Err(error) => {
                    let header = serde_json::from_str::<Value>(line).unwrap_or_default();
                    let id = header["id"].as_str().unwrap_or_default().to_owned();
                    if header["version"].as_u64().is_some_and(|v| v != u64::from(VERSION)) {
                        unsupported(id)
                    } else {
                        Response::empty(id).fail("invalid_request", format!("Cannot read the request. {error}"))
                    }
                }
            }
        };
        serde_json::to_string(&response).expect("JSON response")
    }

    pub fn request(&self, request: Request) -> Response {
        self.request_with_review(request, None, StopFlag::default())
    }

    /// Accept the same draft and check expectations that produced the
    /// visible comparison. The normal activation checks still run.
    pub fn apply_reviewed(&self, request: Request, review: &ReviewToken, cancel: StopFlag) -> Response {
        if !matches!(request.operation, Operation::Apply { .. }) {
            return Response::empty(request.id).fail("invalid_request", "Only Apply can accept a reviewed draft.");
        }
        self.request_with_review(request, Some(review), cancel)
    }

    fn request_with_review(&self, request: Request, review: Option<&ReviewToken>, token: StopFlag) -> Response {
        let id = request.id.clone();
        let empty = Response::empty(id.clone());
        if request.version != VERSION {
            return unsupported(id);
        }
        if id.is_empty() || id.len() > 128 || id.contains(char::is_control) {
            return empty.fail("invalid_request", "Use a request ID of 1 to 128 bytes without control characters.");
        }
        let began = Event { request: id.clone(), phase: "started".into(), rule: None, done: 0, total: 0 };
        {
            let mut active = self.activity.lock().unwrap();
            if active.pending.contains_key(&id) {
                return empty.fail("busy", "That request is already running.");
            }
            active.pending.insert(id.clone(), (request.app.clone(), token.clone(), began.clone()));
        }
        self.notify(began);
        let response = self.once(&request, token, review).unwrap_or_else(|e| empty.fail("storage", e.to_string()));
        self.notify(Event { request: id.clone(), phase: if response.ok { "finished" } else { "failed" }.into(), rule: None, done: 1, total: 1 });
        self.activity.lock().unwrap().pending.remove(&id);
        response
    }

    fn once(&self, req: &Request, token: StopFlag, review: Option<&ReviewToken>) -> Result<Response> {
        if !req.operation.writes() {
            return Ok(self.dispatch(req, token, &|_| Ok(()), None));
        }
        let payload = match review {
            Some(ReviewToken { saved, question: Some(question) }) => serde_json::to_vec(&(req, saved, question))?,
            Some(review) => serde_json::to_vec(&(req, &review.saved))?,
            None => serde_json::to_vec(req)?,
        };
        if payload.len() > MAX_REQUEST {
            return Ok(Response::empty(req.id.clone()).fail("too_large", "A request can contain up to 4 MiB."));
        }
        let mut replay = true;
        let response = crate::journal::once(&self.registry, &self.folder("requests")?, req, &payload, |reserve| {
            replay = false;
            self.dispatch(req, token, reserve, review)
        })?;
        // A cached receipt must expire with the question, even if the agent
        // repeats its original call after cancellation or a desktop upgrade.
        if replay
            && response.ok
            && let Operation::Reply { request, draft, summary, example } = &req.operation
        {
            let base = req.base.as_deref().unwrap_or_default();
            let answer = crate::requests::current_answer(&self.registry, &req.app, request, base);
            if !matches!(answer, Ok(Some(reply)) if reply.draft == *draft && reply.summary == *summary && reply.example == *example) {
                return Ok(Response::empty(req.id.clone()).fail("conflict", "The saved reply changed. Reopen the change request."));
            }
        }
        if response.ok
            && let Operation::UpdatePlan { request, summary, example, .. } = &req.operation
        {
            let base = req.base.as_deref().unwrap_or_default();
            let answer = crate::requests::update_answer(&self.registry, &req.app, request, base);
            if !answer.is_ok_and(|answer| match answer {
                Some((draft, reply)) => Some(draft.id.as_str()) == response.result["draft"].as_str() && reply.summary == *summary && reply.example == *example,
                None => response.result["draft"].is_null(),
            }) {
                return Ok(Response::empty(req.id.clone()).fail("conflict", "This update question or its answer changed. Reopen App Update."));
            }
        }
        Ok(response)
    }

    fn dispatch(&self, req: &Request, token: StopFlag, reserve: &dyn Fn(&Receipt) -> Result<()>, review: Option<&ReviewToken>) -> Response {
        let mut response = Response::empty(req.id.clone());
        let notify = |event| self.notify(event);
        let trial = Trial { id: &req.id, registry: &self.registry, cancel: token.clone(), notify: &notify, catalog: &self.catalog };
        let app = &req.app;
        let mut code = "invalid_request";
        let result = (|| -> Result<Value> {
            match &req.operation {
                Operation::Guide { topic } => {
                    let mut guide = json!({"topic":topic,"text":crate::guide(topic)});
                    if topic == "icons" {
                        guide["standalone"] = json!(otalk_lang::guide::icons::STANDALONE);
                        guide["desktop_extra"] = json!(otalk_lang::guide::icons::DESKTOP_EXTRA);
                    }
                    return Ok(guide);
                }
                Operation::Discover if app.is_empty() => return Ok(self.catalog.describe(inspect::list(&self.registry)?)),
                Operation::Cancel { request } | Operation::Progress { request } => {
                    let active = self.activity.lock().unwrap();
                    let (_, cancel, latest) = active.pending.get(request).filter(|(owner, _, _)| owner == app && request != &req.id).context("That request is not running.")?;
                    if matches!(req.operation, Operation::Cancel { .. }) {
                        cancel.store(true, Ordering::Relaxed);
                    }
                    return Ok(json!({"event":latest,"cancelled":cancel.load(Ordering::Relaxed)}));
                }
                Operation::Create { name, publisher } => {
                    ensure!(app.is_empty() && req.base.is_none(), "A new app receives its own ID.");
                    let draft = self.registry.propose(crate::create(name, publisher)?)?;
                    trial.running()?;
                    let receipt = validation::activate_new(&self.registry, &draft, reserve, || trial.running())?;
                    return receipt_json(&mut response, receipt);
                }
                _ => {}
            }
            let live = self.registry.edit(app)?;
            response.revision = live.expected.clone();
            if (req.operation.writes()
                || req.base.is_some()
                || matches!(
                    req.operation,
                    Operation::UpdateInfo { .. }
                        | Operation::UpdatePlan { .. }
                        | Operation::Preview { draft: Some(_), .. }
                        | Operation::PlanLayer { .. }
                        | Operation::ReadEffective { .. }
                        | Operation::InspectSource { .. }
                ))
                && req.base != live.expected
            {
                code = "conflict";
                bail!("Send the current revision in base. Read it again if the app has changed.");
            }
            let proposed = match &req.operation {
                Operation::Preview { draft: Some(id), .. } | Operation::ReadEffective { draft: Some(id), .. } => {
                    let changes = self.changes(app, id)?;
                    let saved = self.current_save(&live, id, &changes).inspect_err(|_| code = "conflict")?;
                    Some(match saved {
                        Some(saved) => saved,
                        None => changes.apply(live.clone())?,
                    })
                }
                _ => None,
            };
            match &req.operation {
                Operation::Requests => crate::requests::pending(&self.registry, app),
                Operation::UpdateInfo { request, path } => {
                    code = "rejected";
                    crate::update::info(&trial, &live, request, path.as_deref())
                }
                Operation::UpdatePlan { request, choices, edits, summary, example, submit } => {
                    code = "rejected";
                    let submission = submit.then_some(summary.as_deref().unwrap_or_default());
                    crate::update::plan(&trial, &live, request, choices, edits, example.as_ref(), submission)
                }
                Operation::Reply { request, draft, summary, example } => {
                    ensure!(!request.starts_with("update-"), "Use update_plan to answer an App Update request.");
                    let reply = CheckedReply { draft: draft.clone(), summary: summary.clone(), example: example.clone() };
                    reply.check()?;
                    let base = req.base.as_deref().context("Send the active revision in base.")?;
                    code = "rejected";
                    let (candidate, _, checked) = self.inspect_saved(&live, draft, &trial)?;
                    ensure!(checked.verified.is_some(), "This draft did not pass the requested checks. Repair it before replying.");
                    trial.running()?;
                    if let Some(example) = &reply.example {
                        code = "invalid_request";
                        self.reply_example(&live, &candidate, example, trial.cancel.clone())?;
                        code = "rejected";
                    }
                    crate::requests::reply_checked(&self.registry, app, base, request, &candidate, &trial.cancel, reply)
                }
                Operation::Read { path, draft } => {
                    let text = if let Some(id) = draft { self.read_draft(app, id, path)? } else { changes::read(&live, path)? };
                    Ok(json!({"path":path,"text":text}))
                }
                Operation::PlanLayer { edit } => Ok(serde_json::to_value(live.plan(&changes::layer_action(edit)?)?)?),
                Operation::ReadEffective { path, .. } => {
                    let effective = proposed.as_ref().unwrap_or(&live).effective()?;
                    let text =
                        if path == "spec.md" { effective.spec.as_str() } else { inspect::source_text(&effective, path).context("Choose spec.md, a module or an enabled layer in this revision.")? };
                    Ok(json!({"path":path,"text":text}))
                }
                Operation::Batch { edits, expect } => {
                    let mut changes = Changes { base: live.expected.clone().context("Install the app first.")?, expect: expect.clone(), ..Default::default() };
                    changes.extend(&live, edits)?;
                    self.batch(&live, &changes, &trial)
                }
                Operation::ProposeMapping { lens } => {
                    let (changes, details) = mapping::propose(&live, lens)?;
                    let mut result = self.batch(&live, &changes, &trial)?;
                    result["mapping"] = details;
                    Ok(result)
                }
                Operation::Repair { draft, edits, expect } => {
                    let mut changes = self.changes(app, draft)?;
                    self.current_save(&live, draft, &changes).inspect_err(|_| code = "conflict")?;
                    if let Some(expect) = expect {
                        changes.expect.clone_from(expect);
                    }
                    changes.extend(&live, edits)?;
                    self.batch(&live, &changes, &trial)
                }
                Operation::Preview { fixture, steps, draft_steps, .. } => self.preview(&live, proposed.as_ref(), fixture, Script::Preview { steps, draft_steps }, token.clone()),
                Operation::Discard { draft } => {
                    let changes = self.changes(app, draft)?;
                    let [edits, source] = self.review_paths(app, draft)?;
                    if source.try_exists()? {
                        self.registry.discard_unchanged(&live, draft, |base| changes.apply(base)).inspect_err(|_| code = "conflict")?;
                    }
                    fs::remove_file(edits)?;
                    Ok(json!({"discarded":draft}))
                }
                Operation::Apply { draft } => {
                    let (changes, path, bytes) = self.read_edits(app, draft)?;
                    if Some(&changes.base) != live.expected.as_ref() {
                        code = "conflict";
                        bail!("This draft belongs to an older revision.");
                    }
                    code = "rejected";
                    let candidate = self.saved(&live, draft, &changes)?;
                    if let Some(token) = review {
                        ensure!(ReviewToken::new(&candidate, &changes)?.saved == token.saved, "The reply changed. Refresh the review before accepting it.");
                        token.check_question(&self.registry, app)?;
                    }
                    // The registry rechecks the candidate under its lock.
                    // The reviewed edits also contain the expected failures.
                    let publish = || {
                        if let Some(token) = review {
                            ensure!(read(&path)? == bytes, "The reply changed. Refresh the review before accepting it.");
                            token.check_question(&self.registry, app)?;
                        }
                        trial.running()
                    };
                    let receipt = validation::activate_checked(&self.registry, &candidate, "authoring apply", reserve, publish, |effective, observed| {
                        trial.approved(&live, &candidate, effective, &changes.expect, observed)
                    })?;
                    receipt_json(&mut response, receipt)
                }
                Operation::Undo | Operation::Redo => {
                    let redo = matches!(req.operation, Operation::Redo);
                    let draft = if redo { self.registry.redo(app)? } else { self.registry.undo(app)? };
                    ensure!(draft.expected == live.expected, "The revision changed. Try again.");
                    let actor = if redo { "authoring redo" } else { "authoring undo" };
                    let old = Inspection::new(&self.registry, app, &live)?;
                    code = "rejected";
                    let receipt = validation::activate_checked(
                        &self.registry,
                        &draft,
                        actor,
                        reserve,
                        || trial.running(),
                        |effective, observed| {
                            let imports = Imports::resolve(&self.registry, &draft)?;
                            let program = Arc::new(effective.compile(&imports.interfaces)?);
                            ensure!(
                                validation::new_access(&old.program, &old.effective, &program, effective).is_empty(),
                                "This revision needs additional access. Ask the person who owns the profile to review it."
                            );
                            let report = trial.checks(program.clone(), validation::options(effective, &imports, observed)?, "checking");
                            validation::require_pass(&report)?;
                            trial.running()?;
                            Ok((program, report.inputs))
                        },
                    )?;
                    receipt_json(&mut response, receipt)
                }
                _ => {
                    let view = Inspection::new(&self.registry, app, &live)?;
                    match &req.operation {
                        Operation::Outline { query } => view.outline(query),
                        Operation::Discover => Ok(self.catalog.describe(view.discover(&self.registry, &self.catalog)?)),
                        Operation::Locate { control } => view.locate(&self.root, req.window.as_deref(), control),
                        Operation::Rule { rule } => view.rule(&self.registry, &self.catalog, rule),
                        Operation::Definition { definition } => view.definition(&self.registry, definition),
                        Operation::Complete { prefix } => Ok(json!({"names":view.index.complete(prefix),"operations":otalk_lang::guide::operations(prefix)})),
                        Operation::InspectSource { path, byte, prefix } => view.inspect_source(path, *byte, prefix),
                        Operation::Report { rule, kind, note } => {
                            ensure!(view.index.rules.contains_key(rule), "This rule does not exist.");
                            let revision = live.expected.as_deref().context("No active revision.")?;
                            Reviews::record(&self.registry, app, revision, *kind, rule, note)?;
                            Ok(json!({"recorded":rule}))
                        }
                        Operation::Check { rules } => {
                            code = "rejected";
                            validation::require_spec(&view.index, &view.effective)?;
                            let mut opts = validation::options(&view.effective, &view.imports, self.registry.observe(app)?.as_ref())?;
                            opts.rules = rules.clone();
                            opts.rerun = true;
                            opts.revision = live.expected.clone().unwrap_or_default();
                            let report = trial.checks(view.program, opts, "checking");
                            let _ = Reviews::rerun(&self.registry, app, &report);
                            Ok(json!({"passed":report.passed(),"report":report}))
                        }
                        _ => unreachable!("handled above"),
                    }
                }
            }
        })();
        match result {
            Ok(result)
                if token.load(Ordering::Relaxed)
                    && matches!(req.operation, Operation::Batch { .. } | Operation::ProposeMapping { .. } | Operation::Repair { .. } | Operation::Check { .. } | Operation::Preview { .. }) =>
            {
                response.result = result;
                response.fail("cancelled", "The request was cancelled.")
            }
            Ok(result) => {
                response.ok = true;
                response.result = result;
                response
            }
            Err(error) => {
                if token.load(Ordering::Relaxed) {
                    code = "cancelled";
                } else if req.base.is_some()
                    && let Ok(status) = self.registry.status(app)
                    && Some(&status.revision) != req.base.as_ref()
                {
                    code = "conflict";
                    response.revision = Some(status.revision);
                }
                let preview = error.downcast_ref::<PreviewPosition>().copied().filter(|_| code == "invalid_request");
                let message = match error.downcast_ref::<PreviewStepError>() {
                    Some(step) if preview.is_some() => format!("{error} {}", step.cause),
                    Some(step) => step.cause.to_string(),
                    None => error.to_string(),
                };
                response.error = Some(Problem { code: code.into(), message, preview });
                response
            }
        }
    }

    fn batch(&self, live: &Draft, changes: &Changes, trial: &Trial<'_>) -> Result<Value> {
        let id = &live.id;
        let bytes = serde_json::to_vec(changes)?;
        ensure!(bytes.len() <= MAX_REQUEST, "The draft exceeds 4 MiB.");
        save(&self.path(&live.base.manifest.id, id)?, &bytes)?;
        let diagnostic = |e: anyhow::Error| json!({"valid":false,"diagnostics":[{"severity":"error","message":e.to_string()}]});
        let evaluated = (|| -> Result<Value> {
            let draft = changes.apply(live.clone())?;
            self.registry.save(&draft, "authoring")?;
            let checked = draft.effective().and_then(|effective| trial.evaluate(live, &draft, &effective, &changes.expect, self.registry.observe(&live.base.manifest.id)?.as_ref()));
            let mut result = checked.map(|trial| trial.result).unwrap_or_else(diagnostic);
            if result.get("summary").is_none() {
                result["summary"]["layers_plan"] = json!(live.layer_summary(&draft));
            }
            Ok(result)
        })();
        let mut result = evaluated.unwrap_or_else(diagnostic);
        result["draft"] = json!(id);
        Ok(result)
    }

    fn reply_example(&self, live: &Draft, proposed: &Draft, example: &crate::ReplyExample, cancel: StopFlag) -> Result<Value> {
        let fixture = example.fixture()?;
        self.preview(live, Some(proposed), &fixture, Script::Example(&example.steps), cancel)
    }

    fn preview(&self, live: &Draft, proposed: Option<&Draft>, fixture: &Fixture, script: Script<'_>, cancel: StopFlag) -> Result<Value> {
        let (steps, draft_steps) = match script {
            Script::Preview { steps, draft_steps } => (steps, draft_steps),
            Script::Example(steps) => (steps, &[][..]),
        };
        let run = if matches!(script, Script::Example(_)) { otalk_check::preview_example_with } else { preview_with };
        ensure!(draft_steps.is_empty() || proposed.is_some(), "Supply a draft to use draft_steps.");
        let render = |draft: &Draft, sequence: &[Step], side: PreviewSide| -> Result<_> {
            let mut inputs = fixture.clone();
            let (program, dependencies) = validation::prepare_preview(&self.registry, draft, &mut inputs)?;
            run(program, &inputs, sequence, &dependencies, cancel.clone()).map_err(|error| {
                let Some(step) = error.downcast_ref::<PreviewStepError>() else { return error };
                let (list, index) = match step.index.checked_sub(steps.len()) {
                    None => (PreviewList::Steps, step.index),
                    Some(index) => (PreviewList::DraftSteps, index),
                };
                error.context(PreviewPosition { side, list, index })
            })
        };
        let before = render(live, steps, PreviewSide::Before)?;
        let after = proposed
            .map(|draft| {
                // One replay keeps the draft's state and enforces the limits
                // across both lists. Report positions in the caller's list.
                let combined;
                let sequence = if draft_steps.is_empty() {
                    steps
                } else if steps.is_empty() {
                    draft_steps
                } else {
                    combined = [steps, draft_steps].concat();
                    &combined
                };
                render(draft, sequence, PreviewSide::After)
            })
            .transpose()?;
        Ok(json!({"before":before,"after":after}))
    }
}

fn unsupported(id: String) -> Response {
    Response::empty(id).fail("unsupported_version", format!("This host supports otalk editing protocol {VERSION}."))
}

fn receipt_json(response: &mut Response, receipt: Receipt) -> Result<Value> {
    response.revision = Some(receipt.revision.clone());
    Ok(serde_json::to_value(receipt)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelling_or_changing_a_reviewed_reply_while_windows_vote_prevents_publication() -> Result<()> {
        let home = tempfile::tempdir()?;
        let client = Client::new(home.path());
        let registry = &client.registry;
        let first = crate::activate(registry, &registry.propose(otalk_package::Package::create("counter", "Counter", "local")?)?, "test")?;
        let batch = client.request(serde_json::from_value(json!({
            "version":1,"id":"label","op":"batch","app":"counter","base":first.revision,
            "edits":[{"edit":"replace","path":"app.otalk","old":"name: \"total\"","new":"name: \"total\", id: \"number\""}]
        }))?);
        ensure!(batch.ok && batch.result["valid"] == true);
        let draft = batch.result["draft"].as_str().unwrap();
        let ask = || crate::requests::ask(registry, "counter", "label-id", &first.revision, None, "Give the number a stable ID.");
        assert!(ask()?.is_none());
        let reply = client.request(serde_json::from_value(json!({
            "version":1,"id":"answer","op":"reply","app":"counter","base":first.revision,"draft":draft,"request":"label-id"
        }))?);
        ensure!(reply.ok);
        let reply = crate::requests::ask_with_summary(registry, "counter", "label-id", &first.revision, None, "Give the number a stable ID.")?.unwrap();
        let inspect = || client.review_proposal("counter", "label-id", &reply, &first.revision, &Fixture::default(), StopFlag::default());
        let review = inspect()?;
        let saved = registry.load("counter", draft)?;
        let preview = client.preview_guard(&saved, &reply, &review.token)?;
        // Hold the vote on this thread until the pending change arrives.
        enum Vote {
            Cancel(Client),
            Edit(PathBuf, Vec<u8>),
        }
        thread_local! {
            static VOTING: std::cell::RefCell<Option<Vote>> = const { std::cell::RefCell::new(None) };
        }
        otalk_package::coordinate_activation(|root, _| {
            match VOTING.take() {
                Some(Vote::Cancel(client)) => {
                    let cancel = client.request(serde_json::from_value(json!({
                        "version":1,"id":"cancel","op":"cancel","app":"counter","request":"accept"
                    }))?);
                    ensure!(cancel.ok && cancel.result["cancelled"] == true);
                }
                Some(Vote::Edit(path, bytes)) => save(&path, &bytes)?,
                None => return Ok(Box::new(|_| Ok(()))),
            }
            let decision = root.join("decision");
            Ok(Box::new(move |published| fs::write(decision, published.to_string()).map_err(Into::into)))
        });
        VOTING.set(Some(Vote::Cancel(client.clone())));
        let request = Request { version: VERSION, app: "counter".into(), id: "accept".into(), base: Some(first.revision.clone()), window: None, operation: Operation::Apply { draft: draft.into() } };
        let cancel = StopFlag::default();
        let response = client.apply_reviewed(request.clone(), &review.token, cancel.clone());
        assert!(cancel.load(Ordering::Acquire));
        assert_eq!(fs::read_to_string(home.path().join("decision"))?, "false");
        assert_eq!(registry.status("counter")?.revision, first.revision);
        assert_eq!(response.error.unwrap().code, "cancelled");
        assert_eq!(ask()?.as_deref(), Some(draft));
        let edits = client.path("counter", draft)?;
        let original = read(&edits)?;
        VOTING.set(Some(Vote::Edit(edits.clone(), b"{}".to_vec())));
        let stale = client.apply_reviewed(Request { id: "stale".into(), ..request.clone() }, &review.token, StopFlag::default());
        assert_eq!(stale.error.unwrap().code, "rejected");
        assert_eq!(registry.status("counter")?.revision, first.revision);
        assert!(preview().is_err());
        save(&edits, &original)?;
        preview()?;
        let question = crate::requests::path(registry, "counter", "label-id")?;
        let original = read(&question)?;
        let mut altered: Value = serde_json::from_slice(&original)?;
        altered["reply"]["summary"] = json!("A different explanation arrived while the windows were saving.");
        fs::remove_file(home.path().join("decision"))?;
        VOTING.set(Some(Vote::Edit(question.clone(), serde_json::to_vec(&altered)?)));
        let changed = client.apply_reviewed(Request { id: "changed".into(), ..request.clone() }, &review.token, StopFlag::default());
        assert_eq!(fs::read_to_string(home.path().join("decision"))?, "false");
        assert_eq!(changed.error.unwrap().code, "rejected");
        assert_eq!(registry.status("counter")?.revision, first.revision);
        assert!(preview().is_err());
        save(&question, &original)?;
        let refreshed = inspect()?;
        assert_eq!(refreshed.token, review.token);
        let retry = client.apply_reviewed(Request { id: "retry".into(), ..request }, &refreshed.token, StopFlag::default());
        assert!(retry.ok, "{retry:?}");
        assert_eq!(retry.result["decision"]["draft"], draft);
        assert_ne!(registry.status("counter")?.revision, first.revision);
        assert!(preview().is_err());
        Ok(())
    }

    #[test]
    fn accept_requires_the_reviewed_save_even_if_the_draft_id_matches() -> Result<()> {
        let home = tempfile::tempdir()?;
        let client = Client::new(home.path());
        let registry = &client.registry;
        let first = crate::activate(registry, &registry.propose(otalk_package::Package::create("counter", "Counter", "local")?)?, "test")?;
        let response = client.request(serde_json::from_value(json!({
            "version":1,"id":"label","op":"batch","app":"counter","base":first.revision,
            "edits":[{"edit":"replace","path":"app.otalk","old":"name: \"total\"","new":"name: \"total\", id: \"number\""}]
        }))?);
        ensure!(response.ok && response.result["valid"] == true);
        let draft = response.result["draft"].as_str().unwrap();
        let review = || client.review_reply("counter", draft, &first.revision, &Fixture::default(), StopFlag::default());
        let original = review()?;
        assert_eq!(original.files, ["app.otalk"]);
        assert!(original.preview.is_some());

        // The replacement also passes its checks. Both files agree on the
        // new text, so revalidating the draft ID alone would approve it.
        let mut candidate = registry.load("counter", draft)?;
        let mut changes = client.changes("counter", draft)?;
        let text = changes.files.get_mut("app.otalk").unwrap();
        *text = text.replace("id: \"number\"", "id: \"other\"");
        candidate.base.files.insert("app.otalk".into(), text.as_bytes().to_vec());
        registry.save(&candidate, "new label")?;
        save(&client.path("counter", draft)?, &serde_json::to_vec(&changes)?)?;
        let apply = |id: &str, token: &ReviewToken| {
            client.apply_reviewed(
                Request { version: VERSION, app: "counter".into(), id: id.into(), base: Some(first.revision.clone()), window: None, operation: Operation::Apply { draft: draft.into() } },
                token,
                StopFlag::default(),
            )
        };
        let refused = apply("old", &original.token);
        assert_eq!(refused.error.unwrap().code, "rejected");
        assert_eq!(registry.status("counter")?.revision, first.revision);
        let revised = review()?;
        assert_ne!(original.token, revised.token);
        assert_eq!(apply("old", &revised.token).error.unwrap().code, "id_reused");
        let accepted = apply("new", &revised.token);
        assert!(accepted.ok, "{accepted:?}");
        assert_ne!(registry.status("counter")?.revision, first.revision);
        Ok(())
    }
}

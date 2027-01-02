//! Only an explicit Ask writes to this queue. Reading it never adds
//! the window tree, record values or a copy of the person's workspace.

use std::{
    fs::{self, File},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use otalk_package::{Draft, Registry};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    Operation, Response,
    client::{private, read, save},
    work::{self, Kind, Task},
};

/// How far back a request is followed through its revisions.
const REVISIONS: usize = 16;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Item {
    id: String,
    base: String,
    rule: Option<String>,
    text: String,
    // Listing questions must not decode an unrelated answer. Its
    // examples may have come from a newer version of OTalk.
    reply: Option<Value>,
}

impl Item {
    fn answer(&self) -> Result<Option<Answer>> {
        Ok(self.reply.as_ref().map(Answer::deserialize).transpose()?)
    }

    fn asks(&self, id: &str, base: &str, rule: Option<&str>, text: &str) -> bool {
        self.id == id && self.base == base && self.rule.as_deref() == rule && self.text == text
    }
}

#[derive(Serialize, Deserialize)]
struct Answer {
    source: String,
    #[serde(flatten)]
    proposal: CheckedReply,
}

/// The reply shown by the native window. The host reports its own
/// check results and permissions separately from these words.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CheckedReply {
    pub draft: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub example: Option<crate::ReplyExample>,
}

impl CheckedReply {
    pub(crate) fn check(&self) -> Result<()> {
        if let Some(words) = &self.summary {
            check_summary(words)?;
        }
        if let Some(example) = &self.example {
            ensure!(self.summary.is_some(), "Include a summary explaining how to try the example.");
            check_example(example)?;
        }
        Ok(())
    }
}

pub(crate) fn check_example(example: &crate::ReplyExample) -> Result<()> {
    let count = example.steps.len() + example.draft_steps.len();
    ensure!((1..=32).contains(&count) && serde_json::to_vec(example)?.len() <= 8192, "Choose 1 to 32 preview steps in total and keep the example within 8 KiB.");
    Ok(())
}

fn folder(registry: &Registry, app: &str) -> Result<PathBuf> {
    let dir = registry.active_path(app)?.with_file_name("questions");
    private(&dir)?;
    Ok(dir)
}

fn file(dir: &Path, id: &str) -> Result<PathBuf> {
    ensure!(!id.is_empty() && id.len() <= 128 && !id.chars().any(char::is_control), "Choose a request ID of 1 to 128 bytes.");
    Ok(dir.join(format!("{}.json", hex::encode(Sha256::digest(id.as_bytes())))))
}

/// The editor watches this file for a reply to the selected question.
pub fn path(registry: &Registry, app: &str, id: &str) -> Result<PathBuf> {
    file(&folder(registry, app)?, id)
}

/// Where a request stands. A window reads this again when one of the
/// `watched` files changes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Standing {
    /// A draft waits for review.
    pub drafted: bool,
    /// The person stopped it, declined its draft or replaced it.
    pub retired: bool,
    /// The app is still at the revision the request names.
    pub current: bool,
    /// Claude Code’s sandbox kept its last command from saving a draft.
    pub blocked: bool,
    /// What Claude Code did so far, oldest first.
    pub steps: Vec<work::Step>,
}

pub fn standing(registry: &Registry, app: &str, id: &str, base: &str) -> Result<Standing> {
    let path = path(registry, app, id)?;
    let current = live(registry, app, base).is_ok();
    if !path.try_exists()? {
        return Ok(Standing { retired: true, current, ..Default::default() });
    }
    if question(&path, id, base)?.reply.is_some() {
        return Ok(Standing { drafted: true, current, ..Default::default() });
    }
    let blocked = work::note(&path).is_some_and(|note| note.exists());
    Ok(Standing { current, blocked, steps: work::steps(&path), ..Default::default() })
}

pub fn watched(registry: &Registry, app: &str, id: &str) -> Result<Vec<PathBuf>> {
    let path = path(registry, app, id)?;
    let mut all = vec![path.with_extension("steps"), registry.active_path(app)?];
    all.extend(work::note(&path));
    all.push(path);
    Ok(all)
}

/// The draft that an answered question names. It can be damaged or gone.
pub(crate) fn drafted(question: &Path) -> Option<String> {
    let item: Item = serde_json::from_slice(&read(question).ok()?).ok()?;
    Some(item.reply?.get("draft")?.as_str()?.to_owned())
}

/// The person asks Claude Code about this request again, so what stopped
/// it before no longer counts.
pub fn asking(registry: &Registry, app: &str, id: &str) -> Result<()> {
    work::unblocked(&path(registry, app, id)?);
    Ok(())
}

/// A request that a later one replaced, with the draft it had.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Earlier {
    pub id: String,
    pub base: String,
    pub text: String,
    pub draft: Option<String>,
}

/// The requests before this one, newest first. The person asked for a
/// different draft, or for one that fits the app as it is now.
pub fn earlier(registry: &Registry, app: &str, id: &str) -> Result<Vec<Earlier>> {
    let mut all = Vec::new();
    let mut prior = path(registry, app, id)?.with_extension("previous");
    while all.len() < REVISIONS && prior.try_exists()? {
        let item: Item = serde_json::from_slice(&read(&prior)?)?;
        prior = path(registry, app, &item.id)?.with_extension("previous");
        let draft = item.answer().ok().flatten().map(|answer| answer.proposal.draft);
        all.push(Earlier { id: item.id, base: item.base, text: item.text, draft });
    }
    Ok(all)
}

/// The native review displays both previews from one checked candidate.
/// Its approval token stays in the host process.
pub struct Review {
    pub checked: Value,
    pub preview: Option<Value>,
    pub files: Vec<String>,
    pub token: ReviewToken,
}

/// A worker keeps the identity of the reviewed question alongside the
/// saved edits. It never accepts either identity from an agent request.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReviewToken {
    pub(crate) saved: String,
    pub(crate) question: Option<(String, String)>,
}

impl ReviewToken {
    pub(crate) fn new(draft: &Draft, changes: &crate::changes::Changes) -> Result<Self> {
        let saved = hex::encode(Sha256::digest(serde_json::to_vec(&(stamp(draft)?, changes))?));
        Ok(Self { saved, question: None })
    }

    pub(crate) fn bind(&mut self, registry: &Registry, draft: &Draft, request: &str, reply: &CheckedReply) -> Result<()> {
        let bytes = read(&path(registry, &draft.base.manifest.id, request)?)?;
        let item = parse_question(&bytes, request, draft.expected.as_deref().context("The draft has no installed base.")?)?;
        let answer = item.answer()?.context("The draft is no longer available.")?;
        ensure!(answer.proposal == *reply && answer_stamp(draft, request, reply, None)? == answer.source, "The draft changed. Look at it again before you accept it.");
        self.question = Some((request.to_owned(), hex::encode(Sha256::digest(bytes))));
        Ok(())
    }

    // Publication holds the registry lock. Read the original snapshot
    // directly here so we never take the questions lock in reverse order.
    pub(crate) fn check_question(&self, registry: &Registry, app: &str) -> Result<()> {
        if let Some((request, digest)) = &self.question {
            let current = read(&path(registry, app, request)?).context("The draft is no longer available.")?;
            ensure!(&hex::encode(Sha256::digest(current)) == digest, "The draft changed. Look at it again before you accept it.");
        }
        Ok(())
    }
}

pub(crate) fn changed_files(live: &Draft, proposed: &Draft) -> Vec<String> {
    let mut files = std::collections::BTreeSet::new();
    if live.base.manifest != proposed.base.manifest {
        files.insert("manifest.json".to_owned());
    }
    for path in live.base.files.keys().chain(proposed.base.files.keys()) {
        if live.base.files.get(path) != proposed.base.files.get(path) {
            files.insert(path.clone());
        }
    }
    fn layers(draft: &Draft) -> std::collections::BTreeMap<&str, &otalk_package::Layer> {
        draft.layers.iter().map(|layer| (layer.info().id.as_str(), layer)).collect()
    }
    let (before, after) = (layers(live), layers(proposed));
    for name in before.keys().chain(after.keys()) {
        if before.get(name) != after.get(name) || live.disabled.contains(*name) != proposed.disabled.contains(*name) {
            files.insert(format!("layers/{name}.otalk"));
        }
    }
    files.into_iter().collect()
}

fn live(registry: &Registry, app: &str, base: &str) -> Result<()> {
    let state = registry.status(app)?;
    ensure!(state.installed && state.enabled && state.revision == base, "The app changed. Ask again.");
    Ok(())
}

fn stamp(proposal: &Draft) -> Result<String> {
    let effective = proposal.effective()?;
    Ok(hex::encode(Sha256::digest(serde_json::to_vec(&(proposal.saved_stamp(), effective))?)))
}

/// App Update reserves one question ID per handoff. The random part
/// keeps separate conversations about the same release independent.
pub fn update_target(id: &str) -> Option<u32> {
    let (version, nonce) = id.strip_prefix("update-")?.split_once('-')?;
    let target = version.parse::<u32>().ok()?;
    (target > 0 && target.to_string() == version && nonce.len() == 32 && nonce.bytes().all(|b| b.is_ascii_hexdigit())).then_some(target)
}

fn question(path: &Path, id: &str, base: &str) -> Result<Item> {
    parse_question(&read(path).context("The editor has no question with this ID.")?, id, base)
}

fn parse_question(bytes: &[u8], id: &str, base: &str) -> Result<Item> {
    let item: Item = serde_json::from_slice(bytes)?;
    ensure!(item.base == base && item.id == id, "This question belongs to another request or revision.");
    Ok(item)
}

// Rex compares the pending question with the exact text the person saw.
// Keep the update's scope beside that question. A first-frame rollback
// can bring back the same revision in a newer installation generation.
#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Binding {
    app: String,
    generation: u64,
    release: String,
    question: String,
}

impl Binding {
    fn new(item: &Item, package: &otalk_package::Package, generation: u64, previous: &[u8]) -> Result<Self> {
        let question = serde_json::to_vec(&(&item.id, &item.base, &item.rule, &item.text))?;
        Ok(Self { app: package.manifest.id.clone(), generation, release: package.inspect()?.sha256, question: hex::encode(Sha256::new().chain_update(question).chain_update(previous).finalize()) })
    }

    fn verify(path: &Path, item: &Item, package: &otalk_package::Package, generation: u64) -> Result<()> {
        let saved: Self = serde_json::from_slice(&read(&path.with_extension("update")).context("This update request has no release information.")?)?;
        let prior = path.with_extension("previous");
        let previous = if prior.try_exists()? { read(&prior)? } else { Vec::new() };
        ensure!(saved == Self::new(item, package, generation, &previous)?, "This request belongs to another installation or release. Reopen App Update.");
        Ok(())
    }
}

fn bound(registry: &Registry, app: &str, path: &Path, item: &Item) -> Result<(Draft, otalk_package::Package)> {
    let target = update_target(&item.id).context("Choose the update request from App Update.")?;
    let (original, incoming, generation) = crate::update::release(registry, app, &item.base, target)?;
    Binding::verify(path, item, &incoming, generation)?;
    Ok((original, incoming))
}

pub(crate) fn pending_release(registry: &Registry, app: &str, id: &str, base: &str) -> Result<(Draft, otalk_package::Package)> {
    let path = path(registry, app, id)?;
    let item = question(&path, id, base)?;
    ensure!(item.reply.is_none(), "An answer to this update is already waiting for review.");
    bound(registry, app, &path, &item)
}

/// Recheck an agent launch under Rex's existing shared locks.
pub fn pending_update(registry: &Registry, app: &str, id: &str, base: &str) -> Result<u32> {
    Ok(pending_release(registry, app, id, base)?.1.manifest.version)
}

fn find_update(registry: &Registry, app: &str, dir: &Path, base: &str, target: u32) -> Result<Option<(String, String)>> {
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "json") {
            let item: Item = serde_json::from_slice(&read(&path)?)?;
            if item.base == base && update_target(&item.id) == Some(target) && bound(registry, app, &path, &item).is_ok() {
                ensure!(file(dir, &item.id)? == path, "An update question has a different request ID.");
                return Ok(Some((item.id, item.text)));
            }
        }
    }
    Ok(None)
}

/// Reopen the original conversation even when a reply arrived while
/// App Update was closed. Canceling or revising retires its ID.
pub fn current_update(registry: &Registry, app: &str, base: &str, target: u32) -> Result<Option<(String, String)>> {
    let dir = folder(registry, app)?;
    let lock = File::open(&dir)?;
    lock.lock()?;
    find_update(registry, app, &dir, base, target)
}

/// A concurrent submission holds the same directory lock. A cancellation
/// retires the ID even if a delayed launcher repeats the original ask.
pub fn cancel_update(registry: &Registry, app: &str, id: &str, base: &str) -> Result<()> {
    let dir = folder(registry, app)?;
    let lock = File::open(&dir)?;
    lock.lock()?;
    let path = file(&dir, id)?;
    bound(registry, app, &path, &question(&path, id, base)?)?;
    fs::rename(&path, path.with_extension("cancelled"))?;
    lock.sync_all()?;
    work::forget(&path);
    Ok(())
}

/// End a request and return the draft that waited for review. Its ID stays
/// taken even if its first save never happened.
pub(crate) fn retire(registry: &Registry, app: &str, id: &str, base: &str) -> Result<Option<String>> {
    let dir = folder(registry, app)?;
    let lock = File::open(&dir)?;
    lock.lock()?;
    let path = file(&dir, id)?;
    let gone = path.with_extension("cancelled");
    if !path.try_exists()? {
        if !gone.try_exists()? {
            save(&gone, b"")?;
        }
        return Ok(None);
    }
    let item = question(&path, id, base)?;
    fs::rename(&path, gone)?;
    lock.sync_all()?;
    work::forget(&path);
    Ok(item.answer().ok().flatten().map(|answer| answer.proposal.draft))
}

/// Replace a request by a new one. The old request ends last, so an
/// interruption leaves it open and the same call finishes the work.
pub(crate) fn revise(registry: &Registry, app: &str, previous: &str, id: &str, base: &str, rule: Option<&str>, text: &str) -> Result<()> {
    check_text(text)?;
    check_rule(rule)?;
    ensure!(id != previous && !id.starts_with("update-"), "Choose a new request ID.");
    live(registry, app, base)?;
    let dir = folder(registry, app)?;
    let lock = File::open(&dir)?;
    lock.lock()?;
    let (old, next) = (file(&dir, previous)?, file(&dir, id)?);
    let prior = next.with_extension("previous");
    if next.try_exists()? {
        let item: Item = serde_json::from_slice(&read(&next)?)?;
        ensure!(prior.try_exists()? && item.asks(id, base, rule, text), "This request ID already belongs to another question.");
    } else {
        unused(&next)?;
        let bytes = read(&old).context("Reopen the original request.")?;
        ensure!(serde_json::from_slice::<Item>(&bytes)?.id == previous, "Reopen the original request.");
        save(&prior, &bytes)?;
        save(&next, &serde_json::to_vec(&Item { id: id.into(), base: base.into(), rule: rule.map(str::to_owned), text: text.into(), reply: None })?)?;
    }
    if old.try_exists()? {
        fs::rename(&old, old.with_extension("cancelled"))?;
        lock.sync_all()?;
    }
    work::forget(&old);
    Ok(())
}

/// Check that a request still waits for this agent, and note what it does.
pub(crate) fn begin(registry: &Registry, task: &Task, op: &Operation) -> Result<Option<u64>> {
    let dir = folder(registry, &task.app)?;
    let lock = File::open(&dir)?;
    lock.lock()?;
    let path = file(&dir, &task.question)?;
    ensure!(path.try_exists()?, "The person stopped this request in OTalk. Stop working on it. OTalk takes no draft for it.");
    let item: Item = serde_json::from_slice(&read(&path)?)?;
    let state = registry.status(&task.app)?;
    ensure!(state.revision == item.base, "{} changed after the person asked, so OTalk takes no draft for this request. Stop working on it. The person can ask again.", state.name);
    work::writable(&path).map_err(anyhow::Error::msg)?;
    // A record that can't be kept must not stop the work itself.
    Ok(Kind::of(op).filter(|_| item.reply.is_none()).and_then(|kind| work::begin(&path, kind).ok()))
}

pub(crate) fn end(registry: &Registry, task: &Task, step: u64, response: &Response) -> Result<()> {
    let dir = folder(registry, &task.app)?;
    let lock = File::open(&dir)?;
    lock.lock()?;
    Ok(work::end(&file(&dir, &task.question)?, step, response)?)
}

fn answer_stamp(draft: &Draft, request: &str, reply: &CheckedReply, package: Option<&otalk_package::Package>) -> Result<String> {
    ensure!(reply.draft == draft.id, "This answer belongs to another draft.");
    reply.check()?;
    let saved = stamp(draft)?;
    let summary = reply.summary.as_deref();
    let Some(package) = package else {
        // Keep earlier replies readable. Bind the words and any replay
        // to this question and the exact revision and draft.
        let Some(words) = summary else { return Ok(saved) };
        let bytes = if let Some(example) = &reply.example {
            serde_json::to_vec(&(saved, request, &draft.expected, &draft.id, words, example))?
        } else {
            serde_json::to_vec(&(saved, request, &draft.expected, &draft.id, words))?
        };
        return Ok(hex::encode(Sha256::digest(bytes)));
    };
    ensure!(summary.is_some(), "The update proposal needs a summary.");
    ensure!(draft.base.manifest.version == package.manifest.version && draft.base.manifest.publisher == package.manifest.publisher, "This answer belongs to another release.");
    // Bind the words the person will approve to these bytes, this question
    // and the exact bundled release, including files outside the live view.
    let target = package.inspect()?.sha256;
    let bytes = if let Some(example) = &reply.example {
        serde_json::to_vec(&(saved, request, &draft.expected, &draft.id, target, summary, example))?
    } else {
        // Preserve the exact stamp for updates saved before shared examples.
        serde_json::to_vec(&(saved, request, &draft.expected, &draft.id, target, summary))?
    };
    Ok(hex::encode(Sha256::digest(bytes)))
}

/// Read the checked proposal from the trusted App Update window. Opening a
/// saved draft in an editor and saving it again invalidates this answer.
pub fn update_answer(registry: &Registry, app: &str, id: &str, base: &str) -> Result<Option<(Draft, CheckedReply)>> {
    let dir = folder(registry, app)?;
    let lock = File::open(&dir)?;
    lock.lock_shared()?;
    answer_under_lock(registry, app, &dir, id, base)
}

/// Keep a withdrawal or a revision from racing a trusted approval. The
/// callback holds only the questions lock. It may activate the draft,
/// but must not open, revise or cancel a question for the same app.
pub fn with_update_answer<T>(registry: &Registry, app: &str, id: &str, base: &str, approve: impl FnOnce(&Draft, &CheckedReply) -> Result<T>) -> Result<T> {
    let dir = folder(registry, app)?;
    let lock = File::open(&dir)?;
    lock.lock()?;
    let (draft, reply) = answer_under_lock(registry, app, &dir, id, base)?.context("Wait for an answer before approving this update.")?;
    approve(&draft, &reply)
}

fn answer_under_lock(registry: &Registry, app: &str, dir: &Path, id: &str, base: &str) -> Result<Option<(Draft, CheckedReply)>> {
    let path = file(dir, id)?;
    let item = question(&path, id, base)?;
    let (_, package) = bound(registry, app, &path, &item)?;
    let Some((draft, reply)) = checked_answer(registry, app, item, &package)? else { return Ok(None) };
    registry.with_saved(&draft, || Ok(()))?;
    Ok(Some((draft, reply)))
}

fn checked_answer(registry: &Registry, app: &str, item: Item, package: &otalk_package::Package) -> Result<Option<(Draft, CheckedReply)>> {
    let Some(answer) = item.answer()? else { return Ok(None) };
    let draft = crate::candidate(registry, app, &answer.proposal.draft, &item.base)?;
    ensure!(answer_stamp(&draft, &item.id, &answer.proposal, Some(package))? == answer.source, "The draft was edited after Claude Code sent it. Ask for changes.");
    Ok(Some((draft, answer.proposal)))
}

/// Replace an answered update question. The old answer remains current
/// until both new files are durable and the registry confirms its save.
pub fn revise_update(registry: &Registry, app: &str, previous: &str, id: &str, base: &str, text: &str) -> Result<()> {
    check_text(text)?;
    let target = update_target(previous).context("Choose the update request from App Update.")?;
    ensure!(id != previous && update_target(id) == Some(target), "Choose a new request ID for the same release.");
    let dir = folder(registry, app)?;
    let lock = File::open(&dir)?;
    lock.lock()?;
    let old = file(&dir, previous)?;
    let next = file(&dir, id)?;
    unused_update(&next)?;
    let bytes = read(&old).context("Reopen the original update request.")?;
    let item = parse_question(&bytes, previous, base)?;
    let (_, package, generation) = crate::update::release(registry, app, base, target)?;
    Binding::verify(&old, &item, &package, generation)?;
    let (draft, _) = checked_answer(registry, app, item, &package)?.context("Wait for an answer before requesting a revision.")?;

    let proposed = Item { id: id.into(), base: base.into(), rule: None, text: text.into(), reply: None };
    let binding = Binding::new(&proposed, &package, generation, &bytes)?;
    let prior = next.with_extension("previous");
    registry.with_saved(&draft, || {
        // The binding needs the previous answer's exact bytes. The single
        // rename retires the old ID and makes the new question readable.
        save(&next.with_extension("update"), &serde_json::to_vec(&binding)?)?;
        save(&next, &serde_json::to_vec(&proposed)?)?;
        fs::rename(&old, &prior)?;
        if let Err(error) = lock.sync_all() {
            fs::rename(&prior, &old)?;
            lock.sync_all()?;
            return Err(error.into());
        }
        Ok(())
    })?;
    work::forget(&old);
    Ok(())
}

fn check_text(text: &str) -> Result<()> {
    ensure!(!text.trim().is_empty() && text.len() <= 16 * 1024, "Write a request of up to 16 KiB.");
    Ok(())
}

fn check_rule(rule: Option<&str>) -> Result<()> {
    ensure!(rule.is_none_or(|r| !r.is_empty() && r.len() <= 256 && !r.chars().any(char::is_control)), "Choose a rule from this app.");
    Ok(())
}

pub(crate) fn check_summary(text: &str) -> Result<()> {
    ensure!(
        !text.trim().is_empty() && text.len() <= 1000 && !text.chars().any(|c| c.is_control() || matches!(c, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '`')),
        "Describe the proposal in plain language on one line of up to 1,000 bytes."
    );
    Ok(())
}

// A canceled or revised ID retains its binding even after the question
// moves out of the queue. Never reuse it for a different conversation.
fn unused_update(path: &Path) -> Result<()> {
    for ext in ["json", "update", "cancelled", "previous"] {
        ensure!(!path.with_extension(ext).try_exists()?, "This update request ID is already in use or retired.");
    }
    Ok(())
}

fn unused(path: &Path) -> Result<()> {
    ensure!(!path.with_extension("cancelled").try_exists()?, "This request was stopped. Ask again.");
    Ok(())
}

/// The native editor may post a question and later retrieve its answer.
/// A retry must repeat the same words and the same base.
pub fn ask(registry: &Registry, app: &str, id: &str, base: &str, rule: Option<&str>, text: &str) -> Result<Option<String>> {
    Ok(ask_with_summary(registry, app, id, base, rule, text)?.map(|reply| reply.draft))
}

pub fn ask_with_summary(registry: &Registry, app: &str, id: &str, base: &str, rule: Option<&str>, text: &str) -> Result<Option<CheckedReply>> {
    check_text(text)?;
    check_rule(rule)?;
    live(registry, app, base)?;
    let dir = folder(registry, app)?;
    let lock = File::open(&dir)?;
    lock.lock()?;
    let path = file(&dir, id)?;
    if path.try_exists()? {
        let item: Item = serde_json::from_slice(&read(&path)?)?;
        ensure!(item.asks(id, base, rule, text), "This request ID already belongs to another question.");
        if id.starts_with("update-") {
            return Ok(answer_under_lock(registry, app, &dir, id, base)?.map(|(_, reply)| reply));
        }
        drop(lock);
        return local_answer(registry, app, &item);
    } else {
        let item = Item { id: id.into(), base: base.into(), rule: rule.map(str::to_owned), text: text.into(), reply: None };
        if id.starts_with("update-") {
            let target = update_target(id).context("Choose the update ID from App Update.")?;
            let (_, package, generation) = crate::update::release(registry, app, base, target)?;
            unused_update(&path)?;
            ensure!(find_update(registry, app, &dir, base, target)?.is_none(), "Reopen the existing update request or cancel it before asking again.");
            let binding = Binding::new(&item, &package, generation, &[])?;
            save(&path.with_extension("update"), &serde_json::to_vec(&binding)?)?;
        } else {
            unused(&path)?;
        }
        save(&path, &serde_json::to_vec(&item)?)?;
    }
    Ok(None)
}

fn local_answer(registry: &Registry, app: &str, item: &Item) -> Result<Option<CheckedReply>> {
    let Some(answer) = item.answer()? else { return Ok(None) };
    let draft = crate::candidate(registry, app, &answer.proposal.draft, &item.base)?;
    ensure!(answer_stamp(&draft, &item.id, &answer.proposal, None)? == answer.source, "The draft was edited after Claude Code sent it. Ask again.");
    live(registry, app, &item.base)?;
    Ok(Some(answer.proposal))
}

pub(crate) fn current_answer(registry: &Registry, app: &str, id: &str, base: &str) -> Result<Option<CheckedReply>> {
    local_answer(registry, app, &question(&path(registry, app, id)?, id, base)?)
}

pub fn pending(registry: &Registry, app: &str) -> Result<Value> {
    let current = registry.status(app)?;
    live(registry, app, &current.revision)?;
    let dir = folder(registry, app)?;
    let lock = File::open(&dir)?;
    lock.lock_shared()?;
    let mut requests = Vec::new();
    let mut more = false;
    for entry in fs::read_dir(&dir)? {
        let path = entry?.path();
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        let item: Item = serde_json::from_slice(&read(&path)?)?;
        if item.reply.is_some() || item.base != current.revision {
            continue;
        }
        if item.id.starts_with("update-") && bound(registry, app, &path, &item).is_err() {
            continue;
        }
        if requests.len() >= 64 {
            more = true;
            break;
        }
        ensure!(file(&dir, &item.id)? == path, "A question has a different request ID.");
        requests.push(item);
    }
    requests.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(json!({"requests":requests,"more":more}))
}

/// Hand over a checked draft. While the request is open, a newer draft takes
/// the place of the one before it. Return the draft that was replaced.
pub(crate) fn reply_checked(registry: &Registry, app: &str, base: &str, request: &str, saved: &Draft, cancel: &otalk_check::StopFlag, reply: CheckedReply) -> Result<Option<String>> {
    ensure!(!request.starts_with("update-"), "Use update_plan to answer an App Update request.");
    ensure!(saved.base.manifest.id == app && saved.expected.as_deref() == Some(base), "The answer belongs to another app or revision.");
    publish(registry, request, saved, cancel, reply, None)
}

pub(crate) fn reply_update(registry: &Registry, request: &str, saved: &Draft, cancel: &otalk_check::StopFlag, reply: CheckedReply) -> Result<()> {
    let app = &saved.base.manifest.id;
    let base = saved.expected.as_deref().context("This update has no installed base.")?;
    let (_, package) = pending_release(registry, app, request, base)?;
    publish(registry, request, saved, cancel, reply, Some(&package))?;
    Ok(())
}

fn publish(registry: &Registry, request: &str, saved: &Draft, cancel: &otalk_check::StopFlag, proposal: CheckedReply, update: Option<&otalk_package::Package>) -> Result<Option<String>> {
    let app = &saved.base.manifest.id;
    let base = saved.expected.as_deref().context("This reply has no installed base.")?;
    live(registry, app, base)?;
    let dir = folder(registry, app)?;
    let path = file(&dir, request)?;
    let source = answer_stamp(saved, request, &proposal, update)?;
    let lock = File::open(dir)?;
    lock.lock()?;
    let mut item = question(&path, request, base)?;
    if let Some(package) = update {
        Binding::verify(&path, &item, package, registry.status(app)?.generation)?;
    }
    let previous = registry.with_saved(saved, || {
        ensure!(!cancel.load(std::sync::atomic::Ordering::Acquire), "The reply was canceled.");
        let previous = item.answer()?;
        if previous.as_ref().is_some_and(|answer| answer.proposal == proposal && answer.source == source) {
            return Ok(None);
        }
        ensure!(update.is_none() || previous.is_none(), "A different answer is already waiting for review.");
        item.reply = Some(serde_json::to_value(Answer { source, proposal })?);
        save(&path, &serde_json::to_vec(&item)?)?;
        Ok(previous.map(|answer| answer.proposal.draft).filter(|draft| *draft != saved.id))
    })?;
    work::forget(&path);
    Ok(previous)
}

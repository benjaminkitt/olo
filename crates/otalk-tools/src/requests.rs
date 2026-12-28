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

use crate::client::{private, read, save};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Item {
    id: String,
    base: String,
    rule: Option<String>,
    text: String,
    reply: Option<Answer>,
}

#[derive(Serialize, Deserialize)]
struct Answer {
    draft: String,
    source: String,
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

/// The native review displays both previews from one checked candidate.
/// Its approval token stays in the host process.
pub struct Review {
    pub checked: Value,
    pub preview: Option<Value>,
    pub files: Vec<String>,
    pub token: String,
}

pub(crate) fn review_token(draft: &Draft, changes: &crate::changes::Changes) -> Result<String> {
    Ok(hex::encode(Sha256::digest(serde_json::to_vec(&(stamp(draft)?, changes))?)))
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
        if before.get(name) != after.get(name) {
            files.insert(format!("layers/{name}.otalk"));
        }
    }
    files.into_iter().collect()
}

fn live(registry: &Registry, app: &str, base: &str) -> Result<()> {
    let state = registry.status(app)?;
    ensure!(state.installed && state.enabled && state.revision == base, "The app changed. Review its current revision before asking again.");
    Ok(())
}

fn stamp(proposal: &Draft) -> Result<String> {
    let effective = proposal.effective()?;
    Ok(hex::encode(Sha256::digest(serde_json::to_vec(&(proposal.saved_stamp(), effective))?)))
}

/// The native editor may post a question and later retrieve its answer.
/// A retry must repeat the same words and the same base.
pub fn ask(registry: &Registry, app: &str, id: &str, base: &str, rule: Option<&str>, text: &str) -> Result<Option<String>> {
    ensure!(!text.trim().is_empty() && text.len() <= 16 * 1024, "Write a request of up to 16 KiB.");
    ensure!(rule.is_none_or(|r| !r.is_empty() && r.len() <= 256 && !r.chars().any(char::is_control)), "Choose a rule from this app.");
    live(registry, app, base)?;
    let dir = folder(registry, app)?;
    let lock = File::open(&dir)?;
    lock.lock()?;
    let path = file(&dir, id)?;
    if path.try_exists()? {
        let item: Item = serde_json::from_slice(&read(&path)?)?;
        ensure!(item.id == id && item.base == base && item.rule.as_deref() == rule && item.text == text, "This request ID already belongs to another question.");
        drop(lock);
        if let Some(answer) = item.reply {
            ensure!(stamp(&crate::candidate(registry, app, &answer.draft, base)?)? == answer.source, "The proposed change has been edited. Ask for a new reply.");
            live(registry, app, base)?;
            return Ok(Some(answer.draft));
        }
    } else {
        let item = Item { id: id.into(), base: base.into(), rule: rule.map(str::to_owned), text: text.into(), reply: None };
        save(&path, &serde_json::to_vec(&item)?)?;
    }
    Ok(None)
}

pub fn pending(registry: &Registry, app: &str) -> Result<Value> {
    let current = registry.status(app)?;
    live(registry, app, &current.revision)?;
    let dir = folder(registry, app)?;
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

pub(crate) fn reply_checked(registry: &Registry, app: &str, base: &str, request: &str, saved: &Draft, cancel: &otalk_check::StopFlag) -> Result<Value> {
    ensure!(saved.base.manifest.id == app && saved.expected.as_deref() == Some(base), "The answer belongs to another app or revision.");
    let draft = saved.id.as_str();
    live(registry, app, base)?;
    let dir = folder(registry, app)?;
    let path = file(&dir, request)?;
    let get = || -> Result<Item> {
        let item: Item = serde_json::from_slice(&read(&path).context("The editor has no question with this ID.")?)?;
        ensure!(item.base == base && item.id == request, "This question belongs to an earlier revision.");
        Ok(item)
    };
    let source = stamp(saved)?;
    let lock = File::open(dir)?;
    lock.lock()?;
    let mut item = get()?;
    registry.with_saved(saved, || {
        ensure!(!cancel.load(std::sync::atomic::Ordering::Acquire), "The reply was cancelled.");
        if let Some(previous) = item.reply {
            ensure!(previous.draft == draft && previous.source == source, "A different answer is already waiting for review.");
        } else {
            item.reply = Some(Answer { draft: draft.into(), source });
            save(&path, &serde_json::to_vec(&item)?)?;
        }
        Ok(json!({"request":request,"draft":draft,"base":base,"applied":false}))
    })
}

use std::fs::File;
use std::path::Path;

use anyhow::{Result, ensure};
use otalk_package::{Phase, Receipt, Registry};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    Request, Response,
    client::{MAX_REPLY, private, read, save},
};

#[derive(Serialize, Deserialize)]
struct Reply {
    digest: String,
    response: Response,
}

#[derive(Serialize, Deserialize)]
struct Pending {
    digest: String,
    candidate: Option<Receipt>,
}

fn digest(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// One private directory and lock per request. A completed reply is a
/// cache of the registry decision. Losing it cannot justify a second write.
pub(crate) fn once(registry: &Registry, dir: &Path, req: &Request, input: &[u8], dispatch: impl FnOnce(&dyn Fn(&Receipt) -> Result<()>) -> Response) -> Result<Response> {
    let dir = dir.join(digest(req.id.as_bytes()));
    private(&dir)?;
    let lock = File::open(&dir)?;
    let empty = || Response::empty(req.id.clone());
    let reused = || empty().fail("id_reused", "This request ID belongs to different edits.");
    if lock.try_lock().is_err() {
        return Ok(empty().fail("busy", "That request is already running."));
    }
    let path = dir.join("reply.json");
    let key = digest(input);
    if path.try_exists()? {
        let saved: Reply = serde_json::from_slice(&read(&path)?)?;
        return Ok(if saved.digest == key { saved.response } else { reused() });
    }
    let pending = dir.join("pending.json");
    let response = if pending.try_exists()? {
        let original: Pending = serde_json::from_slice(&read(&pending)?)?;
        if original.digest != key {
            return Ok(reused());
        }
        recover(registry, empty(), original.candidate)?
    } else {
        let reserve = |candidate| save(&pending, &serde_json::to_vec(&Pending { digest: key.clone(), candidate })?);
        reserve(None)?;
        dispatch(&|receipt| reserve(Some(receipt.clone())))
    };
    let saved = Reply { digest: key, response };
    let bytes = serde_json::to_vec(&saved)?;
    ensure!(bytes.len() as u64 <= MAX_REPLY, "This response exceeds 32 MiB.");
    save(&path, &bytes)?;
    Ok(saved.response)
}

fn recover(registry: &Registry, mut response: Response, candidate: Option<Receipt>) -> Result<Response> {
    if let Some(mut target) = candidate
        && registry.active_path(&target.id)?.try_exists()?
    {
        let current = registry.status(&target.id)?;
        response.revision = Some(current.revision.clone());
        // The registry timestamps the decision when it publishes it.
        target.decision.at = current.decision.at;
        // A window can also confirm its first frame before the author gets
        // the reply. Suspension and rollback both change the generation.
        if current.installed && current.enabled && current.revision == target.revision && current.generation == target.generation && current.working.as_ref() == Some(&target.revision) {
            target.working.clone_from(&current.working);
        }
        if target == current {
            response.ok = true;
            response.result = serde_json::to_value(current)?;
            return Ok(response);
        }
        if target.revision == current.revision
            || registry.history(&target.id)?.iter().any(|e| e.draft == target.decision.draft && e.phase == Phase::Active && e.revision.as_ref() == Some(&target.revision))
        {
            response.result = serde_json::json!({"id":target.id,"committed":target.revision});
            return Ok(response.fail("committed_conflict", "The write took effect and the app changed again. Read the current revision before editing."));
        }
    }
    Ok(response.fail("interrupted", "The earlier request ended without a reply. Check the app and its history before sending a new request."))
}

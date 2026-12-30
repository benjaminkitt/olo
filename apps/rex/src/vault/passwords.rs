//! The picker can only return opaque IDs issued by this worker. A refresh
//! presents Passwords' encrypted-store approval for each exact source.

use super::{
    Cancel, Failure, Password,
    permission::{Picker, Stamp},
};
use olo_keychain::{
    Request, Response,
    rex::{Approval, Candidate, Field, MAX_BATCH, Proof, Query, Reply},
};
use olo_secret_vault::{Change, Error, Link, NewItem, Secret, Source, Update};
use std::{collections::HashMap, sync::atomic::Ordering};
use zeroize::Zeroizing;

pub(super) type Choices = HashMap<String, Candidate>;

fn ask(query: Query, cancel: &Cancel) -> Result<Reply, Failure> {
    cancel.check()?;
    let mut result = olo_keychain::call_keeping(&Request::Vault { query }, |socket| {
        let mut held = cancel.socket.lock().unwrap_or_else(|e| e.into_inner());
        if cancel.stopped.load(Ordering::Acquire) {
            let _ = socket.shutdown(std::net::Shutdown::Both);
        } else {
            *held = Some(socket);
        }
    });
    cancel.socket.lock().unwrap_or_else(|e| e.into_inner()).take();
    cancel.check()?;
    match result {
        Ok(Response::Vault { reply: Reply::Cancelled }) => Err(Error::Cancelled.into()),
        Ok(Response::Vault { ref mut reply }) => Ok(std::mem::replace(reply, Reply::Choices(Vec::new()))),
        Ok(Response::Locked) => Err(Failure::PasswordsLocked),
        Ok(Response::Declined) => Err(Failure::Refused),
        _ => Err(Failure::Passwords),
    }
}

pub(super) fn list(cancel: &Cancel) -> Result<(Choices, Vec<Password>), Failure> {
    let Reply::Choices(entries) = ask(Query::List, cancel)? else { return Err(Failure::Passwords) };
    let mut choices = Choices::new();
    let mut rows = Vec::new();
    for entry in entries {
        cancel.check()?;
        let id = uuid::Uuid::new_v4().to_string();
        rows.push(Password { id: id.clone(), name: entry.name.clone(), vault: entry.vault.clone(), username: entry.username.clone() });
        choices.insert(id, entry);
    }
    Ok((choices, rows))
}

pub(super) fn select(mut choices: Choices, ids: Vec<String>) -> Result<Vec<Candidate>, Failure> {
    if ids.is_empty() || ids.len() > MAX_BATCH {
        return Err(Error::Limit.into());
    }
    ids.into_iter().map(|id| choices.remove(&id).ok_or_else(|| Error::Conflict.into())).collect()
}

pub(super) struct Linked {
    pub change: Change,
    pub receipt: Option<Proof>,
}

pub(super) fn link(owner: String, app: String, picker: &Picker, stamp: Stamp, selected: Vec<Candidate>, cancel: &Cancel) -> Result<Linked, Failure> {
    let proof = if stamp.allowed {
        match ask(picker.request(stamp, &app, &selected)?, cancel)? {
            Reply::Selected(proof) => Some(proof),
            Reply::Expired => return Err(picker.expired(stamp)),
            _ => return Err(Failure::Refused),
        }
    } else {
        None
    };
    picker.check(stamp)?;
    let mut expected: HashMap<_, _> = selected.iter().map(|c| (c.id.clone(), c.name.clone())).collect();
    let Reply::Entries { records, removed, receipt } = ask(Query::Link { owner, app, scope: stamp.scope, proof, selected }, cancel)? else { return Err(Failure::Passwords) };
    if !removed.is_empty() || records.len() != expected.len() {
        return Err(Failure::Passwords);
    }
    let mut items = Vec::new();
    for mut record in records {
        if expected.remove(&record.approved.id).as_ref() != Some(&record.name) {
            return Err(Failure::Passwords);
        }
        let Field { vault, item, field } = record.approved.id.clone();
        items.push(NewItem {
            source: Source::Passwords { vault, item, field },
            name: std::mem::take(&mut record.name),
            value: take(&mut record.value),
            capability: Some(take(&mut record.approved.token)),
        });
    }
    Ok(Linked { change: Change::Add(items), receipt })
}

fn take(secret: &mut String) -> Secret {
    Secret::new(Zeroizing::new(std::mem::take(secret)))
}

/// Account for every requested field before applying any changes. An
/// unavailable source cannot silently delete a selection.
pub(super) fn refresh(owner: &str, links: &[Link], cancel: &Cancel) -> Result<Change, Failure> {
    let mut updates = Vec::new();
    let mut deleted = Vec::new();
    // A full batch of 64 KiB fields fits the Passwords response bound.
    for batch in links.chunks(64) {
        let mut expected = HashMap::new();
        let mut approved = Vec::new();
        for link in batch {
            let Source::Passwords { vault, item, field } = &link.source else { return Err(Failure::Refused) };
            let id = Field { vault: vault.clone(), item: item.clone(), field: field.clone() };
            let token = link.capability.as_ref().ok_or(Failure::Refused)?.expose().to_owned();
            expected.insert(id.clone(), link.id.clone());
            approved.push(Approval { id, token });
        }
        let Reply::Entries { records, removed, receipt: None } = ask(Query::Refresh { owner: owner.to_owned(), approved }, cancel)? else { return Err(Failure::Passwords) };
        for mut record in records {
            let id = expected.remove(&record.approved.id).ok_or(Failure::Passwords)?;
            updates.push(Update { id, name: Some(std::mem::take(&mut record.name)), value: Some(take(&mut record.value)) });
        }
        for field in removed {
            deleted.push(expected.remove(&field).ok_or(Failure::Passwords)?);
        }
        if !expected.is_empty() {
            return Err(Failure::Passwords);
        }
    }
    Ok(Change::Refresh { updates, deleted })
}

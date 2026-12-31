//! A Passwords approval follows one field through edits. Changing its
//! vault, account, section or type requires a new selection. SSH agent
//! access uses a separate approval for an app and a verified account.

use super::{Item, ItemState, Vault, XChaCha20Poly1305, XNonce, random};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use olo_keychain::{
    Response, app_ssh,
    rex::{Approval, Candidate, Field, MAX_BATCH, MAX_TOTAL, MAX_VALUE, Proof, Query, Record, Reply},
};
use onepassword::{ItemCategory, ItemFieldType};
use sha2::{Digest, Sha256};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet, VecDeque},
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

/// A signed selection survives one local round trip, never a lock.
#[derive(Default)]
pub(super) struct Selections(RefCell<VecDeque<(Instant, [u8; 32])>>);

impl Selections {
    fn issue(&self, proof: Proof) -> Reply {
        let mut pending = self.0.borrow_mut();
        if pending.len() >= MAX_BATCH {
            pending.pop_front();
        }
        pending.push_back((Instant::now() + Duration::from_secs(30), Sha256::digest(proof.0.as_bytes()).into()));
        Reply::Selected(proof)
    }

    fn take(&self, proof: &Proof) -> Option<()> {
        let mut pending = self.0.borrow_mut();
        let now = Instant::now();
        pending.retain(|(until, _)| *until > now);
        let digest: [u8; 32] = Sha256::digest(proof.0.as_bytes()).into();
        let index = pending.iter().position(|(_, p)| *p == digest)?;
        pending.remove(index)?;
        Some(())
    }
}

fn plain(text: &str) -> bool {
    !text.is_empty() && text.len() <= 256 && text.trim() == text && !text.chars().any(|ch| ch.is_control() || matches!(ch, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
}

struct Choice<'a> {
    meta: Candidate,
    value: &'a str,
}

// A custom field can have the ID "notes" on a Secure Note.
#[derive(serde::Serialize)]
enum Kind<'a> {
    Note,
    Concealed { section: Option<&'a str>, id: &'a str },
}

// A remembered grant covers reconnects to this same verified account.
// Allow Once covers only the connection the person approved.
fn ssh_context(scope: &app_ssh::Scope, connection: [u8; 16], remember: bool) -> impl serde::Serialize + '_ {
    ("olo-otalk-ssh-agent-v1", scope, remember, (!remember).then_some(connection))
}

impl Vault {
    /// Never present passkeys, OTP seeds or SSH private keys. An identifier
    /// for one field must resolve to exactly one value.
    fn rex_choices<'a>(&'a self) -> Option<HashMap<Field, Choice<'a>>> {
        let mut result = HashMap::new();
        let mut ambiguous = HashSet::new();
        let vaults: HashMap<_, _> = self.data.vaults.iter().map(|v| (&v.id, &v.title)).collect();
        for entry in &self.data.entries {
            let item = &entry.item;
            if entry.state != ItemState::Active || item.category == ItemCategory::SshKey || !plain(&item.id) || !plain(&item.vault_id) {
                continue;
            }
            let Some(vault_name) = vaults.get(&item.vault_id) else { continue };
            let username = public_username(item);
            let account = self.data.vault_account.get(&item.vault_id);
            let mut add = |kind: Kind<'_>, label: &str, value: &'a str| {
                // Sync can replace a login at the same address. Keep its
                // creation time in the selection and the saved link.
                let encoded = serde_json::to_vec(&(account, item.created_at, item.category, kind)).ok()?;
                let field = Field { vault: item.vault_id.clone(), item: item.id.clone(), field: B64.encode(Sha256::digest(encoded)) };
                let name = if label.is_empty() { item.title.clone() } else { format!("{} · {}", item.title, label) };
                if !plain(&name) || value.is_empty() || value.len() > MAX_VALUE || result.contains_key(&field) {
                    ambiguous.insert(field);
                    return Some(());
                }
                let meta = Candidate { id: field.clone(), name, username: username.to_owned(), vault: (*vault_name).clone() };
                result.insert(field, Choice { meta, value });
                Some(())
            };
            for field in &item.fields {
                if field.field_type == ItemFieldType::Concealed && field.section_id.as_deref() != Some(crate::passkey::SECTION) && plain(&field.id) {
                    let label = if field.id == "password" && field.section_id.is_none() { "" } else { field.title.as_str() };
                    add(Kind::Concealed { section: field.section_id.as_deref(), id: &field.id }, label, &field.value)?;
                }
            }
            if item.category == ItemCategory::SecureNote {
                add(Kind::Note, "", &item.notes)?;
            }
        }
        for field in ambiguous {
            result.remove(&field);
        }
        Some(result)
    }

    /// Authenticate a link under the vault key. The associated data
    /// separates these approvals from every Passwords file format.
    fn issue(&self, context: impl serde::Serialize) -> Option<String> {
        let nonce = random::<24>();
        let aad = serde_json::to_vec(&context).ok()?;
        let tag = XChaCha20Poly1305::new((&*self.key).into()).encrypt(&XNonce::from(nonce), Payload { msg: &[], aad: &aad }).ok()?;
        let mut bytes = Zeroizing::new(nonce.to_vec());
        bytes.extend_from_slice(&tag);
        Some(B64.encode(bytes.as_slice()))
    }

    fn verify(&self, context: impl serde::Serialize, proof: &str) -> Option<()> {
        if proof.len() != 54 {
            return None;
        }
        let bytes = Zeroizing::new(B64.decode(proof).ok()?);
        if bytes.len() != 40 {
            return None;
        }
        let (nonce, tag) = bytes.split_at(24);
        let aad = serde_json::to_vec(&context).ok()?;
        XChaCha20Poly1305::new((&*self.key).into()).decrypt(&XNonce::try_from(nonce).ok()?, Payload { msg: tag, aad: &aad }).ok()?;
        Some(())
    }

    // These are separate authorities. The first is a receipt for the
    // picker, the second binds the exact batch the person selected, and
    // only the original third format authorizes later refreshes.
    const PICKER: &str = "olo-otalk-password-picker-v1";
    const BATCH: &str = "olo-otalk-password-selection-v1";
    const FIELD: &str = "olo-otalk-vault-approval-v1";

    /// Only the native prompt can supply a choice. Every subsequent agent
    /// operation needs its own check, even after a successful Check.
    pub(crate) fn app_ssh_reply(&self, query: &app_ssh::Query, confirmed: Option<bool>, weak: impl FnOnce(String, String)) -> Response {
        use app_ssh::{Query, Reply, Ticket};
        use base64::engine::general_purpose::STANDARD;

        if self.is_shared() || self.unwritten() || !query.valid() {
            return Response::Declined;
        }
        let approved = |t: &Ticket| confirmed.is_none() && self.verify(ssh_context(&t.scope, t.connection, t.remember), &t.proof.0).is_some();
        match query {
            Query::Authorize { scope, connection } => {
                let Some(remember) = confirmed else { return Response::Declined };
                let Some(proof) = self.issue(ssh_context(scope, *connection, remember)) else { return Response::Declined };
                Response::AppSsh { reply: Reply::Granted { proof: Proof(proof), remember } }
            }
            Query::Check { ticket } if approved(ticket) => Response::AppSsh { reply: Reply::Valid },
            Query::Keys { ticket } if approved(ticket) => Response::SshKeys { keys: crate::agent::keys(&self.data) },
            Query::Sign { ticket, key, data, flags } if approved(ticket) => {
                let (Ok(key), Ok(data)) = (STANDARD.decode(key), STANDARD.decode(data)) else { return Response::Declined };
                let data = Zeroizing::new(data);
                let Ok(signed) = crate::agent::sign(&self.data, &key, &data, *flags) else {
                    return Response::Error { message: "Passwords could not sign the SSH request.".into() };
                };
                if let Some(algorithm) = signed.weak_algorithm {
                    weak(signed.title, algorithm);
                }
                Response::SshSignature { signature: STANDARD.encode(signed.signature) }
            }
            _ => Response::Declined,
        }
    }

    pub(crate) fn rex_reply(&self, query: &Query, confirmed: Option<bool>) -> Response {
        if self.is_shared() || self.unwritten() {
            return Response::Declined;
        }
        match self.rex_answer(query, confirmed) {
            Some(reply) => Response::Vault { reply },
            None => Response::Declined,
        }
    }

    fn rex_answer(&self, query: &Query, confirmed: Option<bool>) -> Option<Reply> {
        let mut fields = self.rex_choices()?;
        let mut receipt = None;
        let mut records = Vec::new();
        let mut removed = Vec::new();
        let mut total = 0;
        let mut take = |choice: Choice<'_>, approved| {
            total += choice.value.len();
            if total > MAX_TOTAL {
                return None;
            }
            records.push(Record { approved, name: choice.meta.name, value: choice.value.to_owned() });
            Some(())
        };
        match query {
            Query::Approved { owner, app, scope, receipt, selected } => {
                if self.verify((Self::PICKER, owner, app, scope), &receipt.0).is_none() {
                    return Some(Reply::Expired);
                }
                if selected.is_empty() || selected.len() > MAX_BATCH || selected.iter().any(|entry| fields.remove(&entry.id).is_none_or(|r| &r.meta != entry)) {
                    return None;
                }
                return Some(self.selections.issue(Proof(self.issue((Self::BATCH, owner, app, scope, selected))?)));
            }
            Query::List => {
                let mut names: Vec<_> = fields.into_values().map(|choice| choice.meta).collect();
                names.sort_by_cached_key(|c| (c.name.to_lowercase(), c.vault.to_lowercase(), c.username.to_lowercase()));
                return Some(Reply::Choices(names));
            }
            Query::Link { owner, app, selected, scope, proof } => {
                if !plain(owner) || !plain(app) || selected.is_empty() || selected.len() > MAX_BATCH {
                    return None;
                }
                match (proof, confirmed) {
                    (Some(proof), None) => {
                        self.verify((Self::BATCH, owner, app, scope.as_ref()?, selected), &proof.0)?;
                        self.selections.take(proof)?;
                    }
                    (None, Some(_)) => (),
                    _ => return None,
                }
                for selected in selected {
                    let choice = fields.remove(&selected.id)?;
                    if &choice.meta != selected {
                        return None;
                    }
                    let token = self.issue((Self::FIELD, owner, &selected.id))?;
                    take(choice, Approval { id: selected.id.clone(), token })?;
                }
                if confirmed == Some(true) {
                    receipt = Some(Proof(self.issue((Self::PICKER, owner, app, scope.as_ref()?))?));
                }
            }
            Query::Refresh { owner, approved } => {
                if !plain(owner) || approved.is_empty() || approved.len() > MAX_BATCH {
                    return None;
                }
                let mut seen = HashSet::new();
                for approval in approved {
                    self.verify((Self::FIELD, owner, &approval.id), &approval.token)?;
                    if !seen.insert(&approval.id) {
                        return None;
                    }
                    if let Some(choice) = fields.remove(&approval.id) {
                        take(choice, approval.clone())?;
                    } else {
                        removed.push(approval.id.clone());
                    }
                }
            }
        }
        Some(Reply::Entries { records, removed, receipt })
    }
}

fn public_username(item: &Item) -> &str {
    item.field("username").filter(|f| matches!(f.field_type, ItemFieldType::Text | ItemFieldType::Email) && f.section_id.is_none() && plain(&f.value)).map_or("", |f| f.value.as_str())
}
#[cfg(test)]
mod tests;

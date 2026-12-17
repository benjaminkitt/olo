//! The service keeps grants only for its lifetime. A new run of an agent
//! gets a different socket folder even if its handle and agent ID stay the same.

use super::*;
use crate::vault_wire::Reply;
use base64::engine::general_purpose::STANDARD;
use olo_armada_proto::release_manifest::{MAX_MANIFEST, ReleaseManifest, release_target};
use olo_armada_proto::{GrantedKey, ReleaseSigning, SigningGrant, SigningQuestion};

#[derive(Serialize, Deserialize)]
pub struct Confirmation {
    pub id: String,
    pub person: VaultAccess,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Run {
    pub agent_id: String,
    pub spawn: u64,
    pub socket_id: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Grant {
    pub target: SigningGrant,
    pub run: Run,
}

#[derive(Serialize, Deserialize)]
struct Permission {
    id: String,
    by: String,
    role: VaultReleaseRole,
    grant: Grant,
}

#[derive(Serialize, Deserialize)]
pub struct Signed {
    pub signature: String,
    pub digest: String,
    pub grant_id: String,
    pub granted_by: String,
    pub approved_by: Option<String>,
}

impl VaultStore {
    pub(super) fn reserved_role(db: &Connection, tree: &str, item: &str) -> Result<VaultReleaseRole, VaultError> {
        match Self::role(db, tree, item)?.as_deref() {
            Some("crx") => Ok(VaultReleaseRole::Crx),
            Some("ed25519") => Ok(VaultReleaseRole::Ed25519),
            Some("ml-dsa-87") => Ok(VaultReleaseRole::MlDsa87),
            _ => Err(VaultError::Invalid("Reserve this key for releases first.")),
        }
    }

    pub(super) fn forget_signer(db: &Connection, tree: &str, item: &str) -> Result<(), VaultError> {
        let pending: Option<String> = db.query_row("SELECT question FROM signing_grants WHERE tree = ?1 AND item = ?2", [tree, item], |r| r.get(0)).optional()?.flatten();
        if let Some(record) = pending {
            let q: SigningQuestion = serde_json::from_str(&record)?;
            audit(db, "signing_cancelled", tree, item, &q.id, "Vault service")?;
        }
        db.execute("DELETE FROM signing_grants WHERE tree = ?1 AND item = ?2", [tree, item])?;
        Ok(())
    }

    pub(crate) fn grant_signing(&self, tree: &str, only: Option<&str>, grant: Option<Grant>, access: &VaultAccess, at: i64) -> Result<Vec<GrantedKey>, VaultError> {
        if access.agent {
            return Err(VaultError::Invalid("Only a person can change signing permission."));
        }
        if let Some(grant) = &grant
            && !release_target(&grant.target.repo, &grant.target.tag)
        {
            return Err(VaultError::Invalid("Give a repository as OWNER/NAME and a release tag."));
        }
        let db = self.db.lock().unwrap();
        let tx = write_tx(&db)?;
        // Select once in the same transaction as the grants. A later share
        // or reservation must never inherit permission.
        let mut granted = Vec::new();
        let query = if grant.is_some() {
            "SELECT item FROM release_keys WHERE tree = ?1 AND (?2 IS NULL OR item = ?2) ORDER BY item"
        } else {
            "SELECT item FROM signing_grants WHERE tree = ?1 AND (?2 IS NULL OR item = ?2) ORDER BY item"
        };
        let items = tx.prepare(query)?.query_map(params![tree, only], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?;
        for item in items {
            let role = Self::reserved_role(&tx, tree, &item)?;
            let Some(grant) = &grant else {
                Self::forget_signer(&tx, tree, &item)?;
                audit(&tx, "signing_revoked", tree, &item, role.name(), &access.reported_actor)?;
                continue;
            };
            let summary = Self::summary(&tx, tree, &item)?;
            if summary.key_use != Some(VaultKeyUse::Signing(role)) {
                return Err(VaultError::Invalid("Check Key Use before granting permission."));
            }
            if !summary.share.allows(at) {
                if only.is_some() {
                    return Err(VaultError::Unshared);
                }
                continue;
            }
            let (_, fields) = self.fields(&tx, tree, &item)?;
            let public = crate::vault_release::open(&fields, role)?.spki()?;
            let permission = Permission { id: olo_armada_proto::new_id(), by: access.reported_actor.clone(), role, grant: grant.clone() };
            let record = serde_json::to_string(&permission)?;
            Self::forget_signer(&tx, tree, &item)?;
            tx.execute("INSERT INTO signing_grants (tree, item, grant_json) VALUES (?1, ?2, ?3)", [tree, &item, &record])?;
            audit(&tx, "signing_granted", tree, &item, &record, &access.reported_actor)?;
            granted.push(GrantedKey { item_id: item, role, fingerprint: fingerprint(public.as_ref()) });
        }
        if grant.is_some() && granted.is_empty() {
            return Err(VaultError::Invalid("No shared release key matched. Reserve a key and share it before granting permission."));
        }
        tx.commit()?;
        Ok(granted)
    }

    pub(crate) fn public_key(&self, tree: &str, item: &str, access: &VaultAccess) -> Result<(VaultReleaseRole, String, String), VaultError> {
        if access.agent {
            return Err(VaultError::Invalid("Only a person can export a release public key."));
        }
        let db = self.db.lock().unwrap();
        let role = Self::reserved_role(&db, tree, item)?;
        let (_, fields) = self.fields(&db, tree, item)?;
        let public = crate::vault_release::open(&fields, role)?.spki()?;
        Ok((role, fingerprint(public.as_ref()), STANDARD.encode(public.as_ref())))
    }

    fn permission(db: &Connection, tree: &str, item: &str, request: &ReleaseSigning, run: &Run, access: &VaultAccess, at: i64) -> Result<Permission, VaultError> {
        let denied = VaultError::Invalid("Ask a person to grant this run permission to sign this release with this key.");
        if !access.agent {
            return Err(denied);
        }
        Self::check_share(db, tree, item, access, at)?;
        let record: Option<String> = db.query_row("SELECT grant_json FROM signing_grants WHERE tree = ?1 AND item = ?2", [tree, item], |row| row.get(0)).optional()?;
        let Some(record) = record else { return Err(denied) };
        let permission: Permission = serde_json::from_str(&record)?;
        let target = &permission.grant.target;
        if permission.grant.run != *run
            || target.handle != access.reported_actor
            || target.repo != request.repo
            || target.tag != request.tag
            || permission.role != request.role
            || Self::reserved_role(db, tree, item)? != request.role
        {
            return Err(denied);
        }
        Ok(permission)
    }

    pub(crate) fn cancel_question(&self, tree: &str, item: &str, id: &str, actor: &str, denied: bool) -> Result<(), VaultError> {
        let db = self.db.lock().unwrap();
        let tx = write_tx(&db)?;
        if tx.execute("UPDATE signing_grants SET question = NULL WHERE tree = ?1 AND item = ?2 AND json_extract(question, '$.id') = ?3", [tree, item, id])? != 0 {
            audit(&tx, if denied { "signing_denied" } else { "signing_cancelled" }, tree, item, id, actor)?;
        }
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn sign_release(&self, key_id: (&str, &str), request: &ReleaseSigning, run: &Run, access: &VaultAccess, confirmation: Option<Confirmation>, at: i64) -> Result<Reply, VaultError> {
        let (tree, item) = key_id;
        let db = self.db.lock().unwrap();
        let permission = Self::permission(&db, tree, item, request, run, access, at)?;
        let (summary, fields) = self.fields(&db, tree, item)?;
        if summary.key_use != Some(VaultKeyUse::Signing(permission.role)) {
            return Err(VaultError::Invalid("This key is not enabled for signing."));
        }
        let key = crate::vault_release::open(&fields, permission.role)?;
        if fingerprint(key.spki()?.as_ref()) != request.fingerprint {
            return Err(VaultError::Invalid("The public key does not match the release pin."));
        }
        let Some(encoded) = &request.input else { return Ok(Reply::Ok) };
        let limit = if request.role == VaultReleaseRole::Crx { 32 } else { MAX_MANIFEST };
        if encoded.len() > limit.div_ceil(3) * 4 {
            return Err(VaultError::Invalid("The input exceeds the signing limit for this key."));
        }
        let input = STANDARD.decode(encoded).map_err(|_| VaultError::Invalid("The signing input is not valid base64."))?;
        let digest = if request.role == VaultReleaseRole::Crx {
            if input.len() != 32 {
                return Err(VaultError::Invalid("Give the 32 bytes of the CRX SHA-256 digest."));
            }
            input.iter().map(|b| format!("{b:02x}")).collect::<String>()
        } else {
            ReleaseManifest::parse(&input, &request.repo, &request.tag).ok_or(VaultError::Invalid("Expected an olo-release-v1 manifest for this repository and tag."))?;
            Sha256::digest(&input).iter().map(|b| format!("{b:02x}")).collect()
        };
        // Only a validated payload can raise a question. It lives on the
        // specific temporary grant, so replacing the grant also invalidates
        // the answer. Never keep the manifest in a question or in the audit.
        let mut record = serde_json::json!({
            "role": request.role, "grant": permission.id, "by": permission.by, "sha256": digest,
            "repo": request.repo, "tag": request.tag, "key": request.fingerprint, "run": run.agent_id, "spawn": run.spawn,
        });
        let tx = write_tx(&db)?;
        let mut approved_by = None;
        if summary.ask_before_signing.unwrap_or(true) {
            let existing: Option<String> = tx.query_row("SELECT question FROM signing_grants WHERE tree = ?1 AND item = ?2", [tree, item], |row| row.get(0))?;
            let pending: Option<SigningQuestion> = existing.as_deref().map(serde_json::from_str).transpose()?;
            if let Some(answer) = confirmation {
                let valid = pending.is_some_and(|q| q.id == answer.id && q.expires > at && q.digest == digest && q.fingerprint == request.fingerprint);
                if !valid || answer.person.agent {
                    return Err(VaultError::Invalid("This signature no longer has approval."));
                }
                tx.execute("UPDATE signing_grants SET question = NULL WHERE tree = ?1 AND item = ?2", [tree, item])?;
                record["question"] = answer.id.into();
                record["approved_by"] = answer.person.reported_actor.clone().into();
                audit(&tx, "signing_approved", tree, item, &record.to_string(), &answer.person.reported_actor)?;
                approved_by = Some(answer.person.reported_actor);
            } else {
                if let Some(old) = pending {
                    if old.expires > at {
                        return Err(VaultError::Invalid("A signature with this key is already waiting for a decision."));
                    }
                    audit(&tx, "signing_expired", tree, item, &old.id, "Vault service")?;
                }
                let deadline = at.saturating_add(90_000);
                let question = SigningQuestion {
                    requested_at: at,
                    id: olo_armada_proto::new_id(),
                    item_id: item.into(),
                    handle: access.reported_actor.clone(),
                    spawn: run.spawn,
                    role: request.role,
                    fingerprint: request.fingerprint.clone(),
                    repo: request.repo.clone(),
                    tag: request.tag.clone(),
                    digest,
                    expires: if let VaultShare::Until(end) = summary.share { end.min(deadline) } else { deadline },
                };
                record["question"] = question.id.clone().into();
                tx.execute("UPDATE signing_grants SET question = ?3 WHERE tree = ?1 AND item = ?2", [tree, item, &serde_json::to_string(&question)?])?;
                audit(&tx, "signing_requested", tree, item, &record.to_string(), &access.reported_actor)?;
                tx.commit()?;
                return Ok(Reply::Asked(question));
            }
        } else if confirmation.is_some() {
            return Err(VaultError::Invalid("Signing settings changed. Request a new signature."));
        }
        let signature = STANDARD.encode(key.sign(&input)?);
        audit(&tx, "release_signed", tree, item, &record.to_string(), &access.reported_actor)?;
        tx.commit()?;
        Ok(Reply::Signed(Signed { signature, digest, grant_id: permission.id, granted_by: permission.by, approved_by }))
    }
}

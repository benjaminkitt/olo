//! Key use and sharing are saved together. A signing import must never be
//! visible to an SSH client between adding the item and reserving it.
use super::*;

impl VaultStore {
    pub(super) fn initial_use(fields: &[VaultFieldPayload]) -> Option<VaultKeyUse> {
        let mut kind = None;
        for field in fields.iter().filter(|f| looks_like_private_key(&f.value)) {
            if private_key(&field.value).ok().as_ref().and_then(public_blob).is_some() {
                return Some(VaultKeyUse::Ssh);
            }
            kind = Some(VaultKeyUse::Inactive);
        }
        kind
    }

    /// Existing reservations take precedence over SSH compatibility. Only
    /// summaries change. Legacy move receipts still describe the source rows.
    pub(super) fn migrate_key_use(&self) -> Result<(), VaultError> {
        let db = self.db.lock().unwrap();
        let tx = write_tx(&db)?;
        if tx.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))? == 0 {
            let ids = tx.prepare("SELECT tree, id FROM items")?.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?.collect::<Result<Vec<_>, _>>()?;
            for (tree, id) in ids {
                let (mut item, fields) = match self.fields(&tx, &tree, &id) {
                    Ok(row) => row,
                    Err(VaultError::Crypto) => {
                        // Leave the sealed bytes and any SSH block intact. A
                        // damaged item cannot take the rest of the Vault offline.
                        let mut item = Self::summary(&tx, &tree, &id)?;
                        item.key_use = None;
                        item.ask_before_signing = None;
                        save_summary(&tx, &item)?;
                        audit(&tx, "key_use_unreadable", &tree, &id, "", "Vault service")?;
                        continue;
                    }
                    Err(error) => return Err(error),
                };
                if Self::role(&tx, &tree, &id)?.is_some() {
                    item.key_use = Some(VaultKeyUse::Signing(Self::reserved_role(&tx, &tree, &id)?));
                    item.ask_before_signing = Some(true);
                } else {
                    item.key_use = Self::initial_use(&fields);
                }
                if item.key_use.is_some() {
                    save_summary(&tx, &item)?;
                    audit(&tx, "key_use_migrated", &tree, &id, &serde_json::to_string(&item.key_use)?, "Vault service")?;
                }
            }
            tx.pragma_update(None, "user_version", 1)?;
        }
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn edit(&self, tree: &str, ids: &[String], options: &VaultOptions, access: &VaultAccess, at: i64) -> Result<(), VaultError> {
        if access.agent || ids.is_empty() || (ids.len() != 1 && (options.key_use.is_some() || options.tags.is_some())) {
            return Err(VaultError::Invalid("Only a person can change Key Use or tags, one item at a time."));
        }
        let db = self.db.lock().unwrap();
        let tx = write_tx(&db)?;
        for id in ids {
            let mut item = Self::summary(&tx, tree, id)?;
            self.configure(&tx, &mut item, options, &access.reported_actor, at)?;
        }
        tx.commit()?;
        Ok(())
    }

    pub(super) fn configure(&self, db: &Connection, item: &mut VaultItemSummary, options: &VaultOptions, actor: &str, at: i64) -> Result<(), VaultError> {
        let (tree, id) = (&item.tree_id, &item.item_id);
        if let Some(tags) = &options.tags {
            if tags.len() > 64 || tags.iter().any(|s| s.trim().is_empty() || s.len() > 128 || s.chars().any(char::is_control)) {
                return Err(VaultError::Invalid("Use up to 64 tags of at most 128 bytes each, without control characters."));
            }
            item.tags.clear();
            for tag in tags {
                let tag = tag.trim().to_owned();
                if !item.tags.contains(&tag) {
                    item.tags.push(tag);
                }
            }
            audit(db, "tags_changed", tree, id, "", actor)?;
        }
        let change_use = options.key_use.is_some() && options.key_use != item.key_use;
        if let Some(kind) = options.key_use.filter(|kind| change_use || *kind == VaultKeyUse::Ssh) {
            if change_use && item.share.allows(at) && options.sharing != Some(VaultSharing::Off) {
                return Err(VaultError::Invalid("Stop sharing the item before changing Key Use."));
            }
            let (_, fields) = self.fields(db, tree, id)?;
            if item.key_use.is_none() {
                return Err(VaultError::Invalid("Choose a Vault item with a private key."));
            }
            if let Some(previous) = Self::role(db, tree, id)? {
                // Keep release_ssh even after removing the reservation. Only
                // allow-ssh may lift that block, after checking every project.
                db.execute("DELETE FROM release_keys WHERE tree = ?1 AND item = ?2", [tree, id])?;
                audit(db, "release_unreserved", tree, id, &previous, actor)?;
            }
            match kind {
                VaultKeyUse::Signing(role) => {
                    Self::reserve_key(db, tree, id, &fields, role, actor)?;
                }
                VaultKeyUse::Ssh => {
                    if Self::initial_use(&fields) != Some(VaultKeyUse::Ssh) {
                        return Err(VaultError::Invalid("This key cannot be used for SSH."));
                    }
                    for field in fields.iter().filter(|f| looks_like_private_key(&f.value)) {
                        if let Some(blob) = private_key(&field.value).ok().as_ref().and_then(public_blob)
                            && Self::reserved_identity(db, &blob)?
                        {
                            return Err(VaultError::Invalid("This fingerprint is blocked for SSH. Stop using it for signing before allowing SSH."));
                        }
                    }
                }
                VaultKeyUse::Inactive => {}
            }
            item.key_use = Some(kind);
            audit(db, "key_use_changed", tree, id, &serde_json::to_string(&kind)?, actor)?;
        }
        if let Some(term) = options.sharing {
            item.share = match term {
                VaultSharing::On => VaultShare::On,
                VaultSharing::Hour => VaultShare::Until(at.checked_add(3_600_000).ok_or(VaultError::Invalid("Invalid sharing deadline."))?),
                VaultSharing::Off => VaultShare::Off,
                VaultSharing::Until(end) if end > at => VaultShare::Until(end),
                VaultSharing::Until(_) => return Err(VaultError::Invalid("Choose a time in the future.")),
            };
            audit(db, "share_changed", tree, id, &serde_json::to_string(&item.share)?, actor)?;
        }
        if matches!(item.key_use, Some(VaultKeyUse::Signing(_))) {
            let default = match options.sharing {
                Some(VaultSharing::Hour) => false,
                Some(_) => true,
                None if change_use => true,
                None => item.ask_before_signing.unwrap_or(true),
            };
            item.ask_before_signing = Some(options.ask_before_signing.unwrap_or(default));
        } else if options.ask_before_signing.is_some() && options.sharing.is_none() {
            return Err(VaultError::Invalid("Ask Before Signing needs a signing key."));
        } else {
            item.ask_before_signing = None;
        }
        if change_use || options.sharing.is_some() || options.ask_before_signing.is_some() {
            Self::forget_signer(db, tree, id)?;
            if let Some(ask) = item.ask_before_signing {
                audit(db, "ask_before_signing", tree, id, if ask { "on" } else { "off" }, actor)?;
            }
        }
        save_summary(db, item)
    }
}

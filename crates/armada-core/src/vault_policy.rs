//! Key use and sharing are saved together. A signing import must never be
//! visible to an SSH client between adding the item and reserving it.
use super::*;

/// What an item's `release_keys` row says of it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Reserved {
    Nothing,
    Release(VaultReleaseRole),
    /// The Inactive marker ([`INACTIVE`]). A role no release names counts as it: it
    /// refuses SSH and signs nothing.
    Inactive,
}

impl Reserved {
    /// What a row whose role is `role` says (None: no row).
    fn named(role: Option<&str>) -> Self {
        role.map_or(Reserved::Nothing, |name| release_role_named(name).map_or(Reserved::Inactive, Reserved::Release))
    }

    /// Whether `key_use` is what this row stands for: a release role for signing with
    /// it, the marker for Inactive, and no row for the rest.
    fn holds(self, key_use: Option<VaultKeyUse>) -> bool {
        match self {
            Reserved::Release(role) => key_use == Some(VaultKeyUse::Signing(role)),
            Reserved::Inactive => key_use == Some(VaultKeyUse::Inactive),
            Reserved::Nothing => !matches!(key_use, Some(VaultKeyUse::Signing(_) | VaultKeyUse::Inactive)),
        }
    }
}

/// Key Use, tags, Ask and the sharing term as `item_policy` keeps them for an item.
#[derive(Debug, PartialEq)]
struct Kept {
    key_use: Option<VaultKeyUse>,
    tags: Vec<String>,
    ask: Option<bool>,
    share: VaultShare,
}

impl Kept {
    fn of(item: &VaultItemSummary) -> Self {
        Kept { key_use: item.key_use, tags: item.tags.clone(), ask: item.ask_before_signing, share: item.share }
    }
}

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
                if let Reserved::Release(role) = Self::reserved(&tx, &tree, &id)? {
                    item.key_use = Some(VaultKeyUse::Signing(role));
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

    /// A username that is one of its item's secrets taken out of the item's summary, which
    /// is kept unsealed and listed: an import by an earlier release put it there. Each item
    /// is looked at once as it is, and `username_checked` keeps what was looked at
    /// ([`username_stamp`]). The insert of this release sets it. An earlier release's service
    /// knows nothing of it: an item it adds has none, and one it writes again no longer fits
    /// what is kept. So what that service wrote, put back for a while, is looked at when this
    /// one opens the store again. An item that can't be opened to see loses its username too.
    /// Only the summary is written here: what the older service left out of it is
    /// `keep_policy`'s to put back.
    pub(super) fn withhold_usernames(&self) -> Result<(), VaultError> {
        let db = self.db.lock().unwrap();
        let tx = write_tx(&db)?;
        if !tx.query_row("SELECT EXISTS (SELECT 1 FROM pragma_table_info('items') WHERE name = 'username_checked')", [], |row| row.get::<_, bool>(0))? {
            tx.execute_batch("ALTER TABLE items ADD COLUMN username_checked BLOB")?;
        }
        let listed = tx
            .prepare("SELECT tree, id, json_extract(summary, '$.username') AS username, sealed, username_checked FROM items WHERE username IS NOT NULL")?
            .query_map([], |row| {
                let stamp = username_stamp(&row.get::<_, String>(2)?, &row.get::<_, Vec<u8>>(3)?);
                let looked_at = matches!(row.get_ref(4)?, rusqlite::types::ValueRef::Blob(kept) if kept == stamp);
                Ok((!looked_at).then_some((row.get::<_, String>(0)?, row.get::<_, String>(1)?, stamp)))
            })?
            .filter_map(Result::transpose)
            .collect::<Result<Vec<_>, _>>()?;
        let mut withheld = false;
        for (tree, id, stamp) in listed {
            let mut item = Self::summary(&tx, &tree, &id)?;
            let username = match self.fields(&tx, &tree, &id) {
                Ok((_, fields)) => olo_armada_proto::vault_listed_username(item.username.clone(), &fields),
                Err(VaultError::Crypto) => None,
                Err(error) => return Err(error),
            };
            if username == item.username {
                tx.execute("UPDATE items SET username_checked = ?1 WHERE tree = ?2 AND id = ?3", params![stamp, tree, id])?;
                continue;
            }
            item.username = username;
            tx.execute("UPDATE items SET summary = ?1 WHERE tree = ?2 AND id = ?3", params![serde_json::to_string(&item)?, tree, id])?;
            audit(&tx, "username_withheld", &tree, &id, "", "Vault service")?;
            withheld = true;
        }
        tx.commit()?;
        if withheld {
            // (Out of the database file now, where it is overwritten, not at some later
            // checkpoint. One that can't be made now is made when the store closes.)
            let _ = db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
        }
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
                // (An inactive key's marker goes too, and save_summary puts it
                // back if Inactive is chosen again.)
                db.execute("DELETE FROM release_keys WHERE tree = ?1 AND item = ?2", [tree, id])?;
                if previous != INACTIVE {
                    audit(db, "release_unreserved", tree, id, &previous, actor)?;
                }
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

    pub(super) fn reserved(db: &Connection, tree: &str, item: &str) -> Result<Reserved, VaultError> {
        Ok(Reserved::named(Self::role(db, tree, item)?.as_deref()))
    }

    /// Key Use, tags and Ask made whole when the store opens, for a store a v2026.12.17
    /// service has had meanwhile. That service rewrites a summary without them when its
    /// sharing changes or ends, adds items without them, can reserve a key or remove an
    /// item, and never touches `item_policy`. An item whose summary, policy row and
    /// `release_keys` row agree is left as it is, unread: on an open after no such service,
    /// that is every item. The first open after this table came (`user_version` 2) reads
    /// every item once.
    pub(super) fn keep_policy(&self) -> Result<(), VaultError> {
        let db = self.db.lock().unwrap();
        let tx = write_tx(&db)?;
        let first = tx.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))? < 2;
        tx.execute("DELETE FROM item_policy WHERE NOT EXISTS (SELECT 1 FROM items WHERE items.tree = item_policy.tree AND items.id = item_policy.id)", [])?;
        let rows = tx
            .prepare(
                "SELECT items.summary, item_policy.key_use, item_policy.tags, item_policy.ask, item_policy.share, item_policy.share_seen,
                 release_keys.role FROM items
                 LEFT JOIN item_policy ON item_policy.tree = items.tree AND item_policy.id = items.id
                 LEFT JOIN release_keys ON release_keys.tree = items.tree AND release_keys.item = items.id",
            )?
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<bool>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<i64>>(5)?,
                    row.get::<_, Option<String>>(6)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        for (summary, key_use, tags, ask, share, share_seen, role) in rows {
            let item: VaultItemSummary = serde_json::from_str(&summary)?;
            let kept = match (key_use, tags, share) {
                (Some(key_use), Some(tags), Some(share)) => Some(Kept { key_use: serde_json::from_str(&key_use)?, tags: serde_json::from_str(&tags)?, ask, share: serde_json::from_str(&share)? }),
                _ => None,
            };
            let reserved = Reserved::named(role.as_deref());
            if !first && kept.as_ref().is_some_and(|kept| *kept == Kept::of(&item) && reserved.holds(kept.key_use)) {
                continue;
            }
            // (A sharing term that service set: a share other than the one kept, or one it
            // changed since, which it audits, even back to the same share.)
            let new_term = match (&kept, share_seen) {
                (Some(kept), Some(seen)) => {
                    kept.share != item.share
                        || tx.query_row(
                            "SELECT EXISTS (SELECT 1 FROM audit WHERE seq > ?1 AND tree = ?2 AND item = ?3 AND operation = 'share_changed')",
                            params![seen, item.tree_id, item.item_id],
                            |r| r.get::<_, bool>(0),
                        )?
                }
                _ => false,
            };
            // (As kept beside the summary; else, for an item that service added or a store
            // from before the table, as its summary has it.)
            let recorded = kept.unwrap_or_else(|| Kept::of(&item));
            let (was, asked) = (recorded.key_use, recorded.ask);
            let repaired = self.repaired(&tx, &item, recorded, reserved, new_term)?;
            // (A summary given back what that service left out of it is no change of Key Use.)
            if repaired.key_use != was {
                audit(&tx, "key_use_repaired", &item.tree_id, &item.item_id, &serde_json::to_string(&repaired.key_use)?, "Vault service")?;
            }
            if let Some(ask) = repaired.ask_before_signing
                && Some(ask) != asked
            {
                audit(&tx, "ask_before_signing", &item.tree_id, &item.item_id, if ask { "on" } else { "off" }, "Vault service")?;
            }
            save_summary(&tx, &repaired)?;
        }
        if first {
            tx.pragma_update(None, "user_version", 2)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// `item` with the Key Use, tags and Ask it is to have, from what was `recorded` for
    /// it, its `release_keys` row and its fields. A reservation comes first, as when Key Use
    /// began. Signing or Inactive with no row behind it fails closed to Inactive: a key a
    /// person kept out of SSH never comes back to SSH by itself. Ssh holds only while its
    /// key is still one SSH can use. An item with no private key has no Key Use. Ask is
    /// kept only for the same signing role in the same sharing term; a `new_term` has Ask
    /// on, since a new term gives up the last one's Ask, and a share that ends at a time
    /// can't say whether it was For 1 Hour, whose default is off.
    fn repaired(&self, db: &Connection, item: &VaultItemSummary, recorded: Kept, reserved: Reserved, new_term: bool) -> Result<VaultItemSummary, VaultError> {
        // (What its fields allow, where they can be read: an item that can't be is decided
        // by its row alone, as migrate_key_use leaves it.)
        let allows = match self.fields(db, &item.tree_id, &item.item_id) {
            Ok((_, fields)) => Some(Self::initial_use(&fields)),
            Err(VaultError::Crypto) => None,
            Err(error) => return Err(error),
        };
        let holds_a_key = allows != Some(None);
        let key_use = match (reserved, recorded.key_use) {
            (Reserved::Release(role), _) => Some(VaultKeyUse::Signing(role)),
            (Reserved::Inactive, _) | (Reserved::Nothing, Some(VaultKeyUse::Inactive | VaultKeyUse::Signing(_))) => holds_a_key.then_some(VaultKeyUse::Inactive),
            (Reserved::Nothing, Some(VaultKeyUse::Ssh) | None) => allows.flatten(),
        };
        let ask = match key_use {
            Some(VaultKeyUse::Signing(role)) if !new_term && recorded.key_use == Some(VaultKeyUse::Signing(role)) => Some(recorded.ask.unwrap_or(true)),
            Some(VaultKeyUse::Signing(_)) => Some(true),
            _ => None,
        };
        Ok(VaultItemSummary { key_use, ask_before_signing: ask, tags: recorded.tags, ..item.clone() })
    }
}

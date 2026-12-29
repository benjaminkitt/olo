use super::*;
use crate::vault_backend::{Backend, Refusal, unavailable};
use crate::vault_store::signing::{Grant, Run};
use crate::vault_store::{FieldUse, VaultAccess};
use crate::vault_wire::{Call, Reply};
use olo_armada_proto::{VaultItemSummary, VaultShare, VaultStorage};

impl ArmadaEngine {
    pub(super) fn vault_request(&self, caller: &CallerContext, req: Request) -> Result<ResponseData, Refusal> {
        // (The attachments sent for an import go with it: whatever refuses it, none is kept.)
        let uploads: Vec<String> = if let Request::VaultImportWhole { files, .. } = &req { files.iter().map(|f| f.upload.clone()).collect() } else { Vec::new() };
        let answer = self.vault_answer(caller, req);
        if answer.is_err() && !uploads.is_empty() {
            self.vault.uploads.lock().unwrap().drop_all(&uploader(caller), &uploads);
        }
        answer
    }

    fn vault_answer(&self, caller: &CallerContext, req: Request) -> Result<ResponseData, Refusal> {
        let agent = self.resolve_caller_agent(caller)?;
        let access = VaultAccess {
            reported_actor: agent.as_ref().map(|a| a.manifest.handle.as_str()).or_else(|| caller.user.as_ref().map(|u| u.handle.as_str())).filter(|name| !name.trim().is_empty())
                .unwrap_or("a person").to_owned(),
            agent: agent.is_some(),
        };
        let updating = self.vault.service_update.load(std::sync::atomic::Ordering::Acquire);
        let req = match req {
            // A service from the previous build can still set a deadline.
            // It cannot accept a signature request or an explicit Ask policy.
            Request::VaultEdit { tree_id, item_ids, options }
                if updating
                    && options == (olo_armada_proto::VaultOptions { sharing: Some(olo_armada_proto::VaultSharing::Hour), ..Default::default() }) =>
            {
                Request::VaultShare { tree_id, item_ids, share: VaultShare::Until(now_ms() + 3_600_000) }
            }
            Request::VaultPut { .. } | Request::VaultEdit { .. } | Request::VaultSign { .. } | Request::VaultAnswer { .. }
            | Request::VaultImportWhole { options: Some(_), .. }
                if updating =>
            {
                return Err(("vault_update_required".into(), "Update the Vault service to use Key Use and signing requests.".into()));
            }
            // (A service from the previous build would drop sections and attachments.)
            Request::VaultImportWhole { ref item, ref files, .. } if updating && (!files.is_empty() || item.fields.iter().any(|f| f.section.is_some())) => {
                return Err(("vault_update_required".into(), "Update the Vault service to import sections and attachments.".into()));
            }
            // (Refused at its first part, before the rest is sent and held.)
            Request::VaultFilePart { .. } if updating => return Err(("vault_update_required".into(), "Update the Vault service to import sections and attachments.".into())),
            Request::VaultFilePart { .. } if matches!(*self.vault.backend.read().unwrap(), Backend::Legacy(_)) => {
                return Err(("vault_setup_required".into(), "Set up the Vault service to import attachments.".into()));
            }
            Request::VaultOutline { .. } | Request::VaultReadFile { .. } if updating => {
                return Err(("vault_update_required".into(), "Update the Vault service to see an item’s fields and attachments.".into()));
            }
            other => other,
        };
        let (req, options, files) = match req {
            Request::VaultPut { item, options } => (item.with_share(VaultShare::Off), Some(options), Vec::new()),
            Request::VaultImportWhole { item, shared, options, files } => {
                // (Each attachment's content, whole, from its parts; none kept once this ends.)
                if !files.is_empty() && access.agent {
                    return Err(("vault_forbidden".into(), "Only people can import from a password store or choose how an item is shared.".into()));
                }
                if !files.is_empty() && matches!(*self.vault.backend.read().unwrap(), Backend::Legacy(_)) {
                    return Err(("vault_setup_required".into(), "Set up the Vault service to import attachments.".into()));
                }
                let who = uploader(caller);
                let files = {
                    let mut uploads = self.vault.uploads.lock().unwrap();
                    files
                        .into_iter()
                        .map(|file| {
                            let content = uploads.take(&who, &file.upload)?;
                            Ok((crate::vault_store::NewFile { name: file.name, section: file.section, size: content.len() as u64 }, content))
                        })
                        .collect::<Result<Vec<_>, Refusal>>()?
                };
                let headers: Vec<_> = files.iter().map(|(file, _)| file.clone()).collect();
                if let Some(why) = crate::vault_store::NewFile::refusal(&headers) {
                    return Err(("invalid_request".into(), why.into()));
                }
                let share = if options.is_some() || !shared { VaultShare::Off } else { VaultShare::On };
                (item.with_share(share), options, files)
            }
            other => (other, None, Vec::new()),
        };
        match req {
            Request::VaultFilePart { upload, index, last, data } => {
                if access.agent {
                    return Err(("vault_forbidden".into(), "Only people can import from a password store.".into()));
                }
                let data = data.decode().ok_or_else(|| ("invalid_request".into(), "A part of an attachment could not be read.".to_owned()))?;
                if self.vault.uploads.lock().unwrap().part(&uploader(caller), &upload, index, last, data, now_ms())? {
                    // (The Vault's worker lets go of it at its time if nobody finishes it.)
                    self.vault.wake();
                }
                Ok(ResponseData::Ok)
            }
            Request::VaultUploadsDrop { uploads } => {
                self.vault.uploads.lock().unwrap().drop_all(&uploader(caller), &uploads);
                Ok(ResponseData::Ok)
            }
            Request::VaultOutline { tree_id, item_id } => {
                let backend = self.vault.backend.read().unwrap();
                if let Backend::Legacy(crypto) = &*backend {
                    let (item, fields) = self.legacy_item(crypto, &tree_id, &item_id)?;
                    let fields = crate::vault::outlined(fields);
                    return Ok(ResponseData::VaultOutline(olo_armada_proto::VaultItemOutline { item, fields, files: Vec::new() }));
                }
                let reply = backend.call(Call::Outline { tree: tree_id.clone(), item: item_id.clone(), access: access.clone() });
                drop(backend);
                match reply {
                    Ok(Reply::Outline(outline)) => Ok(ResponseData::VaultOutline(outline)),
                    Ok(_) => Err(unavailable()),
                    Err(why) => {
                        if why.0 == "vault_unshared" {
                            self.vault_share_refused(&tree_id, &access.reported_actor, &item_id);
                        }
                        Err(why)
                    }
                }
            }
            Request::VaultReadFile { tree_id, item_id, file, offset } => {
                let backend = self.vault.backend.read().unwrap();
                if matches!(*backend, Backend::Legacy(_)) {
                    return Err(("vault_file_missing".into(), "The Vault item has no attachment with that name.".into()));
                }
                let reply = backend.call(Call::ReadFile { tree: tree_id.clone(), item: item_id.clone(), file, offset, access: access.clone() });
                drop(backend);
                match reply {
                    Ok(Reply::File(content)) => Ok(ResponseData::VaultFile(content)),
                    Ok(_) => Err(unavailable()),
                    Err(why) => {
                        if why.0 == "vault_unshared" {
                            self.vault_share_refused(&tree_id, &access.reported_actor, &item_id);
                        }
                        Err(why)
                    }
                }
            }
            Request::VaultPending => {
                let who = self.who(caller)?;
                let pending = self.vault.questions.visible(|tree| {
                    let mut list = Request::VaultList { tree_id: tree.to_owned(), agent_handle: None, from_shell: false };
                    !access.agent && !updating && self.authorize(&who, &mut list).is_ok() && self.db.has_tree(tree).unwrap_or(false)
                });
                Ok(ResponseData::VaultPending { now_ms: now_ms(), questions: pending })
            }
            Request::VaultActivate => {
                self.vault.activate(&self.state_dir)?;
                Ok(ResponseData::Ok)
            }
            Request::VaultList { tree_id, from_shell, .. } => {
                let mut snap = self.build_vault_snapshot(&tree_id, access.agent)?;
                if from_shell && snap.storage == VaultStorage::Legacy {
                    if access.agent {
                        if let Some(became) = snap.became_shared.as_mut() {
                            became.shell_told = true;
                        }
                    } else {
                        snap.became_shared = self.db.vault_became_shared_for_shell(&tree_id).map_err(|e| e.refusal())?;
                    }
                }
                Ok(ResponseData::VaultSnapshot(snap))
            }
            Request::VaultImport { tree_id, title, category, url, username, source_op_ref, fields, share } => {
                if caller.wire.is_some_and(|wire| wire < olo_armada_proto::VAULT_SHARED_WIRE) {
                    let words = if matches!(*self.vault.backend.read().unwrap(), Backend::Legacy(_)) {
                        "This host’s Vault is now shared with every agent of a project. Update Olo Agent Armada on this computer to add to it."
                    } else {
                        "Update Olo Agent Armada on this computer to add to the Vault."
                    };
                    return Err(("vault_client_too_old".into(), words.into()));
                }
                if access.agent && (source_op_ref.as_deref().is_some_and(|s| !s.trim().is_empty()) || share != VaultShare::On) {
                    return Err(("vault_forbidden".into(), "Only people can import from a password store or choose how an item is shared.".into()));
                }
                if title.trim().is_empty() {
                    return Err(("invalid_request".into(), "An item in the Vault needs a title.".into()));
                }
                if matches!(share, VaultShare::Until(_)) {
                    return Err(("invalid_request".into(), "Set a share duration after adding the item.".into()));
                }
                let at = now_ms();
                let creator = agent.as_ref().map(|a| a.agent_id.as_str());
                let summary = VaultItemSummary {
                    item_id: olo_armada_proto::short_id("vi"),
                    tree_id: tree_id.clone(),
                    title: title.trim().to_owned(),
                    category: if category.trim().is_empty() { "LOGIN".into() } else { category.trim().to_owned() },
                    url: url.filter(|s| !s.trim().is_empty()),
                    username: olo_armada_proto::vault_listed_username(username, &fields),
                    source_op_ref: source_op_ref.filter(|s| !s.trim().is_empty()),
                    field_keys: fields.iter().map(|f| f.key.clone()).collect(),
                    tags: Vec::new(), key_use: None, ask_before_signing: None,
                    created_by: access.reported_actor.clone(),
                    created_at: at,
                    updated_at: at,
                    added_by_agent: access.agent,
                    share,
                };
                let summary = {
                    let backend = self.vault.backend.read().unwrap();
                    if !self.db.has_tree(&tree_id).map_err(|e| e.refusal())? {
                        return Err(("not_found".into(), format!("This host has no project `{tree_id}`.")));
                    }
                    if let Backend::Legacy(crypto) = &*backend {
                        if options.is_some() {
                            return Err(("vault_setup_required".into(), "Set up the Vault service to save tags or choose Key Use.".into()));
                        }
                        if share != VaultShare::On {
                            return Err(("vault_setup_required".into(), "Set up the Vault service before adding an unshared item.".into()));
                        }
                        let sealed = crypto.seal_fields(&tree_id, &summary.item_id, &fields).map_err(|e| ("vault_crypto".into(), e))?;
                        self.db.upsert_vault_item(
                            &summary.item_id, &tree_id, &summary.title, &summary.category, summary.url.as_deref(), summary.username.as_deref(),
                            summary.source_op_ref.as_deref(), &summary.field_keys, &sealed, (&summary.created_by, creator),
                        ).map_err(|e| e.refusal())?
                    } else {
                        let (headers, contents): (Vec<_>, Vec<_>) = files.into_iter().unzip();
                        let reply = if updating {
                            // (A service from the previous build knows no `PutWhole`. What it
                            // would drop was refused above, but for a field's kind.)
                            backend.call(Call::Add { item: summary, creator: creator.map(str::to_owned), fields })?
                        } else {
                            let call = Call::PutWhole { item: summary, creator: creator.map(str::to_owned), fields, files: headers, options, access };
                            backend.call_with_files(call, &contents)?
                        };
                        let Reply::Added(item) = reply else { return Err(unavailable()) };
                        item
                    }
                };
                let _ = self.db.record_audit(
                    caller.user.as_ref(), if summary.source_op_ref.is_some() { "vault_import" } else { "vault_add" },
                    &format!("{}/{}", summary.tree_id, summary.item_id),
                    serde_json::json!({ "by": summary.created_by }),
                );
                if matches!(summary.share, VaultShare::Until(_)) {
                    self.vault.wake();
                }
                self.broadcast_vault(&tree_id);
                Ok(ResponseData::VaultItem(summary))
            }
            Request::VaultRemove { tree_id, item_id } => self.remove_vault_items(caller, agent.as_ref(), &tree_id, vec![item_id]),
            Request::VaultRemoveMany { tree_id, item_ids } => self.remove_vault_items(caller, agent.as_ref(), &tree_id, item_ids),
            Request::VaultEdit { tree_id, item_ids, options } => {
                let policy = options.key_use.is_some() || options.sharing.is_some() || options.ask_before_signing.is_some();
                let request = Call::Edit { tree: tree_id.clone(), items: item_ids.clone(), options, access };
                if !matches!(self.vault.backend.read().unwrap().call(request)?, Reply::Ok) {
                    return Err(unavailable());
                }
                if policy {
                    self.vault.questions.cancel(Some(&tree_id), Some(&item_ids));
                }
                self.vault.wake();
                self.broadcast_vault(&tree_id);
                Ok(ResponseData::Ok)
            }
            Request::VaultAnswer { tree_id, question_id, allow } => {
                self.vault.questions.answer(&tree_id, &question_id, allow, access)?;
                Ok(ResponseData::Ok)
            }
            Request::VaultSigningGrant { tree_id, item_id, grant } => {
                let grant = match grant {
                    Some(target) => Some(Grant { run: self.signing_run(&tree_id, &target.handle, None)?, target }),
                    None => None,
                };
                let request = Call::SigningGrant { tree: tree_id.clone(), item: item_id.clone(), grant, access };
                let Reply::Granted(keys) = self.vault.backend.read().unwrap().call(request)? else { return Err(unavailable()) };
                self.vault.questions.cancel(Some(&tree_id), item_id.as_ref().map(std::slice::from_ref));
                Ok(if keys.is_empty() { ResponseData::Ok } else { ResponseData::VaultSigningGrants(keys) })
            }
            Request::VaultPublicKey { tree_id, item_id } => {
                let request = Call::PublicKey { tree: tree_id, item: item_id, access };
                let Reply::PublicKey(role, fingerprint, spki) = self.vault.backend.read().unwrap().call(request)? else { return Err(unavailable()) };
                Ok(ResponseData::VaultPublicKey { role, fingerprint, spki })
            }
            Request::VaultSign { tree_id, item_id, signing } => {
                let actor = access.reported_actor.clone();
                let run = self.signing_run(&tree_id, &actor, Some(&caller.principal))?;
                let check = signing.input.is_none();
                let role = signing.role.name();
                let tag = signing.tag.clone();
                let repo = signing.repo.clone();
                let validation = self.vault.questions.validating(&tree_id, &item_id);
                let sign = |confirmation| {
                    let call = Call::RequestSignature {
                        tree: tree_id.clone(), item: item_id.clone(), request: signing.clone(), run: run.clone(), access: access.clone(), confirmation,
                    };
                    self.vault.backend.read().unwrap().call(call)
                };
                let mut reply = sign(None)?;
                if let Reply::Asked(q) = reply {
                    let mut denied_by = None;
                    let result = (|| {
                        let (allow, person) = self.vault.questions.wait(&tree_id, &q, validation, caller, || self.broadcast_vault(&tree_id))?;
                        if !allow {
                            denied_by = Some(person.reported_actor);
                            return Err(("vault_signing_denied".into(), "Signing was declined.".into()));
                        }
                        self.resolve_caller_agent(caller)?;
                        if self.signing_run(&tree_id, &actor, Some(&caller.principal))? != run {
                            return Err(crate::vault_backend::questions::stale());
                        }
                        let mut request = Request::VaultSign { tree_id: tree_id.clone(), item_id: item_id.clone(), signing: signing.clone() };
                        self.check_fork_write_guard(caller, &request)?;
                        self.authorize(&self.who(caller)?, &mut request)?;
                        sign(Some(crate::vault_store::signing::Confirmation { id: q.id.clone(), person }))
                    })();
                    if result.is_err() {
                        let _ = self.vault.backend.read().unwrap().call(Call::CancelQuestion {
                            tree: tree_id.clone(), item: item_id.clone(), id: q.id, denied: denied_by.is_some(), actor: denied_by.unwrap_or_else(|| actor.clone()),
                        });
                    }
                    self.broadcast_vault(&tree_id);
                    reply = result?;
                }
                if check && matches!(reply, Reply::Ok) {
                    return Ok(ResponseData::Ok);
                }
                let Reply::Signed(signed) = reply else { return Err(unavailable()) };
                let detail = serde_json::json!({
                    "vault_signature": new_id(), "approved_by": signed.approved_by, "actor": actor, "repo": repo, "tag": tag,
                    "item_id": item_id, "role": role, "grant": signed.grant_id, "granted_by": signed.granted_by, "sha256": signed.digest,
                });
                self.db.record_audit(None, "release_signed", &format!("{tree_id}/{item_id}"), detail.clone()).map_err(|e| e.refusal())?;
                let words = format!("{actor} signed {repo} {tag} with the {role} key ({item_id}).");
                self.emit(&tree_id, None, Some(&actor), EventKind::DaemonNotice, words, detail, None).map_err(|e| e.refusal())?;
                self.resolve_caller_agent(caller)?;
                Ok(ResponseData::VaultSignature { signature: signed.signature, digest: signed.digest })
            }
            Request::VaultReserve { tree_id, item_id, role } => {
                let request = Call::Reserve { tree: tree_id.clone(), item: item_id, role, access };
                let Reply::Reserved(ssh_fingerprint) = self.vault.backend.read().unwrap().call(request)? else { return Err(unavailable()) };
                self.broadcast_vault(&tree_id);
                Ok(ResponseData::VaultReserved { ssh_fingerprint })
            }
            Request::VaultAllowSsh { fingerprint } => {
                let request = Call::AllowSsh { fingerprint, access };
                if !matches!(self.vault.backend.read().unwrap().call(request)?, Reply::Ok) {
                    return Err(unavailable());
                }
                Ok(ResponseData::Ok)
            }
            Request::VaultShare { tree_id, item_ids, share } => {
                let request = Call::ShareMany { tree: tree_id.clone(), items: item_ids.clone(), share, reported_actor: access.reported_actor };
                if !matches!(self.vault.backend.read().unwrap().call(request)?, Reply::Ok) {
                    return Err(unavailable());
                }
                self.vault.questions.cancel(Some(&tree_id), Some(&item_ids));
                self.vault.wake();
                self.broadcast_vault(&tree_id);
                Ok(ResponseData::Ok)
            }
            Request::VaultGrant { .. } | Request::VaultRevoke { .. } => Err((
                "vault_shares_gone".into(), "Update Olo Agent Armada on this computer to manage project shares.".into(),
            )),
            Request::VaultRead { tree_id, item_id, field, .. } => {
                let mut detail = self.read_vault(&tree_id, &item_id, field.as_deref(), &access, FieldUse::Read)?;
                if field.is_none() {
                    return Ok(ResponseData::VaultItemDetail(detail));
                }
                let mut found = detail.fields.pop().ok_or_else(field_missing)?;
                Ok(ResponseData::VaultSecret(VaultSecretValue {
                    item_id: detail.item.item_id, title: detail.item.title, field: std::mem::take(&mut found.key), value: std::mem::take(&mut found.value),
                }))
            }
            _ => Err(("invalid_request".into(), "Unknown Vault request.".into())),
        }
    }

    fn signing_run(&self, tree: &str, handle: &str, caller: Option<&olo_armada_proto::Principal>) -> Result<Run, Refusal> {
        let Some(ep) = self.endpoints.get(tree, handle).filter(|ep| !ep.is_closed() && caller.is_none_or(|c| *c == ep.principal())) else {
            return Err(("forbidden".into(), "Choose an agent running in this project.".into()));
        };
        let Some(socket_id) = ep.run.file_name().and_then(|name| name.to_str()) else { return Err(unavailable()) };
        // A fresh daemon can reuse a spawn number. Refuse the all-zero
        // folder name left by run_name if it could not get random bytes.
        if socket_id.bytes().all(|b| b == b'0') {
            return Err(unavailable());
        }
        Ok(Run { agent_id: ep.agent_id.clone(), spawn: ep.spawn, socket_id: socket_id.to_owned() })
    }

    fn remove_vault_items(&self, caller: &CallerContext, agent: Option<&StoredAgent>, tree: &str, mut ids: Vec<String>) -> Result<ResponseData, Refusal> {
        ids.sort_unstable();
        ids.dedup();
        {
            let backend = self.vault.backend.read().unwrap();
            if matches!(*backend, Backend::Legacy(_)) {
                let creator = agent.map(|a| (a.agent_id.as_str(), a.manifest.handle.as_str()));
                self.db.remove_vault_items(tree, &ids, creator)?;
            } else {
                let request = Call::RemoveMany { tree: tree.to_owned(), items: ids.clone(), creator: agent.map(|a| a.agent_id.clone()) };
                if !matches!(backend.call(request)?, Reply::Ok) {
                    return Err(unavailable());
                }
            }
        }
        self.vault.questions.cancel(Some(tree), Some(&ids));
        for id in ids {
            let _ = self.db.record_audit(caller.user.as_ref(), "vault_remove", &format!("{tree}/{id}"), serde_json::json!({ "agent": agent.map(|a| &a.manifest.handle) }));
        }
        self.vault.wake();
        self.broadcast_vault(tree);
        Ok(ResponseData::Ok)
    }

    pub(super) fn read_vault(&self, tree: &str, item: &str, field: Option<&str>, access: &VaultAccess, use_for: FieldUse) -> Result<VaultItemDetail, Refusal> {
        let backend = self.vault.backend.read().unwrap();
        if let Backend::Legacy(crypto) = &*backend {
            let (mut summary, fields) = self.legacy_item(crypto, tree, item)?;
            let fields = crate::vault::without_private_keys(fields);
            if access.agent {
                let _ = self.db.record_audit(None, "vault_read", &format!("{tree}/{item}"), serde_json::json!({ "agent": access.reported_actor, "field": field }));
            }
            let fields = match field {
                Some(field) => vec![crate::vault::field_named(fields, field).ok_or_else(field_missing)?],
                None => fields,
            };
            summary.field_keys = fields.iter().map(|f| f.key.clone()).collect();
            return Ok(VaultItemDetail { item: summary, fields, files: Vec::new() });
        }
        let reply = backend.call(Call::Read {
            tree: tree.to_owned(), item: item.to_owned(), field: field.map(str::to_owned), access: access.clone(), use_for,
        });
        drop(backend);
        match reply {
            Ok(Reply::Read(detail)) => Ok(detail),
            Ok(_) => Err(unavailable()),
            Err(error) => {
                if error.0 == "vault_unshared" {
                    self.vault_share_refused(tree, &access.reported_actor, item);
                }
                Err(error)
            }
        }
    }

    /// Item `item` of a Vault that isn't set up, as it is listed, and its fields. (A username
    /// that is one of its secrets, kept in its row by an earlier import, isn't given. The row
    /// stays as it is: the move to the Vault service checks every row it moves.)
    fn legacy_item(&self, crypto: &crate::vault::VaultCrypto, tree: &str, item: &str) -> Result<(VaultItemSummary, Vec<olo_armada_proto::VaultFieldPayload>), Refusal> {
        let stored = self.db.get_vault_item(tree, item).map_err(|_| ("not_found".into(), format!("This project’s Vault has no item `{item}`.")))?;
        let fields = crypto.unseal_fields(tree, item, &stored.sealed_fields).map_err(|e| ("vault_crypto".into(), e))?;
        let mut summary = stored.summary;
        summary.username = olo_armada_proto::vault_listed_username(summary.username, &fields);
        Ok((summary, fields))
    }

    /// The items of `tree` in a Vault that isn't set up, each with its username where that may
    /// be listed: not one that is a secret of its item ([`Self::legacy_item`]), nor that of an
    /// item that can't be opened to see. Each is opened once, and again only once it changed.
    /// What was found is kept while the daemon runs, so an item that an earlier release adds
    /// meanwhile, its daemon put back for a while, is looked at by the next of this one.
    fn legacy_items(&self, crypto: &crate::vault::VaultCrypto, tree: &str) -> Result<Vec<VaultItemSummary>, Refusal> {
        // (Held from before the rows are read: what is kept is of the last list read, never of
        // one that was read before it and came to be kept after.)
        let mut all = self.vault.listed_by_name.lock().unwrap();
        let mut items = self.db.list_vault_items(tree).map_err(|e| e.refusal())?;
        let known = all.remove(tree).unwrap_or_default();
        let mut now = crate::vault_backend::ListedByName::new();
        for item in items.iter_mut().filter(|item| item.username.is_some()) {
            let listed = match known.get(&item.item_id) {
                Some((changed, listed)) if *changed == item.updated_at => Some(*listed),
                _ => match self.legacy_item(crypto, tree, &item.item_id) {
                    Ok((summary, _)) => Some(summary.username.is_some()),
                    Err((code, _)) if code == "vault_crypto" => Some(false),
                    // (Its row couldn't be read now: looked at again the next time.)
                    Err(_) => None,
                },
            };
            if let Some(listed) = listed {
                now.insert(item.item_id.clone(), (item.updated_at, listed));
            }
            if listed != Some(true) {
                item.username = None;
            }
        }
        all.insert(tree.to_owned(), now);
        Ok(items)
    }

    pub(super) fn vault_share_refused(&self, tree: &str, actor: &str, item: &str) {
        let _ = self.emit(
            tree,
            None,
            None,
            EventKind::DaemonNotice,
            format!("Vault item {item} is unshared. The service refused a request from {actor}."),
            serde_json::json!({ "vault_share_refused": item, "refused_caller": actor }),
            None,
        );
    }

    pub(crate) fn build_vault_snapshot(&self, tree: &str, agent: bool) -> Result<VaultSnapshot, Refusal> {
        let backend = self.vault.backend.read().unwrap();
        let mut storage = backend.storage();
        let (items, became_shared) = match &*backend {
            Backend::Legacy(crypto) => (self.legacy_items(crypto, tree)?, self.db.vault_became_shared(tree).map_err(|e| e.refusal())?),
            Backend::Service(service) => {
                let service = service.clone();
                drop(backend);
                let reply = crate::vault_backend::call(&service, Call::List { tree: tree.to_owned(), agent });
                if !self.vault.current(&service) {
                    return Err(unavailable());
                }
                match reply {
                    Ok(Reply::List(items)) => (items, None),
                    Ok(_) => return Err(unavailable()),
                    Err((code, _)) if code == "vault_unavailable" => {
                        storage = VaultStorage::Unavailable;
                        (Vec::new(), None)
                    }
                    Err(why) => return Err(why),
                }
            }
            _ => (Vec::new(), None),
        };
        let service_update = storage == VaultStorage::Service && self.vault.service_update.load(std::sync::atomic::Ordering::Acquire);
        let supports_key_use = storage == VaultStorage::Service && !service_update;
        let signing_questions = if supports_key_use && !agent { self.vault.questions.list(tree) } else { Vec::new() };
        Ok(VaultSnapshot {
            supports_key_use,
            signing_questions,
            service_update,
            tree_id: tree.to_owned(),
            owner_handle: self.tree_owner_handle(tree),
            items,
            shared_with_project: true,
            became_shared,
            storage,
            keeps_whole_items: supports_key_use,
            keeps_sections: storage == VaultStorage::Legacy || supports_key_use,
        })
    }

    pub(crate) fn broadcast_vault(&self, tree: &str) {
        // Another import or a change of service can finish while this
        // request waits. A late reply cannot replace the newer list.
        let ticket = Arc::new(());
        self.vault.publishing.lock().unwrap().insert(tree.to_owned(), ticket.clone());
        let listed = self.build_vault_snapshot(tree, false);
        let mut publishing = self.vault.publishing.lock().unwrap();
        if !publishing.get(tree).is_some_and(|last| Arc::ptr_eq(last, &ticket)) {
            return;
        }
        publishing.remove(tree);
        if let Ok(snapshot) = listed {
            self.broadcast(ServerPush::VaultUpdated(snapshot));
        }
    }

    pub(crate) fn broadcast_vaults(&self) {
        let trees = self.db.list_trees().unwrap_or_default();
        if trees.is_empty() {
            self.broadcast_vault("");
        }
        for tree in trees {
            self.broadcast_vault(&tree.tree_id);
        }
    }
}

/// Who sent an attachment's parts, for holding them apart from anyone else's.
fn uploader(caller: &CallerContext) -> String {
    format!("{:?}/{}", caller.principal, caller.user.as_ref().map_or("", |user| user.handle.as_str()))
}

fn field_missing() -> Refusal {
    ("vault_field_forbidden".into(), "The chosen Vault field is missing or is an SSH key. Use SSH keys through the agent’s SSH agent.".into())
}

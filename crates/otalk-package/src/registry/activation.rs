use super::*;
use crate::{Choice, Proposal, upgrade};

#[derive(Debug)]
struct SyncFailed;

impl std::fmt::Display for SyncFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("The revision is active, but the directory could not be synced. Check the active revision again after a restart.")
    }
}

fn published(result: &Result<Receipt>) -> bool {
    result.is_ok() || result.as_ref().is_err_and(|error| error.is::<SyncFailed>())
}

type SourceOwner = fn(&Path, &str) -> Result<Option<String>>;
static SOURCE_OWNER: OnceLock<SourceOwner> = OnceLock::new();

impl Registry {
    /// A renamed app can still hold its old name in the record store until
    /// its next launch. This reader can run under the publication lock.
    /// It must read the catalog directly without contacting the broker.
    pub fn observe_source_owner(read: SourceOwner) {
        let _ = SOURCE_OWNER.set(read);
    }

    /// Check the compiled `app` declaration. Display titles can repeat.
    pub fn check_source_name(&self, id: &str, name: &str) -> Result<()> {
        self.check_name_change(self.current(id)?.as_ref(), id, name)
    }

    fn check_name_change(&self, current: Option<&Receipt>, id: &str, name: &str) -> Result<()> {
        if current.is_some_and(|r| r.installed && r.enabled && r.source_name == name) {
            return Ok(());
        }
        let installed = self.list()?;
        if let Some(peer) = installed.iter().find(|r| r.enabled && r.id != id && r.source_name == name) {
            bail!("{} already declares `app {name}`. In {id}, choose a different name after `app` in app.otalk.", peer.id);
        }
        if !self.staging
            && let Some(read) = SOURCE_OWNER.get()
            && let Some(owner) = read(&self.root, name)?
            && owner != id
        {
            ensure!(installed.iter().any(|r| r.enabled && r.id == owner), "The name `app {name}` is unavailable. Choose a different name in app.otalk.");
            bail!("The record store still uses `app {name}` for {owner}. Open {owner} to finish its update, then try {id} again.");
        }
        Ok(())
    }

    fn install_receipt(&self, receipt: &Receipt, write: impl FnOnce(&Path, &[u8]) -> Result<()>) -> Result<()> {
        let app = &receipt.id;
        if let Err(error) = write(&self.active_path(app)?, &encode_json(receipt)?) {
            // The file may already have replaced its predecessor. Report
            // that exact outcome to waiting windows and the draft history.
            if self.status(app).as_ref().is_ok_and(|live| live == receipt) {
                return Err(error.context(SyncFailed));
            }
            return Err(error);
        }
        Ok(())
    }

    /// Keep the publisher's bytes even when an author edits a local module.
    pub fn propose(&self, package: Package) -> Result<Draft> {
        match self.update(package, &BTreeMap::new())? {
            Proposal::Ready(draft) => Ok(*draft),
            Proposal::Conflicts(conflicts) => bail!("Review the changes to these items before updating. {}", conflicts.iter().map(|c| c.key.as_str()).collect::<Vec<_>>().join(", ")),
        }
    }

    pub fn update(&self, package: Package, choices: &BTreeMap<String, Choice>) -> Result<Proposal> {
        let m = &package.manifest;
        let bytes = package.bytes()?;
        let _lock = self.lock(&m.id)?;
        let published = self.store(&m.id, &bytes)?;
        if let Some(current) = self.current(&m.id)? {
            ensure!(current.publisher == m.publisher, "The publisher of {} changed. Install the new app under another ID.", m.id);
            let mut draft = self.restore(&current, &current.revision, false)?;
            ensure!(m.version >= current.version, "Use rollback to install an earlier version of {}.", m.id);
            if current.version == m.version {
                ensure!(draft.published == published, "The publisher changed version {} of {}. Give this release a new version.", m.version, m.id);
                return Ok(Proposal::Ready(Box::new(draft)));
            }
            let old = self.published(&m.id, &draft.published)?;
            draft.published = published;
            draft.shipped = Arc::new(package.published_blocks()?);
            drop(_lock);
            return upgrade::merge(&old, draft, package, choices);
        }
        Ok(Proposal::Ready(Box::new(Draft {
            id: Uuid::new_v4().to_string(),
            expected: None,
            shipped: Arc::new(package.published_blocks()?),
            layer_origins: BTreeMap::new(),
            observed: Observed::default(),
            base: package,
            layers: vec![],
            disabled: BTreeSet::new(),
            settings: BTreeMap::new(),
            accepted: BTreeMap::new(),
            skipped: BTreeMap::new(),
            generation: 0,
            published,
            rollback: false,
            safe: false,
            from_editor: false,
            movement: None,
        })))
    }

    pub(super) fn check_current(&self, app: &str, expected: Option<&str>, generation: u64) -> Result<Option<Receipt>> {
        let live = self.current(app)?;
        ensure!(
            live.as_ref().map(|s| s.revision.as_str()) == expected && live.as_ref().map_or(0, |s| s.generation) == generation,
            "The active revision of {app} changed. Review the saved draft against the latest revision."
        );
        Ok(live)
    }

    pub(super) fn dependencies(&self, base: &Package) -> Result<BTreeMap<String, (String, u64)>> {
        let mut found = BTreeMap::new();
        let mut todo = vec![(&base.manifest.id, base.manifest.dependencies.clone())];
        while let Some((app, deps)) = todo.pop() {
            for (id, version) in deps {
                ensure!(id != *app, "The dependencies of {app} lead back to itself.");
                let dep = self.status(&id).with_context(|| format!("Install {id} version {version} or later."))?;
                ensure!(dep.enabled && dep.installed && dep.version >= version, "Enable {id} version {version} or later.");
                if !found.contains_key(&id) {
                    ensure!(found.len() < 128, "This app depends on more than 128 other apps.");
                    found.insert(id, (dep.revision, dep.generation));
                    todo.push((app, dep.dependencies));
                }
            }
        }
        Ok(found)
    }

    fn record(&self, app: &str, draft: &str, pending: &mut Pending, phases: &[Phase], revision: Option<&str>) -> Result<()> {
        for &phase in phases {
            let event = pending.events.last().context("The draft has no author.")?;
            pending.events.push(Event { draft: draft.into(), actor: event.actor.clone(), at: now(), phase, revision: revision.map(str::to_owned) });
        }
        write_json(&self.draft_path(app, draft)?, pending)
    }

    pub fn prepare(&self, draft: &Draft, actor: &str, check: impl FnOnce(&Effective) -> Result<Proof>) -> Result<Candidate> {
        self.prepare_with_inputs(draft, actor, |source, _| check(source))
    }

    /// Pass the broker snapshot for this attempt to the checker. Without
    /// a broker, the proof supplies the inputs. Commit checks them again
    /// even when the checker returns a cached proof.
    pub fn prepare_with_inputs(&self, draft: &Draft, actor: &str, check: impl FnOnce(&Effective, Option<&LiveInputs>) -> Result<Proof>) -> Result<Candidate> {
        self.prepare_checked(draft, actor, false, check)
    }

    /// Use when commit follows immediately. A coordinated activation saves
    /// Ready and Waiting together. Use prepare_with_inputs if a review or
    /// reservation must see Ready before the windows can vote.
    pub fn prepare_for_commit(&self, draft: &Draft, actor: &str, check: impl FnOnce(&Effective, Option<&LiveInputs>) -> Result<Proof>) -> Result<Candidate> {
        self.prepare_checked(draft, actor, true, check)
    }

    fn prepare_checked(&self, draft: &Draft, actor: &str, immediate: bool, check: impl FnOnce(&Effective, Option<&LiveInputs>) -> Result<Proof>) -> Result<Candidate> {
        let mut pending = self.save_pending(draft, actor, true)?;
        let app = &draft.base.manifest.id;

        // Checking, compilation and the host's preview run without a lock.
        // The commit checks every observed revision again under the lock.
        let result = self.checked(draft, actor, &pending, check);
        // An editor save that arrived during checks cancels this attempt
        // before Waiting becomes visible. Publication checks again after
        // the windows vote.
        let editor = if immediate && draft.from_editor && result.is_ok() {
            self.read_layers(app).and_then(|current| {
                ensure!(current.layers == draft.layers && current.expected == draft.expected, "Another save replaced this draft.");
                Ok(())
            })
        } else {
            Ok(())
        };
        let _lock = self.lock(app)?;
        let current = self.pending(app, &draft.id)?;
        ensure!(current.attempt == pending.attempt && current.events.last().is_some_and(|e| e.phase == Phase::Checking), "This check was cancelled or superseded.");
        match result {
            Ok(candidate) => {
                let phases: &[Phase] = if editor.is_err() {
                    &[Phase::Ready, Phase::Cancelled]
                } else if immediate && self.coordinator().is_some() {
                    &[Phase::Ready, Phase::Waiting]
                } else {
                    &[Phase::Ready]
                };
                self.record(app, &draft.id, &mut pending, phases, Some(&candidate.receipt.revision))?;
                editor?;
                Ok(candidate)
            }
            Err(error) => {
                self.record(app, &draft.id, &mut pending, &[Phase::Rejected], None)?;
                Err(error)
            }
        }
    }

    fn checked(&self, draft: &Draft, actor: &str, pending: &Pending, check: impl FnOnce(&Effective, Option<&LiveInputs>) -> Result<Proof>) -> Result<Candidate> {
        let m = &draft.base.manifest;
        let live = self.check_current(&m.id, draft.expected.as_deref(), draft.generation)?;
        let navigation = self.checked_links(draft, &pending.snapshot)?;
        // Verify the saved bytes before invoking the checker. A layer-only
        // edit already read the publisher's exact object as its base.
        {
            let saved = self.saved_source(&m.id, &draft.id, Some(&pending.attempt))?;
            ensure!(saved.saved_stamp() == pending.stamp && saved == *draft, "The saved draft changed. Open it again.");
        }
        let stored;
        let publisher = if pending.snapshot.base == draft.published {
            &draft.base
        } else {
            stored = self.published(&m.id, &draft.published)?;
            &stored
        };
        ensure!(m.publisher == publisher.manifest.publisher && m.version == publisher.manifest.version, "Start an update to change the published version or origin.");
        let dependencies = self.dependencies(&draft.base)?;
        let effective = draft.effective()?;
        let observed = self.observe(&m.id)?;
        let mut proof = check(&effective, observed.as_ref())?;
        // The host dispatches only operations that both the manifest and
        // the program publish. An app can also advertise file actions.
        proof.offers.retain(|name, _| m.operations.contains(name));
        ensure!(effective.matches(&proof.source, proof.ends), "Run the checks against this exact draft.");
        self.check_name_change(live.as_ref(), &m.id, &proof.source_name)?;
        let revision = Revision {
            format: REVISION_FORMAT,
            parent: draft.expected.clone(),
            draft: draft.id.clone(),
            actor: actor.into(),
            at: now(),
            snapshot: pending.snapshot.clone(),
            host: HOST,
            compiled: proof.compiled,
            source_name: proof.source_name,
            offers: proof.offers,
            imports: proof.imports,
            inputs: observed.unwrap_or(proof.inputs),
            dependencies,
            from_editor: draft.from_editor,
            navigation,
        };
        let id = archive::digest(&serde_json::to_vec(&revision)?);
        let mut versions = Vec::new();
        let mut retired = BTreeSet::new();
        let mut layer_origins = live.as_ref().map(|r| r.layer_origins.clone()).unwrap_or_default();
        for layer in &draft.layers {
            let info = layer.info();
            ensure!(layer_origins.get(&info.id).is_none_or(|old| *old == info.origin), "The origin of {} changed. Use a new ID.", info.id);
            layer_origins.insert(info.id.clone(), info.origin.clone());
        }

        if let Some(current) = &live {
            ensure!(m.publisher == current.publisher, "This app has a different publisher.");
            let prior = self.read_revision(&m.id, &current.revision)?;
            // Reinstalling an app can leave the same source in adjacent
            // revisions. Undo and Redo still need to publish their links.
            if revision.navigation.is_none()
                && prior.snapshot == revision.snapshot
                && current.installed
                && prior.offers == revision.offers
                && prior.imports == revision.imports
                && prior.compiled == revision.compiled
                && prior.dependencies == revision.dependencies
                && prior.inputs == revision.inputs
            {
                return Ok(Candidate { app: m.id.clone(), attempt: pending.attempt.clone(), revision, receipt: current.clone() });
            }
            versions.clone_from(&current.versions);
            retired.clone_from(&current.retired);
            if !draft.rollback && prior.snapshot.published != draft.published {
                let old = self.published(&m.id, &prior.snapshot.published)?.identities()?;
                let new = publisher.identities()?;
                if let Some(id) = retired.intersection(&new).next() {
                    bail!("The publisher retired {id}. Give the new definition its own ID.");
                }
                retired.extend(old.difference(&new).cloned());
            }
        }
        if !versions.contains(&m.version) {
            versions.push(m.version);
            versions.sort_unstable();
        }
        let receipt = Receipt {
            format: REVISION_FORMAT,
            id: m.id.clone(),
            name: m.name.clone(),
            version: m.version,
            publisher: m.publisher.clone(),
            revision: id.clone(),
            previous: draft.expected.clone(),
            working: live.as_ref().and_then(|s| s.working.clone()),
            enabled: live.as_ref().is_none_or(|s| !s.installed || s.enabled),
            installed: true,
            layers: draft.layers.iter().map(|l| l.info.id.clone()).collect(),
            disabled: draft.disabled.clone(),
            versions,
            base_sha256: effective.base_sha256,
            layer_sha256: effective.layer_sha256,
            dependencies: m.dependencies.clone(),
            generation: draft.generation + 1,
            source_name: revision.source_name.clone(),
            offers: revision.offers.clone(),
            imports: revision.operations(),
            retired,
            layer_origins,
            trusted: false,
            decision: Event { draft: draft.id.clone(), actor: actor.into(), at: now(), phase: Phase::Active, revision: Some(id.clone()) },
        };
        self.check_imports(&receipt, &revision)?;
        if let Some(current) = &live {
            self.check_consumers(current, &receipt)?;
        }
        Ok(Candidate { app: m.id.clone(), attempt: pending.attempt.clone(), revision, receipt })
    }

    fn ready(&self, candidate: &Candidate) -> Result<Pending> {
        let pending = self.pending(&candidate.app, &candidate.revision.draft)?;
        ensure!(
            pending.attempt == candidate.attempt
                && pending.events.last().is_some_and(|e| matches!(e.phase, Phase::Ready | Phase::Waiting) && e.revision.as_deref() == Some(&candidate.receipt.revision))
                && pending.snapshot == candidate.revision.snapshot,
            "The candidate changed or was already handled."
        );
        Ok(pending)
    }

    pub fn waiting(&self, candidate: &Candidate) -> Result<()> {
        self.change_phase(candidate, Phase::Waiting)
    }

    pub fn cancel(&self, candidate: &Candidate) -> Result<()> {
        self.change_phase(candidate, Phase::Cancelled)
    }

    fn change_phase(&self, candidate: &Candidate, phase: Phase) -> Result<()> {
        let _lock = self.lock(&candidate.app)?;
        let mut pending = self.ready(candidate)?;
        if pending.events.last().is_some_and(|event| event.phase == phase) {
            return Ok(());
        }
        self.record(&candidate.app, &candidate.revision.draft, &mut pending, &[phase], Some(&candidate.receipt.revision))
    }

    pub fn commit(&self, candidate: &Candidate, current: &LiveInputs) -> Result<Receipt> {
        self.commit_checked(candidate, current, || Ok(()))
    }

    /// Recheck a separate source of approval after the windows have voted.
    /// The guard runs under the registry lock before publishing the receipt.
    /// It must not take that lock again or wait for the windows.
    pub fn commit_checked(&self, candidate: &Candidate, current: &LiveInputs, guard: impl FnOnce() -> Result<()>) -> Result<Receipt> {
        let Some(coordinate) = self.coordinator() else { return self.decide(candidate, current, guard) };
        self.waiting(candidate)?;
        let finish = match coordinate(&self.root, candidate) {
            Ok(finish) => finish,
            Err(error) => {
                // A simultaneous cancellation has already recorded its own outcome.
                let _ = self.change_phase(candidate, Phase::Rejected);
                return Err(error);
            }
        };
        let result = self.decide(candidate, current, guard);
        finish(published(&result))?;
        let published = result?;
        // The first frame can fail while finish is running. An editor
        // must never cache success for a revision that already went away.
        let live = self.status(&published.id)?;
        ensure!(
            live.installed && live.enabled == published.enabled && live.generation == published.generation && live.revision == published.revision,
            "{} changed or stopped while opening the new revision. Check its status before editing again.",
            published.id
        );
        Ok(live)
    }

    fn decide(&self, candidate: &Candidate, current: &LiveInputs, guard: impl FnOnce() -> Result<()>) -> Result<Receipt> {
        let app = &candidate.app;
        let observed = self.observe(app);
        let _lock = self.lock(app)?;
        let revision = &candidate.revision;
        let mut pending = self.ready(candidate)?;
        let result = observed.and_then(|snapshot| self.publish(candidate, &pending, snapshot.as_ref().unwrap_or(current), guard));
        if published(&result) {
            // A failure writing the history cannot reverse active.json.
            let _ = self.record(app, &revision.draft, &mut pending, &[Phase::Active], Some(&candidate.receipt.revision));
        } else {
            self.record(app, &revision.draft, &mut pending, &[Phase::Rejected], Some(&candidate.receipt.revision))?;
        }
        result
    }

    fn publish(&self, candidate: &Candidate, pending: &Pending, current: &LiveInputs, guard: impl FnOnce() -> Result<()>) -> Result<Receipt> {
        let app = &candidate.app;
        let revision = &candidate.revision;
        ensure!(current == &revision.inputs, "The records, schema or grants changed. Run the preview again.");
        let live = self.check_current(app, revision.parent.as_deref(), pending.generation)?;
        for (id, (version, generation)) in &revision.dependencies {
            let dep = self.status(id)?;
            ensure!(dep.enabled && dep.installed && &dep.revision == version && dep.generation == *generation, "The installed version of {id} changed. Run the checks again.");
        }
        let mut receipt = candidate.receipt.clone();
        if let Some(current) = &live
            && current.revision == receipt.revision
        {
            guard()?;
            return Ok(current.clone());
        }
        // Another app could have taken the name while the windows voted.
        self.check_name_change(live.as_ref(), app, &receipt.source_name)?;
        if let Some(current) = &live {
            self.check_consumers(current, &receipt)?;
        }
        receipt.decision.at = now();
        receipt.working = live.as_ref().and_then(|s| s.working.clone());
        let path = self.revision_path(app, &receipt.revision)?;
        self.install_receipt(&receipt, |target, bytes| {
            archive::atomic_after(target, bytes, || {
                write_json(&path, revision)?;
                guard()?;
                if !revision.from_editor {
                    return self.mirror(app, live.as_ref(), &revision.snapshot);
                }
                // A window can pause a vote long enough for the editor to
                // restore the previous text. Never mirror over that save.
                let editor = self.read_layers(app)?;
                let keys = editor.layers.iter().map(|layer| layer.inspect().map(|info| info.sha256)).collect::<Result<Vec<_>>>()?;
                ensure!(editor.expected == revision.parent && keys == revision.snapshot.layers, "Another save replaced this draft.");
                Ok(())
            })
        })?;
        Ok(receipt)
    }

    pub fn activate(&self, draft: &Draft, actor: &str, check: impl FnOnce(&Effective) -> Result<Proof>) -> Result<Receipt> {
        let candidate = self.prepare_for_commit(draft, actor, |source, _| check(source))?;
        self.commit(&candidate, candidate.inputs())
    }

    fn control(&self, id: &str, change: impl FnOnce(&mut Receipt) -> Result<()>) -> Result<Receipt> {
        let _lock = self.lock(id)?;
        let mut receipt = self.status(id)?;
        change(&mut receipt)?;
        receipt.generation += 1;
        self.install_receipt(&receipt, archive::atomic)?;
        Ok(receipt)
    }

    pub fn enable(&self, id: &str, enabled: bool) -> Result<Receipt> {
        self.control(id, |s| {
            ensure!(s.installed, "Install {id} before enabling it.");
            if enabled {
                self.check_name_change(Some(s), id, &s.source_name)?;
                self.dependencies(&self.edit(id)?.base)?;
            } else {
                self.can_disable(id)?;
            }
            s.enabled = enabled;
            Ok(())
        })
    }

    pub fn trust(&self, id: &str, revision: &str, trusted: bool) -> Result<Receipt> {
        self.control(id, |s| {
            ensure!(s.installed && s.revision == revision, "Inspect this revision again before trusting it.");
            s.trusted = trusted;
            Ok(())
        })
    }

    /// Remove the registration. Layers and snapshots stay available for
    /// recovery. The registry never opens the records or grants database.
    pub fn remove(&self, id: &str) -> Result<Receipt> {
        self.control(id, |s| {
            self.can_remove(id)?;
            s.enabled = false;
            s.installed = false;
            s.trusted = false;
            Ok(())
        })
    }

    fn fallback(&self, live: &Receipt, id: &str, failed: &Revision) -> Result<Receipt> {
        let prior = self.read_revision(&live.id, id)?;
        let old = self.restore(live, id, false)?;
        self.dependencies(&old.base)?;
        let effective = old.effective()?;
        let restored = Receipt {
            name: old.base.manifest.name,
            version: old.base.manifest.version,
            dependencies: old.base.manifest.dependencies,
            layers: old.layers.into_iter().map(|l| l.info.id).collect(),
            disabled: old.disabled,
            revision: id.to_owned(),
            previous: prior.parent.clone(),
            source_name: prior.source_name.clone(),
            offers: prior.offers.clone(),
            imports: prior.operations(),
            base_sha256: effective.base_sha256,
            layer_sha256: effective.layer_sha256,
            ..live.clone()
        };
        self.check_name_change(Some(live), &live.id, &restored.source_name)?;
        self.check_imports(&restored, &prior)?;
        self.check_consumers(live, &restored)?;
        if !failed.from_editor {
            self.mirror(&live.id, Some(live), &prior.snapshot)?;
        }
        Ok(restored)
    }

    pub fn rendered(&self, app: &str, revision: &str, success: bool) -> Result<Receipt> {
        let _lock = self.lock(app)?;
        let mut receipt = self.status(app)?;
        ensure!(receipt.revision == revision && receipt.installed && receipt.enabled, "This render belongs to a different revision.");
        if receipt.working.as_deref() == Some(revision) {
            return Ok(receipt);
        }
        let mut blocked = None;
        if success {
            receipt.working = Some(revision.into());
        } else {
            let failed = self.read_revision(app, revision)?;
            if let Some(id) = receipt.working.as_ref().or(receipt.previous.as_ref()) {
                match self.fallback(&receipt, id, &failed) {
                    Ok(restored) => receipt = restored,
                    Err(error) => {
                        // A newer client may already use an offer that the
                        // previous provider cannot supply. Suspend this app.
                        receipt.enabled = false;
                        blocked = Some(error);
                    }
                }
            } else {
                receipt.enabled = false;
            }
            receipt.trusted = false;
            receipt.generation += 1;
            receipt.decision = Event { draft: failed.draft, actor: failed.actor, at: now(), phase: if receipt.enabled { Phase::Reverted } else { Phase::Rejected }, revision: Some(revision.into()) };
        }
        self.install_receipt(&receipt, archive::atomic)?;
        if !success && let Ok(pending) = self.pending(app, &receipt.decision.draft) {
            let _ = write_json(&self.draft_path(app, &receipt.decision.draft)?, &pending);
        }
        if let Some(error) = blocked {
            return Err(error.context(format!("Disabled {app} after its first frame failed. The earlier revision cannot be restored.")));
        }
        Ok(receipt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn losing_approval_at_publication_rejects_the_pending_revision() -> Result<()> {
        let tmp = tempfile::tempdir_in("/var/tmp")?;
        let registry = Registry::new(tmp.path());
        let draft = registry.propose(Package::create("count", "Count", "local")?)?;
        let proposal = registry.prepare(&draft, "author", |source| Ok(Proof::new(&source.compile(&[])?)))?;
        let result = registry.commit_checked(&proposal, proposal.inputs(), || {
            assert!(registry.revision_path("count", &proposal.receipt().revision)?.exists());
            assert!(!registry.active_path("count")?.exists());
            assert!(File::open(tmp.path())?.try_lock().is_err());
            bail!("The source changed.")
        });
        assert_eq!(result.unwrap_err().to_string(), "The source changed.");
        assert_eq!(registry.pending("count", &draft.id)?.events.last().unwrap().phase, Phase::Rejected);
        assert!(!registry.active_path("count")?.exists());
        Ok(())
    }

    #[test]
    fn receipt_failures_before_and_after_rename_report_the_visible_revision() -> Result<()> {
        coordinate_activation(|root, _| {
            let decision = root.join("window");
            Ok(Box::new(move |success| Ok(fs::write(decision, success.to_string())?)))
        });
        let tmp = tempfile::tempdir()?;
        let registry = Registry::new(tmp.path());
        let draft = registry.propose(Package::create("test", "Test", "local")?)?;
        let check = |source: &Effective| Ok(Proof::new(&source.compile(&[])?));
        let installed = registry.activate(&draft, "author", check)?;
        let mut edit = registry.edit("test")?;
        edit.put(Layer::parse(
            r#"// @layer {"app":"test","id":"hint","name":"Hint","version":1,"origin":"local","host":[1,1],"base":[1,2]}
// @before buttons
Text("Click to count")
"#,
        )?)?;
        let proposal = registry.prepare(&edit, "author", check)?;
        archive::FAIL_ACTIVE_STAGE.set(true);
        let error = registry.commit(&proposal, proposal.inputs()).unwrap_err();
        assert_eq!(error.to_string(), "Simulated receipt staging failure.");
        assert_eq!(fs::read_to_string(tmp.path().join("window"))?, "false");
        assert_eq!(registry.status("test")?, installed);
        assert_eq!(registry.pending("test", &edit.id)?.events.last().unwrap().phase, Phase::Rejected);
        assert_eq!(fs::read_to_string(registry.layer_path("test", "hint")?)?, edit.layers[0].source());

        let proposal = registry.prepare(&edit, "author", check)?;
        registry.rendered("test", &installed.revision, true)?;
        archive::FAIL_ACTIVE_SYNC.set(true);
        let error = registry.commit(&proposal, proposal.inputs()).unwrap_err();
        assert!(error.is::<SyncFailed>());
        assert_eq!(fs::read_to_string(tmp.path().join("window"))?, "true");
        let active = registry.status("test")?;
        assert_eq!(active.revision, proposal.receipt().revision);
        assert_eq!(active.working, Some(installed.revision));
        assert_eq!(registry.pending("test", &edit.id)?.events.last().unwrap().phase, Phase::Active);
        Ok(())
    }
}

use super::*;

impl Registry {
    pub(super) fn lock(&self, app: &str) -> Result<File> {
        let path = self.app(app)?;
        directory(&self.root)?;
        let lock = File::open(&self.root)?;
        lock.lock()?;
        directory(&path)?;
        for child in ["drafts", "layers", "objects", "revisions"] {
            directory(&path.join(child))?;
        }
        Ok(lock)
    }

    fn object(&self, app: &str, hash: &str) -> Result<PathBuf> {
        check_digest(hash)?;
        Ok(self.app(app)?.join("objects").join(hash))
    }

    /// A fresh copy can also repair the exact object that a damaged
    /// revision references. Preserve the displaced bytes beside it.
    pub(super) fn store(&self, app: &str, bytes: &[u8]) -> Result<String> {
        use rustix::fs::{CWD, RenameFlags, renameat_with};
        let key = archive::digest(bytes);
        let path = self.object(app, &key)?;
        if path.try_exists()? {
            let meta = path.symlink_metadata()?;
            ensure!(meta.is_file(), "The object path is not a regular file.");
            if meta.len() != bytes.len() as u64 || archive::read(&path, archive::MAX_ARCHIVE)? != bytes {
                let damaged = path.with_extension(format!("damaged-{}", Uuid::new_v4()));
                archive::write_new(&damaged, bytes)?;
                renameat_with(CWD, &damaged, CWD, &path, RenameFlags::EXCHANGE)?;
                File::open(archive::parent(&path))?.sync_all()?;
            }
        } else {
            archive::write_new(&path, bytes)?;
        }
        Ok(key)
    }

    pub(super) fn files(&self, app: &str, key: &str) -> Result<crate::Files> {
        let path = self.object(app, key)?;
        ensure!(path.symlink_metadata()?.is_file(), "Expected a source file for {key}.");
        let bytes = archive::read(&path, archive::MAX_ARCHIVE)?;
        ensure!(archive::digest(&bytes) == key, "The saved source for {app} changed. Restore {key} from a backup.");
        archive::decode(&bytes)
    }

    pub(super) fn published(&self, app: &str, key: &str) -> Result<Package> {
        let package = Package::from_files(self.files(app, key)?)?;
        ensure!(package.manifest.id == app, "The saved package belongs to another app.");
        Ok(package)
    }

    pub(super) fn revision_path(&self, app: &str, id: &str) -> Result<PathBuf> {
        check_digest(id)?;
        Ok(self.app(app)?.join("revisions").join(format!("{id}.json")))
    }

    pub(super) fn read_revision(&self, app: &str, id: &str) -> Result<Revision> {
        let path = self.revision_path(app, id)?;
        ensure!(path.symlink_metadata()?.is_file(), "Expected a regular file for revision {id}.");
        let bytes = archive::read(&path, MAX_METADATA)?;
        ensure!(archive::digest(&bytes) == id, "The saved revision of {app} changed. Restore revision {id} from a backup.");
        let revision: Revision = serde_json::from_slice(&bytes)?;
        ensure!(revision.format == REVISION_FORMAT, "Unsupported revision format for {app}.");
        Ok(revision)
    }

    fn unpack(&self, app: &str, snapshot: Snapshot, safe: bool) -> Result<Draft> {
        let mut files = self.files(app, if safe { &snapshot.published } else { &snapshot.base })?;
        let manifest = serde_json::from_slice(&files.remove("manifest.json").context("The draft has no manifest.")?)?;
        let base = Package { manifest, files };
        ensure!(base.manifest.id == app, "The draft belongs to another app.");
        let shipped = if safe || snapshot.published == snapshot.base { base.published_blocks()? } else { self.published(app, &snapshot.published)?.published_blocks()? };
        let mut draft = Draft {
            shipped: Arc::new(shipped),
            observed: Observed::default(),
            layer_origins: BTreeMap::new(),
            id: Uuid::new_v4().to_string(),
            expected: None,
            base,
            layers: vec![],
            disabled: BTreeSet::new(),
            settings: BTreeMap::new(),
            accepted: BTreeMap::new(),
            skipped: BTreeMap::new(),
            generation: 0,
            published: snapshot.published,
            rollback: false,
            safe,
            from_editor: false,
            movement: None,
        };
        if safe {
            return Ok(draft);
        }
        draft.disabled = snapshot.disabled;
        draft.settings = snapshot.settings;
        draft.skipped = snapshot.skipped;
        let mut left = crate::MAX_BYTES * 2;
        let mut layer = |key: &str| -> Result<Layer> {
            let files = self.files(app, key)?;
            left = left.checked_sub(files.values().map(Vec::len).sum()).context("The saved layers exceed the package limit.")?;
            Layer::from_files(files)
        };
        for key in &snapshot.layers {
            draft.layers.push(layer(key)?);
        }
        for (id, key) in snapshot.accepted {
            let accepted = if let Some(index) = snapshot.layers.iter().position(|hash| hash == &key) { draft.layers[index].clone() } else { layer(&key)? };
            draft.accepted.insert(id, accepted);
        }
        Ok(draft)
    }

    pub(super) fn restore(&self, live: &Receipt, revision: &str, safe: bool) -> Result<Draft> {
        let version = self.read_revision(&live.id, revision)?;
        self.restore_snapshot(live, version.snapshot, safe)
    }

    pub(super) fn restore_snapshot(&self, live: &Receipt, snapshot: Snapshot, safe: bool) -> Result<Draft> {
        let mut draft = self.unpack(&live.id, snapshot, safe)?;
        draft.expected = Some(live.revision.clone());
        draft.layer_origins.clone_from(&live.layer_origins);
        draft.generation = live.generation;
        Ok(draft)
    }

    pub(super) fn draft_path(&self, app: &str, id: &str) -> Result<PathBuf> {
        ensure!(Uuid::parse_str(id).is_ok(), "Invalid draft ID.");
        Ok(self.app(app)?.join("drafts").join(format!("{id}.json")))
    }

    fn read_pending(&self, app: &str, id: &str) -> Result<Pending> {
        let mut pending: Pending = read_json(&self.draft_path(app, id)?)?;
        if pending.stamp.is_empty() {
            // Older drafts have no save token. Derive one from the exact
            // metadata until the next successful save assigns a new one.
            pending.stamp = archive::digest(&serde_json::to_vec(&pending)?);
        }
        ensure!(pending.format == REVISION_FORMAT && pending.events.last().is_some_and(|e| e.draft == id), "Unsupported or misplaced draft.");
        Ok(pending)
    }

    pub(super) fn pending(&self, app: &str, id: &str) -> Result<Pending> {
        let mut pending = self.read_pending(app, id)?;
        if let Some(live) = self.current(app)?
            && live.decision.draft == id
            && pending.events.last().is_some_and(|e| e.phase != live.decision.phase)
        {
            pending.events.push(live.decision);
        }
        Ok(pending)
    }

    /// Resume an interrupted check with a new ID and the original
    /// precondition. The interrupted worker cannot approve this attempt.
    pub fn resume(&self, app: &str, id: &str) -> Result<Draft> {
        let mut draft = self.load(app, id)?;
        draft.id = Uuid::new_v4().to_string();
        draft.observed.set("");
        Ok(draft)
    }

    pub fn save(&self, draft: &Draft, actor: &str) -> Result<()> {
        self.save_pending(draft, actor, false).map(|_| ())
    }

    /// A direct check writes Draft and Checking together. An interrupted
    /// check leaves both events and the exact source needed to resume.
    pub(super) fn save_pending(&self, draft: &Draft, actor: &str, checking: bool) -> Result<Pending> {
        label(actor, "the author")?;
        ensure!(!draft.safe, "Open a draft to edit this app. A safe start cannot change its layers.");
        let app = &draft.base.manifest.id;
        let _lock = self.lock(app)?;
        let path = self.draft_path(app, &draft.id)?;
        draft.validate_layers()?;
        let mut base = draft.base.files.clone();
        ensure!(base.insert("manifest.json".into(), serde_json::to_vec_pretty(&draft.base.manifest)?).is_none(), "Edit the manifest through its fields.");
        let save_layer = |layer: &Layer| self.store(app, &archive::encode(&layer.all_files()?)?);
        let layers = draft.layers.iter().map(save_layer).collect::<Result<Vec<_>>>()?;
        let accepted = draft
            .accepted
            .iter()
            .map(|(id, l)| {
                let hash = if let Some(i) = draft.layers.iter().position(|layer| layer == l) { layers[i].clone() } else { save_layer(l)? };
                Ok((id.clone(), hash))
            })
            .collect::<Result<_>>()?;
        let snapshot = Snapshot {
            base: self.store(app, &archive::encode(&base)?)?,
            published: draft.published.clone(),
            layers,
            disabled: draft.disabled.clone(),
            settings: draft.settings.clone(),
            accepted,
            skipped: draft.skipped.clone(),
        };
        let mut pending = Pending {
            stamp: String::new(),
            attempt: String::new(),
            format: REVISION_FORMAT,
            expected: draft.expected.clone(),
            generation: draft.generation,
            snapshot,
            rollback: draft.rollback,
            events: vec![],
        };
        if path.try_exists()? {
            let previous = self.pending(app, &draft.id)?;
            let last = previous.events.last().context("Missing draft history.")?;
            ensure!(!previous.events.iter().any(|e| matches!(e.phase, Phase::Active | Phase::Reverted)), "Open another draft to change the active revision.");
            let same = previous.snapshot == pending.snapshot && previous.expected == draft.expected && previous.rollback == draft.rollback;
            let unchanged = same && previous.generation == draft.generation;
            let observed = draft.observed.token();
            ensure!((unchanged && observed.is_empty()) || (!observed.is_empty() && observed == previous.stamp), "The saved draft changed. Open it again.");
            if !checking && last.phase == Phase::Draft && unchanged && last.actor == actor {
                draft.observed.set(&previous.stamp);
                return Ok(previous);
            }
            // Each check gets a new attempt. Keep the save token for an
            // unchanged reply so cancelling the vote leaves it reviewable.
            if checking && same {
                pending.stamp = previous.stamp;
            }
            ensure!(!matches!(last.phase, Phase::Checking | Phase::Waiting | Phase::Ready), "Cancel the pending activation before editing this draft.");
            pending.events = previous.events;
        } else {
            ensure!(draft.observed.token().is_empty(), "This draft was discarded. Open a new draft.");
        }
        let event = |phase| Event { draft: draft.id.clone(), actor: actor.into(), at: now(), phase, revision: None };
        if pending.stamp.is_empty() {
            pending.stamp = Uuid::new_v4().to_string();
            pending.events.push(event(Phase::Draft));
        }
        if checking {
            pending.attempt = Uuid::new_v4().to_string();
            pending.events.push(event(Phase::Checking));
        }
        write_json(&path, &pending)?;
        draft.observed.set(&pending.stamp);
        Ok(pending)
    }

    /// A saved draft, ready for the app as it is installed now. The app
    /// keeps its revision while someone turns it off and on or trusts it,
    /// so a draft for that revision still fits.
    pub fn load(&self, app: &str, id: &str) -> Result<Draft> {
        let mut draft = self.saved_source(app, id, None)?;
        if let Some(live) = self.current(app)? {
            if draft.expected.as_ref() == Some(&live.revision) {
                draft.generation = live.generation;
            }
            draft.layer_origins = live.layer_origins;
        }
        Ok(draft)
    }

    pub(super) fn saved_source(&self, app: &str, id: &str, attempt: Option<&str>) -> Result<Draft> {
        let pending = self.read_pending(app, id)?;
        if let Some(attempt) = attempt {
            ensure!(pending.attempt == attempt && pending.events.last().is_some_and(|e| e.phase == Phase::Checking), "This check was canceled or superseded.");
        }
        let mut draft = self.unpack(app, pending.snapshot, false)?;
        draft.id = id.into();
        draft.observed.set(&pending.stamp);
        draft.expected = pending.expected;
        draft.generation = pending.generation;
        draft.rollback = pending.rollback;
        Ok(draft)
    }

    /// Publish an answer only if the saved copy that passed its checks
    /// is still current. The callback holds the registry lock and may
    /// write its answer, but must not start another registry operation.
    pub fn with_saved<T>(&self, draft: &Draft, publish: impl FnOnce() -> Result<T>) -> Result<T> {
        let app = &draft.base.manifest.id;
        let _lock = self.lock(app)?;
        let current = self.load(app, &draft.id)?;
        ensure!(current.saved_stamp() == draft.saved_stamp() && current == *draft, "The saved draft changed. Review it again before replying.");
        let live = self.check_current(app, current.expected.as_deref(), current.generation)?;
        ensure!(live.is_some_and(|receipt| receipt.enabled && receipt.installed), "Enable the app before publishing a reply.");
        publish()
    }

    pub fn discard(&self, app: &str, id: &str) -> Result<()> {
        self.remove_draft(app, id, None)
    }

    /// Check that the recorded edits still reproduce the saved text and
    /// settings. Disabling and enabling an app can change its generation
    /// without changing the source. Publication checks the generation again.
    pub fn replay_saved(&self, live: &Draft, id: &str, replay: impl FnOnce(Draft) -> Result<Draft>) -> Result<Draft> {
        let app = &live.base.manifest.id;
        let saved = self.load(app, id)?;
        let mut base = if saved.expected == live.expected {
            live.clone()
        } else {
            let revision = saved.expected.as_deref().context("This draft has no earlier revision.")?;
            self.unpack(app, self.read_revision(app, revision)?.snapshot, false)?
        };
        base.id.clone_from(&saved.id);
        base.expected.clone_from(&saved.expected);
        base.generation = saved.generation;
        ensure!(replay(base)? == saved, "Another editor changed the saved draft.");
        Ok(saved)
    }

    /// Discard the first save only if it has not changed during replay.
    pub fn discard_unchanged(&self, live: &Draft, id: &str, replay: impl FnOnce(Draft) -> Result<Draft>) -> Result<()> {
        let saved = self.replay_saved(live, id, replay)?;
        self.remove_draft(&live.base.manifest.id, id, Some(&saved.saved_stamp()))
    }

    fn remove_draft(&self, app: &str, id: &str, stamp: Option<&str>) -> Result<()> {
        let _lock = self.lock(app)?;
        let pending = self.pending(app, id)?;
        ensure!(!pending.events.iter().any(|e| matches!(e.phase, Phase::Active | Phase::Reverted)), "This draft is in the app history. Use undo.");
        if let Some(stamp) = stamp {
            // A later save can restore the original text. Check the number
            // of saves as well as the token observed before replay.
            ensure!(pending.stamp == stamp && pending.events.iter().filter(|e| e.phase == Phase::Draft).count() == 1, "Another editor saved this draft.");
        }
        let path = self.draft_path(app, id)?;
        fs::remove_file(&path)?;
        File::open(archive::parent(&path))?.sync_all()?;
        Ok(())
    }

    pub fn history(&self, app: &str) -> Result<Vec<Event>> {
        let path = self.app(app)?.join("drafts");
        let mut events = Vec::new();
        if path.try_exists()? {
            for entry in fs::read_dir(path)? {
                let path = entry?.path();
                if path.extension().is_some_and(|ext| ext == "json") {
                    let id = path.file_stem().and_then(|n| n.to_str()).context("Invalid draft name.")?;
                    events.extend(self.pending(app, id)?.events);
                }
            }
        }
        events.sort_by_key(|e| e.at);
        Ok(events)
    }
}

impl Registry {
    /// The editable copies are never read for launch. Leave a newer editor
    /// save alone even when the same layer was also edited in a preview.
    pub(super) fn mirror(&self, app: &str, live: Option<&Receipt>, next: &Snapshot) -> Result<()> {
        let before = if let Some(status) = live { self.read_revision(app, &status.revision)?.snapshot.layers } else { Vec::new() };
        if before == next.layers {
            return Ok(());
        }
        let read = |key: &str| -> Result<_> {
            let layer = Layer::from_files(self.files(app, key)?)?;
            Ok((layer.info.id.clone(), layer.source().to_owned()))
        };
        // Read a shared object once. Every incoming layer must be intact.
        // During repair a missing old object leaves its editor save alone.
        let mut sources = BTreeMap::new();
        for key in &next.layers {
            sources.insert(key, read(key)?);
        }
        for key in &before {
            if let std::collections::btree_map::Entry::Vacant(slot) = sources.entry(key)
                && let Ok(source) = read(key)
            {
                slot.insert(source);
            }
        }
        let index = |layers: &[String]| layers.iter().filter_map(|key| sources.get(key)).map(|(id, text)| (id.as_str(), text.as_str())).collect::<BTreeMap<_, _>>();
        let previous = index(&before);
        let current = index(&next.layers);
        let all: BTreeSet<_> = previous.keys().chain(current.keys()).copied().collect();
        for id in all {
            let path = self.layer_path(app, id)?;
            if path.try_exists()? {
                ensure!(path.symlink_metadata()?.is_file(), "Use a regular file for {}.", path.display());
                let saved = archive::read(&path, archive::MAX_SOURCE)?;
                let same = |source: &&str| saved == source.as_bytes();
                if current.get(id).is_some_and(same) || !previous.get(id).is_some_and(same) {
                    continue;
                }
                replace_saved(&path, &saved, current.get(id).map(|s| s.as_bytes()))?;
            } else if let Some(text) = current.get(id) {
                archive::write_new(&path, text.as_bytes())?;
            }
        }
        Ok(())
    }
}

/// The editor may rename its save into place after the registry reads the
/// old file. Compare the displaced file itself before throwing anything away.
fn replace_saved(path: &Path, expected: &[u8], next: Option<&[u8]>) -> Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    let dir = archive::parent(path);
    let name = path.file_name().context("Missing layer name.")?.to_string_lossy();
    let displaced = dir.join(format!("{name}.conflict-{}", Uuid::new_v4()));
    if let Some(next) = next {
        archive::write_new(&displaced, next)?;
        if let Err(error) = renameat_with(CWD, &displaced, CWD, path, RenameFlags::EXCHANGE) {
            let _ = fs::remove_file(&displaced);
            return Err(error.into());
        }
    } else {
        olo_files::file::rename_new(path, &displaced)?;
    }
    let folder = File::open(dir)?;
    folder.sync_all()?;
    ensure!(
        displaced.symlink_metadata()?.is_file() && archive::read(&displaced, archive::MAX_SOURCE).is_ok_and(|body| body == expected),
        "The editor saved {} during activation. Its file is at {}. Review both copies before trying again.",
        path.display(),
        displaced.display()
    );
    fs::remove_file(displaced)?;
    folder.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_editor_save_between_comparison_and_rename_survives_replace_and_remove() -> Result<()> {
        for replacement in [Some(&b"activated"[..]), None] {
            let tmp = tempfile::tempdir()?;
            let path = tmp.path().join("notes.otalk");
            fs::write(&path, b"initial")?;
            let expected = fs::read(&path)?;
            let editor = tmp.path().join("saving");
            fs::write(&editor, b"newer")?;
            fs::rename(editor, &path)?;
            let error = replace_saved(&path, &expected, replacement).unwrap_err();
            let conflict = fs::read_dir(tmp.path())?.flatten().find(|e| e.file_name().to_string_lossy().starts_with("notes.otalk.conflict-")).unwrap().path();
            assert!(error.to_string().contains(&*conflict.to_string_lossy()));
            assert_eq!(fs::read(conflict)?, b"newer");
        }
        Ok(())
    }
}

//! The kit removes its transient restore file before opening the next
//! window. Keep an authorized draft across a crash in that interval.

use std::{
    collections::BTreeMap,
    fs::{DirBuilder, File},
    io::{self, Write},
    os::unix::fs::DirBuilderExt,
    path::Path,
    sync::{Mutex, MutexGuard},
};

use crate::{Options, Snapshot, access::Denied, author};

/// The app's own window numbers survive a reload. Platform window IDs do not.
#[derive(Clone, Copy, serde::Deserialize, serde::Serialize)]
pub(crate) enum Owner {
    Document(u64),
    Author,
}

/// The private handoff remembers the type of window that owned this
/// position. It never answers a permission question or starts an agent.
#[derive(serde::Deserialize, serde::Serialize)]
pub(crate) enum Panel {
    Ask(author::Work),
    Update(Owner, crate::updates::Resume),
    Access(Owner),
}

impl Panel {
    pub fn for_app(&self, app: &str) -> bool {
        match self {
            Self::Ask(work) => work.app == app,
            Self::Update(_, update) => update.app == app,
            Self::Access(_) => true,
        }
    }
}

/// A looper can invalidate pending saves without waiting for disk I/O.
/// Only workers take the separate lock that covers file writes.
#[derive(Default)]
pub(crate) struct Protection {
    access: Mutex<Access>,
    writer: Mutex<()>,
}

#[derive(Default)]
struct Access {
    windows: BTreeMap<u64, WindowAccess>,
    changes: u64,
}

#[derive(Default)]
struct WindowAccess {
    epoch: u64,
    protected: bool,
    remove_draft: bool,
}

struct Handoff {
    window: Option<(u64, u64)>,
    data: String,
}

impl Protection {
    pub(crate) fn mark(&self, id: u64) {
        let mut access = self.access.lock().unwrap();
        access.windows.entry(id).or_default().protected = true;
        access.changes += 1;
    }

    pub(crate) fn epoch(&self, id: u64) -> u64 {
        self.access.lock().unwrap().windows.get(&id).map_or(0, |window| window.epoch)
    }

    /// Discard snapshots taken under the old grant. A new grant can
    /// allow fresh drafts unless the window has shown a protected field.
    pub(crate) fn revoke(&self, id: u64) {
        let mut access = self.access.lock().unwrap();
        access.windows.entry(id).or_default().epoch += 1;
        access.changes += 1;
    }

    pub(crate) fn after_disconnect(&self, id: u64) {
        let mut access = self.access.lock().unwrap();
        let window = access.windows.entry(id).or_default();
        window.epoch += 1;
        window.remove_draft = true;
        access.changes += 1;
    }

    pub(crate) fn take_removal(&self, id: u64) -> bool {
        self.access.lock().unwrap().windows.get_mut(&id).is_some_and(|w| std::mem::take(&mut w.remove_draft))
    }

    pub(crate) fn revoke_if_current(&self, id: u64, epoch: u64) -> bool {
        let mut access = self.access.lock().unwrap();
        let current = access.windows.entry(id).or_default();
        if current.protected || current.epoch != epoch {
            return false;
        }
        current.epoch += 1;
        access.changes += 1;
        true
    }

    pub(crate) fn permits(&self, id: u64, epoch: u64) -> bool {
        self.access.lock().unwrap().windows.get(&id).map_or(epoch == 0, |window| !window.protected && window.epoch == epoch)
    }

    pub(crate) fn writing(&self) -> MutexGuard<'_, ()> {
        self.writer.lock().unwrap()
    }

    fn encode(&self, windows: &[Handoff]) -> Option<String> {
        // A window can lose access during a later window's check or
        // during serialization. Keep JSON work off the looper's lock.
        loop {
            let before = self.access.lock().unwrap().changes;
            let public: Vec<_> = windows.iter().filter(|item| item.window.is_none_or(|(id, epoch)| self.permits(id, epoch))).map(|item| &item.data).collect();
            let encoded = serde_json::to_string(&public).ok()?;
            if self.access.lock().unwrap().changes == before {
                return Some(encoded);
            }
        }
    }
}

pub(crate) fn replace(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let folder = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    DirBuilder::new().recursive(true).mode(0o700).create(folder)?;
    if !folder.symlink_metadata()?.is_dir() {
        return Err(io::Error::other("Choose a folder for window drafts."));
    }
    let directory = File::open(folder)?;
    let mut file = tempfile::NamedTempFile::new_in(folder)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    directory.sync_all()?;
    if let Some(parent) = folder.parent() {
        File::open(parent)?.sync_all()?;
    }
    Ok(())
}

impl Options {
    /// Runs on the kit's upgrade thread after each looper has supplied its
    /// snapshot. A full profile must not break the separate kit handoff.
    pub(crate) fn handoff(&self, windows: Vec<String>) -> Option<String> {
        if self.private || self.preview {
            return None;
        }
        let mut ready = Vec::with_capacity(windows.len());
        for data in windows {
            let Ok(mut saved) = serde_json::from_str::<Snapshot>(&data) else {
                if self
                    .authoring
                    .as_ref()
                    .is_some_and(|(_, id)| serde_json::from_str::<author::Work>(&data).is_ok_and(|work| work.app == *id) || serde_json::from_str::<Panel>(&data).is_ok_and(|panel| panel.for_app(id)))
                {
                    ready.push(Handoff { window: None, data });
                }
                continue;
            };
            if saved.app != self.app_id || saved.version != 1 || !self.protection.permits(saved.window, saved.access_epoch) {
                continue;
            }
            if let Some(denial) = Denied::check(self.access.as_deref(), saved.revision.as_deref().unwrap_or_default()) {
                if denial.confirmed() {
                    self.forget_if_current(saved.window, saved.access_epoch);
                }
                continue;
            }
            // If protection starts during a save, its removal waits for
            // the save to finish. If removal won, never recreate the file.
            let _guard = self.draft_writer(saved.window);
            if !self.protection.permits(saved.window, saved.access_epoch) {
                continue;
            }
            if let Some(path) = self.draft_path(saved.window) {
                // The private kit handoff keeps the document. A later
                // launch restores only the app's public toolbar settings.
                let draft;
                let bytes = if self.foundation.workspace().is_some() {
                    saved.native = serde_json::Value::Null;
                    draft = serde_json::to_vec(&saved).ok()?;
                    draft.as_slice()
                } else if saved.native.get("models").is_some() || saved.native.get("modelGrants").is_some() {
                    if let Some(native) = saved.native.as_object_mut() {
                        native.remove("models");
                        native.remove("modelGrants");
                    }
                    draft = serde_json::to_vec(&saved).ok()?;
                    draft.as_slice()
                } else {
                    data.as_bytes()
                };
                if let Err(error) = replace(&path, bytes) {
                    eprintln!("Could not save the window draft before restart. {error}");
                }
            }
            ready.push(Handoff { window: Some((saved.window, saved.access_epoch)), data });
        }
        let handoff = self.protection.encode(&ready)?;
        if self.foundation == crate::Foundation::Rex {
            let windows = serde_json::from_str(&handoff).ok()?;
            serde_json::to_string(&olo_rex::HostedRex::handoff(windows)).ok()
        } else {
            Some(handoff)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    use super::*;
    use crate::{AccessRequest, Desktop};

    fn desktop() -> Desktop {
        Desktop::new::<otalk_sandbox::Runtime>("specimen", "Sample", || unreachable!())
    }

    fn draft(id: u64) -> String {
        serde_json::json!({
            "app":"specimen","window":id,"version":1,"revision":"a",
            "size":[400, 300],"state":{"note":"Dock 18"},"inputs":{},"scroll":{}
        })
        .to_string()
    }

    #[test]
    fn protection_during_handoff_withholds_both_earlier_and_pending_drafts() -> anyhow::Result<()> {
        use std::sync::{Barrier, atomic::AtomicUsize};

        let dir = tempfile::tempdir()?;
        let pause = Arc::new(Barrier::new(2));
        let check = pause.clone();
        let calls = AtomicUsize::new(0);
        let app = desktop()
            .drafts(dir.path())
            .access_check(move || {
                if calls.fetch_add(1, Ordering::Relaxed) == 1 {
                    check.wait();
                    check.wait();
                }
                Ok(None)
            })
            .options;
        std::thread::scope(|threads| -> anyhow::Result<()> {
            let restart = threads.spawn(|| app.handoff(vec![draft(1), draft(2), draft(3)]));
            pause.wait();
            // Window 1 has been saved. Window 2 is awaiting its access check.
            for id in [1, 2] {
                app.protection.mark(id);
            }
            let removed = app.protect(1).and(app.protect(2));
            pause.wait();
            removed?;
            let carried = restart.join().unwrap().unwrap();
            assert_eq!(serde_json::from_str::<Vec<String>>(&carried)?, [draft(3)]);
            for id in [1, 2] {
                assert!(!app.draft_path(id).unwrap().try_exists()?);
            }
            assert_eq!(std::fs::read_to_string(app.draft_path(3).unwrap())?, draft(3));
            Ok(())
        })
    }

    #[test]
    fn a_late_disconnected_cleanup_cannot_remove_a_fresh_window_draft() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let app = Arc::new(desktop().drafts(dir.path()).options);
        let path = app.draft_path(1).unwrap();
        replace(&path, draft(1).as_bytes())?;
        let cleanup = app.after_disconnect(1);
        // A newly authorized revision has opened before the old job runs.
        let mut saved: serde_json::Value = serde_json::from_str(&draft(1))?;
        saved["access_epoch"] = app.protection.epoch(1).into();
        saved["state"]["note"] = "Authorized after reconnect".into();
        let fresh = saved.to_string();
        app.handoff(vec![fresh.clone()]).unwrap();
        cleanup();
        assert_eq!(std::fs::read_to_string(&path)?, fresh);
        let carried = app.handoff(vec![fresh.clone()]).unwrap();
        assert_eq!(serde_json::from_str::<Vec<String>>(&carried)?, [fresh]);
        assert_eq!(app.handoff(vec![draft(1)]).as_deref(), Some("[]"));
        Ok(())
    }

    #[test]
    fn accepted_denial_during_handoff_rejects_stale_drafts_and_allows_fresh_ones() -> anyhow::Result<()> {
        use std::sync::{Barrier, atomic::AtomicUsize};

        let dir = tempfile::tempdir()?;
        let pause = Arc::new(Barrier::new(2));
        let check = pause.clone();
        let calls = AtomicUsize::new(0);
        let app = desktop()
            .drafts(dir.path())
            .access_check(move || match calls.fetch_add(1, Ordering::Relaxed) {
                1 => {
                    check.wait();
                    check.wait();
                    Ok(None)
                }
                2 => Ok(Some(AccessRequest { operation: "read".into(), reason: "Expired".into() })),
                _ => Ok(None),
            })
            .options;
        let carried = std::thread::scope(|threads| {
            let restart = threads.spawn(|| app.handoff(vec![draft(1), draft(2), draft(3)]));
            pause.wait();
            // The staged revision was accepted while the old access check
            // for window 2 was pending. Window 1 was already saved.
            let denial = Denied::check(app.access.as_deref(), "b").unwrap();
            for id in [1, 2] {
                app.forget_denied(id, false, &denial);
            }
            pause.wait();
            restart.join().unwrap().unwrap()
        });
        assert_eq!(serde_json::from_str::<Vec<String>>(&carried)?, [draft(3)]);
        for id in [1, 2] {
            assert!(!app.draft_path(id).unwrap().try_exists()?);
        }

        let mut fresh: serde_json::Value = serde_json::from_str(&draft(2))?;
        fresh["access_epoch"] = 1.into();
        fresh["state"]["note"] = "Dock 19".into();
        let fresh = fresh.to_string();
        let carried = app.handoff(vec![fresh.clone()]).unwrap();
        assert_eq!(serde_json::from_str::<Vec<String>>(&carried)?, std::slice::from_ref(&fresh));
        assert_eq!(std::fs::read_to_string(app.draft_path(2).unwrap())?, fresh);
        assert_eq!(app.handoff(vec![draft(2)]).as_deref(), Some("[]"));
        app.forget_if_current(2, 0);
        assert_eq!(std::fs::read_to_string(app.draft_path(2).unwrap())?, fresh);
        Ok(())
    }

    #[test]
    fn revocation_never_reopens_a_protected_window_for_saving() {
        let protection = Protection::default();
        protection.revoke(1);
        let epoch = protection.epoch(1);
        assert!(protection.permits(1, epoch));
        protection.mark(1);
        protection.revoke(1);
        assert!(!protection.permits(1, epoch));
        assert!(!protection.permits(1, protection.epoch(1)));
        assert!(protection.permits(2, 0));
    }

    #[test]
    fn both_drafts_survive_claiming_the_transient_handoff() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let folder = dir.path().join("drafts");
        let allowed = Arc::new(AtomicBool::new(true));
        let gate = allowed.clone();
        let app = desktop().drafts(&folder).access_check(move || Ok((!gate.load(Ordering::Acquire)).then(|| AccessRequest { operation: "read".into(), reason: "Expired".into() }))).options;
        let path = app.draft_path(1).unwrap();
        replace(&path, b"Dock 17")?;
        let windows = vec![draft(1), draft(2)];
        let carried = app.handoff(windows.clone()).unwrap();
        assert_eq!(serde_json::from_str::<Vec<String>>(&carried)?, windows);
        drop(carried);
        for id in [1, 2] {
            assert_eq!(std::fs::read_to_string(app.draft_path(id).unwrap())?, draft(id));
        }
        allowed.store(false, Ordering::Release);
        assert_eq!(app.handoff(windows).as_deref(), Some("[]"));
        assert_eq!(std::fs::read_dir(folder)?.count(), 0);
        Ok(())
    }

    #[test]
    fn a_disconnected_service_withholds_the_new_draft_and_keeps_the_previous_copy() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let app = desktop().drafts(dir.path()).access_check(|| anyhow::bail!("Service disconnected.")).options;
        let path = app.draft_path(1).unwrap();
        let prior = draft(1).replace("Dock 18", "Dock 17");
        replace(&path, prior.as_bytes())?;
        assert_eq!(app.handoff(vec![draft(1)]).as_deref(), Some("[]"));
        assert_eq!(std::fs::read_to_string(path)?, prior);
        Ok(())
    }

    #[test]
    fn failure_to_write_a_draft_keeps_the_kit_handoff_and_protected_windows_keep_neither() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let folder = dir.path().join("drafts");
        for app in [desktop().private(true), desktop().preview()] {
            assert!(app.drafts(&folder).options.handoff(vec![draft(1)]).is_none());
            assert!(!folder.try_exists()?);
        }
        std::fs::write(&folder, "Occupied")?;
        let carried = desktop().drafts(&folder).options.handoff(vec![draft(1)]).unwrap();
        assert_eq!(serde_json::from_str::<Vec<String>>(&carried)?, vec![draft(1)]);
        assert_eq!(std::fs::read_to_string(folder)?, "Occupied");
        Ok(())
    }
}

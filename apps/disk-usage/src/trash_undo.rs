//! DiskUsage remembers the entry and its record so Undo can refuse a reused name.

use std::{
    fs::{self, File},
    io,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

use super::{NodeId, scan::Identity};
use olo_xdg::{file::rename_new, trash};

#[derive(Clone, Debug)]
pub struct Entry {
    pub(super) id: NodeId,
    identity: Identity,
    receipt: trash::Receipt,
}

fn check(stop: &AtomicBool) -> io::Result<()> {
    if stop.load(Ordering::Relaxed) { Err(io::ErrorKind::Interrupted.into()) } else { Ok(()) }
}

impl Entry {
    pub(super) fn record(id: NodeId, path: &Path, identity: Identity, stop: &AtomicBool) -> io::Result<Self> {
        let receipt = trash::move_to_trash_recorded(
            &trash::trash_dir(),
            path,
            path,
            || check(stop),
            |from, to| {
                let held = File::options().read(true).custom_flags(libc::O_PATH | libc::O_NOFOLLOW).open(from)?;
                if Identity::of(&held.metadata()?) != identity {
                    return Err(io::Error::from_raw_os_error(libc::ESTALE).into());
                }
                check(stop)?;
                rename_new(from, to)?;
                Ok(held)
            },
        )?;
        Ok(Self { id, identity, receipt })
    }

    pub(super) fn name(&self) -> String {
        self.receipt.origin.file_name().unwrap_or_default().to_string_lossy().into_owned()
    }

    fn claim(&self) -> io::Result<trash::Claim> {
        let claim = self.receipt.claim_after_link_rename()?.ok_or_else(|| io::Error::from_raw_os_error(libc::ESTALE))?;
        self.identity.verify(&self.receipt.at)?;
        Ok(claim)
    }

    pub(super) fn restore(&self, claim: trash::Claim, stop: &AtomicBool) -> io::Result<PathBuf> {
        let origin = claim.origin();
        let dir = origin.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let name = origin.file_name().ok_or(io::ErrorKind::InvalidInput)?;
        check(stop)?;
        fs::create_dir_all(dir)?;
        let to = trash::move_into_free(dir, name, &self.receipt.at, |from, to| {
            check(stop)?;
            self.identity.verify(from)?;
            rename_new(from, to)?;
            Ok(())
        })?;
        claim.done();
        Ok(to)
    }
}

pub struct Restored {
    pub(super) back: Vec<(NodeId, PathBuf)>,
    pub(super) failed: Vec<(String, String)>,
    pub(super) retry: Vec<Entry>,
}

pub(super) fn run(items: Vec<Entry>, stop: &AtomicBool, mut restore: impl FnMut(&Entry, trash::Claim, &AtomicBool) -> io::Result<PathBuf>) -> Restored {
    let (mut back, mut failed, mut retry) = (Vec::new(), Vec::new(), Vec::new());
    for item in items {
        if stop.load(Ordering::Relaxed) {
            retry.push(item);
            continue;
        }
        match item.claim().and_then(|held| restore(&item, held, stop)) {
            Ok(to) => back.push((item.id, to)),
            Err(e) if e.raw_os_error() == Some(libc::ESTALE) => failed.push((item.name(), olo_kit::words::tr("it changed since the scan").into())),
            Err(e) => {
                if e.kind() != io::ErrorKind::Interrupted || !stop.load(Ordering::Relaxed) {
                    failed.push((item.name(), e.to_string()));
                }
                retry.push(item);
            }
        }
    }
    Restored { back, failed, retry }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The publisher creates an inert file in a private slot. There is no
    // source to move and no worker calls restore() or removes a record.
    fn fixture(root: &Path, id: NodeId) -> Entry {
        pair(root, id, None)
    }

    fn pair(root: &Path, id: NodeId, sibling: Option<&Path>) -> Entry {
        let dir = root.join(format!("pair-{id}"));
        let origin = root.join(format!("source-{id}")).join("report");
        assert!(dir.starts_with(root) && origin.starts_with(root) && !origin.exists());
        let receipt = trash::move_to_trash_recorded(
            &dir,
            &origin,
            &origin,
            || Ok(()),
            |from, to| {
                assert_eq!(from, origin);
                assert!(!from.exists() && to.starts_with(dir.join("files")));
                let file = File::options().create_new(true).write(true).open(to)?;
                if let Some(other) = sibling {
                    assert!(other.starts_with(root));
                    fs::hard_link(to, other)?;
                }
                Ok(file)
            },
        )
        .unwrap();
        assert!(receipt.at.starts_with(root) && !origin.exists());
        let (reported, info) = trash::trash_origin(&receipt.at).unwrap();
        assert!(info.starts_with(dir.join("info")));
        assert_eq!(reported, origin);
        let identity = Identity::of(&fs::symlink_metadata(&receipt.at).unwrap());
        Entry { id, identity, receipt }
    }

    #[test]
    fn undo_refuses_a_different_entry_or_record_before_any_destination_work() {
        let dir = crate::test_dir::new("disk-undo-");
        let original = fixture(dir.path(), 1);
        let replacement = fixture(dir.path(), 2);
        // Point the saved lookup at a different pair with the same leaf name.
        let mut reused = original.clone();
        reused.receipt.at = replacement.receipt.at.clone();
        let mut changed_origin = original.clone();
        changed_origin.receipt.origin = replacement.receipt.origin.clone();
        let mut wrong_entry = original;
        wrong_entry.identity = replacement.identity;
        let result = run(vec![reused, changed_origin, wrong_entry], &AtomicBool::new(false), |_, _, _| panic!("Undo accepted a different item"));
        let Restored { back, failed, retry } = result;
        assert_eq!(failed.len(), 3);
        assert!(back.is_empty() && retry.is_empty());
    }

    #[test]
    fn undo_keeps_busy_and_cancelled_items_but_only_redoes_the_completed_one() {
        let dir = crate::test_dir::new("disk-undo-");
        let items = (1..=3).map(|id| fixture(dir.path(), id)).collect();
        let stopped = AtomicBool::new(false);
        let result = run(items, &stopped, |item, claim, stop| {
            assert_eq!(claim.origin(), item.receipt.origin);
            match item.id {
                1 => Err(io::ErrorKind::WouldBlock.into()),
                2 => {
                    stop.store(true, Ordering::Relaxed);
                    Ok(claim.origin().to_owned())
                }
                _ => panic!("Undo continued after Stop"),
            }
        });
        let Restored { back, failed, retry } = result;
        assert_eq!(back.iter().map(|(id, _)| *id).collect::<Vec<_>>(), [2]);
        assert_eq!(failed.len(), 1);
        assert_eq!(retry.iter().map(|entry| entry.id).collect::<Vec<_>>(), [1, 3]);
    }

    #[test]
    fn a_last_check_failure_cannot_leave_a_stale_item_for_the_next_undo() {
        let dir = crate::test_dir::new("disk-undo-");
        let items = vec![fixture(dir.path(), 1)];
        let result = run(items, &AtomicBool::new(false), |_, _, _| Err(io::Error::from_raw_os_error(libc::ESTALE)));
        assert_eq!(result.failed.len(), 1);
        assert!(result.back.is_empty() && result.retry.is_empty());
    }

    #[test]
    fn undo_accepts_a_hard_link_after_a_ctime_change_but_refuses_an_edit() {
        use std::os::unix::fs::MetadataExt;
        let scratch = crate::test_dir::new("disk-undo-links-");
        let other = scratch.path().join("second-name");
        let entry = pair(scratch.path(), 1, Some(&other));
        let before = fs::symlink_metadata(&other).unwrap();
        assert_eq!(before.nlink(), 2);
        assert!(entry.claim().is_ok());

        // Setting the existing permissions updates ctime, as a rename of the
        // sibling does, without moving either entry or changing the file.
        fs::set_permissions(&other, before.permissions()).unwrap();
        let after = fs::symlink_metadata(&other).unwrap();
        assert_eq!(after.modified().unwrap(), before.modified().unwrap());
        let changed = (before.ctime(), before.ctime_nsec()) != (after.ctime(), after.ctime_nsec());
        assert_eq!(entry.receipt.claim().unwrap().is_none(), changed);
        if !changed || before.created().is_ok() {
            assert_eq!(entry.claim().unwrap().origin(), entry.receipt.origin);
        } else {
            assert!(entry.claim().is_err());
        }
        fs::write(&other, b"changed").unwrap();
        assert!(entry.claim().is_err());
    }
}

//! The observer sees the profile at the start of checking, again after
//! saving, and finally at commit. Use a separate process for this observer.

use anyhow::Result;
use otalk_package::{LiveInputs, Package, Phase, Registry, observe_live_inputs};
use otalk_tools::{activate, activate_measured, activate_reviewed};
use std::sync::atomic::{AtomicUsize, Ordering};

#[test]
fn only_an_unchanged_saved_draft_can_use_the_parallel_check() -> Result<()> {
    static READS: AtomicUsize = AtomicUsize::new(0);
    static CHANGE: AtomicUsize = AtomicUsize::new(usize::MAX);
    let dir = tempfile::tempdir()?;
    let reg = Registry::new(dir.path());
    observe_live_inputs(|root, _| {
        // The observer may also need access to the registry.
        std::fs::File::open(root)?.try_lock()?;
        let n = READS.fetch_add(1, Ordering::SeqCst);
        let mut state = LiveInputs::default();
        if n >= CHANGE.load(Ordering::SeqCst) {
            state.grants = "revoked".into();
        }
        Ok(state)
    });
    let create = reg.propose(Package::create("report", "Report", "local")?)?;
    assert!(!create.can_check_during_save());
    let initial = activate(&reg, &create, "install")?;
    assert_eq!(READS.load(Ordering::SeqCst), 2);
    assert!(!reg.base("report")?.can_check_during_save());

    let mut draft = reg.edit("report")?;
    assert!(draft.can_check_during_save());
    draft.base.manifest.name = "Daily report".into();
    let mut imported = draft.clone();
    imported.base.manifest.dependencies.insert("supplies".into(), 1);
    assert!(!imported.can_check_during_save());

    // A grant expires during the save. Even if it expires later, after
    // the proposed revision is ready, the final comparison still rejects it.
    for change in [1, 2] {
        READS.store(0, Ordering::SeqCst);
        CHANGE.store(change, Ordering::SeqCst);
        let reservations = AtomicUsize::new(0);
        let err = activate_reviewed(&reg, &draft, "edit", |_| {
            reservations.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
        .unwrap_err();
        assert!(err.to_string().contains("grants changed"), "{err}");
        assert_eq!(reservations.load(Ordering::SeqCst), change - 1);
        assert_eq!(reg.status("report")?, initial);
        assert_eq!(reg.history("report")?.last().unwrap().phase, Phase::Rejected);
        assert_eq!(reg.load("report", &draft.id)?, draft);
    }

    CHANGE.store(usize::MAX, Ordering::SeqCst);
    let (accepted, times) = activate_measured(&reg, &draft, "edit")?;
    assert_eq!(accepted.name, "Daily report");
    assert!(times.save_overlap_us <= times.check_us);
    assert!(!reg.rollback("report")?.can_check_during_save());

    // A compile error still leaves an editable, rejected draft on disk.
    let mut broken = reg.edit("report")?;
    broken.base.files.insert("app.otalk".into(), b"app Report {".to_vec());
    assert!(activate(&reg, &broken, "edit").is_err());
    assert_eq!(reg.load("report", &broken.id)?, broken);
    assert_eq!(reg.history("report")?.last().unwrap().phase, Phase::Rejected);
    assert_eq!(reg.status("report")?, accepted);

    let mut winner = reg.edit("report")?;
    reg.save(&winner, "other editor")?;
    let mut stale = winner.clone();
    winner.base.manifest.name = "Second save".into();
    reg.save(&winner, "other editor")?;
    stale.base.manifest.name = "Older save".into();
    assert!(activate(&reg, &stale, "edit").is_err());
    assert_eq!(reg.load("report", &winner.id)?, winner);
    assert_eq!(reg.status("report")?, accepted);
    Ok(())
}

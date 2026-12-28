//! The host installs its observer once, so this integration test has a
//! separate process from the tests of standalone callers.

use anyhow::{Result, ensure};
use otalk_package::{Candidate, Effective, LiveInputs, Package, Phase, Proof, Registry, coordinate_activation, observe_live_inputs};
use std::{
    fs::{self, File},
    path::Path,
    sync::atomic::{AtomicUsize, Ordering},
};

static READS: AtomicUsize = AtomicUsize::new(0);

fn observe(root: &Path, app: &str) -> Result<LiveInputs> {
    READS.fetch_add(1, Ordering::Relaxed);
    ensure!(app == "counter", "Unexpected app");
    // A broker can need the registry while serving this request.
    let lock = File::open(root)?;
    lock.try_lock()?;
    Ok(serde_json::from_slice(&fs::read(root.join(".broker"))?)?)
}

fn coordinate(root: &Path, candidate: &Candidate) -> Result<otalk_package::Finish> {
    File::open(root)?.try_lock()?;
    let registry = Registry::new(root);
    let status = registry.history(&candidate.receipt().id)?.pop().unwrap();
    assert_eq!(status.phase, Phase::Waiting);
    assert_eq!(status.draft, candidate.draft_id());
    match fs::read_to_string(root.join(".window")).as_deref() {
        Ok("cancel") => registry.cancel(candidate)?,
        Ok("edit") => fs::write(root.join(".broker"), serde_json::to_vec(&LiveInputs { records: "5".into(), ..candidate.inputs().clone() })?)?,
        Ok("closed") => anyhow::bail!("Window closed during activation."),
        _ => {}
    }
    let root = root.to_owned();
    Ok(Box::new(move |success| {
        let lock = File::open(&root).unwrap();
        lock.try_lock().expect("the registry lock should have been released");
        fs::write(root.join(".decision"), success.to_string())?;
        Ok(())
    }))
}

fn checked(source: &Effective) -> Result<Proof> {
    let mut proof = Proof::new(&source.compile(&[])?);
    proof.inputs.grants = "client".into();
    Ok(proof)
}

#[test]
fn broker_inputs_override_the_client_and_fail_closed_before_and_after_checks() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let reg = Registry::new(tmp.path());
    let path = tmp.path().join(".broker");
    observe_live_inputs(observe);
    coordinate_activation(coordinate);
    let install = reg.propose(Package::create("counter", "Counter", "workshop")?)?;
    assert!(reg.activate(&install, "person", |_| panic!("The missing broker should prevent checks.")).is_err());
    assert_eq!(reg.history("counter")?.last().unwrap().phase, Phase::Rejected);
    let initial = LiveInputs { schema: "counter-1".into(), records: "4".into(), grants: "read".into() };
    fs::write(&path, serde_json::to_vec(&initial)?)?;
    assert_eq!(reg.observe("counter")?.as_ref(), Some(&initial));
    let live = reg.activate(&install, "person", checked)?;
    let decision = tmp.path().join(".decision");
    assert_eq!(fs::read_to_string(&decision)?, "true");
    let mut edit = reg.edit("counter")?;
    edit.base.files.insert("spec.md".into(), b"# Counter\nCount presses.".to_vec());
    let cached = checked(&edit.effective()?)?;
    let changed = LiveInputs { grants: "withdrawn".into(), ..initial.clone() };
    let reads = READS.load(Ordering::Relaxed);
    let candidate = reg.prepare_with_inputs(&edit, "agent", |_, snapshot| {
        File::open(tmp.path())?.try_lock()?;
        assert_eq!(snapshot, Some(&initial));
        fs::write(&path, serde_json::to_vec(&changed)?)?;
        Ok(cached.clone())
    })?;
    assert_eq!(READS.load(Ordering::Relaxed), reads + 1);
    assert_eq!(candidate.inputs(), &initial);
    assert!(reg.commit(&candidate, &initial).is_err());
    assert_eq!(READS.load(Ordering::Relaxed), reads + 2);
    assert_eq!(reg.status("counter")?, live);
    assert_eq!(reg.history("counter")?.last().unwrap().phase, Phase::Rejected);

    let window = tmp.path().join(".window");
    for (action, expected) in [("cancel", Phase::Cancelled), ("edit", Phase::Rejected), ("closed", Phase::Rejected)] {
        fs::write(&window, action)?;
        fs::remove_file(&decision)?;
        let candidate = reg.prepare_with_inputs(&edit, "agent", |_, snapshot| {
            if action == "edit" {
                assert_eq!(snapshot, Some(&changed));
            }
            Ok(cached.clone())
        })?;
        assert!(reg.commit(&candidate, candidate.inputs()).is_err());
        assert_eq!(reg.history("counter")?.last().unwrap().phase, expected);
        assert_eq!(reg.status("counter")?, live);
        if action == "closed" {
            assert!(!decision.exists());
            fs::write(&decision, "closed")?;
        } else {
            assert_eq!(fs::read_to_string(&decision)?, "false");
        }
    }
    fs::remove_file(&window)?;
    let candidate = reg.prepare(&edit, "agent", checked)?;
    fs::remove_file(&path)?;
    assert!(reg.commit(&candidate, candidate.inputs()).is_err());
    assert_eq!(reg.status("counter")?, live);
    assert_eq!(reg.history("counter")?.last().unwrap().phase, Phase::Rejected);
    Ok(())
}

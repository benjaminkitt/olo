//! Reproduce what a synchronous first-frame coordinator can do before
//! returning control to an editor or its retry journal.

use std::{fs, path::Path};

use anyhow::Result;
use otalk_package::{Candidate, Effective, Package, Proof, Registry, coordinate_activation};

fn checked(effective: &Effective) -> Result<Proof> {
    Ok(Proof::new(&effective.compile(&[])?))
}

fn render(root: &Path, candidate: &Candidate) -> Result<otalk_package::Finish> {
    let choice = root.join(".render");
    let registry = Registry::new(root);
    let app = candidate.receipt().id.clone();
    let revision = candidate.receipt().revision.clone();
    Ok(Box::new(move |published| {
        assert!(published);
        match fs::read_to_string(&choice).as_deref() {
            Ok("uncertain") => anyhow::bail!("The windows could not record a decision."),
            Ok("revert") => {
                registry.rendered(&app, &revision, false).unwrap();
            }
            Ok("suspend") => {
                registry.enable(&app, false).unwrap();
            }
            Ok("replace") => {
                fs::remove_file(choice).unwrap();
                let mut newer = registry.edit(&app).unwrap();
                newer.base.files.insert("catalogs/other.json".into(), b"{}".to_vec());
                registry.activate(&newer, "other editor", checked).unwrap();
            }
            _ => {
                registry.rendered(&app, &revision, true).unwrap();
            }
        }
        Ok(())
    }))
}

#[test]
fn editor_receives_the_outcome_after_other_windows_report_the_first_frame() -> Result<()> {
    coordinate_activation(render);
    let tmp = tempfile::tempdir()?;
    let registry = Registry::new(tmp.path());
    let initial = registry.propose(Package::create("counter", "Counter", "workshop")?)?;
    let first = registry.activate(&initial, "person", checked)?;
    for action in ["revert", "suspend", "replace", "uncertain"] {
        fs::write(tmp.path().join(".render"), action)?;
        let mut draft = registry.edit("counter")?;
        draft.base.files.insert(format!("catalogs/{action}.json"), b"{}".to_vec());
        let candidate = registry.prepare(&draft, "person", checked)?;
        let error = registry.commit(&candidate, candidate.inputs()).unwrap_err();
        let current = registry.status("counter")?;
        match action {
            "uncertain" => {
                assert_eq!(current.revision, candidate.receipt().revision);
                assert!(error.to_string().contains("record a decision"));
            }
            "revert" => assert_eq!(current.revision, first.revision),
            "suspend" => {
                assert!(!current.enabled);
                registry.enable("counter", true)?;
            }
            _ => assert_ne!(current.revision, candidate.receipt().revision),
        }
    }
    assert_eq!(first.working.as_ref(), Some(&first.revision));
    Ok(())
}

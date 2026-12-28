//! The broker observer belongs to this test process. It never contacts a running desktop.

use otalk_package::{LiveInputs, Package, Registry, observe_live_inputs};
use otalk_tools::{activate, validate};
use std::fs;

#[test]
fn first_install_and_changed_authority_always_run_the_full_suite() -> anyhow::Result<()> {
    let profile = tempfile::tempdir()?;
    let write = |key: &str, value: &str| fs::write(profile.path().join(key), value);
    write("schema", "1")?;
    write("grants", "1")?;
    write("records", "1")?;
    observe_live_inputs(|root, _| {
        Ok(LiveInputs { schema: fs::read_to_string(root.join("schema"))?, grants: fs::read_to_string(root.join("grants"))?, records: fs::read_to_string(root.join("records"))? })
    });
    let registry = Registry::new(profile.path());
    let create = registry.propose(Package::create("report", "Report", "local")?)?;
    let verify = |draft: &otalk_package::Draft, cached: bool| -> anyhow::Result<()> {
        let checked = validate(&registry, draft)?;
        assert!(checked.report.passed());
        assert_eq!(checked.report.evidence.len(), 2);
        assert_eq!(checked.report.cached, cached);
        Ok(())
    };
    verify(&create, false)?;
    verify(&create, false)?;
    activate(&registry, &create, "install")?;
    let mut live = registry.edit("report")?;
    verify(&live, true)?;
    write("records", "2")?;
    verify(&live, true)?;
    write("schema", "2")?;
    verify(&live, false)?;
    verify(&live, true)?;
    write("grants", "2")?;
    verify(&live, false)?;
    live.base.manifest.access.push("Project read".into());
    verify(&live, false)?;
    Ok(())
}

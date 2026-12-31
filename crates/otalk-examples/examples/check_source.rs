//! Check an editable standalone OTalk package and any personal layers
//! without compiling the desktop or installing into a profile.
use std::{env, path::PathBuf, sync::Arc};

use anyhow::{Result, ensure};
use otalk_check::Runner;
use otalk_lang::{SourceIndex, SourceMap};
use otalk_package::{Layer, Package};

fn main() -> Result<()> {
    let mut args = env::args_os().skip(1).map(PathBuf::from);
    let Some(folder) = args.next() else { anyhow::bail!("Choose an app folder followed by any layer files.") };
    let package = Package::open(folder)?;
    ensure!(args.len() <= otalk_package::MAX_FILES, "Too many enabled layers.");
    let mut room = otalk_package::MAX_BYTES * 2;
    let mut layers = Vec::new();
    for path in args {
        let layer = Layer::open(path)?;
        let bytes = layer.source().len() + layer.assets.values().map(Vec::len).sum::<usize>();
        ensure!(bytes <= room, "The layers exceed the package limit.");
        room -= bytes;
        layers.push(layer);
    }
    let effective = package.effective(&layers)?;
    let program = Arc::new(effective.compile(&[])?);
    let map = SourceMap::new(&package.manifest.id, "check", &program.source, program.ends);
    let index = SourceIndex::new(&program, &map);
    let diagnostics = index.validate(&effective.spec);
    ensure!(diagnostics.is_empty(), "{diagnostics:#?}");
    let report = Runner::default().run(program, &Default::default());
    let failures = report.evidence.iter().filter(|e| e.status != otalk_check::Status::Passed).collect::<Vec<_>>();
    ensure!(report.passed(), "{} checks failed. {:?} {failures:#?}", failures.len(), report.issue);
    println!("{} passed {} checks.", package.manifest.id, report.evidence.len());
    Ok(())
}

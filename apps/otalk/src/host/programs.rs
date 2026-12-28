//! Ordinary windows can share a compiled program. Each checks its own
//! layers and opens a separate worker and data connection.

use std::sync::{
    Arc, Weak,
    atomic::{AtomicBool, Ordering},
};

use anyhow::{Result, ensure};
use olo_sync::Mutex;
use otalk_lang::{Interface, Program};
use otalk_package::Effective;

#[derive(Default)]
pub(super) struct Programs(Mutex<Option<Revision>>);

struct Revision {
    id: String,
    compiled: Arc<Mutex<Compiled>>,
}

#[derive(Default)]
struct Compiled {
    opening: Option<Arc<Program>>,
    live: Weak<Program>,
}

impl Programs {
    pub(super) fn new(revision: Option<&str>, program: Arc<Program>) -> Self {
        // The first window takes the program used to choose its size.
        // The compiler lists every direct import in Program.dependencies.
        let first = revision.filter(|_| program.dependencies.is_empty()).map(|id| {
            let compiled = Compiled { live: Arc::downgrade(&program), opening: Some(program) };
            Revision { id: id.into(), compiled: Arc::new(Mutex::new(compiled)) }
        });
        Self(Mutex::new(first))
    }

    fn for_revision(&self, revision: &str) -> Arc<Mutex<Compiled>> {
        let mut current = self.0.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(slot) = &*current
            && slot.id == revision
        {
            return slot.compiled.clone();
        }
        let compiled = Arc::new(Mutex::new(Compiled::default()));
        let retired = current.replace(Revision { id: revision.into(), compiled: compiled.clone() });
        drop(current);
        drop(retired);
        compiled
    }
}

pub(super) fn compile(programs: Option<&Programs>, revision: Option<&str>, source: &Effective, imports: &[Interface], cancel: &AtomicBool) -> Result<Arc<Program>> {
    let fresh = || source.compile(imports).map(Arc::new);
    ensure!(!cancel.load(Ordering::Acquire), "The action was cancelled.");
    let (Some(programs), Some(revision)) = (programs, revision) else {
        return fresh();
    };

    // Release a superseded opening program even if the new revision
    // needs imports. Providers can change without changing our receipt.
    let slot = programs.for_revision(revision);
    if !imports.is_empty() {
        return fresh();
    }
    // Only a build task for the same revision can wait here. No lock
    // spans the worker launch, data binding or first render.
    let mut compiled = slot.lock().unwrap_or_else(|p| p.into_inner());
    ensure!(!cancel.load(Ordering::Acquire), "The action was cancelled.");
    if let Some(program) = compiled.opening.take().or_else(|| compiled.live.upgrade()) {
        drop(compiled);
        // Effective::verify checks the app and test bytes and their
        // boundary, then audits ownership with this window's source map.
        return if source.verify(&program).is_ok() { Ok(program) } else { fresh() };
    }
    let program = fresh()?;
    compiled.live = Arc::downgrade(&program);
    Ok(program)
}

#[cfg(test)]
mod tests {
    use super::*;
    use otalk_package::{Layer, Package};
    use std::sync::Barrier;

    fn source() -> Result<Effective> {
        Package::create("counter", "Counter", "workshop")?.effective(&[])
    }

    #[test]
    fn the_first_window_takes_the_sizing_program_and_the_last_releases_it() -> Result<()> {
        let source = source()?;
        let opening = Arc::new(source.compile(&[])?);
        let old = Arc::downgrade(&opening);
        let programs = Programs::new(Some("one"), opening);
        let build = || compile(Some(&programs), Some("one"), &source, &[], &AtomicBool::new(false));
        let first = build()?;
        assert!(old.ptr_eq(&Arc::downgrade(&first)));
        let second = build()?;
        assert!(Arc::ptr_eq(&first, &second));
        drop((first, second));
        assert!(old.upgrade().is_none());
        assert!(!old.ptr_eq(&Arc::downgrade(&build()?)));
        Ok(())
    }

    #[test]
    fn a_replacement_build_can_finish_while_the_previous_compiler_is_busy() -> Result<()> {
        let programs = Programs::default();
        let earlier = programs.for_revision("one");
        let _busy = earlier.lock().unwrap();
        let source = source()?;
        let start = Barrier::new(2);
        let build = || {
            start.wait();
            compile(Some(&programs), Some("two"), &source, &[], &AtomicBool::new(false))
        };
        let (a, b) = std::thread::scope(|s| {
            let one = s.spawn(build);
            let two = s.spawn(build);
            (one.join().unwrap(), two.join().unwrap())
        });
        assert!(Arc::ptr_eq(&a?, &b?));
        Ok(())
    }

    #[test]
    fn a_cancelled_or_invalid_build_cannot_replace_another_windows_program() -> Result<()> {
        let programs = Programs::default();
        let build = |source: &Effective, cancel| compile(Some(&programs), Some("one"), source, &[], &AtomicBool::new(cancel));
        let source = source()?;
        let mut broken = source.clone();
        broken.source.push_str(" ???");
        assert!(build(&broken, false).is_err());
        let first = build(&source, false)?;
        assert!(build(&source, true).is_err());
        assert!(build(&broken, false).is_err());
        assert!(Arc::ptr_eq(&first, &build(&source, false)?));
        Ok(())
    }

    #[test]
    fn a_change_in_the_source_boundary_needs_a_fresh_program() -> Result<()> {
        let mut source = Effective::default();
        source.source = r#"app Jobs { view { Text("Ready") } }"#.into();
        source.checks = "// A comment".into();
        let earlier = Arc::new(source.compile(&[])?);
        let programs = Programs::new(Some("one"), earlier.clone());
        source.source = earlier.source.to_string();
        source.checks.clear();
        let later = compile(Some(&programs), Some("one"), &source, &[], &AtomicBool::new(false))?;
        assert_eq!(earlier.source, later.source);
        assert_ne!(earlier.ends, later.ends);
        Ok(())
    }

    #[test]
    fn an_unclaimed_opening_program_expires_even_when_the_new_version_imports() -> Result<()> {
        let source = source()?;
        let opening = Arc::new(source.compile(&[])?);
        let old = Arc::downgrade(&opening);
        let programs = Programs::new(Some("one"), opening);
        let imported = [Interface { app: "Supplier".into(), ..Default::default() }];
        let build = || compile(Some(&programs), Some("two"), &source, &imported, &AtomicBool::new(false));
        let first = build()?;
        assert!(old.upgrade().is_none());
        assert!(!Arc::ptr_eq(&first, &build()?));
        Ok(())
    }

    #[test]
    fn matching_text_still_needs_matching_layer_permissions() -> Result<()> {
        let app = Package::create("counter", "Counter", "workshop")?;
        let layer = Layer::parse(
            r#"// @layer {"app":"counter","id":"total","name":"Total","origin":"local","version":1,"base":[1,1],"host":[1,1]}
// @after buttons
Text("{count}")
"#,
        )?;
        let layered = app.effective(&[layer])?;
        let mut original = Effective::default();
        original.source.clone_from(&layered.source);
        original.checks.clone_from(&layered.checks);
        let programs = Programs::new(Some("one"), Arc::new(original.compile(&[])?));
        let error = compile(Some(&programs), Some("one"), &layered, &[], &AtomicBool::new(false)).unwrap_err();
        assert!(error.to_string().contains("private state"), "{error}");
        Ok(())
    }
}

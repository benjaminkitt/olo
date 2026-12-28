//! The coordinator is installed once for this test process.

use anyhow::Result;
use otalk_package::{Effective, Package, Phase, Proof, Registry, coordinate_activation};
use rustix::fs::inotify::{self, CreateFlags, ReadFlags, WatchFlags};
use std::fs::{self, File};

fn checked(source: &Effective) -> Result<Proof> {
    Ok(Proof::new(&source.compile(&[])?))
}

fn phases(registry: &Registry, draft: &str) -> Result<Vec<Phase>> {
    Ok(registry.history("notes")?.into_iter().filter(|e| e.draft == draft).map(|e| e.phase).collect())
}

fn replacements(watch: &rustix::fd::OwnedFd) -> Result<usize> {
    let mut buffer = [std::mem::MaybeUninit::uninit(); 2048];
    let mut reader = inotify::Reader::new(watch, &mut buffer);
    let mut count = 0;
    loop {
        match reader.next() {
            Ok(e) => count += usize::from(e.events().contains(ReadFlags::MOVED_TO)),
            Err(rustix::io::Errno::AGAIN) => return Ok(count),
            Err(e) => return Err(e.into()),
        }
    }
}

#[test]
fn only_an_immediate_vote_writes_ready_and_waiting_together() -> Result<()> {
    use Phase::*;
    let dir = tempfile::tempdir()?;
    let reg = Registry::new(dir.path());
    let install = reg.propose(Package::create("notes", "Notes", "local")?)?;
    reg.activate(&install, "author", checked)?;
    assert_eq!(phases(&reg, &install.id)?, [Draft, Checking, Ready, Active]);

    coordinate_activation(|root, candidate| {
        File::open(root)?.try_lock()?;
        let reg = Registry::new(root);
        let events: Vec<_> = reg.history("notes")?.into_iter().filter(|e| e.draft == candidate.draft_id()).collect();
        assert_eq!(events.iter().map(|e| e.phase).collect::<Vec<_>>(), [Draft, Checking, Ready, Waiting]);
        for event in &events[2..] {
            assert_eq!(event.revision.as_ref(), Some(&candidate.receipt().revision));
            assert_eq!(event.actor, events[0].actor);
        }
        if events[0].actor == "withdraw" {
            reg.cancel(candidate)?;
        }
        Ok(Box::new(|_| Ok(())))
    });
    let watch = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)?;
    inotify::add_watch(&watch, dir.path().join("notes/drafts"), WatchFlags::MOVED_FROM | WatchFlags::MOVED_TO)?;
    let mut edit = reg.edit("notes")?;
    edit.base.manifest.name = "Daily notes".into();
    reg.activate(&edit, "author", checked)?;
    assert_eq!(phases(&reg, &edit.id)?, [Draft, Checking, Ready, Waiting, Active]);
    assert_eq!(replacements(&watch)?, 3);

    let mut separate = reg.edit("notes")?;
    separate.base.manifest.name = "More notes".into();
    let proposal = reg.prepare(&separate, "reviewer", checked)?;
    assert_eq!(phases(&reg, &separate.id)?, [Draft, Checking, Ready]);
    assert_eq!(replacements(&watch)?, 2);
    let active = reg.commit(&proposal, proposal.inputs())?;
    assert_eq!(replacements(&watch)?, 2);

    let mut cancelled = reg.edit("notes")?;
    cancelled.base.manifest.name = "Never active".into();
    assert!(reg.activate(&cancelled, "withdraw", checked).is_err());
    assert_eq!(phases(&reg, &cancelled.id)?, [Draft, Checking, Ready, Waiting, Cancelled]);
    assert_eq!(reg.status("notes")?, active);

    let mut interrupted = reg.edit("notes")?;
    interrupted.base.manifest.name = "Unfinished".into();
    drop(reg.prepare_for_commit(&interrupted, "author", |source, _| checked(source))?);
    let reopened = Registry::new(dir.path());
    assert_eq!(phases(&reopened, &interrupted.id)?, [Draft, Checking, Ready, Waiting]);
    let resumed = reopened.resume("notes", &interrupted.id)?;
    assert_ne!(resumed.id, interrupted.id);
    assert_eq!(resumed.base, interrupted.base);
    assert_eq!(reopened.status("notes")?, active);

    let path = reg.layer_path("notes", "caption")?;
    let first = r#"// @layer {"id":"caption","app":"notes","name":"Caption","origin":"local","version":1,"host":[1,1],"base":[1,1]}
// @after buttons
Text("First")
"#;
    fs::write(&path, first)?;
    let stale = reg.read_layers("notes")?;
    let next = first.replace("First", "Second");
    let error = reg
        .activate(&stale, "editor", |source| {
            fs::write(&path, &next)?;
            checked(source)
        })
        .unwrap_err();
    assert!(error.to_string().contains("Another save"));
    assert_eq!(phases(&reg, &stale.id)?, [Draft, Checking, Ready, Cancelled]);
    assert_eq!(fs::read_to_string(path)?, next);
    assert_eq!(reg.status("notes")?, active);
    Ok(())
}

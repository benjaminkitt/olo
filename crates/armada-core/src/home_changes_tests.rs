//! What a person's file manager changes in the host's home, downloads from it and finds
//! in it: never anything outside home, whatever links lead out or are swapped in, and
//! nothing replaced lost.

use std::collections::HashSet;
use std::ffi::CString;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::os::fd::AsRawFd as _;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use olo_armada_proto::files::home_take::{self as take, Ask, Entry, Kind, Reply, Skip};
use olo_armada_proto::files::home_upload::Choice;
use olo_armada_proto::files::{FILES_HEADER, FileAnswer, FileAsk, FileHeader};
use olo_armada_proto::folders::{FindMode, FolderAsk, FolderSaid, Ident, MAX_HITS, Source, TRASH_FILES, TransferOp, Trashed, Visit};
use olo_armada_proto::{AgentManifest, CallerContext, CliKind, Principal, Request, ResponseData, RpcEnvelope};
use olo_files::file::OwnFolder;
use olo_files::kept::Quiet;

use super::tests::{Stream, link, refused, test_engine, watched};
use super::upload::tests::{Emptying, being_started, being_written, edit_in_place};
use super::{ArmadaEngine, DiskCall, disk_calls};

const HANG_GUARD: Duration = Duration::from_secs(75);

impl Stream {
    /// Change `ask` (of id `id`) asked: what ends it (`Working` passed over, what came in
    /// parts put together).
    fn change(&mut self, id: u64, ask: &FolderAsk) -> FolderSaid {
        self.ask(ask);
        self.end_of(id)
    }

    fn end_of(&mut self, id: u64) -> FolderSaid {
        let (mut some_names, mut some_placed, mut some_receipts) = (Vec::new(), Vec::new(), Vec::new());
        loop {
            match self.next().expect("an answer") {
                FolderSaid::Working { .. } => {}
                FolderSaid::Part { id: i, names, placed, receipts, .. } if i == id => {
                    some_names.extend(names);
                    some_placed.extend(placed);
                    some_receipts.extend(receipts);
                }
                said @ (FolderSaid::Made { id: i, .. }
                | FolderSaid::Renamed { id: i, .. }
                | FolderSaid::Conflicts { id: i, .. }
                | FolderSaid::Done { id: i, .. }
                | FolderSaid::Trashed { id: i, .. }
                | FolderSaid::FindDone { id: i, .. }
                | FolderSaid::Info { id: i, .. }
                | FolderSaid::Refused { id: Some(i), .. })
                    if i == id =>
                {
                    let mut said = said;
                    match &mut said {
                        FolderSaid::Conflicts { names, .. } => {
                            names.splice(..0, some_names);
                        }
                        FolderSaid::Done { placed, .. } => {
                            placed.splice(..0, some_placed);
                        }
                        FolderSaid::Trashed { receipts, .. } => {
                            receipts.splice(..0, some_receipts);
                        }
                        _ => {}
                    }
                    return said;
                }
                FolderSaid::Found { .. } | FolderSaid::FindProgress { .. } | FolderSaid::Changed { .. } => {}
                other => panic!("{other:?}"),
            }
        }
    }

    fn transfer(&mut self, id: u64, op: TransferOp, sources: &[&str], dest: &str) -> FolderSaid {
        self.change(id, &FolderAsk::Transfer { id, op, sources: sources.iter().map(|s| Source::at(*s)).collect(), dest: dest.into() })
    }
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir).map(|d| d.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect()).unwrap_or_default();
    names.sort();
    names
}

fn done(said: &FolderSaid) -> (&[olo_armada_proto::folders::Placed], Option<&str>) {
    match said {
        FolderSaid::Done { placed, stopped, .. } => (placed, stopped.as_ref().map(|s| s.code.as_str())),
        other => panic!("not done: {other:?}"),
    }
}

/// Every change finds its paths in home again and acts on the entry itself: a link out of
/// home is renamed, copied, moved and trashed as the link, never what it leads to, and no
/// folder is made, nothing put, through one.
#[test]
fn changes_never_reach_outside_home() {
    let (eng, dir) = test_engine();
    let (home, outside) = (dir.join("home"), dir.join("outside"));
    std::fs::create_dir_all(home.join("inbox")).unwrap();
    std::fs::write(home.join("notes.txt"), b"mine").unwrap();
    link(outside.join("secrets"), home.join("away"));
    link("../outside/secrets/key", home.join("key"));
    let before = names(&outside.join("secrets"));
    let mut s = Stream::person(&eng);
    for (id, ask) in [
        (1, FolderAsk::MakeFolder { id: 1, dir: "away".into(), name: "x".into(), unique: false }),
        (2, FolderAsk::MakeFolder { id: 2, dir: "..".into(), name: "x".into(), unique: false }),
        (3, FolderAsk::MakeFolder { id: 3, dir: outside.to_string_lossy().into_owned(), name: "x".into(), unique: false }),
        (4, FolderAsk::Transfer { id: 4, op: TransferOp::Copy, sources: vec![Source::at("notes.txt")], dest: "away".into() }),
        (5, FolderAsk::Transfer { id: 5, op: TransferOp::Move, sources: vec![Source::at("notes.txt")], dest: "../outside".into() }),
        (6, FolderAsk::Transfer { id: 6, op: TransferOp::Copy, sources: vec![Source::at("away/key")], dest: "inbox".into() }),
        (7, FolderAsk::Rename { id: 7, path: "notes.txt".into(), name: "../escaped".into(), ident: None }),
        (8, FolderAsk::Delete { id: 8, items: vec![Source::at("notes.txt")] }),
    ] {
        let said = s.change(id, &ask);
        let code = refused(&said).0;
        assert!(["outside_home", "not_a_name", "not_in_trash", "not_found"].contains(&code), "{ask:?}: {said:?}");
    }
    // (A link out, copied, is a link in the copy; renamed and trashed, the link itself.)
    assert!(done(&s.transfer(10, TransferOp::Copy, &["away", "key"], "inbox")).1.is_none());
    for name in ["away", "key"] {
        let copy = home.join("inbox").join(name);
        assert!(copy.symlink_metadata().unwrap().is_symlink(), "{name} copied as what it leads to");
        assert_eq!(std::fs::read_link(&copy).unwrap(), std::fs::read_link(home.join(name)).unwrap());
    }
    assert!(matches!(s.change(11, &FolderAsk::Rename { id: 11, path: "away".into(), name: "gone".into(), ident: None }), FolderSaid::Renamed { .. }));
    assert!(matches!(s.change(12, &FolderAsk::Trash { id: 12, items: vec![Source::at("gone"), Source::at("key")] }), FolderSaid::Trashed { ref receipts, stopped: None, .. } if receipts.len() == 2));
    assert_eq!(names(&outside.join("secrets")), before);
    assert_eq!(std::fs::read(outside.join("secrets/key")).unwrap(), b"not yours");
    assert_eq!(names(&outside), ["secrets"]);
}

/// A folder swapped once a change was asked about it: the change finds it again, and one
/// naming the item it saw (`ident`) changes nothing when another is there.
#[test]
fn an_item_swapped_after_it_was_seen_is_left_alone() {
    let (eng, dir) = test_engine();
    let home = dir.join("home");
    std::fs::create_dir(home.join("work")).unwrap();
    std::fs::write(home.join("work/plan"), b"mine").unwrap();
    let mut s = Stream::person(&eng);
    let (items, _, _) = s.list(1, "work", false);
    let seen = items[0].ident;
    std::fs::rename(home.join("work/plan"), home.join("plan-old")).unwrap();
    std::fs::write(home.join("work/plan"), b"someone else's").unwrap();
    let said = s.change(2, &FolderAsk::Rename { id: 2, path: "work/plan".into(), name: "renamed".into(), ident: seen });
    assert_eq!(refused(&said).0, "changed", "{said:?}");
    let said = s.change(3, &FolderAsk::Trash { id: 3, items: vec![Source { path: "work/plan".into(), ident: seen }] });
    assert!(matches!(&said, FolderSaid::Trashed { receipts, stopped: Some(why), .. } if receipts.is_empty() && why.code == "changed"), "{said:?}");
    assert_eq!(names(&home.join("work")), ["plan"]);
    // (The folder a copy goes to, swapped for a link out: refused, nothing put there.)
    std::fs::rename(home.join("work"), home.join("work-old")).unwrap();
    link(dir.join("outside/secrets"), home.join("work"));
    assert_eq!(refused(&s.transfer(4, TransferOp::Copy, &["plan-old"], "work")).0, "outside_home");
    assert_eq!(names(&dir.join("outside/secrets")), ["key"]);
}

/// A folder moved or copied into itself (or into a folder in it) is refused before
/// anything moves.
#[test]
fn a_folder_never_goes_into_itself() {
    let (eng, dir) = test_engine();
    let home = dir.join("home");
    std::fs::create_dir_all(home.join("a/b/c")).unwrap();
    link("a", home.join("to-a"));
    let mut s = Stream::person(&eng);
    for (id, op, dest) in [(1, TransferOp::Move, "a/b"), (2, TransferOp::Copy, "a/b/c"), (3, TransferOp::Move, "a"), (4, TransferOp::Copy, "to-a/b")] {
        let said = s.transfer(id, op, &["a"], dest);
        assert_eq!(refused(&said).0, "into_itself", "{op:?} into {dest}: {said:?}");
    }
    // (Moved to the folder it is in: nothing to do.)
    assert_eq!(done(&s.transfer(5, TransferOp::Move, &["a"], "")), (&[][..], None));
    assert_eq!(names(&home.join("a/b")), ["c"]);
}

/// Trash and Put Back go through the freedesktop Trash the host's own tools read: the item
/// and its record there, then back where it was, only while both are those trashed.
#[test]
fn trash_and_put_back_keep_the_item_and_its_record() {
    let (eng, dir) = test_engine();
    let home = dir.join("home");
    std::fs::create_dir(home.join("docs")).unwrap();
    std::fs::write(home.join("docs/report.txt"), b"draft").unwrap();
    let mut s = Stream::person(&eng);
    // (Shown before anything was moved to it: an empty folder, not a missing one, and what
    // comes into it is said.)
    s.ask(&FolderAsk::Follow { dirs: vec![".local/share/Trash/files".into()] });
    let (items, end, _) = s.list(9, ".local/share/Trash/files", false);
    assert!(items.is_empty() && matches!(end, FolderSaid::Listed { count: 0, .. }), "{end:?}");
    let other = home.join(".local/share/Trash/files/other");
    std::fs::write(&other, b"").unwrap();
    assert!(matches!(s.next(), Some(FolderSaid::Changed { .. })), "the Trash made for its listing isn’t followed");
    std::fs::remove_file(other).unwrap();
    let FolderSaid::Trashed { receipts, stopped: None, .. } = s.change(1, &FolderAsk::Trash { id: 1, items: vec![Source::at("docs/report.txt")] }) else { panic!() };
    let trash = home.join(".local/share/Trash");
    assert_eq!(names(&trash.join("files")), ["report.txt"]);
    let record = std::fs::read_to_string(trash.join("info/report.txt.trashinfo")).unwrap();
    assert!(record.starts_with(&format!("[Trash Info]\nPath={}\nDeletionDate=", home.join("docs/report.txt").display())), "{record}");
    assert_eq!(std::fs::metadata(trash.join("files")).unwrap().mode() & 0o777, 0o700);
    // (Another item trashed under the same name takes the next.)
    std::fs::write(home.join("docs/report.txt"), b"second").unwrap();
    let FolderSaid::Trashed { receipts: second, .. } = s.change(2, &FolderAsk::Trash { id: 2, items: vec![Source::at("docs/report.txt")] }) else { panic!() };
    assert_eq!(second[0].slot, "report 2.txt");
    let said = s.change(3, &FolderAsk::PutBack { id: 3, receipts: receipts.clone() });
    assert_eq!(done(&said).1, None, "{said:?}");
    assert_eq!(std::fs::read(home.join("docs/report.txt")).unwrap(), b"draft");
    assert!(!trash.join("info/report.txt.trashinfo").exists());
    // (Put back once: a second time finds nothing it trashed.)
    // (That it never can be is said of it, by its place among those asked.)
    let mut again = receipts;
    again.splice(..0, second.clone());
    let said = s.change(4, &FolderAsk::PutBack { id: 4, receipts: again.clone() });
    assert!(matches!(&said, FolderSaid::Done { stopped: Some(why), gone, .. } if why.code == "taken" && gone == &[1]), "{said:?}");
    // (Its place taken: left in the Trash, said so.)
    let said = s.change(5, &FolderAsk::Restore { id: 5, items: vec![Source::at(".local/share/Trash/files/report 2.txt")] });
    assert_eq!(done(&said).1, Some("taken"), "{said:?}");
    assert_eq!(names(&trash.join("files")), ["report 2.txt"]);
    // (Removed for good only from the Trash.)
    let said = s.change(6, &FolderAsk::Delete { id: 6, items: vec![Source::at(".local/share/Trash/files/report 2.txt")] });
    assert!(matches!(said, FolderSaid::Done { removed: 1, stopped: None, .. }), "{said:?}");
    assert!(names(&trash.join("files")).is_empty() && names(&trash.join("info")).is_empty());
}

/// Get Info of a link says the link's own owner where it leads nowhere inside home, and
/// where a trashed one came from, whatever it leads to. (Fault: nothing was said of either.)
#[test]
fn get_info_of_a_link_describes_the_link() {
    let (eng, dir) = test_engine();
    let home = dir.join("home");
    std::fs::create_dir(home.join("docs")).unwrap();
    std::fs::write(home.join("docs/budget.csv"), b"sign,420").unwrap();
    link(home.join("docs/budget.csv"), home.join("latest.csv"));
    link(dir.join("outside/secrets"), home.join("out"));
    let mut s = Stream::person(&eng);
    let info = |s: &mut Stream, id, path: &str| match s.change(id, &FolderAsk::Stat { id, path: path.into(), details: true }) {
        FolderSaid::Info { details: Some(details), .. } => details,
        said => panic!("{said:?}"),
    };
    let own = info(&mut s, 1, "docs").owner;
    assert!(own.is_some());
    assert_eq!(info(&mut s, 2, "out").owner, own);
    let FolderSaid::Trashed { stopped: None, .. } = s.change(3, &FolderAsk::Trash { id: 3, items: vec![Source::at("latest.csv"), Source::at("out")] }) else { panic!() };
    for (id, name) in [(4, "latest.csv"), (5, "out")] {
        let details = info(&mut s, id, &format!(".local/share/Trash/files/{name}"));
        assert_eq!((details.trashed_from.as_deref(), details.deleted_ms.is_some()), (Some(format!("~/{name}").as_str()), true), "{name}");
    }
}

#[test]
fn get_info_does_not_count_a_failed_folder_read_as_zero() {
    let (eng, dir) = test_engine();
    let folder = dir.join("home/Documents");
    std::fs::create_dir(&folder).unwrap();
    std::fs::write(folder.join("notes"), b"notes").unwrap();
    let mut stream = Stream::person(&eng);
    let mut count = |id| match stream.change(id, &FolderAsk::Stat { id, path: "Documents".into(), details: true }) {
        FolderSaid::Info { details: Some(details), .. } => details.items,
        said => panic!("{said:?}"),
    };
    let fault = disk_calls::watch(&folder, |call, _| if call == DiskCall::Entry { Err(std::io::Error::from_raw_os_error(libc::EIO)) } else { Ok(()) });
    assert_eq!(count(1), None);
    drop(fault);
    assert_eq!(count(2), Some(1));
}

#[test]
fn an_item_stays_home_if_a_new_trash_folder_cannot_be_synced() {
    for parent in ["", ".local", ".local/share", ".local/share/Trash"] {
        let (eng, dir) = test_engine();
        let home = dir.join("home").canonicalize().unwrap();
        let at = home.join(parent);
        std::fs::write(home.join("note"), b"keep").unwrap();
        let mut stream = Stream::person(&eng);
        let _fault = disk_calls::watch(&home, move |call, path| if call == DiskCall::Sync && path == at { Err(std::io::Error::from_raw_os_error(libc::EIO)) } else { Ok(()) });
        let said = stream.change(1, &FolderAsk::Trash { id: 1, items: vec![Source::at("note")] });
        assert!(matches!(&said, FolderSaid::Refused { .. }), "{parent}: {said:?}");
        assert_eq!(std::fs::read(home.join("note")).unwrap(), b"keep");
    }
}

/// Items trashed together keep a place and a record each, whatever their names; one that
/// can’t go stops it there, those before it in the Trash and no record left of the rest.
#[test]
fn many_items_trashed_together_each_have_their_own_record() {
    let (eng, dir) = test_engine();
    let home = dir.join("home");
    let trash = home.join(".local/share/Trash");
    for i in 0..100 {
        for folder in ["one", "two"] {
            std::fs::create_dir_all(home.join(folder)).unwrap();
            std::fs::write(home.join(format!("{folder}/{i}.txt")), format!("{folder} {i}")).unwrap();
        }
    }
    let item = |i: usize| Source::at(format!("{}/{}.txt", ["one", "two"][i % 2], i / 2));
    let mut s = Stream::person(&eng);
    // (The 151st isn’t there, partway through a lot whose records are written together.)
    let mut items: Vec<Source> = (0..200).map(item).collect();
    items.insert(150, Source::at("one/none.txt"));
    let FolderSaid::Trashed { receipts, stopped: Some(why), .. } = s.change(1, &FolderAsk::Trash { id: 1, items }) else { panic!() };
    assert_eq!((receipts.len(), why.code.as_str()), (150, "not_found"));
    assert_eq!((names(&trash.join("files")).len(), names(&trash.join("info")).len()), (150, 150));
    for receipt in &receipts {
        let (folder, name) = receipt.origin.split_once('/').unwrap();
        assert_eq!(std::fs::read_to_string(trash.join("files").join(&receipt.slot)).unwrap(), format!("{folder} {}", name.trim_end_matches(".txt")));
        assert!(std::fs::read_to_string(trash.join(format!("info/{}.trashinfo", receipt.slot))).unwrap().contains(&format!("Path={}\n", home.join(&receipt.origin).display())));
    }
    // (An item in a folder trashed before it went along with it: it stays there.)
    let FolderSaid::Trashed { receipts: more, stopped: Some(_), .. } = s.change(2, &FolderAsk::Trash { id: 2, items: vec![Source::at("two"), Source::at("two/99.txt")] }) else { panic!() };
    assert_eq!((more.len(), trash.join("files/two/99.txt").exists(), names(&trash.join("info")).len()), (1, true, 151));
    assert!(matches!(s.change(3, &FolderAsk::PutBack { id: 3, receipts: more }), FolderSaid::Done { stopped: None, .. }));
    // (The first has its place taken: the others are put back all the same.)
    std::fs::write(home.join(&receipts[0].origin), "another").unwrap();
    let said = s.change(4, &FolderAsk::PutBack { id: 4, receipts: receipts.clone() });
    assert_eq!((done(&said).0.len(), done(&said).1), (149, Some("taken")), "{said:?}");
    std::fs::remove_file(home.join(&receipts[0].origin)).unwrap();
    assert!(matches!(s.change(5, &FolderAsk::PutBack { id: 5, receipts: receipts[..1].to_vec() }), FolderSaid::Done { stopped: None, .. }));
    assert_eq!((names(&home.join("one")).len(), names(&home.join("two")).len(), names(&trash.join("info")).len()), (100, 100, 0));
}

/// A Trash that leads out of home is never used, and a record edited to name a place
/// outside home (or above it by `..`) puts nothing back there.
#[test]
fn the_trash_never_leads_out_of_home() {
    let (eng, dir) = test_engine();
    let (home, outside) = (dir.join("home"), dir.join("outside"));
    std::fs::write(home.join("a.txt"), b"a").unwrap();
    std::fs::create_dir_all(home.join(".local/share")).unwrap();
    std::fs::create_dir_all(outside.join("Trash")).unwrap();
    link(outside.join("Trash"), home.join(".local/share/Trash"));
    let mut s = Stream::person(&eng);
    let said = s.change(1, &FolderAsk::Trash { id: 1, items: vec![Source::at("a.txt")] });
    assert_eq!(refused(&said).0, "outside_home", "{said:?}");
    assert!(names(&outside.join("Trash")).is_empty() && home.join("a.txt").exists());

    std::fs::remove_file(home.join(".local/share/Trash")).unwrap();
    let FolderSaid::Trashed { .. } = s.change(2, &FolderAsk::Trash { id: 2, items: vec![Source::at("a.txt")] }) else { panic!() };
    let record = home.join(".local/share/Trash/info/a.txt.trashinfo");
    for path in [outside.join("secrets/a.txt").to_string_lossy().into_owned(), "../outside/a.txt".into(), format!("{}/../outside/a.txt", home.display())] {
        std::fs::write(&record, format!("[Trash Info]\nPath={path}\nDeletionDate=2026-12-21T10:00:00\n")).unwrap();
        let said = s.change(3, &FolderAsk::Restore { id: 3, items: vec![Source::at(".local/share/Trash/files/a.txt")] });
        assert_eq!(done(&said).1, Some("outside_home"), "{path}: {said:?}");
    }
    assert_eq!(names(&outside.join("secrets")), ["key"]);
    assert_eq!(names(&outside), ["Trash", "secrets"]);
    assert!(home.join(".local/share/Trash/files/a.txt").exists());
}

/// A Trash that is reached by a link inside home (`.local/share` of a home that keeps it elsewhere) is
/// the Trash, by whichever path it is asked for: its items are said to be in it, with where they came
/// from, and can be emptied. Neither its own folders, nor an item in it, nor a record can be renamed:
/// the one is found by the other's name. (Faults: what was found by the link was taken for any folder,
/// so its items had no place to go back to and its folders could be renamed; and an item renamed there
/// lost its record in any home.)
#[test]
fn a_trash_reached_by_a_link_is_the_trash() {
    let (eng, dir) = test_engine();
    let home = dir.join("home");
    std::fs::create_dir_all(home.join("Data/share")).unwrap();
    std::fs::create_dir(home.join(".local")).unwrap();
    link("../Data/share", home.join(".local/share"));
    std::fs::write(home.join("note"), "x").unwrap();
    let mut s = Stream::person(&eng);
    s.change(1, &FolderAsk::Trash { id: 1, items: vec![Source::at("note")] });
    let own = "Data/share/Trash";
    let mut only = Vec::new();
    for asked in [TRASH_FILES.to_owned(), format!("{own}/files")] {
        let (items, end, _) = s.list(2, &asked, false);
        assert!(matches!(&end, FolderSaid::Listed { dir, .. } if dir == TRASH_FILES), "{end:?}");
        only = items.iter().map(|item| item.trashed().unwrap()).collect::<Vec<_>>();
        assert!(matches!(&only[..], [Trashed { visit: Some(Visit { record: Some(_), .. }), .. }]), "{only:?}");
        let said = s.change(3, &FolderAsk::Stat { id: 3, path: format!("{asked}/note"), details: true });
        let FolderSaid::Info { path, details: Some(details), .. } = &said else { panic!("{said:?}") };
        assert_eq!((path.as_str(), details.trashed_from.as_deref()), (".local/share/Trash/files/note", Some("~/note")));
        let said = s.change(4, &FolderAsk::Trash { id: 4, items: vec![Source::at(format!("{asked}/note"))] });
        assert!(matches!(&said, FolderSaid::Trashed { receipts, stopped: Some(why), .. } if receipts.is_empty() && why.code == "in_trash"), "{said:?}");
    }
    for path in ["", "/files", "/info", "/files/note", "/info/note.trashinfo"] {
        for trash in [".local/share/Trash", own] {
            let said = s.change(5, &FolderAsk::Rename { id: 5, path: format!("{trash}{path}"), name: "other".into(), ident: None });
            assert_eq!(refused(&said).0, "not_allowed", "{trash}{path}: {said:?}");
        }
    }
    let record = format!("{own}/info/note.trashinfo");
    let moved = s.transfer(7, TransferOp::Move, &[&record], "");
    assert_eq!(refused(&moved).0, "not_allowed");
    let trashed = s.change(8, &FolderAsk::Trash { id: 8, items: vec![Source::at(&record)] });
    assert!(matches!(&trashed, FolderSaid::Trashed { receipts, stopped: Some(why), .. } if receipts.is_empty() && why.code == "not_allowed"), "{trashed:?}");
    assert!(home.join(record).is_file());
    let said = s.change(6, &FolderAsk::EmptyTrash { id: 6, only: Some(only) });
    assert!(matches!(&said, FolderSaid::Done { removed: 1, stopped: None, .. }), "{said:?}");
    assert_eq!((names(&home.join(own).join("files")), names(&home.join(own).join("info"))), (vec![], vec![]));
}

/// Where the host can't look for the folder the Trash is in, it isn't known what is in the Trash, and
/// nothing is renamed that could be of it: its own folders, an item, or a record, reached by the link
/// or by where it leads. (Fault: what couldn't be looked at was taken for not being the Trash, so
/// `files` could be given another name, and all that was in it was out of the Trash.)
#[test]
fn nothing_of_the_trash_is_renamed_while_it_cannot_be_looked_for() {
    let mut renamed = Vec::new();
    for (linked, trash) in [(true, "Data/share/Trash"), (true, ".local/share/Trash"), (false, ".local/share/Trash")] {
        let (eng, dir) = test_engine();
        let home = dir.join("home").canonicalize().unwrap();
        std::fs::create_dir(home.join(".local")).unwrap();
        if linked {
            std::fs::create_dir_all(home.join("Data/share")).unwrap();
            link("../Data/share", home.join(".local/share"));
        }
        std::fs::write(home.join("note"), "x").unwrap();
        let mut s = Stream::person(&eng);
        s.change(1, &FolderAsk::Trash { id: 1, items: vec![Source::at("note")] });
        for path in ["files", "info", "files/note", "info/note.trashinfo"] {
            for at in [".local", ".local/share"] {
                // (Each look for it in turn, till one fewer is made.)
                for nth in 1.. {
                    let looks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                    let (looked, looked_at) = (looks.clone(), home.join(at));
                    let watched = disk_calls::watch(&home, move |call, path| {
                        let fails = call == DiskCall::Look && path == looked_at && looked.fetch_add(1, std::sync::atomic::Ordering::AcqRel) + 1 == nth;
                        if fails { Err(std::io::Error::from_raw_os_error(libc::EIO)) } else { Ok(()) }
                    });
                    let said = s.change(2, &FolderAsk::Rename { id: 2, path: format!("{trash}/{path}"), name: "other".into(), ident: None });
                    drop(watched);
                    if !matches!(said, FolderSaid::Refused { .. }) || !home.join(trash).join(path).exists() {
                        renamed.push(format!("{trash}/{path}, look {nth} at {at}: {said:?}"));
                        break;
                    }
                    if looks.load(std::sync::atomic::Ordering::Acquire) < nth {
                        break;
                    }
                }
            }
        }
    }
    assert!(renamed.is_empty(), "{renamed:#?}");
}

/// Nothing is put in the Trash but by moving it there, which gives it a record: not through a link to
/// it either, with or without Replace, as a folder made, a copy, a move, a duplicate or an upload. All
/// in it stays as it is. (Fault: what a link led to was taken for any folder, so what was replaced
/// there went for good and what came had the record of another item, or none.)
#[test]
fn nothing_is_put_in_the_trash_through_a_link() {
    let (eng, dir) = test_engine();
    let home = dir.join("home").canonicalize().unwrap();
    let trash = home.join(".local/share/Trash");
    std::fs::write(home.join("note"), "trashed").unwrap();
    std::fs::create_dir(home.join("album")).unwrap();
    std::fs::write(home.join("album/one"), "one").unwrap();
    let mut s = Stream::person(&eng);
    s.change(1, &FolderAsk::Trash { id: 1, items: ["note", "album"].map(Source::at).to_vec() });
    link(".local/share/Trash/files", home.join("Bin"));
    link(".local/share/Trash", home.join("Whole"));
    for name in ["note", "new"] {
        std::fs::write(home.join(name), "live").unwrap();
    }
    let was = texts_in(&trash);
    let mut said = Vec::new();
    for dest in ["Bin", "Bin/album", "Whole", "Whole/info"] {
        said.push((dest, "folder", s.change(2, &FolderAsk::MakeFolder { id: 2, dir: dest.into(), name: "made".into(), unique: false })));
        for op in [TransferOp::Copy, TransferOp::Move] {
            for name in ["note", "new"] {
                let mut ends = s.transfer(3, op, &[name], dest);
                if matches!(ends, FolderSaid::Conflicts { .. }) {
                    ends = s.change(3, &FolderAsk::Choose { id: 3, choice: Choice::Replace });
                }
                said.push((dest, name, ends));
            }
        }
    }
    said.extend(["Bin/note", "Bin/album/one"].map(|item| (item, "duplicate", s.transfer(4, TransferOp::Duplicate, &[item], ""))));
    let went: Vec<_> = said.iter().filter(|(.., said)| !matches!(said, FolderSaid::Refused { code, .. } if code == "not_allowed")).collect();
    assert!(went.is_empty(), "{went:#?}");
    assert_eq!((texts_in(&trash), names(&trash.join("files"))), (was, vec!["album".to_owned(), "note".to_owned()]));
    assert_eq!(["note", "new"].map(|name| std::fs::read_to_string(home.join(name)).unwrap_or_default()), ["live", "live"]);
}

/// Nothing is put in a folder that went to the Trash, or became the Trash's own, while what was replaced
/// there had its record written through to the disk, or a copy was made: what goes there and what is
/// there stay as they are. (Fault: the folder was looked for before that alone, so the item was put in
/// the Trash with no record, and was said to be in the folder.)
#[test]
fn nothing_goes_to_a_folder_that_went_to_the_trash_meanwhile() {
    let mut went = Vec::new();
    for way in ["replace", "copy", "other disk"] {
        let (eng, dir) = test_engine();
        let home = dir.join("home").canonicalize().unwrap();
        let share = home.join(".local/share");
        let mut s = Stream::person(&eng);
        std::fs::write(home.join("note"), "new").unwrap();
        let dest = if way == "replace" { "to" } else { "Data/Trash/files" };
        if way == "replace" {
            std::fs::create_dir_all(share.join("Trash/files")).unwrap();
            std::fs::create_dir(share.join("Trash/info")).unwrap();
            std::fs::create_dir(home.join("to")).unwrap();
            std::fs::write(home.join("to/note"), "old").unwrap();
        } else {
            std::fs::create_dir(home.join(".local")).unwrap();
            if way == "other disk" && another_disk(&home, "Data").is_none() {
                continue;
            }
            std::fs::create_dir_all(home.join(dest)).unwrap();
        }
        let at = home.clone();
        let watched = disk_calls::watch(&home, move |call, path| {
            match way {
                "replace" if call == DiskCall::Sync && path.ends_with("Trash/info") && at.join("to").exists() => {
                    std::fs::write(share.join("Trash/info/to.trashinfo"), "[Trash Info]\nPath=to\nDeletionDate=2026-01-01T00:00:00\n").unwrap();
                    std::fs::rename(at.join("to"), share.join("Trash/files/to")).unwrap();
                }
                // (The copy is in a folder of its own in there, and has its name next.)
                "copy" if call == DiskCall::Look && !share.exists() && !names(&at.join(dest)).is_empty() => link("../Data", &share),
                "other disk" if matches!(call, DiskCall::Sync | DiskCall::SyncDisk) && !share.exists() => link("../Data", &share),
                _ => {}
            }
            Ok(())
        });
        let mut said = s.transfer(1, if way == "copy" { TransferOp::Copy } else { TransferOp::Move }, &["note"], dest);
        if matches!(said, FolderSaid::Conflicts { .. }) {
            said = s.change(1, &FolderAsk::Choose { id: 1, choice: Choice::Replace });
        }
        drop(watched);
        let stopped = matches!(&said, FolderSaid::Done { placed, stopped: Some(_), .. } if placed.is_empty());
        let left = (std::fs::read_to_string(home.join("note")).unwrap_or_default(), texts_in(&home.join(TRASH_FILES)));
        if !stopped || left != ("new".to_owned(), if way == "replace" { "to/note: old" } else { "" }.to_owned()) {
            went.push((way, said, left));
        }
    }
    assert!(went.is_empty(), "{went:#?}");
}

/// Undo puts back in the Trash what was moved out of it, or out of a folder in it, and gives an item of
/// such a folder its old name; Redo and another Undo work after each. So it is where the folder the
/// Trash is in is a link, too. (Fault: what a move or a rename answered had the path that link led to,
/// which Undo takes for a folder outside the Trash, and it refused.)
#[test]
fn what_was_changed_in_the_trash_can_be_undone_and_redone() {
    let (mut ends, mut expected) = (Vec::new(), Vec::new());
    for linked in [false, true] {
        for (item, renamed) in [("note", false), ("album/one", false), ("album/one", true)] {
            let (eng, dir) = test_engine();
            let home = dir.join("home").canonicalize().unwrap();
            if linked {
                std::fs::create_dir_all(home.join("Data/share")).unwrap();
                std::fs::create_dir(home.join(".local")).unwrap();
                link("../Data/share", home.join(".local/share"));
            }
            std::fs::create_dir(home.join("album")).unwrap();
            for file in ["note", "album/one"] {
                std::fs::write(home.join(file), file).unwrap();
            }
            let mut s = Stream::person(&eng);
            s.change(1, &FolderAsk::Trash { id: 1, items: ["note", "album"].map(Source::at).to_vec() });
            let at = format!("{TRASH_FILES}/{item}");
            let mut items = if renamed {
                let said = s.change(2, &FolderAsk::Rename { id: 2, path: at.clone(), name: "two".into(), ident: None });
                let FolderSaid::Renamed { path, ident, .. } = said else { panic!("{said:?}") };
                // (As the app keeps it.)
                vec![olo_armada_proto::folders::Placed { from: at.clone(), to: path, ident, replaced: None }]
            } else {
                done(&s.transfer(2, TransferOp::Move, &[&at], "")).0.to_vec()
            };
            let to = if renamed { format!("{TRASH_FILES}/album/two") } else { item.rsplit('/').next().unwrap().to_owned() };
            let paths = |items: &[olo_armada_proto::folders::Placed]| items.iter().map(|item| (item.from.clone(), item.to.clone())).collect::<Vec<_>>();
            let mut end = vec![(paths(&items), None, home.join(&at).exists())];
            for id in 3..6 {
                let said = s.change(id, &FolderAsk::Return { id, items });
                items = done(&said).0.to_vec();
                end.push((paths(&items), done(&said).1.map(str::to_owned), home.join(&at).exists()));
            }
            ends.push((linked, item, renamed, end));
            let (did, undid) = ((vec![(at.clone(), to.clone())], None, false), (vec![(to, at)], None, true));
            expected.push((linked, item, renamed, vec![did.clone(), undid.clone(), did, undid]));
        }
    }
    assert_eq!(ends, expected);
}

/// Undo, Restore and Undo of a Move to Trash don't put an item back in a folder that has become a link
/// to one of the Trash's own, nor does Undo where that folder is in the Trash itself, wherever the link
/// leads: the item stays where it is, with the record it has. (Faults: a file moved from a folder outside
/// the Trash was put in it, or among its records, with no record of its own; a trashed one was moved
/// among them, and its record removed; and one moved out of a folder in the Trash was put where the link
/// led, outside the Trash or in another folder there whose name reads the same.)
#[test]
fn nothing_goes_back_to_a_folder_that_leads_to_the_trash() {
    let (mut ends, mut expected) = (Vec::new(), Vec::new());
    for way in ["undo", "undo in the Trash", "restore", "put back"] {
        for leads in ["files", "info", "../../../else", "files/\u{fffd}"] {
            // (Out of the Trash, one that leads elsewhere in home is followed.)
            if way != "undo in the Trash" && leads != "files" && leads != "info" {
                continue;
            }
            // (Not UTF-8, so the stream says it as the name of the link is.)
            let another = leads.ends_with('\u{fffd}');
            let name = if another { "\u{fffd}" } else { "src" };
            let (eng, dir) = test_engine();
            let home = dir.join("home").canonicalize().unwrap();
            let trash = home.join(".local/share/Trash");
            for folder in [name, "done", "else"] {
                std::fs::create_dir(home.join(folder)).unwrap();
            }
            std::fs::write(home.join(name).join("note"), "note").unwrap();
            let mut s = Stream::person(&eng);
            s.list(1, TRASH_FILES, false);
            let mut src = name.to_owned();
            if way == "undo in the Trash" {
                s.change(1, &FolderAsk::Trash { id: 1, items: vec![Source::at(name)] });
                src = format!("{TRASH_FILES}/{name}");
            }
            let back = match way {
                "undo" | "undo in the Trash" => FolderAsk::Return { id: 3, items: done(&s.transfer(2, TransferOp::Move, &[&format!("{src}/note")], "done")).0.to_vec() },
                _ => match s.change(2, &FolderAsk::Trash { id: 2, items: vec![Source::at("src/note")] }) {
                    FolderSaid::Trashed { receipts, .. } if way == "put back" => FolderAsk::PutBack { id: 3, receipts },
                    _ => FolderAsk::Restore { id: 3, items: vec![Source::at(format!("{TRASH_FILES}/note"))] },
                },
            };
            std::fs::remove_dir(home.join(&src)).unwrap();
            let mut to = trash.join(leads);
            if another {
                to = trash.join("files").join(std::ffi::OsStr::from_bytes(b"\xff"));
                std::fs::create_dir(&to).unwrap();
            }
            link(to, home.join(&src));
            let said = s.change(3, &back);
            ends.push((way, leads, done(&said).1.map(str::to_owned), names(&home.join("done")), names(&trash.join("files")), names(&trash.join("info"))));
            let record = format!("{name}.trashinfo");
            let [done, files, info] = match way {
                "undo" => [vec!["note"], vec![], vec![]],
                "undo in the Trash" if another => [vec!["note"], vec![name, name], vec![&record]],
                "undo in the Trash" => [vec!["note"], vec![name], vec![&record]],
                _ => [vec![], vec!["note"], vec!["note.trashinfo"]],
            }
            .map(|names| names.into_iter().map(str::to_owned).collect::<Vec<_>>());
            expected.push((way, leads, Some("not_allowed".to_owned()), done, files, info));
        }
    }
    assert_eq!(ends, expected);
}

/// An item in a Trash that has lost its folder of records is in it all the same: shown there, and
/// emptied. (Fault: the host said nothing by which Empty Trash could name it, and the app then said
/// that the Trash was empty.)
#[test]
fn a_trash_without_its_records_can_be_emptied() {
    let (eng, dir) = test_engine();
    let trash = dir.join("home/.local/share/Trash");
    std::fs::create_dir_all(trash.join("files")).unwrap();
    std::fs::write(trash.join("files/note"), "x").unwrap();
    let mut s = Stream::person(&eng);
    let (items, ..) = s.list(1, TRASH_FILES, false);
    let only: Vec<_> = items.iter().map(|item| item.trashed().unwrap()).collect();
    assert!(matches!(&only[..], [Trashed { visit: Some(Visit { record: None, .. }), .. }]), "{only:?}");
    let said = s.change(2, &FolderAsk::EmptyTrash { id: 2, only: Some(only) });
    assert!(matches!(&said, FolderSaid::Done { removed: 1, stopped: None, .. }), "{said:?}");
    assert_eq!((names(&trash), names(&trash.join("files"))), (vec!["files".to_owned(), "info".into()], vec![]));
}

/// What is moved to the Trash as Tracker empties it is either emptied with what was there or in the
/// Trash after, with its record: Tracker waits for the few being moved, and what comes next goes to
/// the folders that are the Trash's by then. (Fault: the folders found as the first went were used to
/// the last, so Tracker removed for good what was put in them after it had taken them.)
#[test]
fn what_comes_to_the_trash_as_tracker_empties_it_is_in_the_trash() {
    let (eng, dir) = test_engine();
    let home = dir.join("home").canonicalize().unwrap();
    let trash = home.join(".local/share/Trash");
    // (One more than goes at once.)
    let items: Vec<String> = (0..65).map(|n| format!("{n:02}")).collect();
    items.iter().for_each(|name| std::fs::write(home.join(name), name).unwrap());
    let emptying = Arc::new(std::sync::Mutex::new(None));
    let (begun, at, first, mut moving) = (emptying.clone(), trash.clone(), home.join("00"), false);
    let watched = disk_calls::watch(&home, move |call, path| {
        moving |= call == DiskCall::Rename && path == first;
        let mut begun = begun.lock().unwrap();
        if moving && begun.is_none() {
            *begun = Emptying::begins(&at);
        }
        Ok(())
    });
    let said = Stream::person(&eng).change(1, &FolderAsk::Trash { id: 1, items: items.iter().map(Source::at).collect() });
    drop(watched);
    assert!(matches!(&said, FolderSaid::Trashed { receipts, stopped: None, .. } if receipts.len() == 65), "{said:?}");
    emptying.lock().unwrap().take().expect("Tracker has its turn between two lots").ends();
    assert_eq!((texts_in(&trash.join("files")), names(&trash.join("info"))), ("64: 64".to_owned(), vec!["64.trashinfo".to_owned()]));
}

/// A file that another takes the place of, and one a Cut lets go of, are in the Trash after also where
/// Tracker is about to empty it as their records are written. (Fault: as above, and the person was
/// told that they were in the Trash.)
#[test]
fn what_is_replaced_as_tracker_empties_the_trash_is_in_the_trash() {
    let mut ends = Vec::new();
    for is_cut in [false, true] {
        let (eng, dir) = test_engine();
        let home = dir.join("home").canonicalize().unwrap();
        let trash = home.join(".local/share/Trash");
        std::fs::create_dir(home.join("to")).unwrap();
        for (file, text) in [("note", if is_cut { "old" } else { "new" }), ("to/note", "old")] {
            std::fs::write(home.join(file), text).unwrap();
        }
        let mut s = Stream::person(&eng);
        s.list(1, TRASH_FILES, false);
        let emptying = Arc::new(std::sync::Mutex::new(None));
        let (begun, at) = (emptying.clone(), trash.clone());
        let watched = disk_calls::watch(&home, move |call, path| {
            let mut begun = begun.lock().unwrap();
            if call == DiskCall::Sync && path.ends_with("Trash/info") && begun.is_none() {
                *begun = Emptying::begins(&at);
            }
            Ok(())
        });
        if is_cut {
            let mut take = Take::open(&eng, Principal::Operator);
            take.listed(&["note"], true);
            take.start(&[]);
            assert_eq!(take.let_go(&["note"]), [true]);
        } else {
            s.transfer(2, TransferOp::Move, &["note"], "to");
            s.ask(&FolderAsk::Choose { id: 2, choice: Choice::Replace });
            let said = s.end_of(2);
            assert!(matches!(done(&said), ([placed], None) if placed.replaced.is_some()), "{said:?}");
        }
        drop(watched);
        if let Some(emptying) = emptying.lock().unwrap().take() {
            emptying.ends();
        }
        ends.push((texts_in(&trash.join("files")), names(&trash.join("info"))));
    }
    assert_eq!(ends, [(); 2].map(|()| ("note: old".to_owned(), vec!["note.trashinfo".to_owned()])));
}

/// A folder that goes back from the Trash (Undo, Restore, or moved out of it) as Tracker empties that
/// is whole where it is said to be back; one that Tracker has by then isn't. (Fault: it was moved out
/// of the folders found before Tracker took them, and Tracker, which had it open, removed what was in
/// it from where it had gone back to.)
#[test]
fn what_leaves_the_trash_as_tracker_empties_it_is_whole() {
    let mut ends = Vec::new();
    for way in ["undo", "restore", "move"] {
        let (eng, dir) = test_engine();
        let home = dir.join("home").canonicalize().unwrap();
        let trash = home.join(".local/share/Trash");
        std::fs::create_dir(home.join("to")).unwrap();
        for folder in ["a", "b"] {
            std::fs::create_dir(home.join(folder)).unwrap();
            std::fs::write(home.join(folder).join("text"), folder).unwrap();
        }
        let mut s = Stream::person(&eng);
        let FolderSaid::Trashed { receipts, .. } = s.change(1, &FolderAsk::Trash { id: 1, items: ["a", "b"].map(Source::at).to_vec() }) else { panic!() };
        let emptying = Arc::new(std::sync::Mutex::new(None));
        let (begun, at, mut moving) = (emptying.clone(), trash.clone(), false);
        let watched = disk_calls::watch(&home, move |call, path| {
            moving |= call == DiskCall::Rename && path.ends_with("Trash/files/a");
            let mut begun = begun.lock().unwrap();
            if moving && begun.is_none() {
                *begun = Emptying::begins(&at);
            }
            Ok(())
        });
        let in_trash = ["a", "b"].map(|name| format!("{TRASH_FILES}/{name}"));
        let said = match way {
            "undo" => s.change(2, &FolderAsk::PutBack { id: 2, receipts }),
            "restore" => s.change(2, &FolderAsk::Restore { id: 2, items: in_trash.map(Source::at).to_vec() }),
            _ => s.transfer(2, TransferOp::Move, &in_trash.each_ref().map(String::as_str), "to"),
        };
        drop(watched);
        emptying.lock().unwrap().take().expect("Tracker has its turn between the two").ends();
        let back = home.join(if way == "move" { "to" } else { "" });
        let (placed, stopped) = done(&said);
        ends.push((way, placed.len(), stopped.is_some(), texts_in(&back.join("a")), back.join("b").exists()));
    }
    assert_eq!(ends, ["undo", "restore", "move"].map(|way| (way, 1, true, "text: a".to_owned(), false)));
}

/// What takes the name of an item as the file it replaces goes to the Trash, as the folder it goes to is
/// looked for after that, or as the folder its copy is made in is written through, isn't moved or copied
/// in its place: it stays, and that file has its name again. (Faults: the item was looked at before the
/// disk had either, which can take long, and not after; then not after the folder was looked for; and a
/// copy, a move to another disk with it, took whatever had the name by then.)
#[test]
fn what_takes_an_items_name_as_a_file_is_replaced_stays() {
    let (mut ends, mut expected) = (Vec::new(), Vec::new());
    let (replaced, copied, dest) = ("Trash/info", "home-uploads", "home/to");
    for (op, from, synced) in [(TransferOp::Move, "", replaced), (TransferOp::Move, "", dest), (TransferOp::Copy, "", replaced), (TransferOp::Copy, "", copied), (TransferOp::Move, "disk", copied)] {
        let (eng, dir) = test_engine();
        let home = dir.join("home").canonicalize().unwrap();
        if !from.is_empty() && another_disk(&home, from).is_none() {
            continue;
        }
        let from = home.join(from);
        std::fs::create_dir(home.join("to")).unwrap();
        for (file, text) in [(from.join("note"), "asked"), (from.join("another"), "another"), (home.join("to/note"), "old")] {
            std::fs::write(file, text).unwrap();
        }
        let (another, note, replaced) = (from.join("another"), from.join("note"), home.join("to/note"));
        let watched = disk_calls::watch(if synced == copied { &eng.state_dir } else { &home }, move |call, path| {
            let is_it = if synced == dest { call == DiskCall::Look && !replaced.exists() } else { call == DiskCall::Sync };
            if is_it && path.ends_with(synced) && another.exists() {
                std::fs::rename(&another, &note).unwrap();
            }
            Ok(())
        });
        let mut s = Stream::person(&eng);
        let note = from.join("note");
        s.transfer(1, op, &[note.strip_prefix(&home).unwrap().to_str().unwrap()], "to");
        s.ask(&FolderAsk::Choose { id: 1, choice: Choice::Replace });
        let said = s.end_of(1);
        drop(watched);
        let there = [note, home.join("to/note")].map(|file| std::fs::read_to_string(file).unwrap_or_default());
        ends.push((op, synced, done(&said).1.map(str::to_owned), there, names(&home.join(".local/share/Trash/files"))));
        expected.push((op, synced, Some("changed".to_owned()), ["another", "old"].map(str::to_owned), vec![]));
    }
    assert_eq!(ends, expected);
}

/// The Trash is moved out of only while its lock is had, however the item is asked for: with its folder
/// of records not one that can be opened, or not one at all, the item stays, and why is said. (Fault:
/// it was moved out with no lock, and an emptying that began by then deleted it on its way.)
#[test]
fn nothing_leaves_a_trash_that_cannot_be_locked() {
    let mut ends = Vec::new();
    for how in ["move", "undo"] {
        let (eng, dir) = test_engine();
        let home = dir.join("home").canonicalize().unwrap();
        let trash = home.join(".local/share/Trash");
        std::fs::create_dir(home.join("to")).unwrap();
        std::fs::write(home.join("note"), "note").unwrap();
        let mut s = Stream::person(&eng);
        s.change(1, &FolderAsk::Trash { id: 1, items: vec![Source::at("note")] });
        std::fs::rename(trash.join("info"), trash.join("kept")).unwrap();
        std::fs::write(trash.join("info"), "").unwrap();
        let note = format!("{TRASH_FILES}/note");
        let said = match how {
            "move" => s.transfer(2, TransferOp::Move, &[&note], "to"),
            _ => s.change(2, &FolderAsk::Return { id: 2, items: vec![olo_armada_proto::folders::Placed { from: "to/note".into(), to: note, ident: None, replaced: None }] }),
        };
        ends.push((how, done(&said).1.is_some(), names(&trash.join("files")), names(&home.join("to"))));
    }
    assert_eq!(ends, ["move", "undo"].map(|how| (how, true, vec!["note".to_owned()], vec![])));
}

/// Stop while what a Copy or a Duplicate will do is worked out ends it at the item it is at, whichever
/// part of that it is in: no later one is looked for, nor another name for that one, and nothing is
/// made. (Fault: Stop was looked at once all had been found, named and counted, which for thousands on
/// a slow disk took longer than the app waits.)
#[test]
fn a_transfer_stopped_as_it_is_planned_ends_there() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    // (Where Stop comes: at which look for which item.)
    let (copy, duplicate) = (TransferOp::Copy, TransferOp::Duplicate);
    let stops = [(copy, "from/2", 1), (copy, "to/2", 1), (copy, "to/2 2", 1), (copy, "from/2", 2), (duplicate, "from/2 copy", 1)];
    let mut ends = Vec::new();
    for (op, at, nth) in stops {
        let (eng, dir) = test_engine();
        let home = dir.join("home").canonicalize().unwrap();
        std::fs::create_dir(home.join("from")).unwrap();
        std::fs::create_dir(home.join("to")).unwrap();
        for file in ["from/1", "from/2", "from/3", "from/2 copy", "to/2", "to/2 2", "to/3"] {
            std::fs::write(home.join(file), "x").unwrap();
        }
        let before = names(&home.join("from")).len() + names(&home.join("to")).len();
        let (stop, later) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicUsize::new(0)));
        let (press, looked, mut looks) = (stop.clone(), later.clone(), 0);
        let watched = disk_calls::watch(&home, move |call, path| {
            let name = path.file_name().unwrap().to_string_lossy();
            let is_later = name.starts_with('3') || name.starts_with("2 ") && !path.ends_with(at);
            looked.fetch_add(usize::from(call == DiskCall::Look && is_later && press.load(Ordering::Acquire)), Ordering::AcqRel);
            looks += usize::from(call == DiskCall::Look && path.ends_with(at));
            press.fetch_or(looks == nth, Ordering::AcqRel);
            Ok(())
        });
        let ctx = super::changes::Ctx { engine: eng.clone(), home: Arc::new(super::Home::open(&home).unwrap()) };
        let (choice, choose) = std::sync::mpsc::channel();
        choice.send(Choice::KeepBoth).unwrap();
        let sources = ["from/1", "from/2", "from/3"].map(Source::at);
        let said = super::changes::transfer(&ctx, 1, op, &sources, "to", &stop, Arc::new(|_| true), &choose);
        drop(watched);
        let made = names(&home.join("from")).len() + names(&home.join("to")).len() - before;
        ends.push((at, nth, stop.load(Ordering::Acquire), later.load(Ordering::Acquire), done(&said).1.map(str::to_owned), made));
    }
    assert_eq!(ends, stops.map(|(_, at, nth)| (at, nth, true, 0, Some("stopped".to_owned()), 0)));
}

/// A transfer says that it is at it while its items are still looked for, and again while they are
/// given names once the person has chosen. (Fault: nothing was said before all had been found and
/// named, and the app took the host for gone after 90 seconds.)
#[test]
fn a_transfer_says_it_is_at_it_as_it_is_planned() {
    let (eng, dir) = test_engine();
    let home = dir.join("home").canonicalize().unwrap();
    std::fs::create_dir(home.join("to")).unwrap();
    for file in ["note", "to/note"] {
        std::fs::write(home.join(file), "x").unwrap();
    }
    let (says, said) = std::sync::mpsc::channel();
    let mut slow = vec![home.join("to/note 2"), home.join("note")];
    let watched = disk_calls::watch(&home, move |call, path| {
        // (The disk takes until then.)
        if call == DiskCall::Look && slow.last().is_some_and(|slow| slow == path) {
            slow.pop();
            said.recv_timeout(HANG_GUARD).expect("it is said to be at it");
            while said.try_recv().is_ok() {}
        }
        Ok(())
    });
    let ctx = super::changes::Ctx { engine: eng.clone(), home: Arc::new(super::Home::open(&home).unwrap()) };
    let (choice, choose) = std::sync::mpsc::channel();
    choice.send(Choice::KeepBoth).unwrap();
    let say = Arc::new(move |line| {
        if matches!(line, FolderSaid::Working { .. }) {
            let _ = says.send(());
        }
        true
    });
    let ended = super::changes::transfer(&ctx, 1, TransferOp::Copy, &[Source::at("note")], "to", &std::sync::atomic::AtomicBool::new(false), say, &choose);
    drop(watched);
    assert_eq!(done(&ended).0.iter().map(|placed| placed.to.as_str()).collect::<Vec<_>>(), ["to/note 2"], "{ended:?}");
}

/// A name taken: the person is asked once for all; Replace puts what it replaces in the
/// Trash (its receipt in the answer, for Undo), Keep Both takes the next free name, and a
/// copy beside itself is "name copy".
#[test]
fn a_name_taken_is_asked_and_nothing_replaced_is_lost() {
    let (eng, dir) = test_engine();
    let home = dir.join("home");
    std::fs::create_dir_all(home.join("to")).unwrap();
    std::fs::write(home.join("a.txt"), b"new").unwrap();
    std::fs::write(home.join("to/a.txt"), b"old").unwrap();
    let mut s = Stream::person(&eng);
    let said = s.transfer(1, TransferOp::Copy, &["a.txt"], "to");
    assert!(matches!(&said, FolderSaid::Conflicts { names, .. } if names.len() == 1 && names[0].name == "a.txt" && names[0].replaceable), "{said:?}");
    s.ask(&FolderAsk::Choose { id: 1, choice: Choice::KeepBoth });
    let said = s.end_of(1);
    assert_eq!(done(&said).0.iter().map(|p| p.to.as_str()).collect::<Vec<_>>(), ["to/a 2.txt"]);
    assert_eq!(s.transfer(2, TransferOp::Copy, &["a.txt"], "to").clone(), s_conflicts(2));
    s.ask(&FolderAsk::Choose { id: 2, choice: Choice::Replace });
    let said = s.end_of(2);
    let placed = done(&said).0;
    let receipt = placed[0].replaced.clone().expect("a receipt for what was replaced");
    assert_eq!(std::fs::read(home.join("to/a.txt")).unwrap(), b"new");
    assert_eq!(std::fs::read(home.join(".local/share/Trash/files").join(&receipt.slot)).unwrap(), b"old");
    let said = s.transfer(3, TransferOp::Duplicate, &["a.txt"], "");
    assert_eq!(done(&said).0[0].to, "a copy.txt");
    assert_eq!(names(&home), [".local", "a copy.txt", "a.txt", "to"]);
}

/// Every refusal the host says is a sentence that ends in one period, however it is put
/// together: a system error is given one, another refusal brings its own. (Fault: some ended
/// in none, and one said in another in two.)
#[test]
fn every_refusal_ends_in_one_period() {
    let mut in_another = Vec::new();
    for source in [
        include_str!("home_changes.rs"),
        include_str!("home_trash.rs"),
        include_str!("home_files.rs"),
        include_str!("home_take.rs"),
        include_str!("home_upload.rs"),
        include_str!("../../armada-proto/src/home_take.rs"),
    ] {
        for words in source.split("/* words */ \"").skip(1).map(|rest| rest.split_once('"').unwrap().0) {
            if words.ends_with("{}") {
                in_another.push(words);
            } else {
                assert!(words.ends_with('.') && !words.ends_with(".."), "{words}");
            }
        }
    }
    assert_eq!(in_another, ["“{}” couldn’t be replaced: {}", "The Trash on this host can’t be opened: {}", "Nothing was replaced, because the host’s Trash can’t be used. {}"]);

    // (Those that end in another refusal, as the host says them; the last is an upload's.)
    let (eng, dir) = test_engine();
    let (home, trash) = (dir.join("home"), dir.join("home/.local/share/Trash"));
    std::fs::create_dir_all(home.join("to")).unwrap();
    for at in ["a.txt", "to/a.txt", "b.txt"] {
        std::fs::write(home.join(at), b"mine").unwrap();
    }
    let mut s = Stream::person(&eng);
    assert!(matches!(s.change(1, &FolderAsk::Trash { id: 1, items: vec![Source::at("b.txt")] }), FolderSaid::Trashed { .. }));
    std::fs::set_permissions(trash.join("info"), std::fs::Permissions::from_mode(0o500)).unwrap();
    assert!(matches!(s.transfer(2, TransferOp::Copy, &["a.txt"], "to"), FolderSaid::Conflicts { .. }));
    s.ask(&FolderAsk::Choose { id: 2, choice: Choice::Replace });
    let said = s.end_of(2);
    std::fs::set_permissions(trash.join("info"), std::fs::Permissions::from_mode(0o700)).unwrap();
    let FolderSaid::Done { stopped: Some(why), .. } = &said else { panic!("{said:?}") };
    assert_eq!(why.words, "“a.txt” couldn’t be replaced: The Trash on this host can’t take a record: Permission denied (os error 13).");
    std::fs::remove_dir_all(&trash).unwrap();
    link("Trash", trash);
    let said = s.change(3, &FolderAsk::Trash { id: 3, items: vec![Source::at("a.txt")] });
    assert_eq!(refused(&said).1, "The Trash on this host can’t be opened: ~/.local/share/Trash leads through links that go round in a loop.");
}

/// A folder that is a file system of its own, made in `dir`: a btrfs subvolume, which a
/// rename from outside it can't reach (`EXDEV`). None where `dir` is on another kind, which
/// doesn't know the call; one that couldn't be made on btrfs fails the test.
fn another_disk(dir: &Path, name: &str) -> Option<std::path::PathBuf> {
    const SUBVOL_CREATE: u64 = 0x5000_940e;
    // (`btrfs_ioctl_vol_args`: a descriptor, then a name of 4,088 bytes at most.)
    let mut args = [0u8; 4096];
    args[8..8 + name.len()].copy_from_slice(name.as_bytes());
    let held = std::fs::File::open(dir).unwrap();
    // SAFETY: an open folder, and the call's own arguments, which it reads alone.
    if unsafe { libc::ioctl(held.as_raw_fd(), SUBVOL_CREATE as _, args.as_mut_ptr()) } != 0 {
        let why = std::io::Error::last_os_error();
        assert!(matches!(why.raw_os_error(), Some(libc::ENOTTY | libc::EOPNOTSUPP | libc::EINVAL)), "no other disk to test with: {why}");
        eprintln!("skipped: {} isn't on btrfs", dir.display());
        return None;
    }
    Some(dir.join(name))
}

/// A pipe among what is copied is passed over and said, and the rest is copied. A move to
/// another disk lets go only of what it copied: a pipe in the folder moved stays where it
/// was, which is said, and a read-only folder goes whole, its mode kept.
#[test]
fn a_move_to_another_disk_removes_only_what_it_copied() {
    let (eng, dir) = test_engine();
    let home = dir.join("home");
    std::fs::create_dir_all(home.join("to")).unwrap();
    std::fs::create_dir_all(home.join("Photos/kept")).unwrap();
    std::fs::create_dir_all(home.join("locked")).unwrap();
    for file in ["a.txt", "Photos/one.jpg", "Photos/kept/two.jpg", "locked/key"] {
        std::fs::write(home.join(file), file).unwrap();
    }
    for pipe in ["pipe", "Photos/pipe"] {
        let path = std::ffi::CString::new(home.join(pipe).as_os_str().as_bytes()).unwrap();
        // SAFETY: a path of the test's own.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    }
    let mut s = Stream::person(&eng);
    let said = s.transfer(1, TransferOp::Copy, &["pipe", "a.txt"], "to");
    assert!(matches!(&said, FolderSaid::Done { placed, skipped, stopped: None, .. } if placed.len() == 1 && skipped == &["pipe"]), "{said:?}");
    assert_eq!(names(&home.join("to")), ["a.txt"]);
    let Some(disk) = another_disk(&home, "disk") else { return };
    std::fs::set_permissions(home.join("locked"), std::fs::Permissions::from_mode(0o555)).unwrap();
    let said = s.transfer(2, TransferOp::Move, &["pipe", "Photos", "locked"], "disk");
    let FolderSaid::Done { placed, skipped, left, stopped: None, .. } = &said else { panic!("{said:?}") };
    assert_eq!(placed.iter().map(|p| p.to.as_str()).collect::<Vec<_>>(), ["disk/Photos", "disk/locked"]);
    assert_eq!((skipped.as_slice(), left.as_deref()), (["pipe".to_owned(), "Photos/pipe".to_owned()].as_slice(), Some("Photos")));
    assert_eq!(names(&home), ["Photos", "a.txt", "disk", "pipe", "to"]);
    assert_eq!(names(&home.join("Photos")), ["pipe"], "what was copied goes, the pipe stays");
    assert_eq!(std::fs::read(disk.join("Photos/kept/two.jpg")).unwrap(), b"Photos/kept/two.jpg");
    assert_eq!(std::fs::read(disk.join("locked/key")).unwrap(), b"locked/key");
    assert_eq!(std::fs::metadata(disk.join("locked")).unwrap().mode() & 0o777, 0o555);
    // (So the test's own folder can be removed.)
    std::fs::set_permissions(disk.join("locked"), std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn s_conflicts(id: u64) -> FolderSaid {
    FolderSaid::Conflicts { id, names: vec![olo_armada_proto::folders::Conflict { name: "a.txt".into(), replaceable: true }] }
}

/// A download lists a link as a link with its words, reads nothing outside home, and
/// sends a file only while it is the one listed (a folder swapped for a link out between
/// the list and the bytes sends nothing of what is there now).
#[test]
fn a_download_reads_only_what_it_listed_in_home() {
    let (eng, dir) = test_engine();
    let home = dir.join("home");
    std::fs::create_dir_all(home.join("proj/src")).unwrap();
    std::fs::write(home.join("proj/src/main.rs"), b"fn main() {}").unwrap();
    std::fs::write(home.join("proj/README"), b"hi").unwrap();
    link(dir.join("outside/secrets"), home.join("proj/out"));
    let mut take = Take::open(&eng, Principal::Operator);
    let (entries, skipped) = take.manifest(&["proj"]);
    let shown: Vec<(String, &Kind)> = entries.iter().map(|e| (String::from_utf8_lossy(&e.path).into_owned(), &e.kind)).collect();
    assert_eq!(shown.iter().map(|(p, _)| p.as_str()).collect::<Vec<_>>(), ["proj", "proj/README", "proj/out", "proj/src", "proj/src/main.rs"]);
    assert_eq!(shown[2].1, &Kind::Link { target: dir.join("outside/secrets").into_os_string().into_encoded_bytes() });
    assert!(skipped.is_empty());
    // (Swapped once listed: the folder for one outside holding a file of the same name.)
    std::fs::rename(home.join("proj/src"), home.join("src-old")).unwrap();
    std::fs::create_dir_all(dir.join("outside/src")).unwrap();
    std::fs::write(dir.join("outside/src/main.rs"), b"not yours").unwrap();
    link(dir.join("outside/src"), home.join("proj/src"));
    let sent = take.start(&[]);
    assert_eq!(sent, vec![(1, Some(b"hi".to_vec())), (4, None)]);
    // (One the person can't read is said so, not as changed. Root reads everything.)
    std::fs::write(home.join("private"), b"x").unwrap();
    std::fs::set_permissions(home.join("private"), std::fs::Permissions::from_mode(0o000)).unwrap();
    // SAFETY: no arguments, no failure.
    if unsafe { libc::geteuid() } != 0 {
        assert_eq!(Take::open(&eng, Principal::Operator).manifest(&["private"]).1, vec![(b"private".to_vec(), Skip::Unreadable)]);
    }
}

/// Six hundred files of long names copied, then downloaded, at once. The names it asks
/// about and what it did are longer than any line the app reads, and all of them come.
/// While the person is asked, the daemon holds a few descriptors in home and not some for
/// each item, which would leave its agents none. An item the download passes over (a
/// pipe) leaves the rest to come.
#[test]
fn many_items_at_once_hold_few_descriptors_and_one_passed_over_stops_none() {
    let (eng, dir) = test_engine();
    let home = std::fs::canonicalize(dir.join("home")).unwrap();
    let taken: Vec<String> = (0..600).map(|n| format!("{n:0>240}")).collect();
    for folder in ["from", "to"] {
        std::fs::create_dir(home.join(folder)).unwrap();
        for name in &taken {
            std::fs::write(home.join(folder).join(name), b"x").unwrap();
        }
    }
    let held = || std::fs::read_dir("/proc/self/fd").unwrap().flatten().filter_map(|e| std::fs::read_link(e.path()).ok()).filter(|at| at.starts_with(&home)).count();
    let files: Vec<String> = taken.iter().map(|name| format!("from/{name}")).collect();
    let mut items: Vec<&str> = files.iter().map(String::as_str).collect();
    let mut s = Stream::person(&eng);
    let said = s.transfer(1, TransferOp::Copy, &items, "to");
    assert!(matches!(&said, FolderSaid::Conflicts { names, .. } if names.iter().map(|c| &c.name).eq(&taken)), "not every name taken was asked about");
    let planned = held();
    s.ask(&FolderAsk::Choose { id: 1, choice: Choice::KeepBoth });
    assert!(done(&s.end_of(1)).0.iter().map(|p| &p.from).eq(&files));

    let pipe = std::ffi::CString::new(home.join("from/pipe").to_string_lossy().into_owned()).unwrap();
    // SAFETY: a path of the test's own.
    assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o600) }, 0);
    items.insert(0, "from/pipe");
    let mut take = Take::open(&eng, Principal::Operator);
    let (entries, skipped) = take.manifest(&items);
    let listed = held();
    assert_eq!((entries.len(), skipped), (600, vec![(b"pipe".to_vec(), Skip::NotAFile)]));
    assert!(take.start(&[]).iter().all(|(_, bytes)| bytes.as_deref() == Some(b"x")));
    assert!(planned < 30 && listed < 30, "{planned} descriptors held by a plan, {listed} by a list");
}

fn ident_at(path: &Path) -> Ident {
    let item = path.symlink_metadata().unwrap();
    Ident { dev: item.dev(), ino: item.ino() }
}

/// A download's stream, as the app keeps it.
struct Take {
    home: std::path::PathBuf,
    to: UnixStream,
    from: BufReader<UnixStream>,
}

impl Take {
    fn open(eng: &Arc<ArmadaEngine>, principal: Principal) -> Take {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let people = principal == Principal::Operator;
        let serving = eng.clone();
        std::thread::spawn(move || crate::endpoints::serve_rpc(&serving, theirs, principal, people));
        ours.set_read_timeout(Some(HANG_GUARD)).unwrap();
        let mut to = ours.try_clone().unwrap();
        let header = serde_json::to_string(&FileHeader { ask: FileAsk::HomeTake {}, user: None }).unwrap();
        to.write_all(format!("{FILES_HEADER} {header}\n").as_bytes()).unwrap();
        Take { home: eng.home_dir.clone(), to, from: BufReader::new(ours) }
    }

    fn first(&mut self) -> FileAnswer {
        let mut line = String::new();
        self.from.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    fn ask(&mut self, ask: &Ask) {
        self.to.write_all(format!("{}\n", serde_json::to_string(ask).unwrap()).as_bytes()).unwrap();
    }

    fn reply(&mut self) -> Reply {
        let mut line = String::new();
        self.from.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("{e}: {line:?}"))
    }

    /// What the host lists of `items`, a Cut's or a Copy's, and what it passes over.
    fn listed(&mut self, items: &[&str], cut: bool) -> (Vec<Entry>, Vec<(Vec<u8>, Skip)>) {
        assert!(self.first().ok);
        for item in items {
            let ident = cut.then(|| ident_at(&self.home.join(item)));
            self.ask(&Ask::Item { path: (*item).into(), ident });
        }
        self.ask(&Ask::EndItems { cut });
        let (mut entries, mut skipped) = (Vec::new(), Vec::new());
        loop {
            match self.reply() {
                Reply::Entry(entry) => entries.push(entry),
                Reply::Skipped { path, why, .. } => skipped.push((path, why)),
                Reply::EndManifest => return (entries, skipped),
                other => panic!("{other:?}"),
            }
        }
    }

    fn manifest(&mut self, items: &[&str]) -> (Vec<Entry>, Vec<(Vec<u8>, Skip)>) {
        self.listed(items, false)
    }

    /// Every item let go of now they have come: whether each went to the Trash.
    fn let_go(&mut self, items: &[&str]) -> Vec<bool> {
        self.ask(&Ask::LetGo { roots: (0..items.len()).collect() });
        (0..items.len())
            .map(|at| match self.reply() {
                Reply::Went { root, .. } if root == at => true,
                Reply::Stayed { root, code, .. } if root == at => {
                    assert_eq!(code, "changed", "{}", items[at]);
                    false
                }
                other => panic!("{other:?}"),
            })
            .collect()
    }

    /// The files sent, by entry: their bytes, or none where said changed.
    fn start(&mut self, skip: &[usize]) -> Vec<(usize, Option<Vec<u8>>)> {
        for roots in skip.chunks(take::SKIPPED_AT_ONCE) {
            self.ask(&Ask::Skip { roots: roots.to_vec() });
        }
        self.ask(&Ask::Start);
        let mut sent = Vec::new();
        loop {
            match self.reply() {
                Reply::File { entry, size } => {
                    let mut bytes = vec![0; size as usize];
                    self.from.read_exact(&mut bytes).unwrap();
                    match self.reply() {
                        Reply::Digest { .. } => sent.push((entry, Some(bytes))),
                        Reply::Changed { .. } => sent.push((entry, None)),
                        other => panic!("{other:?}"),
                    }
                }
                Reply::Changed { entry } => sent.push((entry, None)),
                Reply::Done => return sent,
                other => panic!("{other:?}"),
            }
        }
    }
}

/// A Cut to another computer lets go only of what it sent. An item another program replaced
/// once its bytes had gone, a folder something new came into, and one with a pipe in it,
/// which was never sent, stay where they are, and what didn't change goes to the Trash.
/// (Fault: each was put in the Trash by its path, whatever was there by then.)
#[test]
fn a_cut_lets_go_only_of_what_it_sent() {
    let (eng, dir) = test_engine();
    let home = dir.join("home");
    std::fs::create_dir_all(home.join("Dir/in")).unwrap();
    for (at, text) in [("A.txt", "sent"), ("Dir/in/one", "one"), ("B.txt", "b"), ("Same/x", "x"), ("Part/x", "x")] {
        std::fs::create_dir_all(home.join(at).parent().unwrap()).unwrap();
        std::fs::write(home.join(at), text).unwrap();
    }
    link("x", home.join("Same/link"));
    let pipe = CString::new(home.join("Part/pipe").into_os_string().into_encoded_bytes()).unwrap();
    // SAFETY: a path of the test's own.
    assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o600) }, 0);
    let mut take = Take::open(&eng, Principal::Operator);
    let items = ["A.txt", "Dir", "B.txt", "Same", "Part"];
    assert_eq!(take.listed(&items, true).1, [(b"Part/pipe".to_vec(), Skip::NotAFile)]);
    assert_eq!(take.start(&[]).len(), 5);
    std::fs::write(home.join("A.new"), b"written since").unwrap();
    std::fs::rename(home.join("A.new"), home.join("A.txt")).unwrap();
    std::fs::write(home.join("Dir/in/two"), b"came since").unwrap();
    let went = take.let_go(&items);
    assert_eq!(std::fs::read(home.join("A.txt")).unwrap(), b"written since");
    assert_eq!(names(&home.join("Dir/in")), ["one", "two"]);
    assert_eq!(names(&home.join(".local/share/Trash/files")), ["B.txt", "Same"]);
    assert_eq!(names(&home.join(".local/share/Trash/info")), ["B.txt.trashinfo", "Same.trashinfo"]);
    assert_eq!(went, [false, false, true, true, false]);
    assert_eq!(names(&home.join("Part")), ["pipe", "x"]);
}

#[test]
fn a_cut_moves_both_hard_links_unless_their_contents_changed() {
    for split in [false, true] {
        let (eng, dir) = test_engine();
        let home = dir.join("home");
        std::fs::write(home.join("A"), "old").unwrap();
        for alias in ["B", "C"] {
            std::fs::hard_link(home.join("A"), home.join(alias)).unwrap();
        }
        let mut take = Take::open(&eng, Principal::Operator);
        take.listed(&["A", "B", "C"], true);
        assert_eq!(take.start(&[]).len(), 3);
        take.ask(&Ask::LetGo { roots: if split { vec![0] } else { vec![0, 1] } });
        assert!(matches!(take.reply(), Reply::Went { root: 0, .. }));
        if split {
            take.ask(&Ask::LetGo { roots: vec![1] });
        }
        let reply = take.reply();
        assert!(matches!(reply, Reply::Went { root: 1, .. }), "{reply:?}");
        assert_eq!(names(&home.join(TRASH_FILES)), ["A", "B"]);
        assert_eq!(names(&home.join(".local/share/Trash/info")), ["A.trashinfo", "B.trashinfo"]);
        edit_in_place(&home.join("C"), "NEW");
        take.ask(&Ask::LetGo { roots: vec![2] });
        assert!(matches!(take.reply(), Reply::Stayed { root: 2, .. }));
        assert_eq!(std::fs::read(home.join("C")).unwrap(), b"NEW");
    }
}

/// Empty Trash removes only what is in the Trash: where `files` or `info` in it is a link
/// to another folder of home, nothing there is removed. (Fault: a Trash whose `files` led
/// to Documents emptied Documents.)
#[test]
fn a_trash_folder_that_is_a_link_is_never_emptied() {
    for part in ["files", "info"] {
        let (eng, dir) = test_engine();
        let home = dir.join("home");
        let trash = home.join(".local/share/Trash");
        std::fs::create_dir_all(&trash).unwrap();
        std::fs::create_dir(home.join("Documents")).unwrap();
        std::fs::write(home.join("Documents/thesis.trashinfo"), b"three years").unwrap();
        for own in ["files", "info"] {
            if own == part { link("../../../Documents", trash.join(own)) } else { std::fs::create_dir(trash.join(own)).unwrap() }
        }
        let mut s = Stream::person(&eng);
        let said = s.change(1, &FolderAsk::EmptyTrash { id: 1, only: None });
        assert_eq!(names(&home.join("Documents")), ["thesis.trashinfo"], "{part}: {said:?}");
        assert_eq!(refused(&said).0, "not_a_folder", "{part}: {said:?}");
        // (Nor is anything put there as if it were the Trash.)
        std::fs::write(home.join("a.txt"), b"a").unwrap();
        assert_eq!(refused(&s.change(2, &FolderAsk::Trash { id: 2, items: vec![Source::at("a.txt")] })).0, "not_a_folder", "{part}");
        assert_eq!(names(&home.join("Documents")), ["thesis.trashinfo"], "{part}");
    }
}

/// Emptying the Trash removes the records of what it removed. One with no item yet, which
/// another program is about to move there, keeps its record. (Fault: every record went, and
/// what came in as the Trash was emptied couldn't be put back.)
#[test]
fn emptying_the_trash_leaves_the_record_of_an_item_on_its_way_there() {
    let (eng, dir) = test_engine();
    let home = dir.join("home");
    let trash = home.join(".local/share/Trash");
    std::fs::write(home.join("old.txt"), b"old").unwrap();
    let mut s = Stream::person(&eng);
    assert!(matches!(s.change(1, &FolderAsk::Trash { id: 1, items: vec![Source::at("old.txt")] }), FolderSaid::Trashed { stopped: None, .. }));
    std::fs::write(trash.join("info/coming.txt.trashinfo"), b"[Trash Info]\n").unwrap();
    assert!(matches!(s.change(2, &FolderAsk::EmptyTrash { id: 2, only: None }), FolderSaid::Done { removed: 1, stopped: None, .. }));
    assert!(names(&trash.join("files")).is_empty());
    assert_eq!(names(&trash.join("info")), ["coming.txt.trashinfo"]);
}

/// A move to another disk lets go of the original only once the copy is known to be on that
/// disk. (Fault: a disk that couldn't be asked, or that failed to write, still lost the
/// original.)
#[test]
fn a_move_whose_copy_cannot_be_made_safe_keeps_the_original() {
    let (eng, dir) = test_engine();
    let home = dir.join("home");
    std::fs::write(home.join("plan.txt"), b"mine").unwrap();
    let Some(disk) = another_disk(&home, "disk") else { return };
    // (A folder that can be written to but not read can't be opened to write its disk
    // through. Root opens any.)
    std::fs::set_permissions(&disk, std::fs::Permissions::from_mode(0o300)).unwrap();
    // SAFETY: no arguments, no failure.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let mut s = Stream::person(&eng);
    let said = s.transfer(1, TransferOp::Move, &["plan.txt"], "disk");
    std::fs::set_permissions(&disk, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(std::fs::read(home.join("plan.txt")).ok().as_deref(), Some(b"mine".as_slice()), "{said:?}");
    assert!(done(&said).0.is_empty() && done(&said).1.is_some(), "{said:?}");
    assert!(names(&disk).is_empty());
}

/// A folder renamed while the person is asked about the names taken in it is no longer the
/// one they chose: nothing is put in it under its new name. (Fault: the copy went on into the
/// folder held.)
#[test]
fn a_folder_renamed_while_the_person_is_asked_takes_nothing() {
    let (eng, dir) = test_engine();
    let home = dir.join("home");
    std::fs::create_dir(home.join("to")).unwrap();
    std::fs::write(home.join("a.txt"), b"new").unwrap();
    std::fs::write(home.join("to/a.txt"), b"old").unwrap();
    let mut s = Stream::person(&eng);
    assert_eq!(s.transfer(1, TransferOp::Copy, &["a.txt"], "to"), s_conflicts(1));
    std::fs::rename(home.join("to"), home.join("to-old")).unwrap();
    std::fs::create_dir(home.join("to")).unwrap();
    s.ask(&FolderAsk::Choose { id: 1, choice: Choice::KeepBoth });
    let said = s.end_of(1);
    assert_eq!((names(&home.join("to-old")), names(&home.join("to"))), (vec!["a.txt".to_owned()], Vec::new()), "{said:?}");
    assert!(done(&said).1.is_some(), "{said:?}");
}

/// An agent can't download a host's files or make a folder through the host picker; a
/// person's picker makes one only in home, at the next free name, and a name typed that is
/// taken is refused, never made as another.
#[test]
fn the_picker_makes_folders_in_home_for_a_person_alone() {
    let (eng, dir) = test_engine();
    let home = dir.join("home");
    let ask = |caller: CallerContext, dir: &Path| {
        eng.handle(RpcEnvelope { id: 1, caller, request: Request::FsMakeFolder { dir: dir.to_string_lossy().into_owned(), name: "New Folder".into(), exact: false } })
    };
    for at in [dir.join("outside"), home.join("..")] {
        let r = ask(CallerContext::operator(), &at);
        assert_eq!(r.error_code.as_deref(), Some("outside_home"), "{at:?}: {r:?}");
    }
    for want in ["New Folder", "New Folder 2"] {
        let r = ask(CallerContext::operator(), &home);
        assert!(matches!(&r.data, Some(ResponseData::FolderMade { path }) if *path == home.join(want).to_string_lossy()), "{r:?}");
    }
    assert_eq!(names(&dir.join("outside")), ["secrets"]);
    let typed =
        eng.handle(RpcEnvelope { id: 1, caller: CallerContext::operator(), request: Request::FsMakeFolder { dir: home.to_string_lossy().into_owned(), name: "New Folder".into(), exact: true } });
    assert_eq!(typed.error_code.as_deref(), Some("taken"), "{typed:?}");
    // (A folder whose name ends in a space is that folder, not one named without it.)
    for name in ["Plans", "Plans "] {
        std::fs::create_dir(home.join(name)).unwrap();
    }
    assert!(ask(CallerContext::operator(), &home.join("Plans ")).ok);
    assert_eq!((names(&home.join("Plans")), names(&home.join("Plans "))), (Vec::new(), vec!["New Folder".to_owned()]));

    let m = AgentManifest::minimal("t", "b", CliKind::Claude, "/srv/t");
    assert!(eng.handle(RpcEnvelope { id: 1, caller: CallerContext::operator(), request: Request::AgentUpsert { manifest: m, start_now: false } }).ok);
    let id = eng.db.get_agent("t", "b").unwrap().agent_id;
    let r = ask(CallerContext::agent(&id), &home);
    assert_eq!(r.error_code.as_deref(), Some("forbidden"), "{r:?}");
    let principal = eng.endpoints.open(&eng, "t", "b", &id, false).unwrap().principal();
    let mut take = Take::open(&eng, principal);
    assert_eq!(take.first().code.as_deref(), Some("forbidden"));
    assert_eq!(names(&home), ["New Folder", "New Folder 2", "Plans", "Plans "]);
}

/// Exactly as many as a Find shows is all there are: it says there are more only once one
/// more is there. (Fault: at 5,000 the walk stopped without looking on, and the app said
/// that was all of them with thousands left.)
#[test]
fn a_find_says_there_are_more_only_when_there_are() {
    let (eng, dir) = test_engine();
    let home = dir.join("home");
    std::fs::create_dir(home.join("many")).unwrap();
    for n in 0..MAX_HITS {
        std::fs::write(home.join(format!("many/hit-{n}")), b"").unwrap();
    }
    let mut s = Stream::person(&eng);
    let mut find = |id: u64| {
        s.ask(&FolderAsk::Find { id, text: "hit-".into(), mode: FindMode::Names, under: "many".into(), everything: true });
        let mut found = 0;
        loop {
            match s.next().expect("an answer") {
                FolderSaid::Found { hits, .. } => found += hits.len(),
                FolderSaid::FindDone { more, .. } => return (found, more),
                FolderSaid::FindProgress { .. } => {}
                other => panic!("{other:?}"),
            }
        }
    };
    assert_eq!(find(1), (MAX_HITS, false));
    std::fs::write(home.join("many/hit-more"), b"").unwrap();
    assert_eq!(find(2), (MAX_HITS, true));
}

/// A Find in a folder the host can't read says it failed, also where the index of names has
/// all the rest; one in the folder above finds the rest and is done. (Fault: it said there
/// was nothing there.)
#[test]
fn a_find_in_a_folder_that_cannot_be_read_says_so() {
    // SAFETY: no arguments, no failure.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let (eng, dir) = test_engine();
    let locked = dir.join("home/locked");
    std::fs::create_dir_all(&locked).unwrap();
    std::fs::write(dir.join("home/key.txt"), "").unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    let mut s = Stream::person(&eng);
    let mut find = |id, under: &str, everything| s.change(id, &FolderAsk::Find { id, text: "key".into(), mode: FindMode::Names, under: under.into(), everything });
    let until = std::time::Instant::now() + HANG_GUARD;
    while !matches!(find(9, "", false), FolderSaid::FindDone { from_index: true, .. }) {
        assert!(std::time::Instant::now() < until, "the index never answered");
        std::thread::sleep(Duration::from_millis(20));
    }
    let said = [(1, "locked", true), (2, "locked", false), (3, "", true), (4, "", false)].map(|(id, under, everything)| find(id, under, everything));
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
    for there in &said[..2] {
        assert!(matches!(there, FolderSaid::Refused { code, .. } if code == "failed"), "{there:?}");
    }
    for above in &said[2..] {
        assert!(matches!(above, FolderSaid::FindDone { more: false, .. }), "{above:?}");
    }
}

/// Find reads only home: a name or a line behind a link out is never found, by the index
/// or by a walk; the index is let go once no file manager is open on the host.
#[test]
fn find_stays_in_home_and_its_index_is_let_go() {
    let (eng, dir) = test_engine();
    let home = dir.join("home");
    std::fs::create_dir_all(home.join("notes")).unwrap();
    std::fs::write(home.join("notes/plan-key.txt"), b"the key is here").unwrap();
    std::fs::create_dir(home.join(".keys")).unwrap();
    std::fs::write(home.join(".keys/key.pem"), b"kept").unwrap();
    std::fs::write(dir.join("outside/secrets/other-key.txt"), b"the key is there").unwrap();
    link(dir.join("outside/secrets"), home.join("away"));
    let mut s = Stream::person(&eng);
    let find_under = |s: &mut Stream, id: u64, under: &str, text: &str, mode: FindMode, everything: bool| {
        s.ask(&FolderAsk::Find { id, text: text.into(), mode, under: under.into(), everything });
        let mut hits = Vec::new();
        loop {
            match s.next().expect("an answer") {
                FolderSaid::Found { hits: more, .. } => hits.extend(more.into_iter().map(|h| h.path)),
                FolderSaid::FindDone { from_index, .. } => return (hits, from_index),
                FolderSaid::FindProgress { .. } => {}
                other => panic!("{other:?}"),
            }
        }
    };
    let find = |s: &mut Stream, id: u64, text: &str, mode: FindMode, everything: bool| find_under(s, id, "", text, mode, everything);
    for (id, mode, everything) in [(1, FindMode::Names, true), (2, FindMode::Contents, false), (3, FindMode::Either, true)] {
        let (mut hits, _) = find(&mut s, id, "key", mode, everything);
        hits.retain(|h| !(everything && h.starts_with(".keys")));
        hits.sort();
        assert_eq!(hits, ["notes/plan-key.txt"], "{mode:?}");
    }
    // (By the index, once walked: its walk happens on a thread of its own.)
    let until = std::time::Instant::now() + HANG_GUARD;
    let (hits, from_index) = loop {
        let (hits, from_index) = find(&mut s, 4, "key", FindMode::Names, false);
        if from_index || std::time::Instant::now() > until {
            break (hits, from_index);
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(from_index, "the index never came");
    assert_eq!(hits, ["notes/plan-key.txt"]);
    // (By a walk's rule: a capital typed is one looked for, and a letter's other forms are
    // the letter. Fault: the index passed over a name with “ς” in it for “σ”.)
    assert_eq!(find(&mut s, 7, "KEY", FindMode::Names, false), (Vec::new(), true));
    std::fs::write(home.join("οδος.txt"), b"").unwrap();
    while find(&mut s, 8, "οδοσ", FindMode::Names, false) != (vec!["οδος.txt".to_owned()], true) {
        assert!(std::time::Instant::now() < until, "a name found by walking, and not by the index");
        std::thread::sleep(Duration::from_millis(20));
    }
    // (What the index can't answer is found all the same: in a hidden folder, which it
    // leaves out, and one letter.)
    assert_eq!(find_under(&mut s, 5, ".keys", "key", FindMode::Names, false), (vec![".keys/key.pem".to_owned()], false));
    assert_eq!(find(&mut s, 6, "k", FindMode::Names, false), (vec!["notes/plan-key.txt".to_owned()], false));
    let ino = std::fs::metadata(&home).unwrap().ino();
    assert!(watched(ino) && super::find::is_kept(&home), "the index doesn't follow home");
    drop(s);
    super::find::linger_now(&home);
    assert!(!super::find::is_kept(&home), "the index was kept with no stream open");
    let until = std::time::Instant::now() + HANG_GUARD;
    while watched(ino) && std::time::Instant::now() < until {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!watched(ino), "the index let go still follows home's folders");
}

/// What every file under `dir` holds, by its path in it.
fn files_in(dir: &Path) -> Vec<(String, String)> {
    let mut found = Vec::new();
    let mut folders = vec![dir.to_owned()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(&folder).into_iter().flatten().flatten() {
            if entry.file_type().unwrap().is_dir() {
                folders.push(entry.path());
            } else {
                found.push((entry.path().strip_prefix(dir).unwrap().to_string_lossy().into_owned(), std::fs::read_to_string(entry.path()).unwrap()));
            }
        }
    }
    found.sort();
    found
}

fn has(files: &[(String, String)], path: &str, text: &str) -> bool {
    files.iter().any(|(p, t)| p == path && t == text)
}

/// A move to another disk, whose copy the disk then fails to keep: what a person changed in
/// the copy or added to it meanwhile stays, and so does the original. Nobody sees the copy
/// before the disk has its files. (Fault: the whole copy was deleted, the person's own
/// changes with it.)
#[test]
fn what_is_changed_in_a_copy_before_its_disk_fails_is_kept() {
    let (eng, dir) = test_engine();
    let home = dir.join("home").canonicalize().unwrap();
    std::fs::create_dir(home.join("Trip")).unwrap();
    std::fs::write(home.join("Trip/plan.txt"), "plan").unwrap();
    let Some(disk) = another_disk(&home, "disk") else { return };
    let copy = disk.join("Trip");
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (seen2, copy2) = (seen.clone(), copy.clone());
    let watched = disk_calls::watch(&disk, move |call, _| {
        if call != DiskCall::Sync {
            return Ok(());
        }
        seen2.lock().unwrap().push((copy2.exists(), being_written(copy2.parent().unwrap())));
        if !copy2.exists() {
            return Ok(());
        }
        std::fs::write(copy2.join("mine.txt"), "mine").unwrap();
        std::fs::write(copy2.join("plan.txt"), "a better plan").unwrap();
        Err(std::io::Error::from_raw_os_error(libc::EIO))
    });
    let mut s = Stream::person(&eng);
    let said = s.transfer(1, TransferOp::Move, &["Trip"], "disk");
    drop(watched);
    assert_eq!(files_in(&home.join("Trip")), [("plan.txt".to_owned(), "plan".to_owned())], "{said:?}");
    let kept = files_in(&disk);
    assert!(has(&kept, "Trip/mine.txt", "mine") && has(&kept, "Trip/plan.txt", "a better plan"), "{kept:?} {said:?}");
    assert!(matches!(&said, FolderSaid::Done { placed, left: Some(left), .. } if placed.len() == 1 && left == "Trip"), "both are there, which isn't said: {said:?}");
    // (The first is asked of what the file was written with, which alone hears of every write
    // that failed.)
    assert_eq!(seen.lock().unwrap().as_slice(), [(false, 1), (true, 0)], "the copy was in its place before the disk had its files, or its file was closed before that");
}

/// A move to another disk lets go of an original only while its copy is still there: a file
/// taken out of the copy before the move ends stays where it was, and so does a folder
/// renamed since it was copied. (Fault: the file was in neither place, and the renamed
/// folder was deleted by a name nobody had copied.)
#[test]
fn a_move_to_another_disk_keeps_what_its_copy_no_longer_has() {
    let (eng, dir) = test_engine();
    let home = dir.join("home").canonicalize().unwrap();
    std::fs::create_dir_all(home.join("Trip/draft")).unwrap();
    for file in ["Trip/a.txt", "Trip/b.txt", "Trip/draft/c.txt"] {
        std::fs::write(home.join(file), file).unwrap();
    }
    let Some(disk) = another_disk(&home, "disk") else { return };
    let (from, copy) = (home.join("Trip"), disk.join("Trip"));
    let watched = disk_calls::watch(&disk, move |call, _| {
        if call == DiskCall::Sync {
            let _ = std::fs::rename(from.join("draft"), from.join("final"));
            let _ = std::fs::remove_file(copy.join("b.txt"));
        }
        Ok(())
    });
    let mut s = Stream::person(&eng);
    let said = s.transfer(1, TransferOp::Move, &["Trip"], "disk");
    drop(watched);
    let left = files_in(&home.join("Trip"));
    assert!(has(&left, "b.txt", "Trip/b.txt"), "a file is in neither place: {left:?} {said:?}");
    assert!(has(&left, "final/c.txt", "Trip/draft/c.txt"), "a folder renamed since it was copied went: {left:?}");
    assert!(!home.join("Trip/a.txt").exists() && disk.join("Trip/a.txt").exists());
    assert!(matches!(&said, FolderSaid::Done { left: Some(left), stopped: None, .. } if left == "Trip"), "{said:?}");
}

/// A move to another disk whose copies are edited while that disk is still writing them down,
/// before they have their names or after, keeps the originals: also where an edit left a file's
/// length and its time as they were. (Fault: the original went, and what was in it was
/// nowhere.)
#[test]
fn a_move_to_another_disk_keeps_the_original_of_a_copy_edited_meanwhile() {
    for staged in [false, true] {
        let (eng, dir) = test_engine();
        let home = dir.join("home").canonicalize().unwrap();
        std::fs::create_dir(home.join("Trip")).unwrap();
        for file in ["Trip/plan.txt", "Trip/same.txt", "note.txt"] {
            std::fs::write(home.join(file), "text").unwrap();
        }
        let Some(disk) = another_disk(&home, "disk") else { return };
        let copies = disk.clone();
        let watched = disk_calls::watch(&disk, move |call, _| {
            let folder = if staged { names(&copies).into_iter().find(|name| name.starts_with('.')).unwrap_or_default() } else { String::new() };
            for copy in ["Trip/plan.txt", "note.txt"].map(|copy| copies.join(&folder).join(copy)) {
                if call == DiskCall::Sync && std::fs::read(&copy).is_ok_and(|bytes| bytes == b"text") {
                    edit_in_place(&copy, "TEXT");
                }
            }
            Ok(())
        });
        let mut s = Stream::person(&eng);
        let said = s.transfer(1, TransferOp::Move, &["Trip", "note.txt"], "disk");
        drop(watched);
        let left: Vec<_> = files_in(&home).into_iter().filter(|(path, _)| !path.starts_with("disk")).collect();
        assert_eq!(left, [("Trip/plan.txt".to_owned(), "text".to_owned()), ("note.txt".to_owned(), "text".to_owned())], "staged {staged}: {said:?}");
        assert!(has(&files_in(&disk), "Trip/same.txt", "text") && has(&files_in(&disk), "note.txt", "TEXT"));
    }
}

/// The copy is looked at again once its original is out of reach, right before that goes: a
/// copy edited or taken away by then keeps the original, in the folder it was in. (Fault: the
/// one look at it came first, and the original went with nothing left of what was in it.)
#[test]
fn a_move_to_another_disk_looks_at_each_copy_again_as_its_original_goes() {
    let (eng, dir) = test_engine();
    let home = dir.join("home").canonicalize().unwrap();
    std::fs::create_dir_all(home.join("Trip/in")).unwrap();
    for file in ["Trip/in/edited", "Trip/taken", "Trip/same"] {
        std::fs::write(home.join(file), "old").unwrap();
    }
    let Some(disk) = another_disk(&home, "disk") else { return };
    let copies = disk.join("Trip");
    let watched = disk_calls::watch(&home, move |call, path| {
        if call == DiskCall::Rename && path.ends_with("Trip/in/edited") && copies.exists() {
            edit_in_place(&copies.join("in/edited"), "NEW");
        }
        if call == DiskCall::Rename && path.ends_with("Trip/taken") && copies.exists() {
            let _ = std::fs::remove_file(copies.join("taken"));
        }
        Ok(())
    });
    let mut s = Stream::person(&eng);
    let said = s.transfer(1, TransferOp::Move, &["Trip"], "disk");
    drop(watched);
    let old = |path: &str| (path.to_owned(), "old".to_owned());
    assert_eq!(files_in(&home.join("Trip")), [old("in/edited"), old("taken")], "{said:?}");
    assert_eq!(files_in(&disk), [("Trip/in/edited".to_owned(), "NEW".to_owned()), old("Trip/same")], "{said:?}");
    assert!(matches!(&said, FolderSaid::Done { left: Some(left), .. } if left == "Trip"), "{said:?}");
}

/// The last look at an original and its going are apart: another file put at its name right
/// then and an edit made right then both stay where the person has them, also on a disk that
/// can't have a program wait to write (NFS), and where the edit left a file's length and its
/// time as they were. (Fault: whatever had the name went, for good.)
#[test]
fn a_move_to_another_disk_keeps_what_takes_an_originals_place_as_it_goes() {
    for waits in [true, false] {
        let (eng, dir) = test_engine();
        let home = dir.join("home").canonicalize().unwrap();
        std::fs::create_dir(home.join("Trip")).unwrap();
        for file in ["Trip/edited", "Trip/moving", "Trip/same", "Trip/swapped", "swapped"] {
            std::fs::write(home.join(file), "old").unwrap();
        }
        let Some(disk) = another_disk(&home, "disk") else { return };
        let holds = Quiet::of(&std::fs::File::open(home.join("Trip")).unwrap(), c"edited").is_ok_and(|held| held.is_some());
        assert!(holds, "btrfs has a program wait");
        let (from, mut tried) = (home.clone(), false);
        let watched = disk_calls::watch(&home, move |call, path| {
            let name = path.file_name().and_then(|name| name.to_str()).unwrap_or_default();
            match (call, name) {
                (DiskCall::Hold, _) if !waits => return Err(std::io::ErrorKind::Unsupported.into()),
                // (Moved as on one disk at first, which finds that it isn't.)
                (DiskCall::Rename, "swapped") if path.parent() == Some(&from) && !std::mem::replace(&mut tried, true) => {}
                (DiskCall::Rename, "swapped") if path.starts_with(&from) => {
                    let new = path.with_file_name("new");
                    std::fs::write(&new, "another").unwrap();
                    std::fs::rename(new, path).unwrap();
                }
                (DiskCall::Rename, "moving") | (DiskCall::Remove, "edited") if !waits => edit_in_place(path, "NEW"),
                (DiskCall::Remove, "edited") => {
                    // (It waits for the file to have its name again: here it only asks.)
                    let asked = std::fs::OpenOptions::new().write(true).custom_flags(libc::O_NONBLOCK).open(path);
                    assert_eq!(asked.err().map(|e| e.kind()), Some(std::io::ErrorKind::WouldBlock));
                }
                _ => {}
            }
            Ok(())
        });
        let mut s = Stream::person(&eng);
        let said = s.transfer(1, TransferOp::Move, &["Trip", "swapped"], "disk");
        drop(watched);
        let left: Vec<_> = files_in(&home).into_iter().filter(|(path, _)| !path.starts_with("disk")).collect();
        let mut stays = vec![("Trip/edited", if waits { "old" } else { "NEW" }), ("Trip/moving", "NEW"), ("Trip/swapped", "another"), ("swapped", "another")];
        stays.retain(|(path, _)| !waits || *path != "Trip/moving");
        assert_eq!(left, stays.iter().map(|(path, text)| ((*path).to_owned(), (*text).to_owned())).collect::<Vec<_>>(), "waits {waits}: {said:?}");
        assert_eq!(files_in(&disk).len(), 5, "{said:?}");
    }
}

/// The copy is there still, unchanged, as its original goes for good: one deleted, moved
/// away, replaced or edited right before that keeps the original. (Fault: a copy held can't be
/// written to, but it can lose its name, and the last of what was in it went.)
#[test]
fn a_move_to_another_disk_keeps_the_original_of_a_copy_that_goes_at_the_last_moment() {
    let mut kept = Vec::new();
    for waits in [true, false] {
        let (eng, dir) = test_engine();
        let home = dir.join("home").canonicalize().unwrap();
        std::fs::create_dir(home.join("Trip")).unwrap();
        for file in ["Trip/edited", "Trip/moved", "Trip/replaced", "Trip/same", "deleted"] {
            std::fs::write(home.join(file), "old").unwrap();
        }
        let Some(disk) = another_disk(&home, "disk") else { return };
        let copies = disk.clone();
        let watched = disk_calls::watch(&home, move |call, path| {
            match (call, path.file_name().and_then(|name| name.to_str()).unwrap_or_default()) {
                (DiskCall::Hold, _) if !waits => return Err(std::io::ErrorKind::Unsupported.into()),
                (DiskCall::Remove, "deleted") => std::fs::remove_file(copies.join("deleted")).unwrap(),
                (DiskCall::Remove, "moved") => std::fs::rename(copies.join("Trip/moved"), copies.join("elsewhere")).unwrap(),
                (DiskCall::Remove, "replaced") => {
                    std::fs::write(copies.join("new"), "another").unwrap();
                    std::fs::rename(copies.join("new"), copies.join("Trip/replaced")).unwrap();
                }
                (DiskCall::Remove, "edited") if !waits => edit_in_place(&copies.join("Trip/edited"), "NEW"),
                _ => {}
            }
            Ok(())
        });
        let mut s = Stream::person(&eng);
        let said = s.transfer(1, TransferOp::Move, &["Trip", "deleted"], "disk");
        drop(watched);
        let there: Vec<_> = files_in(&home).into_iter().filter(|(path, text)| !path.starts_with("disk") && text == "old").map(|(path, _)| path).collect();
        kept.push((waits, there.join(" "), matches!(&said, FolderSaid::Done { left: Some(_), stopped: None, .. })));
    }
    // (An edit waits for a file held, till its original has gone.)
    assert_eq!(kept, [(true, "Trip/moved Trip/replaced deleted".to_owned(), true), (false, "Trip/edited Trip/moved Trip/replaced deleted".to_owned(), true)]);
}

/// The original is looked at last, once its copy has been found again, which the other disk can
/// take its time to say: written to meanwhile, or asked to be, or its copy asked to be, it stays.
/// (Fault: all of that was looked at before, and an edit went with the original.)
#[test]
fn a_move_to_another_disk_looks_at_the_original_last() {
    let mut kept = Vec::new();
    // (`waits`: a program that opens a file held waits to write to it.)
    for (waits, of_copy) in [(true, false), (true, true), (false, false)] {
        let (eng, dir) = test_engine();
        let home = dir.join("home").canonicalize().unwrap();
        std::fs::write(home.join("note"), "old").unwrap();
        let Some(disk) = another_disk(&home, "disk") else { return };
        let (copy, mut going) = (disk.join("note"), None);
        let watched = disk_calls::watch(&home, move |call, path| {
            match call {
                DiskCall::Hold if !waits => return Err(std::io::ErrorKind::Unsupported.into()),
                DiskCall::Remove => going = Some(path.to_owned()),
                DiskCall::Look => {
                    if let Some(original) = going.take() {
                        let of = if of_copy { &copy } else { &original };
                        if waits {
                            let asked = std::fs::OpenOptions::new().write(true).custom_flags(libc::O_NONBLOCK).open(of);
                            assert_eq!(asked.err().map(|e| e.kind()), Some(std::io::ErrorKind::WouldBlock));
                        } else {
                            edit_in_place(of, "NEW");
                        }
                    }
                }
                _ => {}
            }
            Ok(())
        });
        let said = Stream::person(&eng).transfer(1, TransferOp::Move, &["note"], "disk");
        drop(watched);
        assert_eq!(files_in(&disk).len(), 1, "{said:?}");
        kept.push((waits, of_copy, std::fs::read_to_string(home.join("note")).unwrap_or_default()));
    }
    assert_eq!(kept, [(true, false, "old"), (true, true, "old"), (false, false, "NEW")].map(|(waits, of_copy, text)| (waits, of_copy, text.to_owned())));
}

/// A file with two names in a folder moved to another disk, one of which went while nothing
/// could hold it: written to after that, it stays under the other, though the edit left its
/// length and its time as they were and it is held by then. (Fault: holding it then was taken
/// to say that nothing had been written to it before.)
#[test]
fn a_move_to_another_disk_keeps_an_edit_made_between_two_names_of_a_file() {
    let (eng, dir) = test_engine();
    let home = dir.join("home").canonicalize().unwrap();
    let trip = home.join("Trip");
    std::fs::create_dir(&trip).unwrap();
    std::fs::write(trip.join("one"), "old").unwrap();
    std::fs::hard_link(trip.join("one"), trip.join("two")).unwrap();
    let Some(disk) = another_disk(&home, "disk") else { return };
    let mut held = 0;
    let watched = disk_calls::watch(&home, move |call, path| {
        if call != DiskCall::Hold || path.parent() != Some(&trip) {
            return Ok(());
        }
        held += 1;
        if held == 1 {
            return Err(std::io::ErrorKind::Unsupported.into());
        }
        edit_in_place(path, "NEW");
        Ok(())
    });
    let said = Stream::person(&eng).transfer(1, TransferOp::Move, &["Trip"], "disk");
    drop(watched);
    let left: Vec<_> = files_in(&home.join("Trip")).into_iter().map(|(_, text)| text).collect();
    assert_eq!((left, files_in(&disk).len()), (vec!["NEW".to_owned()], 2), "{said:?}");
}

/// What is in another folder that takes the copy's place as the original goes isn't the copy,
/// though the folder with the copied files is in it by then; nor, as a copy its disk can't keep
/// is taken back, is what is in another that takes the original's place. (Fault: only the
/// names on the way were gone by.)
#[test]
fn a_move_to_another_disk_keeps_what_is_only_in_another_folder_of_its_name() {
    let mut kept = Vec::new();
    for taken_back in [false, true] {
        let (eng, dir) = test_engine();
        let home = dir.join("home").canonicalize().unwrap();
        std::fs::create_dir_all(home.join("Trip/Sub")).unwrap();
        std::fs::write(home.join("Trip/Sub/note"), "old").unwrap();
        let Some(disk) = another_disk(&home, "disk") else { return };
        let (other, mut syncs) = (if taken_back { home.clone() } else { disk.clone() }, 0);
        let watched = disk_calls::watch(&home, move |call, path| {
            syncs += usize::from(call == DiskCall::Sync);
            if call == DiskCall::Sync && taken_back && syncs == 2 {
                return Err(std::io::Error::from_raw_os_error(libc::EIO));
            }
            if call == DiskCall::Remove && path.ends_with("note") {
                std::fs::rename(other.join("Trip"), other.join("Moved")).unwrap();
                std::fs::create_dir(other.join("Trip")).unwrap();
                std::fs::rename(other.join("Moved/Sub"), other.join("Trip/Sub")).unwrap();
            }
            Ok(())
        });
        Stream::person(&eng).transfer(1, TransferOp::Move, &["Trip"], "disk");
        drop(watched);
        kept.push((taken_back, [&home, &disk].map(|dir| std::fs::read_to_string(dir.join("Trip/Sub/note")).unwrap_or_default())));
    }
    assert_eq!(kept, [false, true].map(|taken_back| (taken_back, ["old".to_owned(), "old".to_owned()])));
}

/// A file moved to another disk that a program writes to as it is given its name there, having
/// waited for as long as the system has one wait, isn't what was copied: its original stays,
/// also where the edit left its length and its time as they were. (Fault: what it was once it
/// had its name was all it was compared with.)
#[test]
fn a_move_to_another_disk_keeps_the_original_of_a_copy_edited_as_it_is_named() {
    let (eng, dir) = test_engine();
    let home = dir.join("home").canonicalize().unwrap();
    std::fs::write(home.join("note.txt"), "old").unwrap();
    let Some(disk) = another_disk(&home, "disk") else { return };
    let watched = disk_calls::watch(&disk, move |call, path| {
        if call == DiskCall::Rename && path.ends_with("note.txt") {
            waited_out(path);
            edit_in_place(path, "NEW");
        }
        Ok(())
    });
    let mut s = Stream::person(&eng);
    let said = s.transfer(1, TransferOp::Move, &["note.txt"], "disk");
    drop(watched);
    let read = |path: &Path| std::fs::read_to_string(path).ok();
    assert_eq!((read(&home.join("note.txt")).as_deref(), read(&disk.join("note.txt")).as_deref()), (Some("old"), Some("NEW")), "{said:?}");
}

/// Nothing is written to a copy till its original has gone: a program that asks as that goes
/// waits for it. And a copy whose folder is moved away right before that, with another folder
/// put in its place, keeps the original. (Faults: the copy could be written to a moment before
/// its original went; and it was looked for in the folder it had been in, wherever that was.)
#[test]
fn a_copy_stays_where_it_is_until_its_original_has_gone() {
    let mut ends = Vec::new();
    for away in [false, true] {
        let (eng, dir) = test_engine();
        let home = dir.join("home").canonicalize().unwrap();
        std::fs::create_dir(home.join("Trip")).unwrap();
        std::fs::write(home.join("Trip/note.txt"), "old").unwrap();
        let Some(disk) = another_disk(&home, "disk") else { return };
        let ((tell, asked), copy) = (std::sync::mpsc::channel(), disk.join("Trip"));
        let watched = disk_calls::watch(&home, move |call, path| {
            if call == DiskCall::Remove && away && path.ends_with("Trip/note.txt") {
                std::fs::rename(&copy, copy.with_file_name("elsewhere")).unwrap();
                std::fs::create_dir(&copy).unwrap();
            }
            if call == DiskCall::Unlink && path.ends_with("Trip/note.txt") {
                let written = std::fs::OpenOptions::new().write(true).custom_flags(libc::O_NONBLOCK).open(copy.join("note.txt"));
                let _ = tell.send(written.map(drop).map_err(|e| e.kind()));
            }
            Ok(())
        });
        let mut s = Stream::person(&eng);
        s.transfer(1, TransferOp::Move, &["Trip"], "disk");
        drop(watched);
        ends.push((asked.iter().collect::<Vec<_>>(), home.join("Trip/note.txt").exists()));
    }
    assert_eq!(ends, [(vec![Err(std::io::ErrorKind::WouldBlock)], false), (Vec::new(), true)]);
}

/// A copy edited as it was given its name, when the disk couldn't say for once that nobody
/// writes to it, isn't what was copied: where the disk then fails, the edit stays with the
/// original. (Fault: the original alone was known not to have changed, so the copy was taken
/// back unread, and the edit was lost for good.)
#[test]
fn a_copy_edited_as_it_is_named_is_not_taken_back() {
    let (eng, dir) = test_engine();
    let home = dir.join("home").canonicalize().unwrap();
    std::fs::write(home.join("note.txt"), "old").unwrap();
    let Some(disk) = another_disk(&home, "disk") else { return };
    let (copy, mut held, mut named) = (disk.join("note.txt"), false, false);
    let watched = disk_calls::watch(&disk, move |call, path| {
        let failed = || Err(std::io::Error::from_raw_os_error(libc::EIO));
        match call {
            DiskCall::Hold if !std::mem::replace(&mut held, true) => failed(),
            DiskCall::Rename if path.ends_with("note.txt") && !std::mem::replace(&mut named, true) => {
                edit_in_place(path, "NEW");
                Ok(())
            }
            DiskCall::Sync | DiskCall::SyncDisk if copy.exists() => failed(),
            _ => Ok(()),
        }
    });
    let said = Stream::person(&eng).transfer(1, TransferOp::Move, &["note.txt"], "disk");
    drop(watched);
    let read = |path: &Path| std::fs::read_to_string(path).ok();
    assert_eq!((read(&home.join("note.txt")).as_deref(), read(&disk.join("note.txt")).as_deref()), (Some("old"), Some("NEW")), "{said:?}");
}

/// Whoever waits to write to `path` waits no more: this process holds it no longer, as where
/// the system has had a program wait for as long as it does.
fn waited_out(path: &Path) {
    let item = std::fs::metadata(path).unwrap();
    for fd in std::fs::read_dir("/proc/self/fd").unwrap().flatten() {
        let Some(fd) = fd.file_name().to_str().and_then(|fd| fd.parse::<i32>().ok()) else { continue };
        // SAFETY: a plain old type, written by the call; a descriptor of this process's, or none.
        unsafe {
            let mut st: libc::stat = std::mem::zeroed();
            if libc::fstat(fd, &mut st) == 0 && (st.st_dev, st.st_ino) == (item.dev(), item.ino()) && libc::fcntl(fd, libc::F_GETLEASE) == libc::F_RDLCK {
                assert_eq!(libc::fcntl(fd, libc::F_SETLEASE, libc::F_UNLCK), 0);
            }
        }
    }
}

/// Stop as a move to another disk compares a copy with its original, which on a disk that
/// can't have a program wait to write takes as long as reading both, or as it is about to let
/// the original go: that is back in its folder, and the others stay. (Faults: the rest were
/// compared, and went, all the same; and the one it was at went after the Stop.)
#[test]
fn a_move_stopped_as_it_compares_the_copies_lets_no_more_go() {
    for as_it_goes in [false, true] {
        stopped_move(as_it_goes);
    }
}

/// Stop as a folder a move takes to another disk is listed for what is in it to go ends that there:
/// nothing more of it is read, nor goes. (Fault: all of it was listed first, however much that is.)
#[test]
fn a_move_stopped_as_it_lists_what_is_to_go_ends_there() {
    let (eng, dir) = test_engine();
    let home = dir.join("home").canonicalize().unwrap();
    let trip = home.join("Trip");
    std::fs::create_dir(&trip).unwrap();
    for n in 0..20 {
        std::fs::write(trip.join(n.to_string()), "old").unwrap();
    }
    let Some(disk) = another_disk(&home, "disk") else { return };
    let (stop, entries) = (Arc::new(std::sync::atomic::AtomicBool::new(false)), Arc::new(std::sync::atomic::AtomicU64::new(0)));
    let (stops, listed, source, copies, mut goes) = (stop.clone(), entries.clone(), trip.clone(), disk.join("Trip"), false);
    let watched = disk_calls::watch(&home, move |call, path| {
        // (Opened with its copy whole: to be emptied.)
        goes |= call == DiskCall::Open && path == source && names(&copies).len() == 20;
        if call == DiskCall::Entry && path == source && goes {
            stops.store(true, std::sync::atomic::Ordering::Release);
            listed.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        }
        Ok(())
    });
    let ctx = super::changes::Ctx { engine: eng.clone(), home: Arc::new(super::Home::open(&home).unwrap()) };
    let (_choice, choose) = std::sync::mpsc::channel();
    let said = super::changes::transfer(&ctx, 1, TransferOp::Move, &[Source::at("Trip")], "disk", &stop, Arc::new(|_| true), &choose);
    drop(watched);
    // (`.` and `..` are passed over.)
    assert_eq!(((1..=3).contains(&entries.load(std::sync::atomic::Ordering::Acquire)), names(&trip).len()), (true, 20), "{said:?}");
    assert!(matches!(&said, FolderSaid::Done { left: Some(left), .. } if left == "Trip"), "{said:?}");
}

fn stopped_move(as_it_goes: bool) {
    let (eng, dir) = test_engine();
    let home = dir.join("home").canonicalize().unwrap();
    std::fs::create_dir(home.join("Trip")).unwrap();
    for file in ["Trip/a", "Trip/b", "Trip/c"] {
        std::fs::write(home.join(file), "old").unwrap();
    }
    let Some(disk) = another_disk(&home, "disk") else { return };
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (stops, copies) = (stop.clone(), disk.join("Trip"));
    let watched = disk_calls::watch(&home, move |call, path| {
        if as_it_goes {
            stops.fetch_or(call == DiskCall::Remove && path.ends_with("Trip/a"), std::sync::atomic::Ordering::AcqRel);
        }
        if call != DiskCall::Hold || as_it_goes {
            return Ok(());
        }
        // (A copy with its name is held only to be compared.)
        stops.fetch_or(path.starts_with(&copies), std::sync::atomic::Ordering::AcqRel);
        Err(std::io::ErrorKind::Unsupported.into())
    });
    let ctx = super::changes::Ctx { engine: eng.clone(), home: Arc::new(super::Home::open(&home).unwrap()) };
    let (_choice, choose) = std::sync::mpsc::channel();
    let said = super::changes::transfer(&ctx, 1, TransferOp::Move, &[Source::at("Trip")], "disk", &stop, Arc::new(|_| true), &choose);
    drop(watched);
    let all = ["a", "b", "c"].map(|name| (name.to_owned(), "old".to_owned()));
    assert_eq!((files_in(&home.join("Trip")), files_in(&disk.join("Trip"))), (all.to_vec(), all.to_vec()), "{said:?}");
    assert!(matches!(&said, FolderSaid::Done { left: Some(left), .. } if left == "Trip"), "{said:?}");
    assert!(names(&home).iter().all(|name| !super::upload::staging_name(name.as_bytes())), "{:?}", names(&home));
}

/// A folder its owner can't change, moved to another disk, has its own mode again where it
/// stays: after a crash as its files go, and where a file in it stays for its copy was edited
/// and has lost its name meanwhile, which is then in it under the next free one. Where the disk
/// fails to give it that, as it is left or once that file is in it, it has it at the daemon's
/// next start. (Faults: it was `0700` from then on, and such a file was put beside it, in a
/// second folder of its name.) Given another by its owner as its own is written down, it keeps
/// that. (Fault: it was opened up and shut again by what it had before.)
#[test]
fn a_read_only_folder_a_move_leaves_has_its_own_mode() {
    const CRASH_IN: &str = "OLO_TEST_MOVE_ENDS_IN";
    let engine = |dir: &Path| ArmadaEngine::open_in(dir.join("state"), dir.join("d.sock"), dir.join("home"), "dana".into(), dir.join("r")).unwrap();
    if let Some(dir) = std::env::var_os(CRASH_IN) {
        let dir = Path::new(&dir);
        let _watched = disk_calls::watch(&dir.join("home"), |call, _| if call == DiskCall::Remove { std::process::exit(7) } else { Ok(()) });
        let said = Stream::person(&engine(dir)).transfer(1, TransferOp::Move, &["Trip"], "disk");
        panic!("the move ended by itself: {said:?}");
    }
    let mut ends = Vec::new();
    // (`fails`: which time its mode is given back that the disk fails to.)
    for (crash, fails, given) in [(true, 0, false), (false, 0, false), (false, 1, false), (false, 2, false), (false, 0, true)] {
        let dir = crate::engine::tests::short_test_dir("ro");
        std::fs::create_dir_all(dir.join("home/Trip")).unwrap();
        std::fs::DirBuilder::new().mode(0o700).create(dir.join("r")).unwrap();
        let home = dir.join("home").canonicalize().unwrap();
        let trip = home.join("Trip");
        for file in ["key", "same"] {
            std::fs::write(trip.join(file), "old").unwrap();
        }
        let Some(disk) = another_disk(&home, "disk") else { return };
        std::fs::set_permissions(&trip, std::fs::Permissions::from_mode(0o500)).unwrap();
        if crash {
            let test = concat!(module_path!(), "::a_read_only_folder_a_move_leaves_has_its_own_mode").split_once("::").unwrap().1;
            let ended = olo_armada_proto::fds::command(std::env::current_exe().unwrap()).args(["--exact", test]).env(CRASH_IN, &*dir).output().unwrap();
            assert_eq!(ended.status.code(), Some(7), "{ended:?}");
            super::upload::recover(&engine(&dir));
        } else {
            let (key, disk, mut shut, mut taken) = (trip.join("key"), disk.clone(), 0, false);
            let eng = engine(&dir);
            let (open, opened, owned) = (Arc::new(std::sync::atomic::AtomicBool::new(false)), trip.clone(), trip.clone());
            let is_open = open.clone();
            let records = disk_calls::watch(&eng.state_dir, move |call, _| {
                if call == DiskCall::Write && given && is_open.swap(false, std::sync::atomic::Ordering::AcqRel) {
                    std::fs::set_permissions(&owned, std::fs::Permissions::from_mode(0o755)).unwrap();
                }
                Ok(())
            });
            let watched = disk_calls::watch(&home, move |call, path| {
                open.fetch_or(call == DiskCall::Open && path == opened, std::sync::atomic::Ordering::AcqRel);
                shut += usize::from(call == DiskCall::Shut && taken);
                if call == DiskCall::Shut && taken && shut == fails {
                    return Err(std::io::Error::from_raw_os_error(libc::EIO));
                }
                // (Taken out, its copy edited by then; and on its way back, its name taken.)
                if call == DiskCall::Rename && path.ends_with("Trip/key") && !path.starts_with(&disk) {
                    taken = true;
                    if path == key { edit_in_place(&disk.join("Trip/key"), "NEW") } else { std::fs::write(&key, "another").unwrap() }
                }
                Ok(())
            });
            Stream::person(&eng).transfer(1, TransferOp::Move, &["Trip"], "disk");
            drop((watched, records));
            if fails > 0 {
                super::upload::recover(&eng);
            }
        }
        let mode = std::fs::metadata(&trip).unwrap().mode() & 0o777;
        std::fs::set_permissions(&trip, std::fs::Permissions::from_mode(0o700)).unwrap();
        let there = files_in(&home).into_iter().filter(|(path, _)| path.starts_with("Trip")).map(|(path, text)| format!("{path}: {text}"));
        ends.push((format!("{mode:o}"), there.collect::<Vec<_>>().join(", ")));
        assert!(names(&dir.join("state/home-uploads")).is_empty(), "{:?}", names(&dir.join("state")));
        std::fs::set_permissions(disk.join("Trip"), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let (all, left) = ("Trip/key: old, Trip/same: old", "Trip/key: another, Trip/key 2: old");
    assert_eq!(ends, [("500", all), ("500", left), ("500", left), ("500", left), ("755", all)].map(|(mode, files)| (mode.to_owned(), files.to_owned())));
}

/// A file edited in place while the person is asked whether to replace it isn't the one
/// they were asked about: it stays, and they are told. (Fault: only which file it was was
/// checked.)
#[test]
fn a_file_edited_while_its_replacement_is_asked_stays() {
    let (eng, dir) = test_engine();
    let home = dir.join("home");
    std::fs::create_dir(home.join("to")).unwrap();
    std::fs::write(home.join("a.txt"), "new").unwrap();
    std::fs::write(home.join("to/a.txt"), "old").unwrap();
    for (id, op) in [(1, TransferOp::Copy), (2, TransferOp::Move)] {
        let mut s = Stream::person(&eng);
        assert_eq!(s.transfer(id, op, &["a.txt"], "to"), s_conflicts(id));
        std::fs::write(home.join("to/a.txt"), format!("edited {id}")).unwrap();
        s.ask(&FolderAsk::Choose { id, choice: Choice::Replace });
        let said = s.end_of(id);
        assert_eq!(std::fs::read_to_string(home.join("to/a.txt")).unwrap(), format!("edited {id}"), "{said:?}");
        assert_eq!(done(&said).1, Some("changed"), "{said:?}");
        assert!(home.join("a.txt").exists());
    }
}

/// Emptying removes the items that were in the Trash as it began: one restored meanwhile and
/// another of its name trashed in its place stays. It waits its turn for the Trash, as
/// Tracker's own emptying does. (Fault: it went by names, and the new item was gone for
/// good.)
#[test]
fn emptying_removes_only_the_items_it_began_with() {
    let (eng, dir) = test_engine();
    let home = dir.join("home");
    let trash = home.join(".local/share/Trash");
    std::fs::write(home.join("note"), "first").unwrap();
    std::fs::write(home.join("old"), "old").unwrap();
    let mut s = Stream::person(&eng);
    let trashing = |id| FolderAsk::Trash { id, items: vec![Source::at("note")] };
    assert!(matches!(s.change(1, &FolderAsk::Trash { id: 1, items: vec![Source::at("note"), Source::at("old")] }), FolderSaid::Trashed { stopped: None, .. }));
    // (Tracker's emptying, as another program holds the turn.)
    let turn = std::fs::File::open(&trash).unwrap();
    // SAFETY: a file of the test's own.
    assert_eq!(unsafe { libc::flock(turn.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, 0);
    s.ask(&FolderAsk::EmptyTrash { id: 2, only: None });
    loop {
        match s.next().unwrap() {
            FolderSaid::Working { total_files: Some(2), .. } => break,
            FolderSaid::Working { .. } => {}
            said => panic!("it didn't wait its turn: {said:?}"),
        }
    }
    let mut other = Stream::person(&eng);
    assert!(done(&other.change(3, &FolderAsk::Restore { id: 3, items: vec![Source::at(".local/share/Trash/files/note")] })).1.is_none());
    std::fs::rename(home.join("note"), home.join("first")).unwrap();
    std::fs::write(home.join("note"), "second").unwrap();
    assert!(matches!(other.change(4, &trashing(4)), FolderSaid::Trashed { stopped: None, .. }));
    drop(turn);
    let said = s.end_of(2);
    assert_eq!(files_in(&trash.join("files")), [("note".to_owned(), "second".to_owned())], "{said:?}");
    assert_eq!(names(&trash.join("info")), ["note.trashinfo"]);
    assert_eq!(names(&trash), ["files", "info"]);
}

/// A folder being removed for good can't be put back by another connection meanwhile: it is
/// out of the Trash before anything in it goes. (Fault: it came back, and its files went on
/// being removed at home.)
#[test]
fn what_is_being_removed_for_good_cannot_be_restored_half_way() {
    for emptying in [false, true] {
        let (eng, dir) = test_engine();
        let home = dir.join("home").canonicalize().unwrap();
        let trash = home.join(".local/share/Trash");
        std::fs::create_dir(home.join("big")).unwrap();
        for n in 0..4 {
            std::fs::write(home.join(format!("big/{n}")), "x").unwrap();
        }
        let mut s = Stream::person(&eng);
        assert!(matches!(s.change(1, &FolderAsk::Trash { id: 1, items: vec![Source::at("big")] }), FolderSaid::Trashed { stopped: None, .. }));
        let in_trash = Source::at(".local/share/Trash/files/big");
        let (mut other, item) = (Some(Stream::person(&eng)), in_trash.clone());
        let watched = disk_calls::watch(&trash, move |call, _| {
            if call == DiskCall::Remove
                && let Some(mut other) = other.take()
            {
                other.change(9, &FolderAsk::Restore { id: 9, items: vec![item.clone()] });
            }
            Ok(())
        });
        let said = s.change(2, &if emptying { FolderAsk::EmptyTrash { id: 2, only: None } } else { FolderAsk::Delete { id: 2, items: vec![in_trash] } });
        drop(watched);
        assert!(!home.join("big").exists(), "restored with {:?} left of its four files: {said:?}", names(&home.join("big")));
        assert!(matches!(&said, FolderSaid::Done { removed: 5, stopped: None, .. }), "{said:?}");
        assert_eq!((names(&trash), names(&trash.join("info"))), (vec!["files".to_owned(), "info".to_owned()], Vec::new()));
    }
}

/// A Cut's folder with a file in it edited after it was compared, just as it moves to the
/// Trash, goes back where it was, the edit with it. Where its name is taken by then, or that
/// folder can't be written to, it can be put back from the Trash, and that is what is said.
/// (Faults: it went to the Trash as if it had been sent, and the copy didn't have the edit;
/// and one in the Trash was said to be left as it was.)
#[test]
fn a_folder_edited_as_a_cut_lets_it_go_stays() {
    // SAFETY: no arguments, no failure.
    let root = unsafe { libc::geteuid() } == 0;
    for end in ["back", "taken", "locked"].into_iter().filter(|end| !root || *end != "locked") {
        let (eng, dir) = test_engine();
        let home = dir.join("home").canonicalize().unwrap();
        std::fs::create_dir_all(home.join("docs/Trip")).unwrap();
        std::fs::write(home.join("docs/Trip/plan.txt"), "plan").unwrap();
        let mut take = Take::open(&eng, Principal::Operator);
        take.listed(&["docs/Trip"], true);
        assert_eq!(take.start(&[]).len(), 1);
        let (trip, in_trash) = (home.join("docs/Trip"), home.join(TRASH_FILES).join("Trip"));
        let watched = disk_calls::watch(&home, move |call, path| {
            if call == DiskCall::Rename && path == trip {
                std::fs::write(trip.join("plan.txt"), "a better plan").unwrap();
            }
            match end {
                "taken" if call == DiskCall::Rename && path == in_trash => std::fs::create_dir(&trip).unwrap(),
                "locked" if call == DiskCall::Rename && path == in_trash => std::fs::set_permissions(trip.parent().unwrap(), std::fs::Permissions::from_mode(0o500)).unwrap(),
                _ => {}
            }
            Ok(())
        });
        take.ask(&Ask::LetGo { roots: vec![0] });
        let said = take.reply();
        drop(watched);
        let records = names(&home.join(".local/share/Trash/info"));
        let edited = [("plan.txt".to_owned(), "a better plan".to_owned())];
        std::fs::set_permissions(home.join("docs"), std::fs::Permissions::from_mode(0o700)).unwrap();
        let Reply::Stayed { code, error, .. } = &said else { panic!("{said:?}") };
        if end != "back" {
            let words = ["There’s already an item named “Trip” where it came from, so it was left in the Trash.", "“Trip” is in the Trash already."];
            assert_eq!((code.as_str(), error.as_str(), records), ("left_in_trash", words[usize::from(end == "locked")], vec!["Trip.trashinfo".to_owned()]));
            assert_eq!(files_in(&home.join(TRASH_FILES).join("Trip")), edited);
        } else {
            assert_eq!((code.as_str(), records), ("changed", Vec::new()));
            assert_eq!(files_in(&home.join("docs/Trip")), edited);
            assert!(names(&home.join(TRASH_FILES)).is_empty());
        }
    }
}

/// A file edited after it was compared, just as a Cut moves it to the Trash, isn't what was
/// sent, though its length and its time are as they were: it goes back where it was, or, where
/// its name is taken by then, the app hears that the newer one is in the Trash. (Fault: it was
/// said to have gone as it was sent, so nobody was warned before the Trash was emptied.)
#[test]
fn a_file_edited_as_a_cut_lets_it_go_is_known_to_be_newer() {
    let mut ends = Vec::new();
    for (waits, taken) in [(true, false), (true, true), (false, false), (false, true)] {
        let (eng, dir) = test_engine();
        let home = dir.join("home").canonicalize().unwrap();
        std::fs::write(home.join("plan"), "old").unwrap();
        let mut take = Take::open(&eng, Principal::Operator);
        take.listed(&["plan"], true);
        assert_eq!(take.start(&[]).len(), 1);
        let (plan, in_trash) = (home.join("plan"), home.join(TRASH_FILES).join("plan"));
        let watched = disk_calls::watch(&home, move |call, path| {
            match call {
                DiskCall::Hold if !waits => return Err(std::io::ErrorKind::Unsupported.into()),
                DiskCall::Rename if path == plan => {
                    waited_out(path);
                    edit_in_place(path, "NEW");
                }
                DiskCall::Rename if path == in_trash && taken => std::fs::write(&plan, "another").unwrap(),
                _ => {}
            }
            Ok(())
        });
        take.ask(&Ask::LetGo { roots: vec![0] });
        let said = take.reply();
        drop(watched);
        let read = |path: &str| std::fs::read_to_string(home.join(path)).ok();
        let said = if let Reply::Stayed { code, .. } = said { code } else { format!("{said:?}") };
        ends.push((waits, said, read("plan"), read(&format!("{TRASH_FILES}/plan"))));
    }
    let end = |waits, code: &str, there: &str, in_trash: Option<&str>| (waits, code.to_owned(), Some(there.to_owned()), in_trash.map(str::to_owned));
    let both = |waits| [end(waits, "changed", "NEW", None), end(waits, "left_in_trash", "another", Some("NEW"))];
    assert_eq!(ends, [both(true), both(false)].concat());
}

/// Empty Trash asked with the items the person was asked about removes those alone. What a
/// Cut put there since stays, to be put back: another hard link to one of them, and one of
/// them taken out, edited and put there again, too. (Fault: all that was there by then went,
/// or all that was the same file.)
#[test]
fn emptying_only_the_items_asked_about_keeps_the_rest() {
    let (eng, dir) = test_engine();
    let home = dir.join("home");
    let trash = home.join(".local/share/Trash");
    for name in ["shown", "again", "came-since"] {
        std::fs::write(home.join(name), name).unwrap();
    }
    std::fs::hard_link(home.join("shown"), home.join("twin")).unwrap();
    let mut s = Stream::person(&eng);
    let mut trashed = |id, names: &[&str]| {
        let said = s.change(id, &FolderAsk::Trash { id, items: names.iter().map(|name| Source::at(*name)).collect() });
        assert!(matches!(&said, FolderSaid::Trashed { receipts, stopped: None, .. } if receipts.len() == names.len()), "{said:?}");
    };
    trashed(1, &["shown", "again"]);
    // (Put there by a program that keeps no records.)
    std::fs::write(trash.join("files/unrecorded"), "x").unwrap();
    let mut other = Stream::person(&eng);
    let (shown, ..) = other.list(2, TRASH_FILES, false);
    let only: Vec<_> = shown.iter().map(|item| item.trashed().expect("an item of the Trash")).collect();
    assert_eq!(only.len(), 3);
    other.change(3, &FolderAsk::Restore { id: 3, items: vec![Source::at(format!("{TRASH_FILES}/again"))] });
    std::fs::write(home.join("again"), "again, edited").unwrap();
    trashed(4, &["again", "twin", "came-since"]);
    let said = s.change(5, &FolderAsk::EmptyTrash { id: 5, only: Some(only) });
    assert!(matches!(&said, FolderSaid::Done { removed: 2, stopped: None, .. }), "{said:?}");
    let kept = [("again", "again, edited"), ("came-since", "came-since"), ("twin", "shown")];
    assert_eq!(files_in(&trash.join("files")), kept.map(|(name, text)| (name.to_owned(), text.to_owned())));
    assert_eq!(names(&trash.join("info")), kept.map(|(name, _)| format!("{name}.trashinfo")));
}

/// What a removal cut short (a crash, the power gone) left out of the Trash is back in it
/// with its record at the daemon's next start, and nothing removes it but the person.
/// (Fault: it stayed in a folder no Trash window shows.)
#[test]
fn what_a_removal_cut_short_left_comes_back_to_the_trash() {
    let (eng, dir) = test_engine();
    let home = dir.join("home");
    let trash = home.join(".local/share/Trash");
    std::fs::write(home.join("note"), "first").unwrap();
    let mut s = Stream::person(&eng);
    s.change(1, &FolderAsk::Trash { id: 1, items: vec![Source::at("note")] });
    // (Its name taken in the Trash by another since.)
    let left = trash.join(".emptying 3");
    for part in ["files", "info"] {
        std::fs::create_dir_all(left.join(part)).unwrap();
    }
    std::fs::rename(trash.join("files/note"), left.join("files/note")).unwrap();
    std::fs::rename(trash.join("info/note.trashinfo"), left.join("info/note.trashinfo")).unwrap();
    std::fs::write(home.join("note"), "second").unwrap();
    s.change(2, &FolderAsk::Trash { id: 2, items: vec![Source::at("note")] });
    // (One whose records' folder went as it was closed.)
    std::fs::create_dir_all(trash.join(".emptying 4/files")).unwrap();
    std::fs::write(trash.join(".emptying 4/files/lone"), "lone").unwrap();
    // (Nothing there is moved by its path while it is on its way out.)
    let said = s.transfer(3, TransferOp::Move, &[".local/share/Trash/.emptying 3/files/note"], "");
    assert_eq!(refused(&said).0, "not_allowed", "{said:?}");
    super::upload::recover(&eng);
    assert_eq!(names(&trash), ["files", "info"]);
    let back = [("lone", "lone"), ("note", "second"), ("note 2", "first")];
    assert_eq!(files_in(&trash.join("files")), back.map(|(name, text)| (name.to_owned(), text.to_owned())));
    let said = s.change(4, &FolderAsk::Restore { id: 4, items: vec![Source::at(".local/share/Trash/files/note 2")] });
    assert_eq!(done(&said).0.iter().map(|p| p.to.as_str()).collect::<Vec<_>>(), ["note"], "{said:?}");
}

/// What a removal that ended with the daemon left comes back to the Trash however far it
/// got: a folder the removal had opened up with its own mode, or the one its owner has given it
/// since, also once it had its own again, and an item that couldn't be put back the first time at
/// the next. (Faults: the folder came back `0755`, or lost what its owner gave it, before or
/// between the two, and the item was left for good in a folder no Trash window shows, whose
/// records' folder had gone.)
#[test]
fn what_a_removal_left_comes_back_as_it_was() {
    let (eng, dir) = test_engine();
    let home = dir.join("home").canonicalize().unwrap();
    let trash = home.join(".local/share/Trash");
    std::fs::create_dir_all(home.join("locked/given/in")).unwrap();
    std::fs::write(home.join("locked/given/in/key"), "key").unwrap();
    for (folder, mode) in [("locked/given/in", 0o500), ("locked/given", 0o500), ("locked", 0o555)] {
        std::fs::set_permissions(home.join(folder), std::fs::Permissions::from_mode(mode)).unwrap();
    }
    let mut s = Stream::person(&eng);
    let said = s.change(1, &FolderAsk::Trash { id: 1, items: vec![Source::at("locked")] });
    assert!(matches!(&said, FolderSaid::Trashed { stopped: None, .. }), "{said:?}");
    // (The daemon ends as the first file is about to go: nothing after it runs.)
    let watched = disk_calls::watch(&trash, |call, _| if call == DiskCall::Remove { panic!("the daemon ended here") } else { Ok(()) });
    s.ask(&FolderAsk::EmptyTrash { id: 2, only: None });
    while s.next().is_some_and(|said| matches!(said, FolderSaid::Working { .. })) {}
    drop(watched);
    assert_eq!(names(&trash).len(), 3, "what it was removing is out of the Trash");
    std::fs::set_permissions(trash.join(".emptying/files/locked/given"), std::fs::Permissions::from_mode(0o755)).unwrap();
    // (The first time it can't be put back.)
    let watched = disk_calls::watch(&trash, |call, path| if call == DiskCall::Rename && path.ends_with("files/locked") { Err(std::io::Error::from_raw_os_error(libc::EIO)) } else { Ok(()) });
    super::upload::recover(&eng);
    drop(watched);
    std::fs::set_permissions(trash.join(".emptying/files/locked/given/in"), std::fs::Permissions::from_mode(0o700)).unwrap();
    super::upload::recover(&eng);
    assert_eq!(names(&trash), ["files", "info"]);
    let back = trash.join("files/locked");
    let mode = |path: &Path| std::fs::metadata(path).unwrap().mode() & 0o777;
    let folders = ["", "given", "given/in"].map(|folder| back.join(folder));
    let modes = [0, 1, 2].map(|n| {
        let had = mode(&folders[n]);
        std::fs::set_permissions(&folders[n], std::fs::Permissions::from_mode(0o700)).unwrap();
        had
    });
    assert_eq!(modes, [0o555, 0o755, 0o700]);
    assert_eq!(files_in(&back), [("given/in/key".to_owned(), "key".to_owned())]);
    assert_eq!(names(&trash.join("info")), ["locked.trashinfo"]);
}

/// A Cut that waited its turn takes the item the person cut, never another put at its path
/// since, whether that was before the host found it or right after, and none where it isn't
/// said which was cut. (Fault: the other was downloaded, and then moved to the Trash.)
#[test]
fn a_cut_takes_only_the_item_that_was_cut() {
    for (as_it_is_read, named) in [(false, true), (true, true), (false, false)] {
        let (eng, dir) = test_engine();
        let home = dir.join("home").canonicalize().unwrap();
        std::fs::write(home.join("a.txt"), "cut").unwrap();
        let cut = ident_at(&home.join("a.txt"));
        let at = home.join("a.txt");
        let swap = move || {
            std::fs::rename(&at, at.with_file_name("kept.txt")).unwrap();
            std::fs::write(&at, "another").unwrap();
        };
        let mut watched = None;
        if as_it_is_read {
            watched = Some(disk_calls::watch(&home, move |call, _| {
                if call == DiskCall::Read {
                    swap();
                }
                Ok(())
            }));
        } else {
            swap();
        }
        let mut take = Take::open(&eng, Principal::Operator);
        assert!(take.first().ok);
        take.ask(&Ask::Item { path: "a.txt".into(), ident: named.then_some(cut) });
        take.ask(&Ask::EndItems { cut: true });
        let said = take.reply();
        drop(watched);
        assert!(matches!(&said, Reply::Refused { code, .. } if code == "changed"), "{said:?}");
        assert_eq!(std::fs::read(home.join("kept.txt")).unwrap(), b"cut");
    }
}

/// An item another program put in the Trash with no record goes only as it was when it was
/// counted: taken out, edited and put there again while Empty Trash waits its turn, it stays.
/// Two names of one file both go, though the first to go changes when the other changed.
/// (Fault: it went by the file it was, and the edit was lost for good.)
#[test]
fn emptying_keeps_an_item_with_no_record_edited_since_it_was_counted() {
    let (eng, dir) = test_engine();
    let home = dir.join("home");
    let trash = home.join(".local/share/Trash");
    let mut s = Stream::person(&eng);
    s.list(1, TRASH_FILES, false);
    for name in ["edited", "twin"] {
        std::fs::write(trash.join("files").join(name), "old").unwrap();
    }
    std::fs::hard_link(trash.join("files/twin"), trash.join("files/twin 2")).unwrap();
    let turn = std::fs::File::open(&trash).unwrap();
    // SAFETY: a file of the test's own.
    assert_eq!(unsafe { libc::flock(turn.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, 0);
    s.ask(&FolderAsk::EmptyTrash { id: 2, only: None });
    while !matches!(s.next().unwrap(), FolderSaid::Working { total_files: Some(3), .. }) {}
    std::fs::rename(trash.join("files/edited"), home.join("edited")).unwrap();
    edit_in_place(&home.join("edited"), "NEW");
    std::fs::rename(home.join("edited"), trash.join("files/edited")).unwrap();
    drop(turn);
    let said = s.end_of(2);
    assert!(matches!(&said, FolderSaid::Done { removed: 2, stopped: None, .. }), "{said:?}");
    assert_eq!(files_in(&trash.join("files")), [("edited".to_owned(), "NEW".to_owned())]);
}

/// Such an item goes only as it was counted to the last: a file taken out, edited and put back
/// right as it is on its way out of the Trash stays, and so does a folder that something is put
/// into then, or a file in which is edited; one with two names there stays under both. (Faults:
/// each was looked at once, before it was moved, and what was new in it was lost for good; and
/// a file with two names was found to be edited once, and at the next look not.)
#[test]
fn emptying_keeps_an_item_with_no_record_edited_as_it_goes() {
    let mut there = Vec::new();
    for waits in [true, false] {
        let (eng, dir) = test_engine();
        let home = dir.join("home").canonicalize().unwrap();
        let trash = home.join(".local/share/Trash");
        let mut s = Stream::person(&eng);
        s.list(1, TRASH_FILES, false);
        let files = trash.join("files");
        for folder in ["added", "inside"] {
            std::fs::create_dir(files.join(folder)).unwrap();
        }
        for file in ["added/old", "edited", "inside/edited", "plain", "twin"] {
            std::fs::write(files.join(file), "old").unwrap();
        }
        std::fs::hard_link(files.join("twin"), files.join("twin 2")).unwrap();
        let mut twins = 0;
        let (from, out) = (files.clone(), home.join("out"));
        let watched = disk_calls::watch(&trash, move |call, path| {
            match (call, path.strip_prefix(&from).ok().and_then(Path::to_str).unwrap_or_default()) {
                (DiskCall::Hold, _) if !waits => return Err(std::io::ErrorKind::Unsupported.into()),
                (DiskCall::Rename, "edited") if !waits => {
                    std::fs::rename(path, &out).unwrap();
                    edit_in_place(&out, "NEW");
                    std::fs::rename(&out, path).unwrap();
                }
                (DiskCall::Rename, "twin" | "twin 2") if !waits && twins == 0 => {
                    twins += 1;
                    edit_in_place(path, "NEW");
                }
                (DiskCall::Rename, "added") => std::fs::write(path.join("new"), "new").unwrap(),
                (DiskCall::Rename, "inside") => edit_in_place(&path.join("edited"), "NEW"),
                _ => {}
            }
            Ok(())
        });
        let said = s.change(2, &FolderAsk::EmptyTrash { id: 2, only: None });
        drop(watched);
        there.push((waits, files_in(&files).iter().map(|(path, text)| format!("{path}: {text}")).collect::<Vec<_>>().join(", ")));
        assert_eq!(names(&trash), ["files", "info"], "{said:?}");
    }
    let folders = "added/new: new, added/old: old";
    assert_eq!(there, [(true, format!("{folders}, inside/edited: NEW")), (false, format!("{folders}, edited: NEW, inside/edited: NEW, twin: NEW, twin 2: NEW"))]);
}

/// What a removal has out of the Trash comes back where it can't be removed. An Undo of its
/// trashing meanwhile isn't told that it is gone, and has it back when asked again; and another
/// Empty Trash asked for it waits, and removes it then. (Faults: Undo's step was dropped, for
/// the item was taken for one gone for good; the other Empty Trash said that it was removed.)
#[test]
fn an_item_a_removal_has_out_of_the_trash_is_not_said_to_be_gone() {
    let mut ends = Vec::new();
    for emptying in [false, true] {
        let (eng, dir) = test_engine();
        let home = dir.join("home").canonicalize().unwrap();
        let trash = home.join(".local/share/Trash");
        std::fs::write(home.join("note"), "note").unwrap();
        let mut s = Stream::person(&eng);
        let FolderSaid::Trashed { receipts, .. } = s.change(1, &FolderAsk::Trash { id: 1, items: vec![Source::at("note")] }) else { panic!() };
        let put_back = |id| FolderAsk::PutBack { id, receipts: receipts.clone() };
        let ask = if emptying { FolderAsk::EmptyTrash { id: 9, only: Some(vec![receipts[0].trashed()]) } } else { put_back(9) };
        let (tell, told) = std::sync::mpsc::channel();
        let mut other = Some(Stream::person(&eng));
        let watched = disk_calls::watch(&trash, move |call, _| {
            let Some(mut other) = other.take_if(|_| call == DiskCall::Remove) else { return Ok(()) };
            other.ask(&ask);
            // (Ended, or, for the other Empty Trash, at work with nothing there: waiting its turn.)
            let until = std::time::Instant::now() + HANG_GUARD;
            let said = loop {
                match other.next().unwrap() {
                    FolderSaid::Working { .. } if emptying => break None,
                    FolderSaid::Working { .. } => assert!(std::time::Instant::now() < until, "Undo waits for the removal"),
                    said => break Some(said),
                }
            };
            tell.send((other, said)).unwrap();
            Err(std::io::Error::from_raw_os_error(libc::EIO))
        });
        let said = s.change(2, &FolderAsk::EmptyTrash { id: 2, only: None });
        let (mut other, meanwhile) = told.recv_timeout(HANG_GUARD).expect("nothing was removed");
        assert_eq!(done(&said).1, Some("failed"), "{said:?}");
        let mut last = meanwhile.unwrap_or_else(|| other.end_of(9));
        let said_gone = matches!(&last, FolderSaid::Done { gone, .. } if !gone.is_empty());
        if !emptying {
            assert!(matches!(&last, FolderSaid::Done { placed, stopped: Some(_), .. } if placed.is_empty()), "{last:?}");
            last = other.change(10, &put_back(10));
        }
        drop(watched);
        let FolderSaid::Done { removed, stopped, .. } = last else { panic!("{last:?}") };
        ends.push((said_gone, removed, stopped.is_some(), names(&trash.join("files")), home.join("note").exists()));
        assert_eq!(names(&trash), ["files", "info"]);
    }
    // (Undo, not told that it is gone, has it back; the other Empty Trash removed it.)
    assert_eq!(ends, [(false, 0, false, Vec::new(), true), (false, 1, false, Vec::new(), false)]);
}

/// Undo of a Trash whose folders can't be opened or read for now says so, and can be asked
/// again: only an item that is known not to be there is gone for good. (Fault: any failure to
/// look was taken for that, and Undo's step was dropped.)
#[test]
fn an_item_of_a_trash_that_cannot_be_read_is_not_said_to_be_gone() {
    // SAFETY: no arguments, no failure.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let mut said_gone = Vec::new();
    for shut in ["", "files", "info"] {
        let (eng, dir) = test_engine();
        let home = dir.join("home");
        std::fs::write(home.join("note"), "note").unwrap();
        let mut s = Stream::person(&eng);
        let FolderSaid::Trashed { receipts, .. } = s.change(1, &FolderAsk::Trash { id: 1, items: vec![Source::at("note")] }) else { panic!() };
        let folder = home.join(".local/share/Trash").join(shut);
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o000)).unwrap();
        let said = s.change(2, &FolderAsk::PutBack { id: 2, receipts: receipts.clone() });
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(matches!(&said, FolderSaid::Refused { .. }) || matches!(&said, FolderSaid::Done { placed, stopped: Some(_), .. } if placed.is_empty()), "{shut:?}: {said:?}");
        if matches!(&said, FolderSaid::Done { gone, .. } if !gone.is_empty()) {
            said_gone.push(shut);
        }
        let said = s.change(3, &FolderAsk::PutBack { id: 3, receipts });
        assert_eq!((done(&said).0.len(), home.join("note").exists()), (1, true), "{said:?}");
    }
    assert!(said_gone.is_empty(), "said to be gone with one of these shut: {said_gone:?}");
}

/// A folder whose own mode can't be written down, for the disk is full, isn't opened up to be
/// removed: it is back in the Trash as it was, and is tried once more when the rest has gone.
/// (Fault: it was opened all the same, and a daemon that ended then left it so for good.)
#[test]
fn a_folder_whose_mode_cannot_be_noted_stays_shut() {
    for full in [1, usize::MAX] {
        let (eng, dir) = test_engine();
        let home = dir.join("home").canonicalize().unwrap();
        let trash = home.join(".local/share/Trash");
        std::fs::create_dir(home.join("locked")).unwrap();
        std::fs::write(home.join("locked/key"), "key").unwrap();
        std::fs::write(home.join("plain"), "plain").unwrap();
        std::fs::set_permissions(home.join("locked"), std::fs::Permissions::from_mode(0o555)).unwrap();
        let mut s = Stream::person(&eng);
        s.change(1, &FolderAsk::Trash { id: 1, items: vec![Source::at("locked"), Source::at("plain")] });
        let mut left = full;
        let watched = disk_calls::watch(&trash, move |call, _| {
            if call != DiskCall::Sync || left == 0 {
                return Ok(());
            }
            left -= 1;
            Err(std::io::Error::from_raw_os_error(libc::ENOSPC))
        });
        let said = s.change(2, &FolderAsk::EmptyTrash { id: 2, only: None });
        drop(watched);
        let locked = trash.join("files/locked");
        let mode = std::fs::metadata(&locked).ok().map(|md| md.mode() & 0o777);
        let _ = std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700));
        let stopped = done(&said).1;
        if full == 1 {
            assert_eq!((stopped, mode, names(&trash.join("files"))), (None, None, Vec::new()), "{said:?}");
        } else {
            assert_eq!((stopped, mode, names(&trash.join("files"))), (Some("failed"), Some(0o555), vec!["locked".to_owned()]), "{said:?}");
            assert_eq!(files_in(&locked), [("key".to_owned(), "key".to_owned())]);
        }
        assert_eq!(names(&trash), ["files", "info"]);
    }
}

/// Put Back says why the first item couldn't be, though the person stops it before the rest:
/// "Stopped." alone wouldn't say that one never will. With no Trash at all, each is gone.
/// (Fault: the Stop took the reason's place.)
#[test]
fn putting_back_says_what_was_refused_before_a_stop() {
    let (eng, dir) = test_engine();
    let home = dir.join("home").canonicalize().unwrap();
    for name in ["one", "two"] {
        std::fs::write(home.join(name), name).unwrap();
    }
    let mut s = Stream::person(&eng);
    let FolderSaid::Trashed { receipts, .. } = s.change(1, &FolderAsk::Trash { id: 1, items: vec![Source::at("one"), Source::at("two")] }) else { panic!() };
    std::fs::write(home.join("one"), "another").unwrap();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stops = stop.clone();
    let watched = disk_calls::watch(&home.join(TRASH_FILES), move |call, path| {
        stops.fetch_or(call == DiskCall::Rename && path.ends_with("one"), std::sync::atomic::Ordering::AcqRel);
        Ok(())
    });
    let held = super::Home::open(&home).unwrap();
    let put_back = || super::changes::put_back(&held, 2, &receipts, &stop, Arc::new(|_| true));
    let said = put_back();
    drop(watched);
    assert!(matches!(&said, FolderSaid::Done { placed, stopped: Some(why), gone, .. } if placed.is_empty() && why.code == "taken" && gone.is_empty()), "{said:?}");
    std::fs::remove_dir_all(home.join(".local/share/Trash")).unwrap();
    let said = put_back();
    assert!(matches!(&said, FolderSaid::Done { stopped: Some(_), gone, .. } if gone == &[0, 1]), "{said:?}");
}

/// Where a disk can't have a program wait to write, a file that can't be read as it is about to
/// go, or a moment later as it has left the Trash's folder, isn't known to be what it was: it
/// stays in the Trash as that is emptied, which is said, and where it was as a Cut lets it go.
/// (Faults: it went unread, and with it an edit that left its length and its time as they were;
/// and Empty Trash ended as if all had gone.)
#[test]
fn a_file_that_cannot_be_read_as_it_goes_stays() {
    let mut ends = Vec::new();
    for (cut, mut reads) in [(false, 0), (false, 1), (true, 0)] {
        let (eng, dir) = test_engine();
        let home = dir.join("home").canonicalize().unwrap();
        let (mut s, mut take) = (Stream::person(&eng), Take::open(&eng, Principal::Operator));
        s.list(1, TRASH_FILES, false);
        let note = if cut { home.join("note") } else { home.join(TRASH_FILES).join("note") };
        std::fs::write(&note, "old").unwrap();
        if cut {
            take.listed(&["note"], true);
            assert_eq!(take.start(&[]).len(), 1);
        }
        let at = note.clone();
        let watched = disk_calls::watch(&home, move |call, path| {
            match call {
                DiskCall::Hold => return Err(std::io::ErrorKind::Unsupported.into()),
                DiskCall::Read if reads == 0 => return Err(std::io::Error::from_raw_os_error(libc::EIO)),
                DiskCall::Read => reads -= 1,
                DiskCall::Rename if path == at => edit_in_place(path, "NEW"),
                _ => {}
            }
            Ok(())
        });
        let stayed = if cut {
            take.ask(&Ask::LetGo { roots: vec![0] });
            matches!(take.reply(), Reply::Stayed { .. })
        } else {
            done(&s.change(2, &FolderAsk::EmptyTrash { id: 2, only: None })).1 == Some("failed")
        };
        drop(watched);
        ends.push((cut, stayed, std::fs::read_to_string(&note).unwrap_or_default()));
    }
    assert_eq!(ends, [(false, "old"), (false, "NEW"), (true, "old")].map(|(cut, text)| (cut, true, text.to_owned())));
}

/// A folder with no record in the Trash that holds one its owner may not look into stays, for
/// nobody knows what was in that as the Trash was emptied, and keeps its mode; one with nothing
/// in it goes. So does one stay that holds a file nobody may read. (Faults: it was taken for an
/// empty one, then opened up, and all in it went; and the file went unread.)
#[test]
fn emptying_keeps_a_folder_that_cannot_be_looked_into() {
    // SAFETY: no arguments, no failure.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let (eng, dir) = test_engine();
    let home = dir.join("home").canonicalize().unwrap();
    let files = home.join(TRASH_FILES);
    let mut s = Stream::person(&eng);
    s.list(1, TRASH_FILES, false);
    let mode = |mode| std::fs::Permissions::from_mode(mode);
    for folder in ["empty/shut", "full/shut"] {
        std::fs::create_dir_all(files.join(folder)).unwrap();
    }
    std::fs::write(files.join("full/shut/new"), "new").unwrap();
    for folder in ["empty/shut", "full/shut"] {
        std::fs::set_permissions(files.join(folder), mode(0o300)).unwrap();
    }
    std::fs::create_dir(files.join("unread")).unwrap();
    std::fs::write(files.join("unread/key"), "key").unwrap();
    std::fs::set_permissions(files.join("unread/key"), mode(0o000)).unwrap();
    let said: Vec<_> = ["empty", "full", "unread"]
        .into_iter()
        .map(|name| {
            let entry = std::fs::symlink_metadata(files.join(name)).unwrap();
            let at_ns = entry.ctime() * 1_000_000_000 + entry.ctime_nsec();
            let only = Trashed { name: name.into(), raw: None, ident: ident_at(&files.join(name)), visit: Some(Visit { record: None, at_ns }) };
            done(&s.change(2, &FolderAsk::EmptyTrash { id: 2, only: Some(vec![only]) })).1.map(str::to_owned)
        })
        .collect();
    let shut = std::fs::metadata(files.join("full/shut")).ok().map(|md| md.mode() & 0o777);
    let _ = std::fs::set_permissions(files.join("full/shut"), mode(0o700));
    let _ = std::fs::set_permissions(files.join("unread/key"), mode(0o600));
    assert_eq!((said, shut), (vec![None, Some("failed".to_owned()), Some("failed".to_owned())], Some(0o300)));
    assert_eq!(files_in(&files), [("full/shut/new", "new"), ("unread/key", "key")].map(|(file, text)| (file.to_owned(), text.to_owned())));
    assert_eq!(names(&files), ["full", "unread"]);
}

/// A file in a folder with no record that can't be read as it is about to go, where a disk can't
/// have a program wait to write, stays with the folder, for nothing would tell of an edit. (Fault:
/// it was opened alone, which says nothing of whether it can be read, and went.)
#[test]
fn emptying_keeps_a_folder_with_a_file_that_cannot_be_read() {
    let (eng, dir) = test_engine();
    let home = dir.join("home").canonicalize().unwrap();
    let files = home.join(TRASH_FILES);
    let mut s = Stream::person(&eng);
    s.list(1, TRASH_FILES, false);
    std::fs::create_dir(files.join("box")).unwrap();
    std::fs::write(files.join("box/key"), "key").unwrap();
    let watched = disk_calls::watch(&home, |call, path| match call {
        DiskCall::Hold => Err(std::io::ErrorKind::Unsupported.into()),
        DiskCall::Read if path.ends_with("box/key") => Err(std::io::Error::from_raw_os_error(libc::EIO)),
        _ => Ok(()),
    });
    let said = s.change(2, &FolderAsk::EmptyTrash { id: 2, only: None });
    drop(watched);
    assert_eq!(files_in(&files), [("box/key".to_owned(), "key".to_owned())], "{said:?}");
    assert_eq!(done(&said).1, Some("failed"), "{said:?}");
}

/// What comes into a folder with no record as it is being removed for good stays, and so does a
/// file in it edited then; the items after it go all the same. (Fault: once it was out of the
/// Trash, all that was in it went.)
#[test]
fn emptying_keeps_what_changes_in_a_folder_as_it_is_removed() {
    let (eng, dir) = test_engine();
    let home = dir.join("home").canonicalize().unwrap();
    let files = home.join(TRASH_FILES);
    let mut s = Stream::person(&eng);
    s.list(1, TRASH_FILES, false);
    for folder in ["box/one", "box/two"] {
        std::fs::create_dir_all(files.join(folder)).unwrap();
        std::fs::write(files.join(folder).join("note"), "old").unwrap();
    }
    std::fs::write(files.join("plain"), "plain").unwrap();
    let (tell, told) = std::sync::mpsc::channel();
    let mut tell = Some(tell);
    let watched = disk_calls::watch(&home, move |call, path| {
        if call == DiskCall::Remove
            && path.ends_with("note")
            && let Some(tell) = tell.take()
        {
            let (one, two) = (path.parent().unwrap().with_file_name("one"), path.parent().unwrap().with_file_name("two"));
            let (other, name) = if path.starts_with(&one) { (two, "two") } else { (one, "one") };
            edit_in_place(&other.join("note"), "NEW");
            std::fs::write(other.join("new"), "new").unwrap();
            tell.send(name).unwrap();
        }
        Ok(())
    });
    let said = s.change(2, &FolderAsk::EmptyTrash { id: 2, only: None });
    drop(watched);
    let other = told.try_recv().expect("nothing was removed");
    let stays = [("new", "new"), ("note", "NEW")].map(|(file, text)| (format!("box/{other}/{file}"), text.to_owned()));
    assert_eq!(files_in(&files), stays, "{said:?}");
}

/// A file put in the place of one with no record, as that is about to go for good, isn't it: it
/// is in the Trash after. (Fault: it went, for its name was all that was removed by.)
#[test]
fn emptying_keeps_a_file_put_in_the_place_of_one_as_it_goes() {
    let mut there = Vec::new();
    for waits in [true, false] {
        let (eng, dir) = test_engine();
        let home = dir.join("home").canonicalize().unwrap();
        let files = home.join(TRASH_FILES);
        let mut s = Stream::person(&eng);
        s.list(1, TRASH_FILES, false);
        std::fs::write(files.join("note"), "old").unwrap();
        let watched = disk_calls::watch(&home, move |call, path| {
            if call == DiskCall::Hold && !waits {
                return Err(std::io::ErrorKind::Unsupported.into());
            }
            if call == DiskCall::Remove && path.ends_with("note") {
                std::fs::write(path.with_file_name("new"), "another").unwrap();
                std::fs::rename(path.with_file_name("new"), path).unwrap();
            }
            Ok(())
        });
        s.change(2, &FolderAsk::EmptyTrash { id: 2, only: None });
        drop(watched);
        there.push((waits, std::fs::read_to_string(files.join("note")).unwrap_or_default()));
    }
    assert_eq!(there, [(true, "another".to_owned()), (false, "another".to_owned())]);
}

/// A folder with no record whose mode couldn't be noted is tried again as it was the first
/// time: with a file in it edited since, it stays, its mode its own, also where a record is there
/// for its name by then: that is of what another program is about to put there, so it has the next
/// name. (Faults: the second try went by what was in it by then, or by that record alone, and the
/// edit was lost for good.)
#[test]
fn emptying_again_keeps_what_was_edited_since_the_first_time() {
    for recorded in [false, true] {
        emptied_again(recorded);
    }
}

/// Whether `call` on `path` is to write a folder's mode down before it is opened up, `last` being the
/// call there before it: not that one is cut off again.
fn writes_a_mode_down(last: &mut Option<DiskCall>, call: DiskCall, path: &Path) -> bool {
    path.ends_with(".emptying/modes") && last.replace(call) != Some(DiskCall::Cut) && call == DiskCall::Sync
}

fn emptied_again(recorded: bool) {
    let (eng, dir) = test_engine();
    let home = dir.join("home").canonicalize().unwrap();
    let files = home.join(TRASH_FILES);
    let mut s = Stream::person(&eng);
    s.list(1, TRASH_FILES, false);
    std::fs::create_dir(files.join("locked")).unwrap();
    std::fs::write(files.join("locked/key"), "old").unwrap();
    std::fs::set_permissions(files.join("locked"), std::fs::Permissions::from_mode(0o500)).unwrap();
    let (mut noted, mut last, record) = (0, None, home.join(".local/share/Trash/info/locked.trashinfo"));
    let watched = disk_calls::watch(&home, move |call, path| {
        // (The first is to leave the Trash, the second to be emptied.)
        let notes = writes_a_mode_down(&mut last, call, path);
        noted += usize::from(notes);
        if !notes || noted != 2 {
            return Ok(());
        }
        edit_in_place(&path.with_file_name("files").join("locked/key"), "NEW");
        if recorded {
            std::fs::write(&record, "[Trash Info]\nPath=/elsewhere\nDeletionDate=2026-01-01T00:00:00\n").unwrap();
        }
        Err(std::io::Error::from_raw_os_error(libc::ENOSPC))
    });
    let said = s.change(2, &FolderAsk::EmptyTrash { id: 2, only: None });
    drop(watched);
    let name = if recorded { "locked 2" } else { "locked" };
    let mode = std::fs::metadata(files.join(name)).ok().map(|md| md.mode() & 0o777);
    let _ = std::fs::set_permissions(files.join(name), std::fs::Permissions::from_mode(0o700));
    assert_eq!((files_in(&files), mode), (vec![(format!("{name}/key"), "NEW".to_owned())], Some(0o500)), "recorded {recorded}: {said:?}");
    assert_eq!(done(&said).1, Some("failed"), "recorded {recorded}: {said:?}");
}

/// What a removal that ended early left out of the Trash is one of the items Empty Trash is
/// asked for, alone or with others there, and goes with them. One that can't be put back to go
/// is refused, so nobody is told that it has gone. (Faults: alone it wasn't looked for, and with
/// others it was put back in the Trash and left there; and one that stayed out was taken for one
/// that was gone, so Undo's step was dropped, and later said not to be in the Trash any more, as
/// one that went is.)
#[test]
fn emptying_takes_what_an_earlier_removal_left() {
    let mut ends = Vec::new();
    for (others, stuck) in [(false, false), (true, false), (false, true)] {
        let (eng, dir) = test_engine();
        let home = dir.join("home").canonicalize().unwrap();
        let trash = home.join(".local/share/Trash");
        std::fs::write(home.join("left"), "left").unwrap();
        std::fs::write(home.join("other"), "other").unwrap();
        let mut s = Stream::person(&eng);
        let FolderSaid::Trashed { receipts, .. } = s.change(1, &FolderAsk::Trash { id: 1, items: vec![Source::at("left")] }) else { panic!() };
        if others {
            s.change(2, &FolderAsk::Trash { id: 2, items: vec![Source::at("other")] });
        }
        left_out(&trash, "left");
        let fails = move |call, path: &Path| stuck && call == DiskCall::Rename && path.ends_with(".emptying/files/left");
        let watched = disk_calls::watch(&trash, move |call, path| if fails(call, path) { Err(std::io::Error::from_raw_os_error(libc::EIO)) } else { Ok(()) });
        let said = s.change(3, &FolderAsk::EmptyTrash { id: 3, only: stuck.then(|| vec![receipts[0].trashed()]) });
        drop(watched);
        let FolderSaid::Done { removed, stopped, .. } = said else { panic!("{said:?}") };
        if stuck {
            assert_eq!(serde_json::to_value(&stopped).unwrap()["removal"], serde_json::json!({"name":"left", "errno":libc::EIO}));
        }
        ends.push((removed, stopped.map(|why| (why.code, why.words)), names(&trash)));
    }
    let clear = ["files", "info"].map(str::to_owned).to_vec();
    let why = ("busy".to_owned(), "“left” couldn’t be removed: Input/output error (os error 5).".to_owned());
    assert_eq!(ends, [(1, None, clear.clone()), (2, None, clear.clone()), (0, Some(why), [vec![".emptying".to_owned()], clear].concat())]);
}

#[test]
fn a_trash_listing_recovers_what_a_previous_emptying_left() {
    let (eng, dir) = test_engine();
    let home = dir.join("home").canonicalize().unwrap();
    let trash = home.join(".local/share/Trash");
    std::fs::write(home.join("left"), b"keep").unwrap();
    let mut stream = Stream::person(&eng);
    let FolderSaid::Trashed { receipts, .. } = stream.change(1, &FolderAsk::Trash { id: 1, items: vec![Source::at("left")] }) else { panic!() };
    left_out(&trash, "left");
    let fault = disk_calls::watch(&trash, |call, path| if call == DiskCall::Rename && path.ends_with(".emptying/files/left") { Err(std::io::Error::from_raw_os_error(libc::EIO)) } else { Ok(()) });
    let (_, end, _) = stream.list(2, TRASH_FILES, true);
    assert!(matches!(&end, FolderSaid::Refused { .. }), "a failed recovery must not report an empty Trash: {end:?}");
    drop(fault);
    let (items, _, _) = stream.list(3, TRASH_FILES, true);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].trashed(), Some(receipts[0].trashed()));
    assert_eq!(std::fs::read(trash.join("files/left")).unwrap(), b"keep");
}

/// The turn to empty the Trash at `trash`, as another program holds it.
fn turn_of(trash: &Path) -> std::fs::File {
    let turn = std::fs::File::open(trash).unwrap();
    // SAFETY: a file of the test's own.
    assert_eq!(unsafe { libc::flock(turn.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, 0);
    turn
}

/// The texts of the files in `dir`, each after its path.
fn texts_in(dir: &Path) -> String {
    files_in(dir).iter().map(|(path, text)| format!("{path}: {text}")).collect::<Vec<_>>().join(", ")
}

/// What a removal that ended early left of an item with no record goes with Empty Trash only as
/// it was when that began: edited while Empty Trash waits its turn, its length and its time as
/// they were, or between its two looks at what is out of the Trash, it is in the Trash after, and
/// that is said. So is a folder with another file in the place of one, its time as it was. (Faults:
/// it was compared with how it was at either look, and by its length and its time alone once it was
/// back, a folder to the last, and the edit was lost for good.)
#[test]
fn emptying_keeps_what_was_edited_while_it_was_left_out() {
    let (eng, dir) = test_engine();
    let home = dir.join("home").canonicalize().unwrap();
    let trash = home.join(".local/share/Trash");
    let mut s = Stream::person(&eng);
    s.list(1, TRASH_FILES, false);
    let left = trash.join(".emptying/files");
    std::fs::create_dir_all(&left).unwrap();
    let album = left.join("album");
    std::fs::create_dir(&album).unwrap();
    for item in [album.join("one"), left.join("as-it-was"), left.join("between"), left.join("same-length"), trash.join("files/there")] {
        std::fs::write(item, "old").unwrap();
    }
    let turn = turn_of(&trash);
    let (between, mut looks) = (left.join("between"), 0);
    let watched = disk_calls::watch(&trash, move |call, path| {
        looks += usize::from(call == DiskCall::Look && path == between);
        if call == DiskCall::Look && path == between && looks == 2 {
            std::fs::write(path, "edited").unwrap();
        }
        Ok(())
    });
    s.ask(&FolderAsk::EmptyTrash { id: 2, only: None });
    while !matches!(s.next().unwrap(), FolderSaid::Working { total_files: Some(1), .. }) {}
    edit_in_place(&left.join("same-length"), "NEW");
    let modified = std::fs::metadata(&album).unwrap().modified().unwrap();
    std::fs::remove_file(album.join("one")).unwrap();
    std::fs::write(album.join("one"), "another").unwrap();
    std::fs::File::open(&album).unwrap().set_modified(modified).unwrap();
    drop(turn);
    let said = s.end_of(2);
    drop(watched);
    assert_eq!(texts_in(&trash.join("files")), "album/one: another, between: edited, same-length: NEW", "{said:?}");
    assert!(matches!(&said, FolderSaid::Done { removed: 2, stopped: Some(why), .. } if why.code == "changed"), "{said:?}");
}

/// A folder with no record that a removal left out of the Trash, and in which another file takes the
/// place of one right as it is put back, stays, that file with it, also where the folder has the
/// times it had. (Fault: all that had changed since it was looked at was taken for what putting it
/// back did, and the file went for good.)
#[test]
fn emptying_keeps_a_folder_changed_as_it_is_put_back() {
    let (eng, dir) = test_engine();
    let home = dir.join("home").canonicalize().unwrap();
    let trash = home.join(".local/share/Trash");
    let mut s = Stream::person(&eng);
    s.list(1, TRASH_FILES, false);
    let album = trash.join(".emptying/files/album");
    std::fs::create_dir_all(&album).unwrap();
    std::fs::write(album.join("one"), "old").unwrap();
    let mut replaced = false;
    let watched = disk_calls::watch(&trash, move |call, path| {
        if call == DiskCall::Rename && path == album && !std::mem::replace(&mut replaced, true) {
            let modified = std::fs::metadata(&album).unwrap().modified().unwrap();
            std::fs::remove_file(album.join("one")).unwrap();
            std::fs::write(album.join("one"), "another").unwrap();
            std::fs::File::open(&album).unwrap().set_modified(modified).unwrap();
        }
        Ok(())
    });
    let said = s.change(2, &FolderAsk::EmptyTrash { id: 2, only: None });
    drop(watched);
    assert_eq!(texts_in(&trash.join("files")), "album/one: another", "{said:?}");
    assert!(matches!(&said, FolderSaid::Done { removed: 0, stopped: Some(why), .. } if why.code == "changed"), "{said:?}");
}

/// An item with no record left out of the Trash goes only as it was when it was first seen there,
/// also where it couldn't be said then that it has none, for its record's name couldn't be looked at,
/// whether or not it has one by the next look; and one that couldn't be looked at itself then, nor
/// the folder it is in listed, stays. So does one that is in the Trash as any other is.
/// (Faults: the next look was taken for the first, and what was edited between the two went for good;
/// so it was with a record written then; and an item in the Trash was compared only where one out of
/// it couldn't be looked at.)
#[test]
fn emptying_keeps_what_was_edited_after_it_could_not_be_looked_at() {
    let mut ends = Vec::new();
    let (record, item) = ((DiskCall::Look, "info/between.trashinfo"), (DiskCall::Look, "files/between"));
    let left = [(Some(record), false), (Some(record), true), (Some(item), false), (Some((DiskCall::List, "files")), false)].map(|(fails, recorded)| (true, fails, recorded));
    for (left_out, fails, recorded) in left.into_iter().chain([(None, false), (Some(item), false), (Some(item), true)].map(|(fails, recorded)| (false, fails, recorded))) {
        let (eng, dir) = test_engine();
        let home = dir.join("home").canonicalize().unwrap();
        let trash = home.join(".local/share/Trash");
        let mut s = Stream::person(&eng);
        s.list(1, TRASH_FILES, false);
        let stage = if left_out { trash.join(".emptying") } else { trash.clone() };
        for folder in ["files", "info"] {
            std::fs::create_dir_all(stage.join(folder)).unwrap();
        }
        std::fs::write(stage.join("files/between"), "old").unwrap();
        let (mut looks, mut has_failed, mut edited) = (0, false, false);
        let watched = disk_calls::watch(&trash, move |call, path| {
            looks += usize::from(call == DiskCall::Look && path == stage.join("files/between"));
            let again = if fails.is_some() { has_failed } else { looks == 2 };
            if call == DiskCall::Look && path == stage.join("files/between") && again && !std::mem::replace(&mut edited, true) {
                edit_in_place(path, "NEW");
                if recorded {
                    std::fs::write(stage.join("info/between.trashinfo"), "[Trash Info]\nPath=/elsewhere\nDeletionDate=2026-01-01T00:00:00\n").unwrap();
                }
            }
            let failing = fails.is_some_and(|(fails, at)| call == fails && path == stage.join(at)) && !std::mem::replace(&mut has_failed, true);
            if failing { Err(std::io::Error::from_raw_os_error(libc::EIO)) } else { Ok(()) }
        });
        let said = s.change(2, &FolderAsk::EmptyTrash { id: 2, only: None });
        drop(watched);
        ends.push((texts_in(&trash.join("files")), matches!(&said, FolderSaid::Done { removed: 0, stopped: Some(_), .. })));
    }
    assert_eq!(ends, [(); 7].map(|()| ("between: NEW".to_owned(), true)));
}

/// What is put in the Trash between Empty Trash's first two looks at it stays: it is what the person
/// put there since they asked. So does another name of a file that was there (`since`), and a file put
/// back, edited in place and trashed again (`note`): each has a record of its own. One that couldn't be
/// looked at the first time (`unseen`) stays, which is said, though its file has another name there.
/// (Faults: all that the second look found went for good; then what came was told by its file alone.)
#[test]
fn emptying_leaves_what_came_as_it_began() {
    let (eng, dir) = test_engine();
    let home = dir.join("home").canonicalize().unwrap();
    let trash = home.join(".local/share/Trash");
    let mut s = Stream::person(&eng);
    for name in ["asked", "note"] {
        std::fs::write(home.join(name), name).unwrap();
    }
    for name in ["since", "unseen"] {
        std::fs::hard_link(home.join("asked"), home.join(name)).unwrap();
    }
    for name in ["asked", "note", "since", "unseen"] {
        s.change(1, &FolderAsk::Trash { id: 1, items: vec![Source::at(name)] });
    }
    let record = std::fs::read(trash.join("info/note.trashinfo")).unwrap();
    for (folder, name) in [("info", "since.trashinfo"), ("files", "since")] {
        std::fs::rename(trash.join(folder).join(name), home.join(name)).unwrap();
    }
    let (at, coming, mut first) = (trash.clone(), home.clone(), true);
    let watched = disk_calls::watch(&trash, move |call, path| {
        if first && call == DiskCall::Look && path.ends_with("files/unseen") {
            return Err(std::io::Error::from_raw_os_error(libc::EIO));
        }
        // (The items have been looked at once: what is out of the Trash is next.)
        if first && call == DiskCall::List && path == at {
            first = false;
            std::fs::rename(at.join("files/note"), coming.join("note")).unwrap();
            std::fs::remove_file(at.join("info/note.trashinfo")).unwrap();
            edit_in_place(&coming.join("note"), "NEW!");
            std::fs::write(at.join("info/note.trashinfo"), &record).unwrap();
            std::fs::rename(coming.join("note"), at.join("files/note")).unwrap();
            for (folder, name) in [("info", "since.trashinfo"), ("files", "since")] {
                std::fs::rename(coming.join(name), at.join(folder).join(name)).unwrap();
            }
        }
        Ok(())
    });
    let said = s.change(2, &FolderAsk::EmptyTrash { id: 2, only: None });
    drop(watched);
    assert!(matches!(&said, FolderSaid::Done { removed: 1, stopped: Some(why), .. } if why.words.contains("“unseen”")), "{said:?}");
    assert_eq!(texts_in(&trash.join("files")), "note: NEW!, since: asked, unseen: asked");
    assert_eq!(names(&trash.join("info")), ["note", "since", "unseen"].map(|name| format!("{name}.trashinfo")));
}

/// An item Empty Trash was asked for that couldn't be looked at when it was listed, and that a removal
/// left out of the Trash and which can't be put back, isn't there to be emptied: that is said, though
/// it can be looked at by now. (Fault: it was passed over, and the app said that all had gone.)
#[test]
fn an_item_not_looked_at_and_left_out_is_not_said_to_be_gone() {
    let (eng, dir) = test_engine();
    let home = dir.join("home").canonicalize().unwrap();
    let trash = home.join(".local/share/Trash");
    std::fs::write(home.join("note"), "note").unwrap();
    let mut s = Stream::person(&eng);
    let FolderSaid::Trashed { receipts, .. } = s.change(1, &FolderAsk::Trash { id: 1, items: vec![Source::at("note")] }) else { panic!() };
    left_out(&trash, "note");
    let watched = disk_calls::watch(&trash, |call, path| if call == DiskCall::Rename && path.ends_with(".emptying/files/note") { Err(std::io::Error::from_raw_os_error(libc::EIO)) } else { Ok(()) });
    let said = s.change(2, &FolderAsk::EmptyTrash { id: 2, only: Some(vec![Trashed { visit: None, ..receipts[0].trashed() }]) });
    drop(watched);
    assert!(matches!(&said, FolderSaid::Done { removed: 0, stopped: Some(why), .. } if why.code == "busy"), "{said:?}");
}

/// Stop as Empty Trash looks for a free name for an item with no record that an earlier removal left
/// out of the Trash ends that, and so it does once one is found: the item stays where it is for the
/// next. (Faults: every name taken was looked at first, however many, and the item was put back all
/// the same.)
#[test]
fn emptying_stopped_as_it_looks_for_a_free_name_ends_there() {
    let taken = ["note", "note 2", "note 3", "note 4", "note 5", "note 6"];
    let mut ends = Vec::new();
    // (Each that is there has been looked at once by then, to be counted.)
    for (at, nth) in [("files/note 3", 2), ("info/note 7.trashinfo", 1)] {
        let (eng, dir) = test_engine();
        let home = dir.join("home").canonicalize().unwrap();
        let trash = home.join(".local/share/Trash");
        Stream::person(&eng).list(1, TRASH_FILES, false);
        std::fs::create_dir_all(trash.join(".emptying/files")).unwrap();
        std::fs::write(trash.join(".emptying/files/note"), "left").unwrap();
        for name in taken {
            std::fs::write(trash.join("files").join(name), "there").unwrap();
        }
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let after = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (stops, looked, files, at, mut looks) = (stop.clone(), after.clone(), trash.join("files"), trash.join(at), 0);
        let watched = disk_calls::watch(&trash, move |call, path| {
            let name = call == DiskCall::Look && path.starts_with(&files);
            looked.fetch_add(usize::from(name && stops.load(std::sync::atomic::Ordering::Acquire)), std::sync::atomic::Ordering::AcqRel);
            looks += usize::from(call == DiskCall::Look && path == at);
            stops.fetch_or(looks == nth, std::sync::atomic::Ordering::AcqRel);
            Ok(())
        });
        let said = super::changes::empty_trash(&super::Home::open(&home).unwrap(), 2, None, &stop, Arc::new(|_| true));
        drop(watched);
        let left = (names(&trash.join("files")).len(), names(&trash.join(".emptying/files")));
        super::upload::recover(&eng);
        ends.push((after.load(std::sync::atomic::Ordering::Acquire), done(&said).1.map(str::to_owned), left, std::fs::read_to_string(trash.join("files/note 7")).ok()));
    }
    assert_eq!(ends, [(); 2].map(|()| (0, Some("stopped".to_owned()), (taken.len(), vec!["note".to_owned()]), Some("left".to_owned()))));
}

/// Stop as Empty Trash puts back what an earlier removal left out of the Trash ends that at the item
/// on its way, which is whole in the Trash: the others, of another such removal too, stay as they
/// are for the next. (Fault: all of them were put back first, however many.)
#[test]
fn emptying_stopped_as_it_puts_back_what_was_left_ends_there() {
    let (eng, dir) = test_engine();
    let home = dir.join("home").canonicalize().unwrap();
    let trash = home.join(".local/share/Trash");
    let mut s = Stream::person(&eng);
    let all = ["a", "b", "c", "d"];
    for name in all {
        std::fs::write(home.join(name), name).unwrap();
    }
    s.change(1, &FolderAsk::Trash { id: 1, items: all.map(Source::at).to_vec() });
    for (n, two) in all.chunks(2).enumerate() {
        two.iter().for_each(|name| left_out(&trash, name));
        std::fs::rename(trash.join(".emptying"), trash.join(format!(".emptying {}", n + 2))).unwrap();
    }
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stops = stop.clone();
    let watched = disk_calls::watch(&trash, move |call, path| {
        stops.fetch_or(call == DiskCall::Rename && path.parent().is_some_and(|dir| dir.ends_with("files")), std::sync::atomic::Ordering::AcqRel);
        Ok(())
    });
    let said = super::changes::empty_trash(&super::Home::open(&home).unwrap(), 2, None, &stop, Arc::new(|_| true));
    drop(watched);
    let (files, records) = (names(&trash.join("files")), names(&trash.join("info")));
    assert_eq!((files.len(), done(&said).1), (1, Some("stopped")), "{said:?}");
    assert_eq!(records, [format!("{}.trashinfo", files[0])]);
    super::upload::recover(&eng);
    assert_eq!((names(&trash.join("files")), names(&trash.join("info")).len(), names(&trash)), (all.map(str::to_owned).to_vec(), 4, vec!["files".to_owned(), "info".to_owned()]));
}

/// Such an item is known by how it was first seen, with no record, though another program writes
/// one for its name before it is back, on the way to put its own item there: edited since, it stays,
/// and goes where it wasn't, under the next free name too; what the other program put there stays.
/// (Faults: that record was taken for the item's, so the edit went for good and the record with it;
/// and one back under another name was passed over with nothing said.)
#[test]
fn emptying_tells_an_item_with_no_record_from_one_another_program_trashes() {
    let mut ends = Vec::new();
    for (arrives, edited) in [(false, true), (true, true), (true, false)] {
        let (eng, dir) = test_engine();
        let home = dir.join("home").canonicalize().unwrap();
        let trash = home.join(".local/share/Trash");
        let mut s = Stream::person(&eng);
        s.list(1, TRASH_FILES, false);
        let note = trash.join(".emptying/files/note");
        std::fs::create_dir_all(note.parent().unwrap()).unwrap();
        for item in [&note, &trash.join("files/there")] {
            std::fs::write(item, "old").unwrap();
        }
        let turn = turn_of(&trash);
        let (left, record, mut looks) = (note.clone(), trash.join("info/note.trashinfo"), 0);
        let watched = disk_calls::watch(&trash, move |call, path| {
            looks += usize::from(call == DiskCall::Look && path == left);
            if call == DiskCall::Look && path == left && looks == 2 {
                std::fs::write(&record, "another").unwrap();
            }
            Ok(())
        });
        s.ask(&FolderAsk::EmptyTrash { id: 2, only: None });
        while !matches!(s.next().unwrap(), FolderSaid::Working { total_files: Some(1), .. }) {}
        if edited {
            edit_in_place(&note, "NEW");
        }
        if arrives {
            std::fs::write(trash.join("files/note"), "another").unwrap();
        }
        drop(turn);
        let said = s.end_of(2);
        drop(watched);
        let FolderSaid::Done { removed, stopped, .. } = said else { panic!("{said:?}") };
        assert_eq!(texts_in(&trash.join("info")), "note.trashinfo: another");
        ends.push((texts_in(&trash.join("files")), removed, stopped.map(|why| why.code)));
    }
    let changed = || Some("changed".to_owned());
    assert_eq!(ends, [("note 2: NEW".to_owned(), 1, changed()), ("note: another, note 2: NEW".to_owned(), 1, changed()), ("note: another".to_owned(), 2, None)]);
}

/// An item with no record that another removal puts back just after Empty Trash has seen it out of
/// the Trash, and that is edited before Empty Trash looks through that, stays: nothing tells there
/// whether it is as it was. So it does where it couldn't be looked at there, or whether it has a
/// record couldn't be told, and that is said; one that was in the Trash all along goes. (Faults: it
/// was taken as one that had been there edited all along; and with the disk well again by the time it
/// was back, that it couldn't be looked at was forgotten.)
#[test]
fn emptying_keeps_what_comes_back_edited_before_it_is_counted() {
    let mut ends = Vec::new();
    for (at, fails) in [("Trash/info/note.trashinfo", false), ("Trash/info/note.trashinfo", true), (".emptying/files/note", true)] {
        let (eng, dir) = test_engine();
        let home = dir.join("home").canonicalize().unwrap();
        let trash = home.join(".local/share/Trash");
        let mut s = Stream::person(&eng);
        s.list(1, TRASH_FILES, false);
        let (left, files) = (trash.join(".emptying/files/note"), trash.join("files"));
        std::fs::create_dir_all(left.parent().unwrap()).unwrap();
        std::fs::write(&left, "old").unwrap();
        std::fs::write(files.join("here"), "here").unwrap();
        let back = files.join("note");
        // (Right after it was looked at there, as its record is looked for: a listing begun before may
        // not have it.)
        let mut is_out = true;
        let watched = disk_calls::watch(&trash, move |call, path| {
            if call == DiskCall::Look && path.ends_with(at) && std::mem::take(&mut is_out) {
                std::fs::rename(&left, &back).unwrap();
                edit_in_place(&back, "NEW");
                return if fails { Err(std::io::Error::from_raw_os_error(libc::EIO)) } else { Ok(()) };
            }
            Ok(())
        });
        let said = s.change(2, &FolderAsk::EmptyTrash { id: 2, only: None });
        drop(watched);
        let FolderSaid::Done { removed, stopped, .. } = said else { panic!("{said:?}") };
        ends.push((texts_in(&files), removed, stopped.map(|why| why.code)));
    }
    assert_eq!(ends, ["changed", "failed", "failed"].map(|why| ("note: NEW".to_owned(), 1, Some(why.to_owned()))));
}

/// An item Empty Trash is asked for that another removal takes out of the Trash once it was
/// counted, and leaves out, goes too: also under the next free name, where another has its own by
/// then, which stays. One that can't be put back to go is refused, so nobody is told that it has
/// gone. (Fault: only where some weren't there as it began was it looked for what is out of the
/// Trash; so it ended as if all had gone, and Undo's step was dropped.)
#[test]
fn emptying_looks_again_for_what_another_removal_took() {
    let mut ends = Vec::new();
    for stuck in [false, true] {
        let (eng, dir) = test_engine();
        let home = dir.join("home").canonicalize().unwrap();
        let trash = home.join(".local/share/Trash");
        std::fs::write(home.join("note"), "asked").unwrap();
        let mut s = Stream::person(&eng);
        let trashing = |id| FolderAsk::Trash { id, items: vec![Source::at("note")] };
        let FolderSaid::Trashed { receipts, .. } = s.change(1, &trashing(1)) else { panic!() };
        let turn = turn_of(&trash);
        s.ask(&FolderAsk::EmptyTrash { id: 2, only: Some(vec![receipts[0].trashed()]) });
        while !matches!(s.next().unwrap(), FolderSaid::Working { total_files: Some(1), .. }) {}
        left_out(&trash, "note");
        std::fs::write(home.join("note"), "another").unwrap();
        Stream::person(&eng).change(3, &trashing(3));
        let fails = move |call, path: &Path| stuck && call == DiskCall::Rename && path.ends_with(".emptying/files/note");
        let watched = disk_calls::watch(&trash, move |call, path| if fails(call, path) { Err(std::io::Error::from_raw_os_error(libc::EIO)) } else { Ok(()) });
        drop(turn);
        let said = s.end_of(2);
        drop(watched);
        let FolderSaid::Done { removed, stopped, .. } = said else { panic!("{said:?}") };
        ends.push((removed, stopped.map(|why| why.code), texts_in(&trash.join("files")), names(&trash).len()));
    }
    let another = || "note: another".to_owned();
    assert_eq!(ends, [(1, None, another(), 2), (0, Some("busy".to_owned()), another(), 3)]);
}

/// An item that is to stay, and can't be put back in the Trash for the disk fails, is refused for
/// that, and the others go. It is back once the disk lets it be. (Fault: that failure was dropped,
/// and Empty Trash ended as if all had gone with the item in a folder no Trash window shows.)
#[test]
fn emptying_says_what_it_could_not_put_back() {
    let (eng, dir) = test_engine();
    let home = dir.join("home").canonicalize().unwrap();
    let trash = home.join(".local/share/Trash");
    let mut s = Stream::person(&eng);
    s.list(1, TRASH_FILES, false);
    let files = trash.join("files");
    std::fs::create_dir(files.join("added")).unwrap();
    for file in ["added/old", "plain"] {
        std::fs::write(files.join(file), "old").unwrap();
    }
    let watched = disk_calls::watch(&trash, move |call, path| {
        if call == DiskCall::Rename && path.ends_with(".emptying/files/added") {
            return Err(std::io::Error::from_raw_os_error(libc::EIO));
        }
        if call == DiskCall::Rename && path.ends_with("files/added") {
            std::fs::write(path.join("new"), "new").unwrap();
        }
        Ok(())
    });
    let said = s.change(2, &FolderAsk::EmptyTrash { id: 2, only: None });
    drop(watched);
    let words = "“added” couldn’t be removed: Input/output error (os error 5).";
    assert!(matches!(&said, FolderSaid::Done { removed: 1, stopped: Some(why), .. } if why.words == words), "{said:?}");
    super::upload::recover(&eng);
    assert_eq!((texts_in(&files), names(&trash)), ("added/new: new, added/old: old".to_owned(), vec!["files".to_owned(), "info".to_owned()]));
}

/// A record in the Trash that can't be looked at keeps its own item there, which is said, and
/// no other: not one asked for without it, nor those there with one that a removal left out whose
/// record can't be. (Fault: Empty Trash ended there, and nothing went.)
#[test]
fn emptying_goes_on_past_a_record_that_cannot_be_looked_at() {
    let mut ends = Vec::new();
    // (`out`: a removal left it out of the Trash. `asked`: not all is emptied, but the others.)
    for (out, asked) in [(false, false), (false, true), (true, false)] {
        let (eng, dir) = test_engine();
        let home = dir.join("home").canonicalize().unwrap();
        let trash = home.join(".local/share/Trash");
        let all = ["a", "bad", "c"];
        for name in all {
            std::fs::write(home.join(name), name).unwrap();
        }
        let mut s = Stream::person(&eng);
        let FolderSaid::Trashed { receipts, .. } = s.change(1, &FolderAsk::Trash { id: 1, items: all.map(Source::at).to_vec() }) else { panic!() };
        if out {
            left_out(&trash, "bad");
        }
        let only = asked.then(|| [0, 2].map(|at| receipts[at].trashed()).to_vec());
        let watched = disk_calls::watch(&trash, |call, path| if call == DiskCall::Look && path.ends_with("info/bad.trashinfo") { Err(std::io::Error::from_raw_os_error(libc::EIO)) } else { Ok(()) });
        let said = s.change(2, &FolderAsk::EmptyTrash { id: 2, only });
        drop(watched);
        super::upload::recover(&eng);
        let why = match said {
            FolderSaid::Done { removed, stopped, .. } => (removed, stopped.map(|why| why.words)),
            said => panic!("{said:?}"),
        };
        ends.push((why, names(&trash.join("files")), names(&trash.join("info"))));
    }
    let why = Some("“bad” couldn’t be removed: Input/output error (os error 5).".to_owned());
    assert_eq!(ends, [why.clone(), None, why].map(|why| ((2, why), vec!["bad".to_owned()], vec!["bad.trashinfo".to_owned()])));
}

/// A record that another program writes for an item's name, once that item has left the Trash's
/// folder to be removed, is of what that program is about to put there: it stays, whether the item
/// had none of its own or one it replaced. An item with none that then can't be removed is back
/// under the next free name. (Fault: whatever record had the name went with the item, or came back
/// as its own.)
#[test]
fn emptying_leaves_the_record_another_program_wrote_for_the_name() {
    let mut ends = Vec::new();
    for (recorded, fails) in [(false, false), (true, false), (false, true)] {
        let (eng, dir) = test_engine();
        let home = dir.join("home").canonicalize().unwrap();
        let trash = home.join(".local/share/Trash");
        let mut s = Stream::person(&eng);
        s.list(1, TRASH_FILES, false);
        if recorded {
            std::fs::write(home.join("note"), "old").unwrap();
            s.change(2, &FolderAsk::Trash { id: 2, items: vec![Source::at("note")] });
        } else {
            std::fs::write(trash.join("files/note"), "old").unwrap();
        }
        let mut reserves = Some(trash.join("info/note.trashinfo"));
        let watched = disk_calls::watch(&trash, move |call, path| {
            if (call == DiskCall::Rename && path.ends_with("info/note.trashinfo")) || call == DiskCall::Remove {
                if let Some(record) = reserves.take() {
                    std::fs::write(record.with_extension("new"), "another").unwrap();
                    std::fs::rename(record.with_extension("new"), record).unwrap();
                }
                if fails && call == DiskCall::Remove {
                    return Err(std::io::Error::from_raw_os_error(libc::EIO));
                }
            }
            Ok(())
        });
        let said = s.change(3, &FolderAsk::EmptyTrash { id: 3, only: None });
        drop(watched);
        assert_eq!(done(&said).1, fails.then_some("failed"), "{said:?}");
        ends.push((names(&trash.join("files")), texts_in(&trash.join("info"))));
    }
    let record = || "note.trashinfo: another".to_owned();
    assert_eq!(ends, [(Vec::new(), record()), (Vec::new(), record()), (vec!["note 2".to_owned()], record())]);
}

/// So is one taken out of the Trash in the place of an item's own record just then, which can't go
/// back at once for the disk fails: the item is back without it, and it is in the Trash again for
/// what it is of, at the daemon's next start where the disk fails again, also one that says it was
/// written long ago, whose item is there by then. (Faults: it was taken for the item's, which
/// Restore then put where the other came from; and it went for good, as one whose item had gone.)
#[test]
fn an_item_never_comes_back_with_the_record_of_another() {
    for (times, is_old) in [(1, false), (2, false), (2, true)] {
        comes_back_without_it(times, is_old);
    }
}

/// One such item, the disk failing `times`, and the record of another that `is_old`.
fn comes_back_without_it(mut times: usize, is_old: bool) {
    let (eng, dir) = test_engine();
    let home = dir.join("home").canonicalize().unwrap();
    let trash = home.join(".local/share/Trash");
    std::fs::write(home.join("note"), "old").unwrap();
    let mut s = Stream::person(&eng);
    s.change(1, &FolderAsk::Trash { id: 1, items: vec![Source::at("note")] });
    let record = trash.join("info/note.trashinfo");
    let mut writes = true;
    let watched = disk_calls::watch(&trash, move |call, path| {
        if call == DiskCall::Rename && path == record && std::mem::take(&mut writes) {
            let mut another = std::fs::File::create(record.with_extension("new")).unwrap();
            another.write_all(b"another").unwrap();
            if is_old {
                another.set_modified(std::time::SystemTime::UNIX_EPOCH).unwrap();
            }
            std::fs::rename(record.with_extension("new"), &record).unwrap();
        }
        let back = call == DiskCall::Rename && path.ends_with(".emptying/info/note.trashinfo") && times > 0;
        times -= usize::from(back);
        if back { Err(std::io::Error::from_raw_os_error(libc::EIO)) } else { Ok(()) }
    });
    let said = s.change(2, &FolderAsk::EmptyTrash { id: 2, only: None });
    drop(watched);
    let mut files = "note 2: old".to_owned();
    if is_old {
        std::fs::write(trash.join("files/note"), "another").unwrap();
        files.insert_str(0, "note: another, ");
    }
    super::upload::recover(&eng);
    assert_eq!((texts_in(&trash.join("files")), texts_in(&trash.join("info"))), (files, "note.trashinfo: another".to_owned()), "{times} {is_old}: {said:?}");
    assert_eq!((done(&said).1, names(&trash).len()), (Some("failed"), 2), "{said:?}");
}

/// An item with no record that a removal left out of the Trash leaves an older one there of its name
/// its record: that is put back where it came from, and the item is in the Trash beside it with none.
/// (Fault: the record was taken for the item's own, and the one it was of had none from then on.)
#[test]
fn what_is_put_back_in_the_trash_leaves_another_item_its_record() {
    let (eng, dir) = test_engine();
    let home = dir.join("home").canonicalize().unwrap();
    let trash = home.join(".local/share/Trash");
    std::fs::write(home.join("note"), "there").unwrap();
    let mut s = Stream::person(&eng);
    s.change(1, &FolderAsk::Trash { id: 1, items: vec![Source::at("note")] });
    std::fs::create_dir_all(trash.join(".emptying/files")).unwrap();
    std::fs::write(trash.join(".emptying/files/note"), "left").unwrap();
    super::upload::recover(&eng);
    assert_eq!((texts_in(&trash.join("files")), names(&trash.join("info"))), ("note: there, note 2: left".to_owned(), vec!["note.trashinfo".to_owned()]));
    let said = s.change(2, &FolderAsk::Restore { id: 2, items: vec![Source::at(format!("{TRASH_FILES}/note"))] });
    assert_eq!(std::fs::read_to_string(home.join("note")).ok().as_deref(), Some("there"), "{said:?}");
}

/// What a removal left out of the Trash waits there while what says its folders' modes isn't a file
/// to read, as where it can't be read, and comes back once it isn't in the way. (Fault: that was
/// taken for one that says nothing, so a folder came back open for good.)
#[test]
fn what_a_removal_left_waits_for_what_says_its_modes() {
    let (eng, dir) = test_engine();
    let home = dir.join("home").canonicalize().unwrap();
    let trash = home.join(".local/share/Trash");
    std::fs::write(home.join("note"), "note").unwrap();
    Stream::person(&eng).change(1, &FolderAsk::Trash { id: 1, items: vec![Source::at("note")] });
    left_out(&trash, "note");
    let modes = trash.join(".emptying/modes");
    let pipe = CString::new(modes.as_os_str().as_bytes()).unwrap();
    // SAFETY: a path that outlives the call.
    assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o600) }, 0);
    super::upload::recover(&eng);
    assert_eq!((texts_in(&trash.join("files")), texts_in(&trash.join(".emptying/files"))), (String::new(), "note: note".to_owned()));
    std::fs::remove_file(modes).unwrap();
    super::upload::recover(&eng);
    assert_eq!((texts_in(&trash.join("files")), names(&trash)), ("note: note".to_owned(), vec!["files".to_owned(), "info".to_owned()]));
}

/// An item a removal left out of the Trash comes back with its record, though either couldn't be
/// looked at or moved at the first try, and another has its name by now: Restore still knows where
/// it came from. So it does where what was done of that till then stays, as after the power goes
/// between the two. (Faults: a record that couldn't be looked at was taken for none, and removed as
/// one with no item; and it was in the Trash alone, under a name the item then didn't get, at the
/// next try too.)
#[test]
fn what_is_put_back_in_the_trash_keeps_its_record_when_the_disk_fails() {
    let mut ends = Vec::new();
    let tries = [(DiskCall::Look, "info/left.trashinfo", false), (DiskCall::Look, "files/left", false), (DiskCall::Rename, "files/left", false), (DiskCall::Rename, "files/left", true)];
    for (fails, at, stays) in tries {
        let (eng, dir) = test_engine();
        let home = dir.join("home").canonicalize().unwrap();
        let trash = home.join(".local/share/Trash");
        let mut s = Stream::person(&eng);
        let mut trashed = |text| {
            std::fs::write(home.join("left"), text).unwrap();
            s.change(1, &FolderAsk::Trash { id: 1, items: vec![Source::at("left")] });
        };
        trashed("mine");
        left_out(&trash, "left");
        trashed("another");
        let (at, records, mut failed, mut undone) = (trash.join(".emptying").join(at), trash.join("info"), false, !stays);
        let watched = disk_calls::watch(&trash, move |call, path| {
            let undoes = failed && matches!(call, DiskCall::Rename | DiskCall::Unlink) && path.starts_with(&records);
            let first = (call == fails && path == at && !std::mem::replace(&mut failed, true)) || (undoes && !std::mem::replace(&mut undone, true));
            if first { Err(std::io::Error::from_raw_os_error(libc::EIO)) } else { Ok(()) }
        });
        super::upload::recover(&eng);
        super::upload::recover(&eng);
        drop(watched);
        let said = s.change(2, &FolderAsk::Restore { id: 2, items: vec![Source::at(format!("{TRASH_FILES}/left 2"))] });
        ends.push((matches!(said, FolderSaid::Done { placed, .. } if placed.len() == 1), std::fs::read_to_string(home.join("left")).unwrap_or_default(), names(&trash.join("info"))));
    }
    assert_eq!(ends, [(); 4].map(|()| (true, "mine".to_owned(), vec!["left.trashinfo".to_owned()])));
}

/// A record that can't leave the Trash's folder, which takes no change, keeps its item there with
/// it, whether that was to go for good or back where it came from, and why is said. (Fault: the
/// item went, which was said to be all, and its record was in the Trash for good.)
#[test]
fn an_item_whose_record_cannot_go_stays_in_the_trash() {
    // SAFETY: no arguments, no failure.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let mut ends = Vec::new();
    for how in ["empty", "restore", "undo"] {
        let (eng, dir) = test_engine();
        let home = dir.join("home").canonicalize().unwrap();
        let trash = home.join(".local/share/Trash");
        std::fs::write(home.join("note"), "note").unwrap();
        let mut s = Stream::person(&eng);
        let FolderSaid::Trashed { receipts, .. } = s.change(1, &FolderAsk::Trash { id: 1, items: vec![Source::at("note")] }) else { panic!() };
        std::fs::set_permissions(trash.join("info"), std::fs::Permissions::from_mode(0o500)).unwrap();
        let said = s.change(
            2,
            &match how {
                "empty" => FolderAsk::EmptyTrash { id: 2, only: None },
                "restore" => FolderAsk::Restore { id: 2, items: vec![Source::at(format!("{TRASH_FILES}/note"))] },
                _ => FolderAsk::PutBack { id: 2, receipts },
            },
        );
        std::fs::set_permissions(trash.join("info"), std::fs::Permissions::from_mode(0o700)).unwrap();
        let FolderSaid::Done { removed: 0, placed, stopped, gone, .. } = said else { panic!("{how}: {said:?}") };
        assert!(placed.is_empty() && gone.is_empty(), "{how}");
        ends.push((stopped.map(|why| why.code), names(&home).contains(&"note".to_owned()), names(&trash.join("files")), names(&trash.join("info"))));
    }
    assert_eq!(ends, [(); 3].map(|()| (Some("failed".to_owned()), false, vec!["note".to_owned()], vec!["note.trashinfo".to_owned()])));
}

#[test]
fn restore_checks_the_destination_again_as_the_item_leaves_the_trash() {
    let (eng, dir) = test_engine();
    let home = dir.join("home").canonicalize().unwrap();
    let trash = home.join(".local/share/Trash");
    let docs = home.join("Documents");
    let elsewhere = home.join("Elsewhere");
    std::fs::create_dir(&docs).unwrap();
    std::fs::write(docs.join("note"), b"keep").unwrap();
    let mut stream = Stream::person(&eng);
    stream.change(1, &FolderAsk::Trash { id: 1, items: vec![Source::at("Documents/note")] });
    let fault = disk_calls::watch(&trash, move |call, path| {
        if call == DiskCall::Rename && path.ends_with("files/note") {
            std::fs::rename(&docs, &elsewhere).unwrap();
            std::fs::create_dir(&docs).unwrap();
        }
        Ok(())
    });
    let said = stream.change(2, &FolderAsk::Restore { id: 2, items: vec![Source::at(format!("{TRASH_FILES}/note"))] });
    drop(fault);
    assert!(matches!(&said, FolderSaid::Done { placed, stopped: Some(_), .. } if placed.is_empty()), "{said:?}");
    assert!(names(&home.join("Elsewhere")).is_empty());
    assert!(names(&home.join("Documents")).is_empty());
    assert_eq!(std::fs::read(trash.join("files/note")).unwrap(), b"keep");
    assert!(trash.join("info/note.trashinfo").is_file());
}

/// Restore that moves another item out of the Trash, put in the place of the one asked for just
/// then, says that this one isn't there any more, and keeps the record. The other stays where it is
/// by then, for nothing says whose it is. (Faults: it was said to be restored, and the record went;
/// and the other was moved again.)
#[test]
fn restoring_another_item_than_asked_for_is_not_said_to_be_done() {
    let (eng, dir) = test_engine();
    let home = dir.join("home").canonicalize().unwrap();
    let trash = home.join(".local/share/Trash");
    std::fs::write(home.join("note"), "note").unwrap();
    let mut s = Stream::person(&eng);
    s.change(1, &FolderAsk::Trash { id: 1, items: vec![Source::at("note")] });
    let watched = disk_calls::watch(&home, move |call, path| match call {
        DiskCall::Rename if path.ends_with("files/note") => {
            std::fs::rename(path, path.with_file_name("moved")).unwrap();
            std::fs::write(path, "another").unwrap();
            Ok(())
        }
        _ => Ok(()),
    });
    let said = s.change(2, &FolderAsk::Restore { id: 2, items: vec![Source::at(format!("{TRASH_FILES}/note"))] });
    drop(watched);
    assert!(matches!(&said, FolderSaid::Done { placed, stopped: Some(why), .. } if placed.is_empty() && why.code == "changed"), "{said:?}");
    assert_eq!((texts_in(&trash.join("files")), std::fs::read_to_string(home.join("note")).ok()), ("moved: note".to_owned(), Some("another".to_owned())));
    assert_eq!(names(&trash.join("info")), ["note.trashinfo"]);
}

/// What another program puts at the name an item was just given stays there, as an editor does that
/// saves over it, where that item was then to go back: its record can't leave the Trash, or it is a
/// folder that can't have its own mode again. The item is where that program moved it, with its
/// own mode. (Fault: whatever had the name by then was moved in the item's stead, to the Trash or to
/// the folder it came from.)
#[test]
fn what_takes_the_name_of_an_item_just_moved_stays_there() {
    let mut ends = Vec::new();
    for (how, folder) in [("restore", false), ("undo", false), ("restore", true), ("move", true)] {
        let (eng, dir) = test_engine();
        let home = dir.join("home").canonicalize().unwrap();
        let trash = home.join(".local/share/Trash");
        std::fs::create_dir(home.join("to")).unwrap();
        if folder {
            std::fs::create_dir(home.join("item")).unwrap();
            std::fs::write(home.join("item/key"), "mine").unwrap();
            std::fs::set_permissions(home.join("item"), std::fs::Permissions::from_mode(0o500)).unwrap();
        } else {
            std::fs::write(home.join("item"), "mine").unwrap();
        }
        let mut s = Stream::person(&eng);
        let mut receipts = Vec::new();
        if how != "move" {
            let FolderSaid::Trashed { receipts: put, .. } = s.change(1, &FolderAsk::Trash { id: 1, items: vec![Source::at("item")] }) else { panic!() };
            receipts = put;
        }
        let at = home.join(if how == "move" { "to/item" } else { "item" });
        let (moved, aside, mut arrives) = (at.clone(), home.join("aside"), true);
        let watched = disk_calls::watch(&home, move |call, path| {
            let fails = if folder { call == DiskCall::Shut } else { call == DiskCall::Unlink && path.ends_with("info/item.trashinfo") };
            if !fails || !std::mem::take(&mut arrives) {
                return Ok(());
            }
            std::fs::rename(&moved, &aside).unwrap();
            std::fs::write(&moved, "another").unwrap();
            Err(std::io::Error::from_raw_os_error(libc::EIO))
        });
        let said = match how {
            "move" => s.transfer(2, TransferOp::Move, &["item"], "to"),
            "undo" => s.change(2, &FolderAsk::PutBack { id: 2, receipts }),
            _ => s.change(2, &FolderAsk::Restore { id: 2, items: vec![Source::at(format!("{TRASH_FILES}/item"))] }),
        };
        drop(watched);
        let mode = std::fs::metadata(home.join("aside")).unwrap().mode() & 0o777;
        let mine = std::fs::read_to_string(home.join(if folder { "aside/key" } else { "aside" })).unwrap();
        ends.push((std::fs::read_to_string(&at).unwrap_or_default(), mine, mode & 0o200 != 0, names(&trash.join("files")).len(), names(&trash.join("info")).len(), done(&said).1.is_some()));
        if folder {
            std::fs::set_permissions(home.join("aside"), std::fs::Permissions::from_mode(0o700)).unwrap();
        }
    }
    // (Its record stays too, and it isn't said to be restored.)
    let stays = |writable, restored| ("another".to_owned(), "mine".to_owned(), writable, 0, usize::from(restored), restored);
    assert_eq!(ends, [stays(true, true), stays(true, true), stays(false, true), stays(false, false)]);
}

/// What another program saves over the name of an item right as that comes to the Trash stays there
/// with the record: it isn't put where the item came from. (Fault: it was, for it wasn't the item.)
#[test]
fn what_takes_an_items_name_in_the_trash_is_not_moved_out_of_it() {
    let (eng, dir) = test_engine();
    let home = dir.join("home").canonicalize().unwrap();
    let trash = home.join(".local/share/Trash");
    std::fs::create_dir(home.join("item")).unwrap();
    std::fs::set_permissions(home.join("item"), std::fs::Permissions::from_mode(0o500)).unwrap();
    let (there, aside) = (trash.join("files/item"), home.join("aside"));
    let (moved, put_aside, mut arrives) = (there.clone(), aside.clone(), true);
    // (A folder has its own mode again once it is there: the last there is to see of the move.)
    let watched = disk_calls::watch(&home, move |call, _| {
        if call == DiskCall::Shut && std::mem::take(&mut arrives) {
            std::fs::rename(&moved, &put_aside).unwrap();
            std::fs::write(&moved, "another").unwrap();
        }
        Ok(())
    });
    let said = Stream::person(&eng).change(1, &FolderAsk::Trash { id: 1, items: vec![Source::at("item")] });
    drop(watched);
    assert_eq!((std::fs::read_to_string(&there).ok().as_deref(), home.join("item").exists()), (Some("another"), false), "{said:?}");
    assert_eq!((names(&trash.join("info")), std::fs::metadata(aside).unwrap().mode() & 0o777), (vec!["item.trashinfo".to_owned()], 0o500));
    assert!(matches!(&said, FolderSaid::Trashed { stopped: Some(why), .. } if why.code == "left_in_trash"), "{said:?}");
}

/// A folder its owner can't change is opened up to leave the Trash only once what says its mode can be
/// found after the power goes: the names of the folder that is in and of its file are on the disk.
/// Where the disk can't keep them it stays as it is. (Fault: its text alone was written through, so
/// the folder could be open after that with nothing to say what it had.)
#[test]
fn a_folder_is_opened_up_only_once_its_mode_can_be_found() {
    for fails in ["Trash", ".emptying"] {
        let (eng, dir) = test_engine();
        let home = dir.join("home").canonicalize().unwrap();
        let locked = home.join(TRASH_FILES).join("locked");
        std::fs::create_dir(home.join("locked")).unwrap();
        std::fs::set_permissions(home.join("locked"), std::fs::Permissions::from_mode(0o500)).unwrap();
        let mut s = Stream::person(&eng);
        s.change(1, &FolderAsk::Trash { id: 1, items: vec![Source::at("locked")] });
        let modes = Arc::new(std::sync::Mutex::new(HashSet::new()));
        let (seen, at) = (modes.clone(), locked.clone());
        let watched = disk_calls::watch(&home, move |call, path| {
            seen.lock().unwrap().insert(std::fs::metadata(&at).map(|md| md.mode() & 0o777).ok());
            if call == DiskCall::Sync && path.ends_with(fails) { Err(std::io::Error::from_raw_os_error(libc::EIO)) } else { Ok(()) }
        });
        let said = s.change(2, &FolderAsk::EmptyTrash { id: 2, only: None });
        drop(watched);
        let modes = modes.lock().unwrap().iter().copied().collect::<Vec<_>>();
        assert_eq!((modes, done(&said).1), (vec![Some(0o500)], Some("failed")), "{fails}");
    }
}

/// `locked`, a `0500` folder in the Trash that can't leave it for the folder it was to go to lets
/// nobody write, though it was opened up for that: what the disk is asked about it once Empty Trash
/// has tried, `fails` saying which of that it can't do.
fn stays_in_the_trash(eng: &Arc<ArmadaEngine>, home: &Path, mut fails: impl FnMut(DiskCall, &Path) -> bool + Send + 'static) -> Vec<DiskCall> {
    std::fs::create_dir(home.join("locked")).unwrap();
    std::fs::set_permissions(home.join("locked"), std::fs::Permissions::from_mode(0o500)).unwrap();
    let mut s = Stream::person(eng);
    s.change(1, &FolderAsk::Trash { id: 1, items: vec![Source::at("locked")] });
    let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = calls.clone();
    let watched = disk_calls::watch(&home.join(".local/share/Trash"), move |call, path| {
        if call == DiskCall::Sync && path.ends_with(".emptying/modes") {
            let _ = std::fs::set_permissions(path.with_file_name("files"), std::fs::Permissions::from_mode(0o500));
        }
        let fails = fails(call, path);
        if path.ends_with("files/locked") || path.ends_with(".emptying/modes") {
            seen.lock().unwrap().push(call);
        }
        if fails { Err(std::io::Error::from_raw_os_error(libc::EIO)) } else { Ok(()) }
    });
    let said = s.change(2, &FolderAsk::EmptyTrash { id: 2, only: None });
    drop(watched);
    assert!(matches!(&said, FolderSaid::Done { removed: 0, stopped: Some(why), .. } if why.code == "failed"), "{said:?}");
    calls.lock().unwrap().clone()
}

/// A folder that couldn't leave the Trash, opened up for that, and has its own mode again only at the
/// second try keeps the one its owner gives it since. (Fault: what was written down of its mode
/// stayed as if it had none, so the daemon's next start gave it that again.)
#[test]
fn a_folder_shut_at_the_second_try_keeps_the_mode_it_is_given_since() {
    let (eng, dir) = test_engine();
    let home = dir.join("home").canonicalize().unwrap();
    let trash = home.join(".local/share/Trash");
    let mut first = true;
    stays_in_the_trash(&eng, &home, move |call, _| call == DiskCall::Shut && std::mem::take(&mut first));
    let locked = trash.join("files/locked");
    let mode = || std::fs::metadata(&locked).unwrap().mode() & 0o777;
    let once = mode();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
    super::upload::recover(&eng);
    assert_eq!((once, mode(), names(&trash)), (0o500, 0o700, ["files", "info"].map(str::to_owned).to_vec()));
}

/// What says the mode of a folder that has it again stays till that is on the disk: where the disk
/// fails to write the folder it is given the mode once more, and where it can't say then that all is
/// written, that waits for the daemon's next start. (Fault: the disk was asked for all there is on it
/// right after, which can say that all is written once it has said that it wasn't, and nothing said
/// the mode from then on.)
#[test]
fn a_mode_is_written_down_until_it_is_on_the_disk() {
    let mut ends = Vec::new();
    for all_fails in [false, true] {
        let (eng, dir) = test_engine();
        let home = dir.join("home").canonicalize().unwrap();
        let trash = home.join(".local/share/Trash");
        let calls = stays_in_the_trash(&eng, &home, move |call, path| (call == DiskCall::Sync && path.ends_with("files/locked")) || (all_fails && call == DiskCall::SyncDisk));
        let shuts = calls.iter().filter(|call| **call == DiskCall::Shut).count();
        let left = std::fs::read_to_string(trash.join(".emptying/modes")).unwrap_or_default();
        super::upload::recover(&eng);
        ends.push((shuts, calls.contains(&DiskCall::Cut), left.contains("\n500\tlocked"), names(&trash).len(), std::fs::metadata(trash.join("files/locked")).unwrap().mode() & 0o777));
    }
    assert_eq!(ends, [(2, false, false, 2, 0o500), (2, false, true, 2, 0o500)]);
}

/// What a mode that isn't so any more was cut off is on the disk before anything more is written
/// after it: where the disk fails to keep that, it is cut again. (Fault: it was taken for done, so
/// after a power cut the line could be there still, and be gone by.)
#[test]
fn a_cut_the_disk_did_not_keep_is_made_again() {
    let (eng, dir) = test_engine();
    let home = dir.join("home").canonicalize().unwrap();
    std::fs::create_dir(home.join("locked")).unwrap();
    std::fs::write(home.join("locked/key"), "key").unwrap();
    std::fs::set_permissions(home.join("locked"), std::fs::Permissions::from_mode(0o500)).unwrap();
    let mut s = Stream::person(&eng);
    s.change(1, &FolderAsk::Trash { id: 1, items: vec![Source::at("locked")] });
    let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (seen, mut fails) = (calls.clone(), true);
    let watched = disk_calls::watch(&home, move |call, path| {
        if !path.ends_with(".emptying/modes") {
            return Ok(());
        }
        let mut seen = seen.lock().unwrap();
        let cut = seen.last() == Some(&DiskCall::Cut);
        seen.push(call);
        if cut && std::mem::take(&mut fails) { Err(std::io::Error::from_raw_os_error(libc::EIO)) } else { Ok(()) }
    });
    let said = s.change(2, &FolderAsk::EmptyTrash { id: 2, only: None });
    drop(watched);
    assert!(matches!(&said, FolderSaid::Done { removed: 2, stopped: None, .. }), "{said:?}");
    // (Written down to leave the Trash, cut, and cut again before it is written down to be emptied.)
    use DiskCall::{Cut, Sync};
    assert!(calls.lock().unwrap().starts_with(&[Sync, Cut, Sync, Cut, Sync, Sync]), "{calls:?}");
}

/// `locked`, a folder in the Trash at `trash`, as a removal that ended as it opened that up to take it
/// out leaves it: open, and its own mode, `0500`, written down in a folder of the removal's.
fn opened_in_the_trash(trash: &Path) -> std::path::PathBuf {
    let locked = trash.join("files/locked");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o500)).unwrap();
    for folder in ["files", "info"] {
        std::fs::create_dir_all(trash.join(".emptying").join(folder)).unwrap();
    }
    let own = OwnFolder::open(&locked).unwrap();
    std::fs::write(trash.join(".emptying/modes"), olo_files::trash::mode_lines("locked".as_ref(), Some("locked".as_ref()), &own, 0o200).unwrap()).unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
    locked
}

/// A folder in the Trash that an earlier removal opened up and that can't have its own mode again yet
/// is left there by Empty Trash, which says why, and has that mode at the daemon's next start; the
/// others go. (Fault: nothing was said of it, and it went as it was.)
#[test]
fn emptying_leaves_a_folder_that_cannot_have_its_mode_yet() {
    let (eng, dir) = test_engine();
    let home = dir.join("home").canonicalize().unwrap();
    let trash = home.join(".local/share/Trash");
    std::fs::create_dir(home.join("locked")).unwrap();
    std::fs::write(home.join("locked/key"), "key").unwrap();
    std::fs::write(home.join("note"), "note").unwrap();
    let mut s = Stream::person(&eng);
    s.change(1, &FolderAsk::Trash { id: 1, items: ["locked", "note"].map(Source::at).to_vec() });
    let locked = opened_in_the_trash(&trash);
    let at = locked.clone();
    let watched = disk_calls::watch(&trash, move |call, path| if call == DiskCall::Shut && path == at { Err(std::io::Error::from_raw_os_error(libc::EIO)) } else { Ok(()) });
    let said = s.change(2, &FolderAsk::EmptyTrash { id: 2, only: None });
    drop(watched);
    let FolderSaid::Done { removed, stopped, .. } = &said else { panic!("{said:?}") };
    assert_eq!((*removed, stopped.as_ref().map(|why| why.words.as_str())), (1, Some("“locked” couldn’t be removed: Input/output error (os error 5).")));
    let wire = serde_json::to_value(stopped).unwrap();
    assert_eq!(wire["removal"], serde_json::json!({"name":"locked", "errno":libc::EIO}));
    #[derive(serde::Deserialize)]
    struct PreviousStop {
        code: String,
        words: String,
    }
    let old: PreviousStop = serde_json::from_value(wire).unwrap();
    assert_eq!(old.code, "failed");
    assert_eq!(old.words, "“locked” couldn’t be removed: Input/output error (os error 5).");
    super::upload::recover(&eng);
    assert_eq!((names(&trash.join("files")), std::fs::metadata(&locked).unwrap().mode() & 0o777, names(&trash).len()), (vec!["locked".to_owned()], 0o500, 2));
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn emptying_waits_for_an_unreadable_record_of_folders_opened_in_the_trash() {
    let (eng, dir) = test_engine();
    let home = dir.join("home").canonicalize().unwrap();
    let trash = home.join(".local/share/Trash");
    std::fs::create_dir(home.join("locked")).unwrap();
    std::fs::write(home.join("locked/key"), "key").unwrap();
    let mut stream = Stream::person(&eng);
    stream.change(1, &FolderAsk::Trash { id: 1, items: vec![Source::at("locked")] });
    let locked = opened_in_the_trash(&trash);
    let modes = trash.join(".emptying/modes");
    let saved = home.join("saved");
    std::fs::rename(&modes, &saved).unwrap();
    std::fs::create_dir(&modes).unwrap();
    let answer = stream.change(2, &FolderAsk::EmptyTrash { id: 2, only: None });
    assert!(done(&answer).1.is_some(), "{answer:?}");
    assert_eq!(std::fs::read(locked.join("key")).unwrap(), b"key");
    std::fs::remove_dir(&modes).unwrap();
    std::fs::rename(&saved, &modes).unwrap();
    super::upload::recover(&eng);
    assert_eq!(std::fs::metadata(&locked).unwrap().mode() & 0o777, 0o500);
    assert!(trash.join("info/locked.trashinfo").is_file());
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
}

/// A folder that has its own mode again as the daemon starts, though the disk fails to say that it is
/// written, keeps the one its owner gives it since; and what says its mode stays while the disk can't
/// say so at all. (Fault: the next start gave it its own again; or nothing said it any more.)
#[test]
fn a_mode_given_back_as_the_daemon_starts_is_said_until_it_is_written() {
    let mut ends = Vec::new();
    for always in [false, true] {
        let (eng, dir) = test_engine();
        let home = dir.join("home").canonicalize().unwrap();
        let trash = home.join(".local/share/Trash");
        for name in ["locked", "note"] {
            std::fs::create_dir(home.join(name)).unwrap();
        }
        Stream::person(&eng).change(1, &FolderAsk::Trash { id: 1, items: ["locked", "note"].map(Source::at).to_vec() });
        // (Something else left out, which can't go back yet: all of it is gone through again.)
        if !always {
            left_out(&trash, "note");
        }
        let (locked, mut fails) = (opened_in_the_trash(&trash), true);
        let watched = disk_calls::watch(&trash, move |call, path| {
            let fails = match call {
                DiskCall::SyncDisk => always || std::mem::take(&mut fails),
                DiskCall::Rename => path.ends_with(".emptying/files/note"),
                _ => false,
            };
            if fails { Err(std::io::Error::from_raw_os_error(libc::EIO)) } else { Ok(()) }
        });
        super::upload::recover(&eng);
        drop(watched);
        let says = std::fs::read_to_string(trash.join(".emptying/modes")).is_ok_and(|modes| modes.contains("\n500\t"));
        if !always {
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        super::upload::recover(&eng);
        ends.push((says, std::fs::metadata(&locked).unwrap().mode() & 0o777, names(&trash).len()));
    }
    assert_eq!(ends, [(false, 0o700, 2), (true, 0o500, 2)]);
}

/// On a disk where a file has one name only an item left out of the Trash, whose name another has by
/// now, waits there with its record till the name is free, and then comes back as it was. (Fault: the
/// record was given the next free name first, and a crash before the item had that too left it with
/// nothing to say where it came from.)
#[test]
fn an_item_waits_for_its_name_where_a_record_can_have_no_other() {
    let (eng, dir) = test_engine();
    let home = dir.join("home").canonicalize().unwrap();
    let trash = home.join(".local/share/Trash");
    std::fs::write(home.join("note"), "left").unwrap();
    let mut s = Stream::person(&eng);
    s.change(1, &FolderAsk::Trash { id: 1, items: vec![Source::at("note")] });
    left_out(&trash, "note");
    std::fs::write(trash.join("files/note"), "another").unwrap();
    let _watched = disk_calls::watch(&trash, |call, _| if call == DiskCall::Link { Err(std::io::Error::from_raw_os_error(libc::EOPNOTSUPP)) } else { Ok(()) });
    super::upload::recover(&eng);
    let stage = trash.join(".emptying");
    let waits = (texts_in(&trash.join("files")), names(&trash.join("info")).len(), names(&stage.join("files")), names(&stage.join("info")));
    assert_eq!(waits, ("note: another".to_owned(), 0, vec!["note".to_owned()], vec!["note.trashinfo".to_owned()]));
    std::fs::remove_file(trash.join("files/note")).unwrap();
    super::upload::recover(&eng);
    let said = s.change(2, &FolderAsk::Restore { id: 2, items: vec![Source::at(format!("{TRASH_FILES}/note"))] });
    assert_eq!((std::fs::read_to_string(home.join("note")).ok().as_deref(), names(&trash).len()), (Some("left"), 2), "{said:?}");
}

/// A folder its owner can't change that is moved, or put in the Trash, and can't have its own mode
/// again at once for the disk fails, is where it was with that mode, and why is said. (Fault: it was
/// moved and open to be changed from then on, and nothing was said.)
#[test]
fn a_folder_that_cannot_have_its_mode_again_is_not_moved() {
    let mut ends = Vec::new();
    for to_trash in [true, false] {
        let (eng, dir) = test_engine();
        let home = dir.join("home").canonicalize().unwrap();
        for folder in ["locked", "to"] {
            std::fs::create_dir(home.join(folder)).unwrap();
        }
        std::fs::set_permissions(home.join("locked"), std::fs::Permissions::from_mode(0o500)).unwrap();
        let mut fails = true;
        let watched = disk_calls::watch(&home, move |call, _| if call == DiskCall::Shut && std::mem::take(&mut fails) { Err(std::io::Error::from_raw_os_error(libc::EIO)) } else { Ok(()) });
        let mut s = Stream::person(&eng);
        let said = if to_trash { s.change(1, &FolderAsk::Trash { id: 1, items: vec![Source::at("locked")] }) } else { s.transfer(1, TransferOp::Move, &["locked"], "to") };
        drop(watched);
        let (FolderSaid::Trashed { stopped, .. } | FolderSaid::Done { stopped, .. }) = said else { panic!("{said:?}") };
        let mode = std::fs::metadata(home.join("locked")).map(|md| format!("{:o}", md.mode() & 0o777)).unwrap_or_default();
        ends.push((mode, stopped.map(|why| why.code), names(&home.join(".local/share/Trash/info")).len()));
    }
    assert_eq!(ends, [(); 2].map(|()| ("500".to_owned(), Some("failed".to_owned()), 0)));
}

/// A folder that couldn't be listed, for want of memory, isn't held open from then on. (Fault: each
/// try left the daemon one open file more, until it could open none.)
#[test]
fn a_folder_that_cannot_be_listed_is_not_held_open() {
    let dir = crate::engine::tests::short_test_dir("nl");
    let big = dir.join("home/Big");
    std::fs::create_dir_all(&big).unwrap();
    let big = big.canonicalize().unwrap();
    let home = super::Home::open(big.parent().unwrap()).unwrap();
    let watched = disk_calls::watch(&big, |call, _| if call == DiskCall::List { Err(std::io::Error::from_raw_os_error(libc::ENOMEM)) } else { Ok(()) });
    assert!(home.list("Big", false, &std::sync::atomic::AtomicBool::new(false), |_| true).is_err());
    assert!(super::read_names(&home.find("Big", true).unwrap().fd).is_err());
    drop(watched);
    let open = std::fs::read_dir("/proc/self/fd").unwrap().flatten().filter(|fd| std::fs::read_link(fd.path()).is_ok_and(|to| to == big)).count();
    assert_eq!(open, 0);
}

/// A folder that was opened up to be removed, or to leave the Trash for that, and can't have its
/// own mode again for the disk fails or refuses it, stays out of the Trash with that written down,
/// which is said, and comes back with it at the daemon's next start. (Faults: it was put back open
/// for good, and nothing said what it had; so it was where the disk said that it isn't allowed; and
/// one opened up to leave the Trash was as good as shut.)
#[test]
fn a_folder_that_cannot_be_shut_again_waits_for_it() {
    let mut ends = Vec::new();
    for (error, of) in [(libc::EIO, "files/locked"), (libc::EACCES, ".emptying/files/locked"), (libc::EIO, "Trash/files/locked")] {
        let (eng, dir) = test_engine();
        let home = dir.join("home").canonicalize().unwrap();
        let trash = home.join(".local/share/Trash");
        std::fs::create_dir(home.join("locked")).unwrap();
        std::fs::write(home.join("locked/key"), "key").unwrap();
        std::fs::set_permissions(home.join("locked"), std::fs::Permissions::from_mode(0o500)).unwrap();
        let mut s = Stream::person(&eng);
        s.change(1, &FolderAsk::Trash { id: 1, items: vec![Source::at("locked")] });
        let watched = disk_calls::watch(&trash, move |call, path| match call {
            DiskCall::Remove => Err(std::io::Error::from_raw_os_error(libc::EIO)),
            DiskCall::Shut if path.ends_with(of) => Err(std::io::Error::from_raw_os_error(error)),
            _ => Ok(()),
        });
        let said = s.change(2, &FolderAsk::EmptyTrash { id: 2, only: None });
        drop(watched);
        super::upload::recover(&eng);
        let locked = trash.join("files/locked");
        let mode = std::fs::metadata(&locked).unwrap().mode() & 0o777;
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!((texts_in(&locked), names(&trash)), ("key: key".to_owned(), vec!["files".to_owned(), "info".to_owned()]), "{said:?}");
        ends.push((format!("{mode:o}"), done(&said).1.map(str::to_owned)));
    }
    assert_eq!(ends, [(); 3].map(|()| ("500".to_owned(), Some("failed".to_owned()))));
}

/// A folder its owner can't change has its own mode again at the daemon's next start where that ended
/// with it opened up to leave the Trash or to go back to it, on either side of that; and where the
/// disk has no room to write that mode down it isn't opened up at all. (Fault: it was written down
/// only once the folder had moved and couldn't be shut, so a crash left it open for good.)
#[test]
fn a_folder_opened_up_to_be_moved_has_its_mode_after_a_crash() {
    const CRASH_IN: &str = "OLO_TEST_EMPTYING_ENDS_IN";
    const CRASH_AT: &str = "OLO_TEST_EMPTYING_ENDS_AT";
    let engine = |dir: &Path| ArmadaEngine::open_in(dir.join("state"), dir.join("d.sock"), dir.join("home"), "dana".into(), dir.join("r")).unwrap();
    if let Some(dir) = std::env::var_os(CRASH_IN) {
        // (Which time it is about to be given its mode again that the daemon ends: none with no room.)
        let (nth, dir, mut shut) = (std::env::var(CRASH_AT).unwrap().parse::<usize>().unwrap(), Path::new(&dir), 0);
        let mut s = Stream::person(&engine(dir));
        s.change(1, &FolderAsk::Trash { id: 1, items: vec![Source::at("locked")] });
        let _watched = disk_calls::watch(&dir.join("home"), move |call, _| {
            shut += usize::from(call == DiskCall::Shut);
            if call == DiskCall::Shut && shut == nth.max(1) {
                std::process::exit(7);
            }
            if call == DiskCall::Remove || (call == DiskCall::Sync && nth == 0) { Err(std::io::Error::from_raw_os_error(libc::ENOSPC)) } else { Ok(()) }
        });
        s.change(2, &FolderAsk::EmptyTrash { id: 2, only: None });
        return;
    }
    let mut ends = Vec::new();
    // (`before`: it hadn't moved yet.)
    for (nth, before) in [(1, false), (1, true), (3, false), (3, true), (0, false)] {
        let dir = crate::engine::tests::short_test_dir("cr");
        std::fs::create_dir_all(dir.join("home/locked")).unwrap();
        std::fs::DirBuilder::new().mode(0o700).create(dir.join("r")).unwrap();
        let home = dir.join("home").canonicalize().unwrap();
        std::fs::write(home.join("locked/key"), "key").unwrap();
        std::fs::set_permissions(home.join("locked"), std::fs::Permissions::from_mode(0o500)).unwrap();
        let test = concat!(module_path!(), "::a_folder_opened_up_to_be_moved_has_its_mode_after_a_crash").split_once("::").unwrap().1;
        let ended = olo_armada_proto::fds::command(std::env::current_exe().unwrap()).args(["--exact", test]).env(CRASH_IN, &*dir).env(CRASH_AT, nth.to_string()).output().unwrap();
        assert!(ended.status.success() || ended.status.code() == Some(7), "{ended:?}");
        let trash = home.join(".local/share/Trash");
        let (there, out) = (trash.join("files/locked"), trash.join(".emptying/files/locked"));
        let left = (there.exists(), out.exists());
        if before {
            let (from, to) = if left.0 { (&there, &out) } else { (&out, &there) };
            std::fs::rename(from, to).unwrap();
        }
        super::upload::recover(&engine(&dir));
        let mode = std::fs::metadata(&there).unwrap().mode() & 0o777;
        std::fs::set_permissions(&there, std::fs::Permissions::from_mode(0o700)).unwrap();
        ends.push((left, format!("{mode:o}"), texts_in(&there), names(&trash).len()));
    }
    let shut = |there: bool| ((there, !there), "500".to_owned(), "key: key".to_owned(), 2);
    assert_eq!(ends, [shut(false), shut(false), shut(true), shut(true), shut(true)]);
}

/// Why Empty Trash leaves something is said of the first that stays, as they were looked
/// through: also where that one was tried once more after the others, and before any of them
/// where it is one that can't be put back in the Trash. (Fault: one that failed after it was said
/// instead.)
#[test]
fn emptying_says_why_the_first_that_stays_does() {
    let (mut said_of, mut first_of) = (Vec::new(), Vec::new());
    for left in [false, true] {
        let (eng, dir) = test_engine();
        let home = dir.join("home").canonicalize().unwrap();
        let trash = home.join(".local/share/Trash");
        let mut s = Stream::person(&eng);
        let all = ["one", "two", "three", "left"];
        for name in all {
            std::fs::create_dir(home.join(name)).unwrap();
            std::fs::write(home.join(name).join("key"), name).unwrap();
        }
        s.change(1, &FolderAsk::Trash { id: 1, items: all.map(Source::at).to_vec() });
        if left {
            left_out(&trash, "left");
        }
        let there: Vec<_> = std::fs::read_dir(trash.join("files")).unwrap().map(|entry| entry.unwrap().file_name().into_string().unwrap()).collect();
        let (last, before) = there.split_last().unwrap();
        // (No room for the mode of these, which are tried again; and the last can't be removed.)
        for name in before {
            std::fs::set_permissions(trash.join("files").join(name), std::fs::Permissions::from_mode(0o500)).unwrap();
        }
        let last = last.clone();
        let watched = disk_calls::watch(&trash, move |call, path| {
            let fails = match call {
                DiskCall::Sync => true,
                DiskCall::Remove => path.parent().unwrap().ends_with(&last),
                DiskCall::Rename => left && path.ends_with(".emptying/files/left"),
                _ => false,
            };
            if fails { Err(std::io::Error::from_raw_os_error(libc::EIO)) } else { Ok(()) }
        });
        let said = s.change(2, &FolderAsk::EmptyTrash { id: 2, only: None });
        drop(watched);
        for name in before {
            std::fs::set_permissions(trash.join("files").join(name), std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let FolderSaid::Done { removed: 0, stopped: Some(why), .. } = said else { panic!("{said:?}") };
        said_of.push(why.words);
        first_of.push(format!("“{}” couldn’t be removed: Input/output error (os error 5).", if left { "left" } else { &before[0] }));
    }
    assert_eq!(said_of, first_of);
}

/// Stop as the Trash is looked through, before anything in it goes, ends that there: as what it
/// has is listed too, or what a removal left out of it. (Faults: all of it was looked at first,
/// and all of a folder listed, however much that is.)
#[test]
fn emptying_stopped_as_the_trash_is_looked_through_ends_there() {
    let mut ends = Vec::new();
    // (`.` and `..` are passed over.)
    for (at, of, most) in [(DiskCall::Look, "files", 1), (DiskCall::Entry, "files", 3), (DiskCall::Entry, ".emptying/files", 3), (DiskCall::Look, "info", 1)] {
        let (eng, dir) = test_engine();
        let home = dir.join("home").canonicalize().unwrap();
        Stream::person(&eng).list(1, TRASH_FILES, false);
        let trash = home.join(".local/share/Trash");
        let files = trash.join(of);
        std::fs::create_dir_all(&files).unwrap();
        if of == "info" {
            // A previous recovery reserved several names for this
            // record. Stop while Empty Trash checks which are its own.
            std::fs::write(trash.join("files/note"), "left").unwrap();
            std::fs::write(files.join("note.trashinfo"), "record").unwrap();
            left_out(&trash, "note");
            for n in 0..20 {
                std::fs::hard_link(trash.join(".emptying/info/note.trashinfo"), files.join(format!("{n}.trashinfo"))).unwrap();
            }
        } else {
            for n in 0..20 {
                std::fs::write(files.join(n.to_string()), "x").unwrap();
            }
        }
        let (stop, looks) = (Arc::new(std::sync::atomic::AtomicBool::new(false)), Arc::new(std::sync::atomic::AtomicU64::new(0)));
        let (stops, looked) = (stop.clone(), looks.clone());
        let watched = disk_calls::watch(&files, move |call, path| {
            if call == at && (of != "info" || path.extension().is_some_and(|ext| ext == "trashinfo")) {
                looked.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                stops.store(true, std::sync::atomic::Ordering::Release);
            }
            Ok(())
        });
        let said = super::changes::empty_trash(&super::Home::open(&home).unwrap(), 2, None, &stop, Arc::new(|_| true));
        drop(watched);
        ends.push(((1..=most).contains(&looks.load(std::sync::atomic::Ordering::Acquire)), names(&files).len(), done(&said).1.map(str::to_owned)));
    }
    assert_eq!(ends, [(); 4].map(|()| (true, 20, Some("stopped".to_owned()))));
}

/// Two names of a file that aren't text and are shown the same are told apart: Empty Trash asked
/// for the one removes that, and the other, put there with no record either, stays. (Fault: they
/// were known by the name shown, and both went.)
#[test]
fn emptying_tells_names_apart_that_are_shown_the_same() {
    let (eng, dir) = test_engine();
    let files = dir.join("home").join(TRASH_FILES);
    let mut s = Stream::person(&eng);
    s.list(1, TRASH_FILES, false);
    let name = |byte: u8| files.join(std::ffi::OsStr::from_bytes(&[byte]));
    std::fs::write(name(0xff), "note").unwrap();
    std::fs::hard_link(name(0xff), name(0xfe)).unwrap();
    let (shown, ..) = s.list(2, TRASH_FILES, false);
    let one = shown.iter().find(|item| item.raw.as_deref() == Some(&[0xff])).unwrap_or_else(|| panic!("{shown:?}"));
    let said = s.change(3, &FolderAsk::EmptyTrash { id: 3, only: Some(vec![one.trashed().unwrap()]) });
    assert!(matches!(&said, FolderSaid::Done { removed: 1, stopped: None, .. }), "{said:?}");
    assert_eq!([0xff, 0xfe].map(|byte| name(byte).exists()), [false, true]);
}

/// Another name of a file that a removal left out of the Trash, trashed as Empty Trash waits for
/// that one to be back in it, came after the question and stays. (Fault: it was taken for the
/// one left, for it is the same file, and went for good.)
#[test]
fn emptying_what_was_left_keeps_another_name_of_it_trashed_since() {
    let (eng, dir) = test_engine();
    let home = dir.join("home").canonicalize().unwrap();
    let trash = home.join(".local/share/Trash");
    std::fs::write(home.join("left"), "note").unwrap();
    std::fs::hard_link(home.join("left"), home.join("since")).unwrap();
    let mut s = Stream::person(&eng);
    s.change(1, &FolderAsk::Trash { id: 1, items: vec![Source::at("left")] });
    left_out(&trash, "left");
    let mut other = Some(Stream::person(&eng));
    let watched = disk_calls::watch(&trash, move |call, path| {
        if call == DiskCall::Rename
            && path.ends_with(".emptying/files/left")
            && let Some(mut other) = other.take()
        {
            let said = other.change(9, &FolderAsk::Trash { id: 9, items: vec![Source::at("since")] });
            assert!(matches!(&said, FolderSaid::Trashed { receipts, .. } if receipts.len() == 1), "{said:?}");
        }
        Ok(())
    });
    let said = s.change(2, &FolderAsk::EmptyTrash { id: 2, only: None });
    drop(watched);
    assert!(matches!(&said, FolderSaid::Done { removed: 1, stopped: None, .. }), "{said:?}");
    assert_eq!((names(&trash.join("files")), names(&trash.join("info"))), (vec!["since".to_owned()], vec!["since.trashinfo".to_owned()]));
}

/// An item that has gone from the Trash isn't said to be out of it still for another name of the
/// same file, trashed by itself, that is. (Fault: they were told apart by the file alone, and
/// Undo kept a step it could never take back.)
#[test]
fn emptying_what_has_gone_is_not_refused_for_another_name_of_it() {
    let (eng, dir) = test_engine();
    let home = dir.join("home").canonicalize().unwrap();
    let trash = home.join(".local/share/Trash");
    std::fs::write(home.join("gone"), "note").unwrap();
    std::fs::hard_link(home.join("gone"), home.join("left")).unwrap();
    let mut s = Stream::person(&eng);
    let FolderSaid::Trashed { receipts, .. } = s.change(1, &FolderAsk::Trash { id: 1, items: vec![Source::at("gone"), Source::at("left")] }) else { panic!() };
    std::fs::remove_file(trash.join("files/gone")).unwrap();
    std::fs::remove_file(trash.join("info/gone.trashinfo")).unwrap();
    left_out(&trash, "left");
    let watched = disk_calls::watch(&trash, |call, path| if call == DiskCall::Rename && path.ends_with(".emptying/files/left") { Err(std::io::Error::from_raw_os_error(libc::EIO)) } else { Ok(()) });
    let refused = receipts.iter().map(|receipt| done(&s.change(2, &FolderAsk::EmptyTrash { id: 2, only: Some(vec![receipt.trashed()]) })).1.map(str::to_owned)).collect::<Vec<_>>();
    drop(watched);
    assert_eq!(refused, [None, Some("busy".to_owned())]);
}

/// Empty Trash goes on past an item that can't be removed: that one stays in the Trash with its
/// record and is named, and those after it go. (Fault: it ended there, and all after it stayed.)
#[test]
fn emptying_goes_on_after_an_item_that_stays() {
    let (eng, dir) = test_engine();
    let home = dir.join("home").canonicalize().unwrap();
    let trash = home.join(".local/share/Trash");
    for name in ["a", "b", "c"] {
        std::fs::write(home.join(name), name).unwrap();
    }
    let mut s = Stream::person(&eng);
    s.change(1, &FolderAsk::Trash { id: 1, items: ["a", "b", "c"].map(Source::at).to_vec() });
    let first = Arc::new(std::sync::Mutex::new(None));
    let stays = first.clone();
    let watched = disk_calls::watch(&trash, move |call, path| {
        let name = path.file_name().unwrap().to_owned();
        if call == DiskCall::Remove && *stays.lock().unwrap().get_or_insert_with(|| name.clone()) == name { Err(std::io::Error::from_raw_os_error(libc::EIO)) } else { Ok(()) }
    });
    let said = s.change(2, &FolderAsk::EmptyTrash { id: 2, only: None });
    drop(watched);
    let first = first.lock().unwrap().take().unwrap().into_string().unwrap();
    let FolderSaid::Done { removed, stopped: Some(why), .. } = said else { panic!("{said:?}") };
    assert_eq!((removed, why.words), (2, format!("“{first}” couldn’t be removed: Input/output error (os error 5).")));
    assert_eq!((names(&trash.join("files")), names(&trash.join("info"))), (vec![first.clone()], vec![format!("{first}.trashinfo")]));
}

/// Item `name` of the Trash at `trash`, with its record, as a removal that ended early leaves it.
fn left_out(trash: &Path, name: &str) {
    for (folder, item) in [("files", name.to_owned()), ("info", format!("{name}.trashinfo"))] {
        std::fs::create_dir_all(trash.join(".emptying").join(folder)).unwrap();
        std::fs::rename(trash.join(folder).join(&item), trash.join(".emptying").join(folder).join(&item)).unwrap();
    }
}

/// Stop as an empty folder its owner can't change is about to go for good, its mode written down
/// for that, keeps the folder, and its mode; and one its owner gives another mode then stays with
/// that, also where it can't be put back in the Trash till the daemon starts again, and what was
/// written down can't be cut off its file by then either. (Faults: with nothing in it to stop at,
/// it went; and so did the other, opened up by what it had before; and what was written down gave
/// it that again, from the next start on too.)
#[test]
fn emptying_stopped_as_an_empty_folder_goes_keeps_it() {
    let ends = [(None, 0), (Some(0o755), 0), (Some(0o755), 1), (Some(0o700), 1), (Some(0o700), 2)].map(|(given, stuck)| emptied_at_its_mode(given, stuck));
    let stays = |mode, why: &str| (Some(mode), Some(why.to_owned()));
    assert_eq!(ends, [stays(0o500, "stopped"), stays(0o755, "changed"), stays(0o755, "changed"), stays(0o700, "changed"), stays(0o700, "failed")]);
}

/// The mode a `0500` folder has in the Trash after that is emptied, and why it isn't gone, where
/// it is `given` a mode as its own is written down to be emptied, or Stop is pressed then; `stuck`
/// where it can't be put back until the daemon's next start, nor, where that would open it up too,
/// what was written down be cut off, at that start either; and at 2 nor crossed out at once.
fn emptied_at_its_mode(given: Option<u32>, stuck: u8) -> (Option<u32>, Option<String>) {
    let (eng, dir) = test_engine();
    let home = dir.join("home").canonicalize().unwrap();
    let locked = home.join(TRASH_FILES).join("locked");
    std::fs::create_dir(home.join("locked")).unwrap();
    std::fs::set_permissions(home.join("locked"), std::fs::Permissions::from_mode(0o500)).unwrap();
    Stream::person(&eng).change(1, &FolderAsk::Trash { id: 1, items: vec![Source::at("locked")] });
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let starts = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (stops, again, mut crosses, mut last) = (stop.clone(), starts.clone(), None, None);
    let watched = disk_calls::watch(&home, move |call, path| {
        let at_first = !again.load(std::sync::atomic::Ordering::Acquire);
        // (Out of the Trash by then.)
        if writes_a_mode_down(&mut last, call, path) && at_first && path.with_file_name("files").join("locked").exists() {
            match given {
                Some(mode) => std::fs::set_permissions(path.with_file_name("files").join("locked"), std::fs::Permissions::from_mode(mode)).unwrap(),
                None => stops.store(true, std::sync::atomic::Ordering::Release),
            }
            crosses.get_or_insert(stuck < 2);
        }
        let fails = match call {
            DiskCall::Cut => stuck > 0 && given == Some(0o700),
            DiskCall::Write => crosses.as_mut().is_some_and(|crosses| !std::mem::replace(crosses, true)),
            DiskCall::Rename => stuck > 0 && at_first && path.ends_with(".emptying/files/locked"),
            _ => false,
        };
        if fails { Err(std::io::Error::from_raw_os_error(libc::EIO)) } else { Ok(()) }
    });
    let said = super::changes::empty_trash(&super::Home::open(&home).unwrap(), 2, None, &stop, Arc::new(|_| true));
    starts.store(true, std::sync::atomic::Ordering::Release);
    super::upload::recover(&eng);
    drop(watched);
    (std::fs::metadata(&locked).ok().map(|md| md.mode() & 0o777), done(&said).1.map(str::to_owned))
}

/// Stop as a file is about to go for good keeps it, though it has another name in the Trash,
/// where a disk can't have a program wait to write and it is read for that; and so it does right
/// before its name would go. (Faults: the Stop ended the reading, and the file went all the same;
/// and it wasn't looked for that late.)
#[test]
fn emptying_stopped_as_a_file_goes_keeps_it() {
    let mut ends = Vec::new();
    for at in [DiskCall::Remove, DiskCall::Unlink] {
        let (eng, dir) = test_engine();
        let home = dir.join("home").canonicalize().unwrap();
        let files = home.join(TRASH_FILES);
        std::fs::write(home.join("note"), "note").unwrap();
        let mut s = Stream::person(&eng);
        s.change(1, &FolderAsk::Trash { id: 1, items: vec![Source::at("note")] });
        std::fs::hard_link(files.join("note"), files.join("twin")).unwrap();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stops = stop.clone();
        let watched = disk_calls::watch(&home, move |call, _| {
            if call == DiskCall::Hold {
                return Err(std::io::ErrorKind::Unsupported.into());
            }
            stops.fetch_or(call == at, std::sync::atomic::Ordering::AcqRel);
            Ok(())
        });
        let said = super::changes::empty_trash(&super::Home::open(&home).unwrap(), 2, None, &stop, Arc::new(|_| true));
        drop(watched);
        assert!(stop.load(std::sync::atomic::Ordering::Acquire), "nothing was about to go");
        ends.push((names(&files), done(&said).1.map(str::to_owned)));
    }
    assert_eq!(ends, [(); 2].map(|()| (vec!["note".to_owned(), "twin".to_owned()], Some("stopped".to_owned()))));
}

/// The Trash can be emptied again as soon as that is done, by Tracker too, though a program is
/// being started, which has all the daemon had open until it runs. (Fault: the turn was taken
/// until then.)
#[test]
fn the_trash_can_be_emptied_again_while_a_program_is_being_started() {
    let (eng, dir) = test_engine();
    let home = dir.join("home").canonicalize().unwrap();
    std::fs::write(home.join("note"), "note").unwrap();
    let mut s = Stream::person(&eng);
    s.change(1, &FolderAsk::Trash { id: 1, items: vec![Source::at("note")] });
    let (tell, told) = std::sync::mpsc::channel();
    let watched = disk_calls::watch(&home, move |call, _| {
        if call == DiskCall::Remove {
            let _ = tell.send(being_started());
        }
        Ok(())
    });
    let said = s.change(2, &FolderAsk::EmptyTrash { id: 2, only: None });
    drop(watched);
    let (mut runs, starting) = told.try_recv().expect("nothing was removed");
    let turn = std::fs::File::open(home.join(".local/share/Trash")).unwrap();
    // SAFETY: a file of the test's own.
    let free = unsafe { libc::flock(turn.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0;
    runs.write_all(&[1]).unwrap();
    starting.join().unwrap().unwrap();
    assert!(free, "{said:?}");
}

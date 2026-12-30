//! Back up, change, back up again, restore both: what comes back is what
//! was there; the second backup reads only what changed and keeps only
//! what's new; what's left out stays out; nothing in the store is readable.

#[path = "support/noise.rs"]
mod noise;
mod sources;
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;
#[path = "../../../tools/dev/test_mounts.rs"]
mod test_mounts;

use std::{
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Arc, atomic::AtomicBool},
};

use noise::noise;
use olo_diskbackup::{
    Key, LocalStore, Options, Progress, Repo, Store, backup,
    exclude::{Excludes, default_groups},
    restore::{find, restore},
};

/// Every file, folder and link under `dir`: its path, kind, mode, mtime
/// and content (or target).
fn listing(dir: &Path) -> Vec<(String, String)> {
    let mut out = Vec::new();
    fn walk(root: &Path, at: &Path, out: &mut Vec<(String, String)>) {
        let mut names: Vec<_> = std::fs::read_dir(at).unwrap().map(|e| e.unwrap().path()).collect();
        names.sort();
        for p in names {
            let md = std::fs::symlink_metadata(&p).unwrap();
            let rel = p.strip_prefix(root).unwrap().display().to_string();
            if md.file_type().is_symlink() {
                out.push((rel, format!("link {}", std::fs::read_link(&p).unwrap().display())));
            } else if md.is_dir() {
                out.push((rel.clone(), format!("dir {:o}", md.mode() & 0o7777)));
                walk(root, &p, out);
            } else {
                let data = std::fs::read(&p).unwrap();
                out.push((rel, format!("file {:o} {} {:x}", md.mode() & 0o7777, md.mtime(), data.iter().fold(0u64, |h, b| h.wrapping_mul(31).wrapping_add(*b as u64)))));
            }
        }
    }
    walk(dir, dir, &mut out);
    out
}

mod restore_names {
    use std::{
        io,
        sync::{Mutex, atomic::Ordering::Relaxed},
    };

    use super::*;
    use olo_diskbackup::{
        Error, Snapshot,
        restore::{RestoreMode, restore_beside},
    };

    // The source and store live in a private directory. A range read
    // lets a new file appear while its snapshot contents are arriving.
    type OnRead = Box<dyn FnOnce() -> io::Result<()> + Send>;
    struct DuringRead {
        store: LocalStore,
        once: Mutex<Option<OnRead>>,
    }

    impl Store for DuringRead {
        fn put(&self, name: &str, data: &[u8]) -> io::Result<()> {
            self.store.put(name, data)
        }
        fn get(&self, name: &str) -> io::Result<Vec<u8>> {
            self.store.get(name)
        }
        fn get_range(&self, name: &str, offset: u64, len: u64) -> io::Result<Vec<u8>> {
            if let Some(action) = self.once.lock().unwrap().take() {
                action()?;
            }
            self.store.get_range(name, offset, len)
        }
        fn list(&self, dir: &str) -> io::Result<Vec<(String, u64)>> {
            self.store.list(dir)
        }
        fn delete(&self, name: &str) -> io::Result<()> {
            self.store.delete(name)
        }
        fn describe(&self) -> String {
            self.store.describe()
        }
    }

    fn fixture() -> (tempfile::TempDir, Arc<DuringRead>, Repo, Snapshot) {
        let dir = test_dir::new("keep-both-");
        let base = dir.path();
        let source = base.join("home");
        std::fs::create_dir_all(source.join("folder")).unwrap();
        std::fs::write(source.join("folder/note.txt"), "snapshot").unwrap();
        std::fs::write(source.join("folder/.note.txt.restoring"), "a real file").unwrap();
        let locked = source.join("read-only");
        std::fs::create_dir(&locked).unwrap();
        std::fs::write(locked.join("note.txt"), "private").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
        std::os::unix::fs::symlink("folder/note.txt", source.join("link")).unwrap();
        std::fs::create_dir(base.join("out")).unwrap();
        let store = Arc::new(DuringRead { store: LocalStore::new(base.join("store")), once: Mutex::new(None) });
        let mut repo = Repo::init(store.clone(), Key::generate(), Some(base.join("cache"))).unwrap();
        let excludes = Excludes::new(&default_groups(), &[], &source);
        let opts = Options { sources: sources::home(base, &source), excludes: &excludes, host: "private".into(), one_file_system: true };
        let (_, snap) = backup(&mut repo, &opts, None, &AtomicBool::new(false), &Progress::default()).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        (dir, store, repo, snap)
    }

    #[test]
    fn replace_preserves_real_siblings_and_never_writes_through_a_link() {
        let (dir, _, repo, snap) = fixture();
        let source = dir.path().join("home/folder");
        let out = dir.path().join("out");
        let cancel = AtomicBool::new(false);
        let progress = Progress::default();
        // The name an earlier Restore used for its temporary file
        // belongs to another file in this very snapshot.
        restore(&repo, &snap.tree, &source, &out, &cancel, &progress).unwrap();
        let sibling = out.join(".note.txt.restoring");
        assert_eq!(std::fs::read_to_string(&sibling).unwrap(), "a real file");
        let original = out.join("note.txt");
        assert_eq!(std::fs::read_to_string(&original).unwrap(), "snapshot");
        let elsewhere = out.join("notes");
        std::fs::write(&elsewhere, "unrelated").unwrap();
        std::fs::remove_file(&sibling).unwrap();
        std::os::unix::fs::symlink("notes", &sibling).unwrap();
        std::fs::write(&original, "edited").unwrap();
        restore(&repo, &snap.tree, &source.join("note.txt"), &original, &cancel, &progress).unwrap();
        assert_eq!(std::fs::read_to_string(&elsewhere).unwrap(), "unrelated");
        assert_eq!(std::fs::read_link(sibling).unwrap(), Path::new("notes"));
        assert!(original.symlink_metadata().unwrap().is_file());
        assert_eq!(std::fs::read_to_string(original).unwrap(), "snapshot");
    }

    #[test]
    fn replace_keeps_the_old_file_and_its_neighbor_on_read_failure() {
        let (dir, store, repo, snap) = fixture();
        let out = dir.path().join("out");
        let target = out.join("note.txt");
        std::fs::write(&target, "edited").unwrap();
        std::fs::write(out.join(".note.txt.restoring"), "also mine").unwrap();
        let before = listing(&out);
        *store.once.lock().unwrap() = Some(Box::new(|| Err(io::Error::other("read failed"))));
        let result = restore(&repo, &snap.tree, &dir.path().join("home/folder/note.txt"), &target, &AtomicBool::new(false), &Progress::default());
        assert!(matches!(result, Err(Error::Io(_))));
        assert_eq!(listing(&out), before);
    }

    #[test]
    fn replace_stopped_during_the_last_read_keeps_the_old_destination() {
        let (dir, store, repo, snap) = fixture();
        let out = dir.path().join("out");
        let target = out.join("note.txt");
        std::fs::write(out.join("other"), "existing").unwrap();
        std::os::unix::fs::symlink("other", &target).unwrap();
        let before = listing(&out);
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = cancel.clone();
        *store.once.lock().unwrap() = Some(Box::new(move || {
            stop.store(true, Relaxed);
            Ok(())
        }));
        let result = restore(&repo, &snap.tree, &dir.path().join("home/folder/note.txt"), &target, &cancel, &Progress::default());
        assert!(matches!(result, Err(Error::Cancelled)), "the cancelled write completed: {result:?}");
        assert_eq!(listing(&out), before);
    }

    #[test]
    fn replace_with_a_link_preserves_the_old_file_if_the_link_cannot_be_created() {
        let (dir, _, mut repo, snap) = fixture();
        let out = dir.path().join("out");
        let target = out.join("link");
        std::fs::write(&target, "edited").unwrap();
        let before = listing(&out);
        let cancel = AtomicBool::new(false);
        let progress = Progress::default();
        let source = dir.path().join("home/link");
        // A partial tree lacks the link target.
        let mut link = find(&repo, &snap.tree, &source).unwrap().unwrap();
        link.target = None;
        let (root, _) = repo.put(&olo_diskbackup::Tree { nodes: vec![link] }.encode(), true).unwrap();
        assert!(restore(&repo, &root, Path::new("/link"), &target, &cancel, &progress).is_err());
        assert_eq!(listing(&out), before);
        restore(&repo, &snap.tree, &source, &target, &cancel, &progress).unwrap();
        assert_eq!(std::fs::read_link(&target).unwrap(), Path::new("folder/note.txt"));
        assert_eq!(std::fs::read_dir(&out).unwrap().count(), 1);
    }

    #[test]
    fn restore_here_recreates_the_missing_parent_for_each_kind_of_entry() {
        let (dir, _, repo, snap) = fixture();
        let home = dir.path().join("home");
        std::fs::rename(&home, dir.path().join("old-home")).unwrap();
        let mut errors = Vec::new();
        for (index, (choice, mode)) in [("new", RestoreMode::New), ("replace", RestoreMode::Replace)].into_iter().enumerate() {
            for (entry, relative) in [("folder", "folder"), ("file", "folder/note.txt"), ("link", "link")] {
                let path = home.join(relative);
                let mut to = path.clone();
                assert!(!home.exists());
                match mode.restore(&repo, &snap.tree, &path, &mut to, &AtomicBool::new(false), &Progress::default()) {
                    Ok(()) => {
                        assert_eq!(to, path);
                        match entry {
                            "folder" => assert_eq!(std::fs::read_to_string(path.join("note.txt")).unwrap(), "snapshot"),
                            "file" => assert_eq!(std::fs::read_to_string(path).unwrap(), "snapshot"),
                            _ => assert_eq!(std::fs::read_link(path).unwrap(), Path::new("folder/note.txt")),
                        }
                    }
                    Err(why) => errors.push(format!("{choice} {entry}: {why}")),
                }
                if home.exists() {
                    std::fs::rename(&home, dir.path().join(format!("restored-{index}-{entry}"))).unwrap();
                }
            }
        }
        assert!(errors.is_empty(), "a missing parent stopped Restore Here: {errors:?}");
    }

    #[test]
    fn restore_here_keeps_recreated_parents_private_and_read_only_when_needed() {
        let (dir, _, repo, snap) = fixture();
        let home = dir.path().join("home");
        std::fs::rename(&home, dir.path().join("old-home")).unwrap();
        let path = home.join("read-only/note.txt");
        RestoreMode::New.restore(&repo, &snap.tree, &path, &mut path.clone(), &AtomicBool::new(false), &Progress::default()).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "private");
        assert_eq!(home.metadata().unwrap().mode() & 0o777, 0o700);
        assert_eq!(home.join("read-only").metadata().unwrap().mode() & 0o777, 0o500);
        std::fs::set_permissions(home.join("read-only"), std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[test]
    fn restore_to_accepts_a_relative_parent_and_an_existing_folder_alias() {
        let (dir, _, repo, snap) = fixture();
        let actual = dir.path().join("out");
        std::fs::create_dir(actual.join("nested")).unwrap();
        std::os::unix::fs::symlink("out/nested", dir.path().join("alias")).unwrap();
        // Let the filesystem resolve .. after the alias, as in the CLI.
        let to = dir.path().join("alias/../note.txt");
        restore(&repo, &snap.tree, &dir.path().join("home/folder/note.txt"), &to, &AtomicBool::new(false), &Progress::default()).unwrap();
        assert_eq!(std::fs::read_to_string(actual.join("note.txt")).unwrap(), "snapshot");
        assert!(!dir.path().join("note.txt").exists());
    }

    #[test]
    fn restore_here_drops_the_missing_branch_on_stop_or_a_new_link() {
        for stop in [true, false] {
            let (dir, store, repo, snap) = fixture();
            let home = dir.path().join("home");
            let out = dir.path().join("out");
            std::fs::rename(&home, dir.path().join("old-home")).unwrap();
            let path = home.join("folder/note.txt");
            let mut to = path.clone();
            let cancel = Arc::new(AtomicBool::new(false));
            let (here, elsewhere, stopped) = (home.clone(), out.clone(), cancel.clone());
            *store.once.lock().unwrap() = Some(Box::new(move || {
                if stop {
                    stopped.store(true, Relaxed);
                    Ok(())
                } else {
                    std::os::unix::fs::symlink(elsewhere, here)
                }
            }));
            let result = RestoreMode::New.restore(&repo, &snap.tree, &path, &mut to, &cancel, &Progress::default());
            if stop {
                assert!(matches!(result, Err(Error::Cancelled)));
                assert!(home.symlink_metadata().is_err(), "Stop left an empty parent folder");
            } else {
                assert!(result.is_err());
                assert_eq!(std::fs::read_link(home).unwrap(), out);
                assert_eq!(std::fs::read_dir(out).unwrap().count(), 0);
            }
            assert!(!std::fs::read_dir(dir.path()).unwrap().any(|e| e.unwrap().file_name().as_encoded_bytes().starts_with(b".olo-restore-")));
        }
    }

    #[test]
    fn restore_to_requires_the_chosen_folder_to_still_be_there() {
        let (dir, _, repo, snap) = fixture();
        let source = dir.path().join("home/folder");
        let out = dir.path().join("out");
        std::fs::remove_dir(&out).unwrap();
        let mut to = out.join("folder");
        let result = RestoreMode::Replace.restore_to(&repo, &snap.tree, &source, &mut to, &AtomicBool::new(false), &Progress::default());
        assert!(result.is_err() && !out.exists(), "Restore To recreated a folder that had gone away");

        // Picking the original location manually is still Restore To.
        let original = dir.path().join("home");
        std::fs::rename(&original, dir.path().join("old-home")).unwrap();
        let result = RestoreMode::New.restore_to(&repo, &snap.tree, &source, &mut source.clone(), &AtomicBool::new(false), &Progress::default());
        assert!(result.is_err() && !original.exists());
    }

    #[test]
    fn restore_to_stops_if_the_chosen_folder_is_replaced_with_a_link() {
        for mode in [RestoreMode::New, RestoreMode::Replace] {
            let (dir, store, repo, snap) = fixture();
            let source = dir.path().join("home/folder/note.txt");
            let out = dir.path().join("out");
            let mut to = out.join("note.txt");
            let moved = dir.path().join("moved");
            let other = dir.path().join("other");
            std::fs::create_dir(&other).unwrap();
            let (old, new) = (moved.clone(), other.clone());
            *store.once.lock().unwrap() = Some(Box::new(move || {
                std::fs::rename(&out, old)?;
                std::os::unix::fs::symlink(new, out)
            }));
            let result = mode.restore_to(&repo, &snap.tree, &source, &mut to, &AtomicBool::new(false), &Progress::default());
            assert!(result.is_err());
            assert_eq!(std::fs::read_dir(other).unwrap().count(), 0, "followed the new link");
            assert_eq!(std::fs::read_dir(moved).unwrap().count(), 0, "left work in the moved folder");
        }
    }

    #[test]
    fn restore_destination_that_appears_during_the_read_is_not_replaced() {
        let (dir, store, repo, snap) = fixture();
        let root = dir.path();
        let out = root.join("out");
        let source = root.join("home/folder/note.txt");
        let mut target = out.join("note.txt");
        let arrived = target.clone();
        *store.once.lock().unwrap() = Some(Box::new(move || std::fs::write(arrived, "arrived")));
        let restore = |mode: RestoreMode, source: &Path, to: &mut PathBuf| mode.restore(&repo, &snap.tree, source, to, &AtomicBool::new(false), &Progress::default());
        let result = restore(RestoreMode::New, &source, &mut target);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "arrived");
        assert!(matches!(result, Err(Error::Io(e)) if e.kind() == io::ErrorKind::AlreadyExists));
        assert_eq!(std::fs::read_dir(&out).unwrap().count(), 1);
        let mut folder = out.join("work");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("mine"), "keep").unwrap();
        assert!(restore(RestoreMode::New, &root.join("home/folder"), &mut folder).is_err());
        assert!(!folder.join("note.txt").exists());
        restore(RestoreMode::Replace, &root.join("home/folder"), &mut folder).unwrap();
        assert_eq!(std::fs::read_to_string(folder.join("mine")).unwrap(), "keep");
        assert_eq!(std::fs::read_to_string(folder.join("note.txt")).unwrap(), "snapshot");
        let mut link = out.join("other");
        std::os::unix::fs::symlink("missing", &link).unwrap();
        assert!(restore(RestoreMode::New, &root.join("home/link"), &mut link).is_err());
        assert_eq!(std::fs::read_link(&link).unwrap(), Path::new("missing"));
        let mut free = out.join("free");
        restore(RestoreMode::New, &source, &mut free).unwrap();
        assert_eq!(std::fs::read_to_string(free).unwrap(), "snapshot");
    }

    #[test]
    fn keep_both_preserves_edited_files_folders_and_links() {
        let (dir, _, repo, snapshot) = fixture();
        let source = dir.path().join("home");
        let out = dir.path().join("out");
        let copy = |from: &str, name: &str| restore_beside(&repo, &snapshot.tree, &source.join(from), &out.join(name), &AtomicBool::new(false), &Progress::default()).unwrap();
        let file = copy("folder/note.txt", "copy.txt");
        std::fs::write(&file, "edited").unwrap();
        std::fs::write(out.join("copy 2.txt"), "another edit").unwrap();
        let again = copy("folder/note.txt", "copy.txt");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "edited");
        assert_eq!(std::fs::read_to_string(out.join("copy 2.txt")).unwrap(), "another edit");
        assert_eq!(again, out.join("copy 3.txt"));
        assert_eq!(std::fs::read_to_string(again).unwrap(), "snapshot");

        let folder = copy("folder", "project");
        std::fs::write(folder.join("note.txt"), "my change").unwrap();
        let again = copy("folder", "project");
        assert_eq!(std::fs::read_to_string(folder.join("note.txt")).unwrap(), "my change");
        assert_eq!(again, out.join("project 2"));
        assert_eq!(std::fs::read_to_string(again.join("note.txt")).unwrap(), "snapshot");
        assert_eq!(std::fs::read_to_string(again.join(".note.txt.restoring")).unwrap(), "a real file");

        std::os::unix::fs::symlink("absent", out.join("link")).unwrap();
        let link = copy("link", "link");
        assert_eq!(std::fs::read_link(out.join("link")).unwrap(), Path::new("absent"));
        assert_eq!(link, out.join("link 2"));
        assert_eq!(std::fs::read_link(link).unwrap(), Path::new("folder/note.txt"));
        std::os::unix::fs::symlink("project", out.join("alias")).unwrap();
        assert_eq!(copy("folder", "alias"), out.join("alias 2"));
        assert_eq!(std::fs::read_to_string(folder.join("note.txt")).unwrap(), "my change");
    }

    #[test]
    fn keep_both_handles_a_new_destination_mid_restore_and_cleans_up_on_failure() {
        let (dir, store, repo, snapshot) = fixture();
        let source = dir.path().join("home/folder/note.txt");
        let out = dir.path().join("out");
        let target = out.join("copy.txt");
        let cancel = Arc::new(AtomicBool::new(false));
        let copy = || restore_beside(&repo, &snapshot.tree, &source, &target, &cancel, &Progress::default());
        let new_file = target.clone();
        *store.once.lock().unwrap() = Some(Box::new(move || std::fs::write(new_file, "arrived")));
        let mut saved = target.clone();
        RestoreMode::KeepBoth.restore(&repo, &snapshot.tree, &source, &mut saved, &cancel, &Progress::default()).unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "arrived");
        assert_eq!(saved, out.join("copy 2.txt"));
        assert_eq!(std::fs::read_to_string(saved).unwrap(), "snapshot");
        let before = listing(&out);
        // The complete read-only folder is staged before its name is
        // refused. Its contents still have to be removed on failure.
        let failure = restore_beside(&repo, &snapshot.tree, &dir.path().join("home/read-only"), &out.join("x".repeat(512)), &cancel, &Progress::default());
        assert!(matches!(failure, Err(Error::Io(ref e)) if e.raw_os_error() == Some(libc::ENAMETOOLONG)));
        assert_eq!(listing(&out), before, "a failed rename left a read-only staging folder");
        *store.once.lock().unwrap() = Some(Box::new(|| Err(io::Error::other("read failed"))));
        assert!(matches!(copy(), Err(Error::Io(_))));
        assert_eq!(listing(&out), before, "an interrupted read left part of a restore behind");
        let stop = cancel.clone();
        *store.once.lock().unwrap() = Some(Box::new(move || {
            stop.store(true, Relaxed);
            Ok(())
        }));
        assert!(matches!(copy(), Err(Error::Cancelled)));
        assert_eq!(listing(&out), before, "a cancelled restore left a file or staging folder");
    }
}

#[test]
fn back_up_change_back_up_restore_both() {
    let scratch = test_dir::new("main-");
    let base = scratch.path();
    let src = base.join("home");
    std::fs::create_dir_all(src.join("docs/empty")).unwrap();
    std::fs::create_dir_all(src.join("proj/node_modules/pkg")).unwrap();
    std::fs::create_dir_all(src.join("proj/build-cache")).unwrap();
    std::fs::write(src.join("docs/note.txt"), "SECRET-MARKER a note to keep").unwrap();
    let twin = noise(512 << 10, 110);
    std::fs::write(src.join("docs/same-a.bin"), &twin).unwrap();
    std::fs::write(src.join("docs/same-b.bin"), &twin).unwrap();
    // The middle lands in the second of four chunks. The insertion shifts both later chunks.
    let original = noise(5 << 20, 9);
    std::fs::write(src.join("big.bin"), &original).unwrap();
    std::fs::write(src.join("script.sh"), "#!/bin/sh\necho hi\n").unwrap();
    std::fs::set_permissions(src.join("script.sh"), std::fs::Permissions::from_mode(0o755)).unwrap();
    std::os::unix::fs::symlink("docs/note.txt", src.join("link")).unwrap();
    std::fs::write(src.join("proj/node_modules/pkg/index.js"), "module.exports = 1").unwrap();
    std::fs::write(src.join("proj/build-cache/CACHEDIR.TAG"), "Signature: 8a477f597d28d172789f06886806bc55\n").unwrap();
    std::fs::write(src.join("proj/build-cache/junk"), "junk").unwrap();
    std::fs::write(src.join("proj/main.rs"), "fn main() {}").unwrap();

    let store_dir = base.join("store");
    let store: Arc<dyn Store> = Arc::new(LocalStore::new(&store_dir));
    let key = Key::generate();
    let mut repo = Repo::init(store.clone(), key.clone(), Some(base.join("cache"))).unwrap();
    let excludes = Excludes::new(&default_groups(), &[], &src);
    let opts = Options { sources: sources::home(base, &src), excludes: &excludes, host: "test".into(), one_file_system: true };
    let (cancel, progress) = (AtomicBool::new(false), Progress::default());

    // The first: everything read; the twin files kept once.
    let (id1, s1) = backup(&mut repo, &opts, None, &cancel, &progress).unwrap();
    assert!(s1.summary.bytes >= (twin.len() * 2 + original.len()) as u64, "{:?}", s1.summary);
    assert_eq!(s1.summary.new_bytes + twin.len() as u64, s1.summary.bytes, "the twin kept once");
    assert!(s1.summary.errors.is_empty(), "{:?}", s1.summary.errors);
    // Left out: node_modules (a group), a folder tagged as a cache.
    assert!(find(&repo, &s1.tree, &src.join("proj/node_modules")).unwrap().is_none());
    assert!(find(&repo, &s1.tree, &src.join("proj/build-cache")).unwrap().is_none());
    assert!(find(&repo, &s1.tree, &src.join("proj/main.rs")).unwrap().is_some());

    // Restored whole: as it was (what was left out, left out).
    let before = listing(&src);
    let r1 = base.join("r1");
    restore(&repo, &s1.tree, &src, &r1, &cancel, &progress).unwrap();
    let kept: Vec<_> = before.iter().filter(|(p, _)| !p.starts_with("proj/node_modules") && !p.starts_with("proj/build-cache")).cloned().collect();
    assert_eq!(listing(&r1), kept);

    // Changed: bytes typed into the middle of the big file, one new, one gone.
    let mut big = original.clone();
    let middle = big.len() / 2;
    big.splice(middle..middle, b"inserted".iter().copied());
    std::fs::write(src.join("big.bin"), &big).unwrap();
    std::fs::write(src.join("docs/new.txt"), "new").unwrap();
    std::fs::remove_file(src.join("docs/same-b.bin")).unwrap();

    // The second, from the first: only what changed read, only what's new kept.
    let mut repo = Repo::open(store.clone(), key.clone(), Some(base.join("cache"))).unwrap();
    let (_, s2) = backup(&mut repo, &opts, Some((id1, &s1)), &cancel, &progress).unwrap();
    assert_eq!((s2.summary.changed_files, s2.summary.new_files), (1, 1), "{:?}", s2.summary);
    assert!(s2.summary.unchanged_files >= 4, "{:?}", s2.summary);
    assert!(s2.summary.new_bytes < 2 << 20, "an edit's chunks only: {:?}", s2.summary);
    assert_eq!(repo.snapshots().unwrap().len(), 2);

    // Both versions of the big file come back.
    let old = base.join("old.bin");
    restore(&repo, &s1.tree, &src.join("big.bin"), &old, &cancel, &progress).unwrap();
    assert!(std::fs::read(&old).unwrap() == original, "restored the wrong original");
    let new = base.join("new.bin");
    restore(&repo, &s2.tree, &src.join("big.bin"), &new, &cancel, &progress).unwrap();
    assert!(std::fs::read(&new).unwrap() == big, "restored the wrong edited file");

    // Nothing readable in the store.
    for (name, _) in store.list("").unwrap() {
        let data = store.get(&name).unwrap();
        assert!(!data.windows(13).any(|w| w == b"SECRET-MARKER"), "{name}");
        assert!(!data.windows(7).any(|w| w == b"note.tx"), "names too: {name}");
    }

    // Stopped: said so.
    let stop = AtomicBool::new(true);
    assert!(matches!(backup(&mut repo, &opts, None, &stop, &progress), Err(olo_diskbackup::Error::Cancelled)));
}

/// How fast, on a real folder (`OLO_DB_SRC`, default this repository's
/// crates/): a first backup, then one with nothing changed.
/// `cargo test --release -p olo-diskbackup --test round_trip throughput -- --ignored --nocapture`
#[test]
#[ignore]
fn throughput() {
    let src = std::env::var("OLO_DB_SRC").map(PathBuf::from).unwrap_or_else(|_| PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/..")).canonicalize().unwrap());
    let scratch = test_dir::new("speed-");
    let base = scratch.path();
    let store: Arc<dyn Store> = Arc::new(LocalStore::new(base.join("store")));
    let mut repo = Repo::init(store, Key::generate(), Some(base.join("cache"))).unwrap();
    let home = std::env::var("HOME").map(PathBuf::from).unwrap();
    let excludes = Excludes::new(&default_groups(), &[], &home);
    let opts = Options { sources: sources::home(base, &src), excludes: &excludes, host: "test".into(), one_file_system: true };
    let (cancel, progress) = (AtomicBool::new(false), Progress::default());
    let t = std::time::Instant::now();
    let (id, s1) = backup(&mut repo, &opts, None, &cancel, &progress).unwrap();
    let first = t.elapsed().as_secs_f64();
    let t = std::time::Instant::now();
    let (_, s2) = backup(&mut repo, &opts, Some((id, &s1)), &cancel, &progress).unwrap();
    let second = t.elapsed().as_secs_f64();
    let mb = |b: u64| b as f64 / 1e6;
    eprintln!(
        "{}: {} files, {} folders, {:.0} MB; first {first:.2} s ({:.0} MB/s), {:.0} MB new, {:.0} MB stored; again unchanged {second:.2} s ({} unchanged, {:.1} MB stored)",
        src.display(),
        s1.summary.files,
        s1.summary.dirs,
        mb(s1.summary.bytes),
        mb(s1.summary.bytes) / first,
        mb(s1.summary.new_bytes),
        mb(s1.summary.stored_bytes),
        s2.summary.unchanged_files,
        mb(s2.summary.stored_bytes)
    );
}

#[test]
fn backup_and_restore_leave_unselected_mounts_alone() {
    use olo_diskbackup::backup::{Sources, count};
    use std::{fs, sync::atomic::Ordering::Relaxed};
    let scratch = test_dir::new("backup-mounts-");
    let base = scratch.path();
    let home = base.join("home");
    let drive = home.join("Cloud Drive");
    let local = home.join("Disk");
    let nested = drive.join("Share");
    for folder in [&local, &drive, &nested] {
        fs::create_dir_all(folder).unwrap();
        fs::write(folder.join("note"), "original").unwrap();
    }
    let table = base.join("mountinfo");
    test_mounts::write(&table, &[(&drive, "fuse.rclone"), (&nested, "nfs4"), (&local, "ext4")]);
    let excludes = Excludes::new(&[], &[], &home);
    let cancel = AtomicBool::new(false);
    let mut repo = Repo::init(Arc::new(LocalStore::new(base.join("store"))), Key::generate(), Some(base.join("cache"))).unwrap();
    let sources = |paths: &[String]| Sources::new(paths, |s| olo_diskbackup::host::expand(s, &home)).with_table(table.clone());
    let opened = test_mounts::watch(&[&local, &drive, &nested]);
    for one_file_system in [true, false] {
        let opts = Options { sources: sources(&["~".into()]), excludes: &excludes, host: "test".into(), one_file_system };
        let progress = Progress::default();
        count(&opts, &cancel, &progress).unwrap();
        assert_eq!(opened(), [local.as_path()]);
        assert_eq!(progress.total_files.load(Relaxed), 1);
        let (_, snap) = backup(&mut repo, &opts, None, &cancel, &progress).unwrap();
        assert_eq!(opened(), [local.as_path()]);
        assert_eq!(snap.summary.errors.len(), 1);
        assert!(snap.summary.errors[0].contains("FUSE"));
        assert!(snap.summary.errors[0].contains(&drive.display().to_string()));
        assert!(find(&repo, &snap.tree, &drive).unwrap().is_none());
        fs::remove_file(local.join("note")).unwrap();
        restore(&repo, &snap.tree, &home, &home, &cancel, &progress).unwrap();
        assert_eq!(opened(), [local.as_path()]);
        assert_eq!(fs::read(local.join("note")).unwrap(), b"original");
        assert_eq!(fs::read(drive.join("note")).unwrap(), b"original");
        assert_eq!(fs::read(nested.join("note")).unwrap(), b"original");
        opened();
    }
    let opts = Options { sources: sources(&["~".into(), "~/Cloud Drive".into()]), excludes: &excludes, host: "test".into(), one_file_system: true };
    let progress = Progress::default();
    count(&opts, &cancel, &progress).unwrap();
    assert_eq!(progress.total_files.load(Relaxed), 2);
    let (_, snap) = backup(&mut repo, &opts, None, &cancel, &progress).unwrap();
    let seen = opened();
    assert!(seen.contains(&drive.as_path()) && !seen.contains(&nested.as_path()));
    assert!(find(&repo, &snap.tree, &drive.join("note")).unwrap().is_some());
    assert_eq!(snap.summary.errors.len(), 1);
    assert!(snap.summary.errors[0].contains(&nested.display().to_string()));

    // If the default source itself becomes a mount, neither pass probes it.
    test_mounts::write(&table, &[(&home, "nfs")]);
    let opened = test_mounts::watch(&[&home]);
    let opts = Options { sources: sources(&["~".into()]), ..opts };
    let before = repo.snapshots().unwrap().len();
    assert!(count(&opts, &cancel, &Progress::default()).is_err());
    let error = backup(&mut repo, &opts, None, &cancel, &progress).unwrap_err().to_string();
    assert!(opened().is_empty());
    assert_eq!(repo.snapshots().unwrap().len(), before);
    assert!(error.contains(&home.display().to_string()) && error.contains("source"), "{error}");
}

#[test]
fn back_up_only_the_named_folder_on_a_drive() {
    use olo_diskbackup::backup::{Sources, count};
    use std::{fs, os::unix::fs::symlink, sync::atomic::Ordering::Relaxed};
    let scratch = test_dir::new("backup-folder-");
    let base = scratch.path();
    let home = base.join("home");
    let drive = home.join("Drive");
    let photos = drive.join("Albums/Photos");
    let sibling = drive.join("Other");
    let nested = photos.join("Share");
    let alias = home.join("Link");
    let table = base.join("mountinfo");
    for dir in [&home, &photos, &sibling, &nested] {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("note"), "original").unwrap();
    }
    let cancel = AtomicBool::new(false);
    let mut repo = Repo::init(Arc::new(LocalStore::new(base.join("store"))), Key::generate(), Some(base.join("cache"))).unwrap();
    let excludes = Excludes::none();
    let options = |paths: &[String]| Options {
        sources: Sources::new(paths, |s| olo_diskbackup::host::expand(s, &home)).with_table(table.clone()),
        excludes: &excludes,
        host: "test".into(),
        one_file_system: true,
    };
    test_mounts::write(&table, &[(&drive, "fuseblk"), (&nested, "nfs")]);
    let opened = test_mounts::watch(&[&drive, &photos, &sibling, &nested]);
    for with_home in [false, true] {
        let mut paths = vec!["~/Drive/Albums/Photos".into()];
        if with_home {
            paths.push("~".into());
        }
        let opts = options(&paths);
        let progress = Progress::default();
        count(&opts, &cancel, &progress).unwrap();
        assert_eq!(opened(), [photos.as_path()]);
        let expected = if with_home { 2 } else { 1 };
        assert_eq!(progress.total_files.load(Relaxed), expected);
        let (_, snap) = backup(&mut repo, &opts, None, &cancel, &progress).unwrap();
        assert_eq!(opened(), [photos.as_path()]);
        assert_eq!(snap.summary.files, expected);
        assert_eq!(find(&repo, &snap.tree, &home.join("note")).unwrap().is_some(), with_home);
        assert!(find(&repo, &snap.tree, &sibling).unwrap().is_none());
        assert!(find(&repo, &snap.tree, &nested).unwrap().is_none());
        let errors = &snap.summary.errors;
        assert_eq!(errors.len(), expected as usize, "{errors:?}");
        assert!(errors.iter().any(|e| e.contains(&nested.display().to_string())));
        if with_home {
            assert!(errors.iter().any(|e| e.contains(&drive.display().to_string()) && e.contains(&photos.display().to_string()) && e.contains("only")), "{errors:?}");
        }
        fs::remove_file(photos.join("note")).unwrap();
        restore(&repo, &snap.tree, &photos, &photos, &cancel, &progress).unwrap();
        assert_eq!(fs::read(photos.join("note")).unwrap(), b"original");
        assert_eq!(opened(), [photos.as_path()]);
    }
    symlink(&photos, &alias).unwrap();
    let opts = options(&["~/Link".into()]);
    let progress = Progress::default();
    for error in [count(&opts, &cancel, &progress).unwrap_err(), backup(&mut repo, &opts, None, &cancel, &progress).unwrap_err()] {
        let message = error.to_string();
        assert!(message.contains(&alias.display().to_string()) && message.contains(&drive.display().to_string()), "{message}");
    }
    assert!(opened().is_empty());

    fs::remove_file(&table).unwrap();
    for error in [count(&opts, &cancel, &progress).unwrap_err(), backup(&mut repo, &opts, None, &cancel, &progress).unwrap_err()] {
        let message = error.to_string();
        assert!(message.contains(&table.display().to_string()) && message.contains("mount table"), "{message}");
    }
    assert!(opened().is_empty());
}

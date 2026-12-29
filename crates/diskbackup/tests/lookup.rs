//! What Tracker asks: is a file's current version backed up, and what
//! versions of it were; answered by a tree reader (another thread's, while
//! a backup runs) as a repository would.

#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;
mod sources;

use std::sync::{Arc, atomic::AtomicBool};

use olo_diskbackup::{
    Id, Key, LocalStore, Options, Progress, Repo, Snapshot, Store,
    backup::{backup, unchanged_since},
    exclude::Excludes,
    restore::{find, versions},
};

#[test]
fn versions_and_marks() {
    let scratch = test_dir::new("lookup-");
    let base = scratch.path();
    let src = base.join("home");
    std::fs::create_dir_all(src.join("docs")).unwrap();
    std::fs::write(src.join("docs/a.txt"), "first").unwrap();
    std::fs::write(src.join("docs/b.txt"), "stays").unwrap();
    let store: Arc<dyn Store> = Arc::new(LocalStore::new(base.join("store")));
    let mut repo = Repo::init(store, Key::generate(), Some(base.join("cache"))).unwrap();
    let excludes = Excludes::none();
    let opts = Options { sources: sources::home(base, &src), excludes: &excludes, host: "test".into(), one_file_system: true };
    let (cancel, progress) = (AtomicBool::new(false), Progress::default());
    // Backups record whole seconds. Give each snapshot a distinct time.
    let mut backup_at = |time, parent: Option<(Id, &Snapshot)>| {
        let (id, mut snapshot) = backup(&mut repo, &opts, parent, &cancel, &progress).unwrap();
        repo.forget(&id).unwrap();
        snapshot.time = time;
        (repo.save_snapshot(&snapshot).unwrap(), snapshot)
    };
    let (id1, s1) = backup_at(1, None);
    std::fs::write(src.join("docs/a.txt"), "second, longer").unwrap();
    let (id2, s2) = backup_at(2, Some((id1, &s1)));
    let (id3, s3) = backup_at(3, Some((id2, &s2)));

    let reader = repo.tree_reader();
    let snaps = repo.snapshots().unwrap();
    assert_eq!(snaps.iter().map(|(id, _)| *id).collect::<Vec<_>>(), [id1, id2, id3]);
    // Two versions of a.txt (the third snapshot kept the second's), newest first.
    let v = versions(&reader, &snaps, &src.join("docs/a.txt")).unwrap();
    assert_eq!(v.len(), 2, "{v:?}");
    assert_eq!((v[0].node.size, v[1].node.size), (14, 5));
    assert_eq!((v[0].snapshot, v[1].snapshot), (id3, id1));
    assert_eq!(v[0].time, s3.time);
    assert_eq!(v[0].first, s2.time);
    assert_eq!(versions(&reader, &snaps, &src.join("docs/b.txt")).unwrap().len(), 1);
    // As the repository finds them.
    let docs = src.join("docs");
    assert_eq!(find(&reader, &s3.tree, &docs).unwrap(), find(&repo, &s3.tree, &docs).unwrap());

    // Backed up as it is now; then changed, not.
    let a = find(&reader, &s3.tree, &docs.join("a.txt")).unwrap().unwrap();
    assert!(unchanged_since(&a, &docs.join("a.txt")));
    std::fs::write(docs.join("a.txt"), "third").unwrap();
    assert!(!unchanged_since(&a, &docs.join("a.txt")));
}

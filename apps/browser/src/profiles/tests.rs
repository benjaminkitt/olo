use super::*;
use std::{os::unix::fs::symlink, process::Command, sync::mpsc, thread, time::Instant};

/// Ends a broken run. A passing one waits for the event itself.
const HANG_GUARD: Duration = Duration::from_secs(75);

fn home(directory: &Path) -> Home {
    Home { root: directory.join("olo/Browser"), screen: None }
}

fn submit(home: &Home, edit: Edit) -> mpsc::Receiver<io::Result<Index>> {
    let (tx, rx) = mpsc::channel();
    home.edit(edit, move |result| tx.send(result).unwrap()).unwrap();
    rx
}

fn wait(rx: mpsc::Receiver<io::Result<Index>>) -> io::Result<Index> {
    rx.recv_timeout(HANG_GUARD).unwrap()
}

fn change(home: &Home, edit: Edit) -> io::Result<Index> {
    wait(submit(home, edit))
}

/// An edit asked again for as long as another edit keeps the list locked,
/// as a person would ask.
fn insist(home: &Home, edit: impl Fn() -> Edit + Send + 'static) -> thread::JoinHandle<Index> {
    let home = home.clone();
    thread::spawn(move || {
        let guard = Instant::now() + HANG_GUARD;
        loop {
            match change(&home, edit()) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => assert!(Instant::now() < guard, "the other edit never let go of the list"),
                result => return result.unwrap(),
            }
        }
    })
}

fn create(home: &Home, name: &str) -> Id {
    change(home, Edit::Create(name.into())).unwrap().profiles.pop().unwrap().id
}

#[test]
fn only_the_original_desktop_profile_follows_links_to_another_disk() {
    let temp = tempfile::tempdir().unwrap();
    let home = home(temp.path());
    let disk = temp.path().join("disk");
    fs::create_dir_all(disk.join("Browser/Profile")).unwrap();
    fs::create_dir(disk.join("cache")).unwrap();
    fs::create_dir(home.root.parent().unwrap()).unwrap();
    symlink(disk.join("Browser"), &home.root).unwrap();
    symlink(disk.join("cache"), home.root.join("Profile/cache")).unwrap();
    assert_eq!(home.select(None).unwrap().id, Id::original());
    let id = create(&home, "Studio");
    let named = home.select(Some(&id)).unwrap().root;
    let screen = Home { root: named.clone(), screen: Some("harbour".into()) };
    fs::create_dir_all(named.join("Chromium/Default")).unwrap();
    // Chromium itself keeps the process lock as a link.
    symlink("host-1234", named.join("Chromium/SingletonLock")).unwrap();
    for path in ["Chromium/OloProfile", "Chromium/Default/Cache", "Chromium/Default/Cookies"] {
        symlink(disk.join("cache"), named.join(path)).unwrap();
        assert!(home.select(Some(&id)).is_err());
        assert!(screen.select(None).is_err());
        fs::remove_file(named.join(path)).unwrap();
    }
    assert!(home.select(Some(&id)).is_ok());
    assert!(screen.select(None).is_ok());
    fs::create_dir(named.join("Profile")).unwrap();
    symlink(disk.join("cache"), named.join("Profile/cache")).unwrap();
    assert!(home.select(Some(&id)).is_err());
    assert!(home.select(Some(&Id::original())).is_ok());
    let screen = Home { root: disk.join("Browser"), screen: Some("harbour".into()) };
    assert!(screen.select(None).is_err());
}

/// A stopped copy of Browser held the Profiles folder's lock, and every
/// edit but Erase waited for it without end, so its caller never heard.
#[test]
fn an_edit_gives_up_on_a_profile_list_another_copy_keeps_locked() {
    let temp = tempfile::tempdir().unwrap();
    let home = home(temp.path());
    create(&home, "Studio");
    let list = home.root.join("Profiles.json");
    let before = fs::read(&list).unwrap();
    let other = File::open(home.root.join("Profiles")).unwrap();
    other.lock().unwrap();
    let refused = change(&home, Edit::Create("Archive".into())).err().map(|e| e.kind());
    assert_eq!(refused, Some(io::ErrorKind::WouldBlock));
    assert_eq!(fs::read(&list).unwrap(), before);
    assert_eq!(fs::read_dir(home.root.join("Profiles")).unwrap().count(), 1);
    drop(other);
    assert_eq!(change(&home, Edit::Create("Archive".into())).unwrap().profiles.len(), 3);
}

#[test]
fn two_writers_keep_the_original_folder_and_each_others_edits() {
    let temp = tempfile::tempdir().unwrap();
    let home = home(temp.path());
    assert_eq!(home.select(None).unwrap().root, home.root);
    assert!(!home.root.exists());
    fs::create_dir_all(home.root.join("Profile")).unwrap();
    fs::write(home.root.join("Profile/OloProfile"), b"1\n").unwrap();
    let a = insist(&home, || Edit::Create("Studio".into()));
    let b = insist(&home, || Edit::Create("Archive".into()));
    a.join().unwrap();
    b.join().unwrap();
    let index = home.list().unwrap();
    assert_eq!(index.profiles.len(), 3);
    let id = index.profiles[1].id.clone();
    let folder = home.select(Some(&id)).unwrap();
    assert_eq!(fs::metadata(&folder.root).unwrap().permissions().mode() & 0o777, 0o700);
    let (renaming, choosing) = (id.clone(), id.clone());
    let renamed = insist(&home, move || Edit::Rename(renaming.clone(), "../Home/夏".into()));
    let default = insist(&home, move || Edit::SetDefault(choosing.clone()));
    renamed.join().unwrap();
    default.join().unwrap();
    assert_eq!(home.list().unwrap().profiles[1].name.as_deref(), Some("../Home/夏"));
    assert_eq!(home.select(None).unwrap().root, folder.root);
    assert!(!folder.root.join("Profile").exists());
    assert_eq!(fs::read(home.select(Some(&Id::original())).unwrap().root.join("Profile/OloProfile")).unwrap(), b"1\n");
    assert_eq!(fs::metadata(home.root.join("Profiles.json")).unwrap().permissions().mode() & 0o777, 0o600);
    drop(folder);
    for protected in [Id::original(), id] {
        assert!(change(&home, Edit::SetArchived(protected.clone(), true)).is_err());
        assert!(change(&home, Edit::Erase(protected)).is_err());
    }
}

#[test]
fn a_damaged_list_or_folder_cannot_open_a_different_profile() {
    let temp = tempfile::tempdir().unwrap();
    let home = home(temp.path());
    let id = create(&home, "Field notes");
    let other = create(&home, "Library");
    change(&home, Edit::SetDefault(id.clone())).unwrap();
    let path = home.root.join("Profiles.json");
    let good = fs::read(&path).unwrap();
    let mut newer: serde_json::Value = serde_json::from_slice(&good).unwrap();
    newer["version"] = 2.into();
    for broken in [b"{".to_vec(), serde_json::to_vec(&newer).unwrap(), String::from_utf8(good.clone()).unwrap().replace(id.as_str(), "../Library").into_bytes()] {
        fs::write(&path, &broken).unwrap();
        assert!(home.select(None).is_err());
        assert!(change(&home, Edit::SetDefault(Id::original())).is_err());
        assert_eq!(fs::read(&path).unwrap(), broken);
    }
    fs::write(&path, &good).unwrap();
    let mode = fs::metadata(&home.root).unwrap().permissions();
    fs::set_permissions(&home.root, Permissions::from_mode(0o500)).unwrap();
    let result = change(&home, Edit::Rename(id.clone(), "Moved".into()));
    let create = change(&home, Edit::Create("Not saved".into()));
    fs::set_permissions(&home.root, mode).unwrap();
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(create.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(fs::read_dir(home.root.join("Profiles")).unwrap().count(), 2);
    assert_eq!(fs::read(&path).unwrap(), good);
    let folder = home.path(&id);
    let moved = temp.path().join("moved");
    fs::rename(&folder, &moved).unwrap();
    assert!(home.select(None).is_err());
    assert!(home.select(Some(&id)).is_err());
    assert!(home.select(Some(&other)).is_ok());
    symlink(home.path(&other), &folder).unwrap();
    assert!(home.select(None).is_err());
    change(&home, Edit::SetDefault(Id::original())).unwrap();
    assert!(change(&home, Edit::SetArchived(id.clone(), true)).is_err());
    fs::remove_file(&folder).unwrap();
    fs::rename(home.path(&other), &folder).unwrap();
    assert!(home.select(Some(&id)).is_err());
    fs::rename(&folder, home.path(&other)).unwrap();
    fs::rename(&moved, &folder).unwrap();
    change(&home, Edit::SetDefault(id)).unwrap();
    symlink(home.path(&other), folder.join("Profile")).unwrap();
    assert!(home.select(None).is_err());
    assert_eq!(fs::read(&path).unwrap(), good);
}

#[test]
fn archive_waits_for_users_and_an_interrupted_erase_cannot_be_undone() {
    let temp = tempfile::tempdir().unwrap();
    let home = home(temp.path());
    let id = create(&home, "Studio");
    let folder = home.select(Some(&id)).unwrap();
    let root = folder.root.clone();
    fs::write(root.join("Library.sqlite"), b"records").unwrap();
    fs::create_dir_all(root.join("Profile/data")).unwrap();
    fs::write(root.join("Profile/data/Ladybird.db"), b"Ladybird").unwrap();
    fs::create_dir_all(root.join("Chromium/Default")).unwrap();
    fs::write(root.join("Chromium/Default/Cookies"), b"Chromium").unwrap();
    assert!(change(&home, Edit::SetArchived(id.clone(), true)).is_err());
    drop(folder);
    assert!(change(&home, Edit::Erase(id.clone())).is_err());
    change(&home, Edit::SetArchived(id.clone(), true)).unwrap();
    assert!(home.select(Some(&id)).is_err());
    assert!(change(&home, Edit::SetDefault(id.clone())).is_err());
    change(&home, Edit::SetArchived(id.clone(), false)).unwrap();
    let restored = home.select(Some(&id)).unwrap();
    assert_eq!(fs::read(restored.root.join("Library.sqlite")).unwrap(), b"records");
    assert_eq!(fs::read(restored.engine_profile(Backend::Ladybird).join("data/Ladybird.db")).unwrap(), b"Ladybird");
    assert_eq!(fs::read(restored.engine_profile(Backend::Chromium).join("Default/Cookies")).unwrap(), b"Chromium");
    drop(restored);
    change(&home, Edit::SetArchived(id.clone(), true)).unwrap();
    let editor = File::open(root.parent().unwrap()).unwrap();
    editor.try_lock().unwrap();
    assert!(change(&home, Edit::Erase(id.clone())).is_err());
    drop(editor);
    let writer = File::open(&root).unwrap();
    writer.try_lock().unwrap();
    assert!(change(&home, Edit::Erase(id.clone())).is_err());
    assert!(root.exists());
    drop(writer);
    let interrupted = root.with_file_name(format!(".erasing-{}", id.as_str()));
    fs::rename(&root, &interrupted).unwrap();
    fs::remove_file(interrupted.join("Identity")).unwrap();
    assert!(change(&home, Edit::SetArchived(id.clone(), false)).is_err());
    let list = change(&home, Edit::Erase(id.clone())).unwrap();
    assert!(!list.profiles.iter().any(|p| p.id == id));
    assert!(!interrupted.exists());
}

/// Exercise the storage API here so the shipped Browser has no agent
/// command for creating or erasing a profile.
#[test]
#[ignore = "live: needs a signed Browser set and a headless desktop"]
fn profiles_on_one_site() {
    let temp = tempfile::tempdir().unwrap();
    let home = home(temp.path());
    let phase = |step: &str| {
        let result = Command::new("/usr/bin/python3").args(["-I", "-u"]).arg(concat!(env!("CARGO_MANIFEST_DIR"), "/../../tools/browser/profiles-check")).arg(temp.path()).arg(step).status().unwrap();
        assert!(result.success(), "{step}");
    };
    phase("original");
    let first = create(&home, "Aster");
    let second = create(&home, "Birch");
    change(&home, Edit::SetDefault(first.clone())).unwrap();
    phase("together");
    change(&home, Edit::SetArchived(second.clone(), true)).unwrap();
    phase("archived");
    let list = change(&home, Edit::Erase(second.clone())).unwrap();
    assert!(!list.profiles.iter().any(|profile| profile.id == second));
    assert!(!home.path(&second).exists());
    assert_eq!(home.select(None).unwrap().id, first);
    phase("erased");
}

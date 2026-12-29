use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
};

use tempfile::TempDir;

use super::*;

const OWNER: &str = "app/profile";
const NOW: u64 = 1_000;
const TOKEN: &str = "fixture-approval-never-share";
const VALUE: &str = "fixture-secret\n  keep whitespace  ";

fn key() -> Key {
    Key::new(Zeroizing::new([31; 32]))
}

fn secret(text: &str) -> Secret {
    Secret::new(Zeroizing::new(text.to_owned()))
}

fn custom(name: &str, value: &str) -> NewItem {
    NewItem { name: name.into(), source: Source::Custom, value: secret(value), capability: None }
}

fn linked(item: &str) -> NewItem {
    NewItem { name: "Account".into(), source: Source::Passwords { vault: "fixture-vault".into(), item: item.into(), field: "password".into() }, value: secret(VALUE), capability: Some(secret(TOKEN)) }
}

fn directory() -> TempDir {
    let parent = std::env::var_os("TMPDIR").map(PathBuf::from).filter(|p| p.is_absolute()).unwrap_or_else(|| PathBuf::from("/var/tmp"));
    tempfile::Builder::new().prefix("olo-vault-").permissions(fs::Permissions::from_mode(0o700)).tempdir_in(parent).unwrap()
}

fn fixture() -> (TempDir, Vault) {
    let dir = directory();
    let vault = Vault::new(dir.path(), OWNER, key()).unwrap();
    (dir, vault)
}

fn apply(vault: &Vault, change: Change) -> Snapshot {
    let old = vault.snapshot().unwrap();
    vault.apply(old.revision, change, NOW, &AtomicBool::new(false)).unwrap()
}

fn share(vault: &Vault, ids: &[String], scope: Scope, until: Option<u64>) -> Snapshot {
    apply(vault, Change::Share { ids: ids.to_vec(), grant: Grant { scope, until } })
}

fn ids(s: &Snapshot) -> Vec<String> {
    s.items.iter().map(|item| item.id.clone()).collect()
}

fn denied(replica: &Replica, session: &str, id: &str, now: u64) {
    assert!(matches!(replica.read(session, id, now), Err(Error::Denied)));
}

#[test]
fn overlapping_grants_expire_independently_and_revoking_selected_rules_preserves_the_rest() {
    let (_dir, vault) = fixture();
    let both = ids(&apply(&vault, Change::Add(vec![custom("Same", "one"), custom("Same", "two")])));
    let original = session_key("server-one", "7").unwrap();
    let restarted = session_key("server-two", "7").unwrap();
    let session = Scope::Session { host: "east".into(), session: original.clone() };
    let host = Scope::Host { host: "east".into() };
    share(&vault, &both, session.clone(), Some(NOW + 90));
    share(&vault, &both, host.clone(), Some(NOW + 60));
    let before = share(&vault, &both, Scope::Everywhere, Some(NOW + 30));
    let east = vault.replica("east", NOW).unwrap();
    let west = vault.replica("west", NOW).unwrap();
    assert_eq!(west.items(&original, NOW + 29).unwrap()[0].grants.len(), 1);
    denied(&west, &original, &both[0], NOW + 30);
    assert_eq!(east.read(&restarted, &both[1], NOW + 59).unwrap().expose(), "two");
    denied(&east, &restarted, &both[1], NOW + 60);
    assert_eq!(east.read(&original, &both[0], NOW + 89).unwrap().expose(), "one");
    denied(&east, &original, &both[0], NOW + 90);
    assert!(east.items(&original, NOW + 90).unwrap().is_empty());

    let after = apply(&vault, Change::RevokeGrants(vec![(both[0].clone(), host), (both[1].clone(), session.clone())]));
    assert_eq!(after.revision, before.revision + 1);
    let east = vault.replica("east", NOW).unwrap();
    denied(&east, &restarted, &both[0], NOW + 30);
    assert_eq!(east.read(&original, &both[0], NOW + 60).unwrap().expose(), "one");
    denied(&east, &original, &both[1], NOW + 60);
    assert_eq!(east.read(&restarted, &both[1], NOW + 30).unwrap().expose(), "two");
    apply(&vault, Change::Revoke { ids: both.clone(), scope: Some(Scope::Everywhere) });
    assert!(vault.replica("west", NOW).unwrap().items(&original, NOW).unwrap().is_empty());
    let revised = share(&vault, &both[..1], session, Some(NOW + 5));
    assert_eq!(revised.items[0].grants.len(), 1);
    denied(&vault.replica("east", NOW).unwrap(), &original, &both[0], NOW + 5);
    apply(&vault, Change::Revoke { ids: both, scope: None });
    assert!(vault.replica("east", NOW).unwrap().items(&original, NOW).unwrap().is_empty());
}

#[test]
fn incomplete_batches_and_stale_windows_leave_the_committed_selection_intact() {
    let (dir, first) = fixture();
    let second = Vault::new(dir.path(), OWNER, key()).unwrap();
    let s = apply(&first, Change::Add(vec![custom("First", VALUE), custom("Second", "other")]));
    let id = s.items[0].id.clone();
    let grant = Grant { scope: Scope::Everywhere, until: None };
    let go = AtomicBool::new(false);
    for (change, error) in [
        (Change::Share { ids: vec![id.clone(), "missing".into()], grant: grant.clone() }, Error::Missing),
        (Change::Share { ids: vec![id.clone(), id.clone()], grant: grant.clone() }, Error::Duplicate),
        (Change::Share { ids: ids(&s), grant: Grant { until: Some(NOW), ..grant } }, Error::Invalid),
        (Change::Delete(vec![id.clone(), "missing".into()]), Error::Missing),
        (Change::Add(vec![linked("1"), linked("1")]), Error::Duplicate),
        (Change::Add(vec![custom("Third", VALUE), custom("Fourth", "")]), Error::Invalid),
        (Change::Add(vec![custom("Huge", &"x".repeat(MAX_SECRET_BYTES + 1))]), Error::Limit),
    ] {
        assert_eq!(first.apply(s.revision, change, NOW, &go), Err(error));
        assert_eq!(second.snapshot().unwrap(), s);
    }
    assert_eq!(first.apply(s.revision, Change::Delete(ids(&s)), NOW, &AtomicBool::new(true)), Err(Error::Cancelled));
    let newer = share(&second, &ids(&s), Scope::Everywhere, None);
    assert_eq!(first.apply(s.revision, Change::Delete(ids(&s)), NOW, &go), Err(Error::Conflict));
    assert!(matches!(first.replica_filtered_at(s.revision, "east", NOW, true, true), Err(Error::Conflict)));
    assert_eq!(first.snapshot().unwrap(), newer);
}

#[test]
fn later_edits_and_empty_replacements_reach_hosts_even_when_the_first_reply_was_lost() {
    let (dir, vault) = fixture();
    let initial = apply(&vault, Change::Add(vec![custom("Initial", VALUE)]));
    let id = initial.items[0].id.clone();
    share(&vault, &ids(&initial), Scope::Everywhere, None);
    let received = vault.replica("west", NOW).unwrap();
    let east = vault.replica("east", NOW).unwrap();
    vault.acknowledge("east", east.revision()).unwrap();
    let renamed = apply(&vault, Change::Update(vec![Update { id: id.clone(), name: Some("Renamed".into()), value: Some(secret("updated")) }]));
    assert_eq!(renamed.items[0].id, id);
    assert_eq!(received.read("session", &id, NOW + 1).unwrap().expose(), VALUE);
    assert_eq!(vault.replica("east", NOW).unwrap().read("session", &id, NOW).unwrap().expose(), "updated");
    let empty = apply(&vault, Change::Delete(vec![id.clone()]));
    drop(vault);

    let vault = Vault::new(dir.path(), OWNER, key()).unwrap();
    let pending = vault.snapshot().unwrap();
    assert_eq!(pending.hosts.len(), 2);
    assert!(pending.hosts.iter().all(|target| target.acknowledged != Some(empty.revision)));
    assert_eq!(pending.hosts.iter().find(|target| target.host == "west").unwrap().acknowledged, None);
    let gone = vault.replica("west", NOW + 2).unwrap();
    denied(&gone, "session", &id, NOW + 2);
    assert_eq!(gone.revision(), empty.revision);
    vault.acknowledge_with_label("west", gone.revision(), Some("  Western Studio  ")).unwrap();
    vault.acknowledge_with_label("west", received.revision(), Some("Old label")).unwrap();
    assert_eq!(vault.acknowledge("east", gone.revision() + 1), Err(Error::Conflict));
    let checked = vault.snapshot().unwrap();
    let west = checked.hosts.iter().find(|target| target.host == "west").unwrap();
    assert_eq!(west.acknowledged, Some(empty.revision));
    assert_eq!(west.last_label(), Some("Western Studio"));
    assert!(!format!("{west:?}").contains("Western Studio"));
}

#[test]
fn a_restored_desktop_must_pause_a_different_host_history_before_sharing_again() {
    let (dir, vault) = fixture();
    let entries = ids(&apply(&vault, Change::Add(vec![custom("Test", VALUE)])));
    share(&vault, &entries, Scope::Everywhere, None);
    let original = vault.replica("west", NOW).unwrap();
    vault.acknowledge("west", original.revision()).unwrap();
    let folder = only_entry(dir.path());
    let backup = ["secrets.vault", "latest.vault"].map(|name| {
        let file = folder.join(name);
        let data = fs::read(&file).unwrap();
        (file, data)
    });
    apply(&vault, Change::Add(vec![custom("Private", "other")]));
    let remote = vault.replica("west", NOW).unwrap();
    assert_eq!(remote.replaces(&original), Ok(true));
    assert_eq!(vault.replica("west", NOW + 1).unwrap().replaces(&remote), Ok(false));
    drop(vault);

    // Both backup files match. A counter alone would tell the desktop
    // that the pause had arrived even though the host still had access.
    for (file, data) in backup {
        fs::write(file, data).unwrap();
    }
    let restored = Vault::new(dir.path(), OWNER, key()).unwrap();
    let hosts = |permitted| Change::SetHosts { ids: vec!["west".into()], permitted };
    apply(&restored, hosts(false));
    let pause = restored.replica("west", NOW + 2).unwrap();
    assert_eq!(pause.revision(), remote.revision());
    assert_eq!(pause.replaces(&remote), Err(Error::Conflict));
    // Offline edits can also give the restored profile a higher number.
    apply(&restored, hosts(true));
    let later = restored.replica("west", NOW + 3).unwrap();
    assert_eq!(later.replaces(&remote), Err(Error::Conflict));
    let recover = |r| restored.pause_after_restore(r, "west", remote.revision(), remote.transaction(), NOW + 4);
    assert_eq!(recover(pause.revision()), Err(Error::Conflict));
    let fixed = recover(later.revision()).unwrap();
    assert!(fixed.hosts[0].recovering && !fixed.hosts[0].permitted && fixed.hosts[0].acknowledged.is_none());
    assert_eq!(restored.apply(fixed.revision, hosts(true), NOW + 4, &AtomicBool::new(false)), Err(Error::Conflict));
    let empty = restored.replica("west", NOW + 5).unwrap();
    assert_eq!(empty.replaces(&remote), Ok(true));
    denied(&empty, "session", &entries[0], NOW + 5);
    restored.acknowledge("west", empty.revision()).unwrap();
    drop(restored);
    let restored = Vault::new(dir.path(), OWNER, key()).unwrap();
    let again = restored.replica("west", NOW + 6).unwrap();
    assert_eq!(again.replaces(&empty), Ok(false));
    denied(&again, "session", &entries[0], NOW + 6);
    assert!(!apply(&restored, hosts(true)).hosts[0].recovering);
    let resumed = restored.replica("west", NOW + 7).unwrap();
    assert_eq!(resumed.replaces(&again), Ok(true));
    assert!(resumed.read("session", &entries[0], NOW + 7).is_ok());
}

#[test]
fn linked_updates_follow_passwords_ids_and_deleted_fields_cannot_restore_grants() {
    let (dir, vault) = fixture();
    let initial = apply(&vault, Change::Add(vec![linked("1"), linked("2"), custom("Other", "third")]));
    let ids = ids(&initial);
    let shared = share(&vault, &ids, Scope::Everywhere, None);
    drop(vault);
    let vault = Vault::new(dir.path(), OWNER, key()).unwrap();
    let (revision, links) = vault.links().unwrap();
    assert_eq!(revision, shared.revision);
    assert_eq!(links.len(), 2);
    assert_eq!(links[0].capability.as_ref().unwrap().expose(), TOKEN);
    assert_eq!(links[1].id, ids[1]);
    assert_eq!(links[1].source, shared.items[1].source);
    let go = AtomicBool::new(false);
    let update = || Update { id: ids[0].clone(), name: Some("New title".into()), value: Some(secret("new value")) };
    assert_eq!(vault.apply(revision, Change::Update(vec![update()]), NOW, &go), Err(Error::Linked));
    assert_eq!(vault.apply(revision, Change::Refresh { updates: vec![update()], deleted: vec![ids[2].clone()] }, NOW, &go), Err(Error::Linked));
    let refreshed = vault.apply(revision, Change::Refresh { updates: vec![update()], deleted: vec![ids[1].clone()] }, NOW, &go).unwrap();
    assert_eq!(refreshed.revision, revision + 1);
    assert_eq!(refreshed.items[0].id, ids[0]);
    assert_eq!(refreshed.items[0].name, "New title");
    let repeated = apply(&vault, Change::Refresh { updates: vec![update()], deleted: vec![] });
    assert_eq!(refreshed, repeated);
    let copy = vault.replica("west", NOW).unwrap();
    assert_eq!(copy.read("session", &ids[0], NOW).unwrap().expose(), "new value");
    denied(&copy, "session", &ids[1], NOW);
    let listed = format!("{:?}", copy.items("session", NOW).unwrap());
    assert!(!listed.contains("fixture-vault"));
    let added = apply(&vault, Change::Add(vec![linked("2")]));
    assert_ne!(added.items[2].id, ids[1]);
    assert!(added.items[2].grants.is_empty());
    assert_eq!(vault.apply(revision, Change::Refresh { updates: vec![update()], deleted: vec![] }, NOW, &go), Err(Error::Conflict));
}

#[test]
fn a_locked_source_can_revoke_but_cannot_deliver_extend_or_broaden_access() {
    let (_dir, vault) = fixture();
    let initial = apply(&vault, Change::Add(vec![linked("1"), linked("2"), custom("Local", "custom")]));
    let all = ids(&initial);
    let host = Scope::Host { host: "west".into() };
    share(&vault, &all, host.clone(), Some(NOW + 30));
    let old = vault.replica("west", NOW).unwrap();
    assert!(!old.needs_previous());
    let locked = vault.replica_filtered("west", NOW + 1, false, true).unwrap();
    assert!(locked.revision() > old.revision());
    let host_key = Key::generate().unwrap();
    let mut stored = Replica::open(&locked.seal(&host_key).unwrap(), OWNER, "west", &host_key).unwrap();
    assert!(stored.needs_previous());
    denied(&stored, "s", &all[0], NOW + 1);
    assert_eq!(stored.items("s", NOW + 1).unwrap().len(), 1);
    stored.retain_authorized(&old).unwrap();
    assert!(!stored.needs_previous());
    assert_eq!(stored.read("s", &all[0], NOW + 1).unwrap().expose(), VALUE);

    share(&vault, &all[..1], host, None);
    share(&vault, &all[..1], Scope::Everywhere, None);
    apply(&vault, Change::Revoke { ids: vec![all[1].clone()], scope: None });
    let mut next = vault.replica("west", NOW + 2).unwrap();
    next.retain_authorized(&stored).unwrap();
    let reopened = Replica::open(&next.seal(&host_key).unwrap(), OWNER, "west", &host_key).unwrap();
    assert_eq!(reopened.read("s", &all[0], NOW + 29).unwrap().expose(), VALUE);
    denied(&reopened, "s", &all[0], NOW + 30);
    denied(&reopened, "s", &all[1], NOW + 2);
    let mut elsewhere = vault.replica_filtered("east", NOW + 2, false, true).unwrap();
    assert_eq!(elsewhere.retain_authorized(&old), Err(Error::Denied));
    denied(&elsewhere, "s", &all[0], NOW + 2);
    let mut blocked = vault.replica_filtered("west", NOW + 3, false, false).unwrap();
    blocked.retain_authorized(&reopened).unwrap();
    assert!(blocked.items("s", NOW + 3).unwrap().is_empty());
    let resumed = vault.apply(blocked.revision(), Change::SetHosts { ids: vec!["west".into()], permitted: true }, NOW + 4, &AtomicBool::new(false)).unwrap();
    let unlocked = vault.replica_filtered_at(resumed.revision, "west", NOW + 4, true, true).unwrap();
    assert!(unlocked.revision() > blocked.revision());
    assert_eq!(unlocked.read("s", &all[0], NOW + 30).unwrap().expose(), VALUE);
    denied(&unlocked, "s", &all[1], NOW + 4);
}

fn only_entry(path: &Path) -> PathBuf {
    let mut entries = fs::read_dir(path).unwrap().filter(|entry| entry.as_ref().unwrap().file_name() != "latest.vault");
    let path = entries.next().unwrap().unwrap().path();
    assert!(entries.next().is_none());
    path
}

fn contains(bytes: &[u8], text: &str) -> bool {
    bytes.windows(text.len()).any(|part| part == text.as_bytes())
}

#[test]
fn protected_storage_and_host_copies_refuse_wrong_keys_owners_targets_and_modified_bytes() {
    let dir = directory();
    let root = dir.path().join("vaults");
    assert!(!Vault::exists(&root, OWNER).unwrap());
    assert!(matches!(Vault::new(&root, OWNER, Key::new(Zeroizing::new([0; 32]))), Err(Error::Unavailable)));
    assert!(!root.exists());
    let vault = Vault::new(&root, OWNER, key()).unwrap();
    let s = apply(&vault, Change::Add(vec![linked("1")]));
    let s = share(&vault, &ids(&s), Scope::Everywhere, None);
    let replica = vault.replica("west", NOW).unwrap();
    let host_key = Key::generate().unwrap();
    let mut sealed = replica.seal(&host_key).unwrap();
    let owner_dir = only_entry(&root);
    let file = only_entry(&owner_dir);
    let bytes = fs::read(&file).unwrap();
    assert_eq!(fs::metadata(&owner_dir).unwrap().permissions().mode() & 0o777, 0o700);
    assert_eq!(fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
    for text in [VALUE, TOKEN, "fixture-vault", "Account"] {
        assert!(!contains(&bytes, text));
        assert!(!contains(&sealed, text));
        assert!(!format!("{:?}", s.audit).contains(text));
    }
    for text in [VALUE, TOKEN] {
        assert!(!format!("{s:?}").contains(text));
    }
    assert!(Vault::exists(&root, OWNER).unwrap());
    assert!(matches!(Vault::new(&root, OWNER, Key::generate().unwrap()), Err(Error::Corrupt)));
    assert_eq!(fs::read(&file).unwrap(), bytes);
    let other = Vault::new(&root, "other/profile", key()).unwrap();
    assert!(other.snapshot().unwrap().items.is_empty());
    let other_dir = fs::read_dir(&root).unwrap().map(|entry| entry.unwrap().path()).find(|path| path != &owner_dir).unwrap();
    fs::write(only_entry(&other_dir), &bytes).unwrap();
    assert_eq!(other.snapshot(), Err(Error::Corrupt));
    assert!(Replica::open(&bytes, OWNER, "west", &key()).is_err());
    assert!(Replica::open(&sealed, OWNER, "west", &key()).is_err());
    assert!(Replica::open(&sealed, "other/profile", "west", &host_key).is_err());
    assert!(Replica::open(&sealed, OWNER, "east", &host_key).is_err());
    let copy = Replica::open(&sealed, OWNER, "west", &host_key).unwrap();
    assert_eq!(copy.read("s", &s.items[0].id, NOW).unwrap().expose(), VALUE);
    *sealed.last_mut().unwrap() ^= 1;
    assert!(Replica::open(&sealed, OWNER, "west", &host_key).is_err());
    fs::write(&file, &bytes[..bytes.len() - 1]).unwrap();
    assert_eq!(vault.snapshot(), Err(Error::Corrupt));
    fs::File::options().write(true).open(&file).unwrap().set_len(MAX_SEALED_BYTES as u64 + 1).unwrap();
    assert_eq!(vault.snapshot(), Err(Error::Limit));
}

#[test]
fn replaced_paths_and_insecure_permissions_cannot_redirect_a_vault_edit() {
    let (dir, vault) = fixture();
    let owner = only_entry(dir.path());
    let file = only_entry(&owner);
    let untouched = fs::read(&file).unwrap();
    let other = dir.path().join("unrelated");
    fs::rename(&file, &other).unwrap();
    symlink(&other, &file).unwrap();
    let add = || vault.apply(0, Change::Add(vec![custom("Test", VALUE)]), NOW, &AtomicBool::new(false));
    assert!(add().is_err());
    assert!(Vault::exists(dir.path(), OWNER).is_err());
    fs::remove_file(&file).unwrap();
    fs::hard_link(&other, &file).unwrap();
    assert!(add().is_err());
    assert_eq!(fs::read(&other).unwrap(), untouched);
    fs::remove_file(&other).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(add().is_err());
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    let guard = fs::File::open(&owner).unwrap();
    guard.try_lock().unwrap();
    assert_eq!(add(), Err(Error::Conflict));
    drop(guard);
    fs::rename(&owner, dir.path().join("previous")).unwrap();
    fs::create_dir(&owner).unwrap();
    fs::set_permissions(&owner, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(add(), Err(Error::Conflict));
    assert!(fs::read_dir(&owner).unwrap().next().is_none());
}

#[test]
fn an_interrupted_desktop_save_recovers_the_rotation_but_never_rolls_back_to_the_old_value() {
    let (dir, vault) = fixture();
    let added = apply(&vault, Change::Add(vec![custom("Entry", VALUE)]));
    let entry = added.items[0].id.clone();
    share(&vault, &ids(&added), Scope::Everywhere, None);
    let folder = only_entry(dir.path());
    let body = folder.join("secrets.vault");
    let marker = folder.join("latest.vault");
    let prior_body = fs::read(&body).unwrap();
    let prior_marker = fs::read(&marker).unwrap();
    let updated = apply(&vault, Change::Update(vec![Update { id: entry.clone(), name: None, value: Some(secret("rotated")) }]));
    let current_body = fs::read(&body).unwrap();
    drop(vault);

    // The data rename committed, the marker rename did not.
    fs::write(&marker, &prior_marker).unwrap();
    let fresh = Vault::new(dir.path(), OWNER, key()).unwrap();
    assert_eq!(fresh.snapshot().unwrap(), updated);
    let copy = fresh.replica("west", NOW).unwrap();
    assert_eq!(copy.read("s", &entry, NOW).unwrap().expose(), "rotated");
    let last_body = fs::read(&body).unwrap();
    let current_marker = fs::read(&marker).unwrap();
    assert_ne!(current_marker, prior_marker);
    fs::write(&body, &prior_body).unwrap();
    assert!(matches!(Vault::new(dir.path(), OWNER, key()), Err(Error::Conflict)));
    fs::write(&marker, &prior_marker).unwrap();
    assert_eq!(fresh.snapshot(), Err(Error::Conflict));
    fs::write(&body, &last_body).unwrap();
    fs::write(&marker, &current_marker).unwrap();
    fs::remove_file(&body).unwrap();
    assert!(Vault::exists(dir.path(), OWNER).unwrap());
    assert!(Vault::new(dir.path(), OWNER, key()).is_err());
    assert!(!body.exists());
    fs::write(&body, current_body).unwrap();
    fs::set_permissions(&body, fs::Permissions::from_mode(0o600)).unwrap();
    fs::remove_file(&marker).unwrap();
    assert!(Vault::new(dir.path(), OWNER, key()).is_err());
}

fn protected(dir: &Path, floor: &Path) -> Result<HostStorage> {
    HostStorage::with_floor(fs::File::open(dir)?, fs::File::open(floor)?, Box::new(key()), "fixture broker")
}

fn host_key() -> Box<Key> {
    Box::new(Key::new(Zeroizing::new([89; 32])))
}

fn state(copy: &Replica, time: u64) -> HostState {
    let key = host_key();
    let sealed = copy.seal(&key).unwrap();
    HostState { key, owner: copy.owner().into(), host: copy.host().into(), revision: copy.revision(), sealed, time, server: "server".into() }
}

#[test]
fn protected_restart_recovers_the_clock_and_key_without_transferring_session_grants() {
    let (_desktop, vault) = fixture();
    let all = ids(&apply(&vault, Change::Add(vec![custom("Session", VALUE), custom("Host", "two"), custom("All", "three")])));
    let original = session_key("instance A", "7").unwrap();
    let restarted = session_key("instance B", "7").unwrap();
    share(&vault, &all[0..1], Scope::Session { host: "east".into(), session: original.clone() }, None);
    share(&vault, &all[1..2], Scope::Host { host: "east".into() }, Some(NOW + 10));
    share(&vault, &all[2..], Scope::Everywhere, None);
    let dir = directory();
    let floor = directory();
    {
        let storage = protected(dir.path(), floor.path()).unwrap();
        assert!(storage.read().unwrap().is_none());
        assert!(matches!(protected(dir.path(), floor.path()), Err(Error::Conflict)));
        let copy = vault.replica("east", NOW).unwrap();
        let saved = state(&copy, NOW);
        storage.save(&saved).unwrap();
        let path = only_entry(dir.path());
        let bytes = fs::read(&path).unwrap();
        assert!(!contains(&bytes, VALUE));
        assert!(!bytes.windows(32).any(|w| w == saved.key.bytes()));
        storage.advance(NOW + 10).unwrap();
        assert_eq!(storage.advance(NOW + 9), Err(Error::Conflict));
        assert_eq!(fs::read(path).unwrap(), bytes);
        assert_eq!(storage.save(&saved), Err(Error::Conflict));
        let different_ciphertext = state(&copy, NOW + 10);
        assert_eq!(storage.save(&different_ciphertext), Err(Error::Conflict));
    }
    let storage = protected(dir.path(), floor.path()).unwrap();
    let restored = storage.read().unwrap().unwrap();
    let reopened = Replica::open(&restored.sealed, &restored.owner, &restored.host, &restored.key).unwrap();
    assert_eq!(restored.time, NOW + 10);
    assert_eq!(reopened.read(&original, &all[0], restored.time).unwrap().expose(), VALUE);
    denied(&reopened, &restarted, &all[0], restored.time);
    denied(&reopened, &restarted, &all[1], restored.time);
    assert_eq!(reopened.read(&restarted, &all[2], restored.time).unwrap().expose(), "three");
}

#[test]
fn a_revoked_host_copy_survives_a_crash_and_rejects_restored_or_missing_data() {
    let (_desktop, vault) = fixture();
    let initial = apply(&vault, Change::Add(vec![custom("Entry", VALUE)]));
    share(&vault, &ids(&initial), Scope::Everywhere, None);
    let dir = directory();
    let floor = directory();
    let path = dir.path().join("secrets.vault");
    let marker = floor.path().join("latest.vault");
    let accepted = state(&vault.replica("west", NOW).unwrap(), NOW);
    let storage = protected(dir.path(), floor.path()).unwrap();
    storage.save(&accepted).unwrap();
    let old_copy = fs::read(&path).unwrap();
    let old_floor = fs::read(&marker).unwrap();
    apply(&vault, Change::Revoke { ids: ids(&initial), scope: None });
    let revoked = state(&vault.replica("west", NOW + 1).unwrap(), NOW + 1);
    storage.save(&revoked).unwrap();
    assert_eq!(storage.save(&accepted), Err(Error::Conflict));
    drop(storage);

    fs::write(&marker, &old_floor).unwrap();
    let storage = protected(dir.path(), floor.path()).unwrap();
    let recovered = storage.read().unwrap().unwrap();
    assert_eq!(recovered.revision, revoked.revision);
    let copy = Replica::open(&recovered.sealed, OWNER, "west", &recovered.key).unwrap();
    assert!(copy.items("s", NOW + 2).unwrap().is_empty());
    assert_ne!(fs::read(&marker).unwrap(), old_floor);
    drop(storage);

    // The protected directory survives replacement of the entire data directory.
    let restored = directory();
    let file = restored.path().join("secrets.vault");
    fs::write(&file, old_copy).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    let storage = protected(restored.path(), floor.path()).unwrap();
    assert!(matches!(storage.read(), Err(Error::Conflict)));
    assert!(storage.save(&accepted).is_err());
    fs::remove_file(file).unwrap();
    assert!(matches!(storage.read(), Err(Error::Corrupt)));
    drop(storage);
    fs::remove_file(marker).unwrap();
    assert!(matches!(protected(dir.path(), floor.path()).unwrap().read(), Err(Error::Corrupt)));
}

#[test]
fn a_failed_host_save_requires_reloading_the_committed_copy_before_another_read() {
    let (_desktop, vault) = fixture();
    let first = apply(&vault, Change::Add(vec![custom("Entry", VALUE)]));
    let dir = directory();
    let floor = directory();
    let storage = protected(dir.path(), floor.path()).unwrap();
    let private = state(&vault.replica("west", NOW).unwrap(), NOW);
    storage.save(&private).unwrap();
    share(&vault, &ids(&first), Scope::Everywhere, None);
    let candidate = state(&vault.replica("west", NOW + 1).unwrap(), NOW + 1);
    fs::set_permissions(floor.path(), fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(storage.save(&candidate), Err(Error::Denied));
    fs::set_permissions(floor.path(), fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(storage.advance(NOW + 2), Err(Error::Unavailable));
    let restored = storage.read().unwrap().unwrap();
    let replica = Replica::open(&restored.sealed, OWNER, "west", &restored.key).unwrap();
    denied(&replica, "s", &first.items[0].id, NOW + 2);
    storage.advance(NOW + 2).unwrap();
}

#[test]
fn protected_recovery_checks_the_service_context_target_identity_and_exact_inner_revision() {
    let (_desktop, vault) = fixture();
    let initial = apply(&vault, Change::Add(vec![custom("Entry", VALUE)]));
    share(&vault, &ids(&initial), Scope::Everywhere, None);
    let dir = directory();
    let floor = directory();
    assert!(matches!(protected(dir.path(), dir.path()), Err(Error::Denied)));
    let storage = protected(dir.path(), floor.path()).unwrap();
    let mut first = state(&vault.replica("west", NOW).unwrap(), NOW);
    storage.save(&first).unwrap();
    first.revision += 1;
    assert_eq!(storage.save(&first), Err(Error::Corrupt));
    first.revision -= 1;
    first.server = "replacement".into();
    assert_eq!(storage.save(&first), Err(Error::Denied));
    let wrong_host = state(&vault.replica("east", NOW).unwrap(), NOW);
    assert_eq!(storage.save(&wrong_host), Err(Error::Denied));
    let other_dir = directory();
    let other = Vault::new(other_dir.path(), "another owner", key()).unwrap();
    let other_entries = apply(&other, Change::Add(vec![custom("Entry", "other")]));
    share(&other, &ids(&other_entries), Scope::Everywhere, None);
    let other_state = state(&other.replica("west", NOW).unwrap(), NOW);
    assert_eq!(storage.save(&other_state), Err(Error::Denied));
    drop(storage);
    for (key, context) in [(Box::new(key()), "other service"), (host_key(), "fixture broker")] {
        let storage = HostStorage::with_floor(fs::File::open(dir.path()).unwrap(), fs::File::open(floor.path()).unwrap(), key, context).unwrap();
        assert!(matches!(storage.read(), Err(Error::Corrupt)));
    }
    assert_eq!(protected(dir.path(), floor.path()).unwrap().read().unwrap().unwrap().server, "server");
}

#[test]
fn an_invalid_late_row_cannot_partially_edit_or_revoke_a_batch() {
    let (_dir, vault) = fixture();
    let entries = ids(&apply(&vault, Change::Add(vec![custom("First", VALUE), custom("Second", "two")])));
    let host = Scope::Host { host: "west".into() };
    share(&vault, &entries, host.clone(), None);
    let before = share(&vault, &entries, Scope::Everywhere, None);
    let first = || Update { id: entries[0].clone(), name: Some("changed".into()), value: Some(secret("changed")) };
    let rule = (entries[0].clone(), host);
    let go = AtomicBool::new(false);
    for (change, error) in [
        (Change::RevokeGrants(vec![rule.clone(), rule.clone()]), Error::Duplicate),
        (Change::RevokeGrants(vec![rule, (entries[1].clone(), Scope::Host { host: "missing".into() })]), Error::Missing),
        (Change::Update(vec![first(), first()]), Error::Duplicate),
        (Change::Update(vec![first(), Update { id: entries[1].clone(), name: Some(" ".into()), value: None }]), Error::Invalid),
        (Change::Add(vec![NewItem { capability: None, ..linked("item") }]), Error::Invalid),
        (Change::Add(vec![NewItem { capability: Some(secret(TOKEN)), ..custom("Invalid", VALUE) }]), Error::Invalid),
    ] {
        assert_eq!(vault.apply(before.revision, change, NOW, &go), Err(error));
        assert_eq!(vault.snapshot().unwrap(), before);
    }
}

#[test]
fn pausing_a_host_overrides_every_grant_until_resume_and_keeps_the_original_deadlines() {
    let (dir, vault) = fixture();
    let go = AtomicBool::new(false);
    let entries = ids(&apply(&vault, Change::Add(vec![custom("Local", VALUE), linked("i")])));
    share(&vault, &entries[..1], Scope::Host { host: "west".into() }, Some(NOW + 12));
    share(&vault, &entries[..1], Scope::Session { host: "east".into(), session: "s".into() }, Some(NOW + 30));
    let original = share(&vault, &entries[1..], Scope::Everywhere, None);
    let prior = vault.replica("west", NOW).unwrap();
    let hosts = |permitted| Change::SetHosts { ids: vec!["west".into(), "east".into()], permitted };
    let paused = vault.apply(original.revision, hosts(false), NOW + 1, &go).unwrap();
    assert_eq!(paused.revision, original.revision + 1);
    assert_eq!(paused.items, original.items);
    assert!(paused.hosts.iter().all(|h| !h.permitted && h.policy_revision == paused.revision));
    assert_eq!(paused.audit.iter().filter(|a| a.action == Action::SetHost { permitted: false } && a.revision == paused.revision).count(), 2);
    assert!(matches!(vault.replica_filtered_at(original.revision, "west", NOW + 2, true, true), Err(Error::Conflict)));
    let direct = Change::Share { ids: entries.clone(), grant: Grant { scope: Scope::Host { host: "west".into() }, until: None } };
    assert_eq!(vault.apply(paused.revision, direct, NOW + 2, &go), Err(Error::Denied));
    let mut empty = vault.replica_filtered_at(paused.revision, "west", NOW + 2, true, true).unwrap();
    empty.retain_authorized(&prior).unwrap();
    assert!(empty.items("s", NOW + 2).unwrap().is_empty());
    vault.acknowledge("west", empty.revision()).unwrap();
    vault.acknowledge("east", prior.revision()).unwrap();
    drop(vault);

    let vault = Vault::new(dir.path(), OWNER, key()).unwrap();
    let change = Change::Update(vec![Update { id: entries[0].clone(), name: None, value: Some(secret("rotated")) }]);
    let changed = vault.apply(paused.revision, change, NOW + 5, &go).unwrap();
    let west = changed.hosts.iter().find(|h| h.host == "west").unwrap();
    assert_eq!(west.policy_revision, paused.revision);
    assert_eq!(west.acknowledged, Some(west.policy_revision));
    let east = changed.hosts.iter().find(|h| h.host == "east").unwrap();
    assert!(east.acknowledged.unwrap() < east.policy_revision);
    assert!(vault.replica("east", NOW + 6).unwrap().items("s", NOW + 6).unwrap().is_empty());
    assert!(vault.replica_filtered("west", NOW + 6, true, true).unwrap().items("s", NOW + 6).unwrap().is_empty());
    let other = vault.replica("other", NOW + 6).unwrap();
    assert_eq!(other.read("s", &entries[1], NOW + 6).unwrap().expose(), VALUE);

    assert_eq!(vault.apply(paused.revision, hosts(true), NOW + 13, &go), Err(Error::Conflict));
    let resumed = vault.apply(changed.revision, hosts(true), NOW + 13, &go).unwrap();
    assert_eq!(resumed.items, changed.items);
    let west = vault.replica("west", NOW + 13).unwrap();
    denied(&west, "s", &entries[0], NOW + 13);
    assert_eq!(west.read("s", &entries[1], NOW + 13).unwrap().expose(), VALUE);
    let east = vault.replica("east", NOW + 13).unwrap();
    assert_eq!(east.read("s", &entries[0], NOW + 13).unwrap().expose(), "rotated");
    denied(&east, "other", &entries[0], NOW + 13);
    denied(&east, "s", &entries[0], NOW + 30);
}

#[test]
fn another_saved_address_cannot_reactivate_a_paused_endpoint_or_inherit_another_hosts_grants() {
    let (dir, vault) = fixture();
    let slot = |n: u64| format!("{n:064x}.");
    let host = |n: u64, fingerprint: u64| format!("{}{fingerprint:064x}", slot(n));
    let original = host(1, 101);
    let second = host(2, 102);
    let go = AtomicBool::new(false);
    let entries = ids(&apply(&vault, Change::Add(vec![custom("Test", VALUE)])));
    let shared = share(&vault, &entries, Scope::Everywhere, None);
    let pause = |ids| Change::SetHosts { ids, permitted: false };
    let play = |ids| Change::SetHosts { ids, permitted: true };
    let paused = vault.apply(shared.revision, pause(vec![original.clone()]), NOW + 1, &go).unwrap();
    let empty = vault.replica(&original, NOW + 2).unwrap();
    assert!(empty.items("s", NOW + 2).unwrap().is_empty());
    vault.acknowledge(&original, empty.revision()).unwrap();
    let registered = vault.add_alias(paused.revision, &original, &slot(3)).unwrap();
    assert_eq!(registered.hosts[0].acknowledged, Some(paused.revision));
    assert_eq!(registered.hosts[0].aliases, vec![slot(3)]);
    assert_eq!(registered, vault.add_alias(paused.revision, &original, &slot(3)).unwrap());
    assert_eq!(registered, vault.add_alias(paused.revision, &original, &slot(1)).unwrap());
    assert_eq!(vault.add_alias(paused.revision, &original, "label."), Err(Error::Invalid));
    drop(vault);
    let vault = Vault::new(dir.path(), OWNER, key()).unwrap();
    assert_eq!(vault.snapshot().unwrap(), registered);
    for duplicate in [host(1, 201), host(3, 302), host(4, 101)] {
        assert!(matches!(vault.replica(&duplicate, NOW + 3), Err(Error::Denied)));
    }
    let allowed = vault.replica(&second, NOW + 3).unwrap();
    assert_eq!(allowed.read("s", &entries[0], NOW + 3).unwrap().expose(), VALUE);
    let before = vault.snapshot().unwrap();
    assert_eq!(vault.add_alias(paused.revision, &second, &slot(3)), Err(Error::Denied));
    assert_eq!(vault.add_alias(paused.revision, &original, &slot(2)), Err(Error::Denied));
    for (change, reason) in [
        (pause(vec![second.clone(), second.clone()]), Error::Duplicate),
        (pause(vec![second.clone(), " invalid".into()]), Error::Invalid),
        (play(vec![original.clone(), host(9, 909)]), Error::Missing),
        (play(vec![original.clone(), second.clone()]), Error::Conflict),
    ] {
        assert_eq!(vault.apply(before.revision, change, NOW + 4, &go), Err(reason));
        assert_eq!(vault.snapshot().unwrap(), before);
    }
    let resumed = vault.apply(before.revision, play(vec![original.clone()]), NOW + 5, &go).unwrap();
    assert_eq!(vault.add_alias(before.revision, &original, &slot(4)), Err(Error::Conflict));
    assert_eq!(resumed.hosts[0].policy_revision, resumed.revision);
    assert_eq!(vault.replica(&original, NOW + 6).unwrap().read("s", &entries[0], NOW + 6).unwrap().expose(), VALUE);
}

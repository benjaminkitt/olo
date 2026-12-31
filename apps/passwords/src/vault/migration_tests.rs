//! Only the child created here can use the fake Secret Service. It has
//! its own home, bus and display, even when the parent runs other tests.

use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs,
    process::Command,
    sync::{Arc, Mutex, mpsc},
    time::Duration,
};

use super::*;
use crate::test_app::verified_key;
use zbus::blocking::Connection;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

#[path = "../../../../tools/dev/test_invocation.rs"]
mod test_invocation;

const HANG_GUARD: Duration = Duration::from_secs(75);

/// Each migration step has its own deadline. A slow disk can take the
/// whole migration past [`HANG_GUARD`] while every step makes progress.
static GUARD: Mutex<Option<mpsc::Sender<String>>> = Mutex::new(None);

/// Says the migration child begins `name`, feeding its hang guard.
fn begin(name: impl Into<String>) {
    if let Some(guard) = &*GUARD.lock().unwrap_or_else(|e| e.into_inner()) {
        let _ = guard.send(name.into());
    }
}
const SERVICE: &str = "org.freedesktop.secrets";
const ROOT: &str = "/org/freedesktop/secrets";
const ITEM: &str = "/org/freedesktop/secrets/collection/login/1";
const SESSION: &str = "/org/freedesktop/secrets/session/test";

fn object(path: &str) -> OwnedObjectPath {
    OwnedObjectPath::try_from(path).unwrap()
}

#[derive(Default)]
struct State {
    present: bool,
    fail_delete: bool,
    acknowledge_only: bool,
    replaced: bool,
    extra: bool,
    searches: usize,
    deletes: usize,
}
#[derive(Clone)]
struct Peer(Arc<Mutex<State>>);

#[zbus::interface(name = "org.freedesktop.Secret.Service")]
impl Peer {
    fn search_items(&self, attrs: HashMap<String, String>) -> (Vec<OwnedObjectPath>, Vec<OwnedObjectPath>) {
        assert_eq!(attrs, attributes());
        let mut state = self.0.lock().unwrap();
        state.searches += 1;
        (if state.present { vec![object(ITEM)] } else { vec![] }, vec![])
    }

    fn open_session(&self, algorithm: &str, _input: OwnedValue) -> zbus::fdo::Result<(OwnedValue, OwnedObjectPath)> {
        if algorithm != "plain" {
            return Err(zbus::fdo::Error::NotSupported("plain only".into()));
        }
        Ok((Value::from("").try_into().unwrap(), object(SESSION)))
    }
}

fn attributes() -> HashMap<String, String> {
    KEY_ATTRS.iter().map(|&(k, v)| (k.to_owned(), v.to_owned())).collect()
}

struct Item(Arc<Mutex<State>>);

#[zbus::interface(name = "org.freedesktop.Secret.Item")]
impl Item {
    #[zbus(property)]
    fn attributes(&self) -> HashMap<String, String> {
        // Both Olo and GNOME add a generic schema to items created
        // without one. A further attribute identifies a different item.
        let mut attrs = attributes();
        attrs.insert("xdg:schema".into(), "org.freedesktop.Secret.Generic".into());
        if self.0.lock().unwrap().extra {
            attrs.insert("account".into(), "ana".into());
        }
        attrs
    }

    #[zbus(out_args("secret"))]
    fn get_secret(&self, session: OwnedObjectPath) -> ((OwnedObjectPath, Vec<u8>, Vec<u8>, String),) {
        let state = self.0.lock().unwrap();
        assert!(state.present);
        ((session, vec![], vec![if state.replaced { 8 } else { 7 }; 32], "application/octet-stream".into()),)
    }

    fn delete(&self) -> zbus::fdo::Result<OwnedObjectPath> {
        let mut state = self.0.lock().unwrap();
        if state.fail_delete {
            return Err(zbus::fdo::Error::Failed("try again".into()));
        }
        if state.acknowledge_only {
            return Ok(object("/"));
        }
        state.deletes += 1;
        state.present = false;
        Ok(object("/"))
    }
}

struct Session;
#[zbus::interface(name = "org.freedesktop.Secret.Session")]
impl Session {
    fn close(&self) {}
}

#[test]
fn passwords_survive_an_interrupted_migration() {
    with_service("vault::migration_tests::passwords_survive_an_interrupted_migration", interruptions);
}

#[test]
fn a_bad_copy_or_a_failed_retirement_is_retried() {
    // Linux's socket name can hold 107 bytes, even in a deeper test home.
    let home = if cfg!(target_os = "linux") { "private-home-".repeat(9) } else { String::new() };
    with_service_in("vault::migration_tests::a_bad_copy_or_a_failed_retirement_is_retried", &home, failures);
}

// The bus and all its clients run in the child's verified working directory.
// Only the socket name needs to fit in sockaddr_un.
const BUS_ADDRESS: &str = "unix:path=bus";

/// Everything the migration gets besides the parent and test name.
fn child_env(dir: &Path) -> BTreeMap<OsString, OsString> {
    let folder = |key: &str| (OsString::from(key), dir.as_os_str().to_owned());
    [folder("MIGRATION_CHILD"), folder("HOME"), folder("TMPDIR"), folder("XDG_RUNTIME_DIR"), folder("XDG_CONFIG_HOME")]
        .into_iter()
        .chain([("DBUS_SESSION_BUS_ADDRESS", BUS_ADDRESS), ("DBUS_SYSTEM_BUS_ADDRESS", "unix:path=/nonexistent"), ("WAYLAND_DISPLAY", "test-display")].map(|(k, v)| (k.into(), v.into())))
        .collect()
}

/// Lets the hang guard go once the child's run is over, returned or
/// unwound: declared before all it made, it is dropped after them.
struct Released;

impl Drop for Released {
    fn drop(&mut self) {
        GUARD.lock().unwrap_or_else(|e| e.into_inner()).take();
    }
}

fn with_service(test: &str, run: fn(&Path, &Mutex<State>, &Connection)) {
    with_service_in(test, "", run);
}

fn with_service_in(test: &str, home: &str, run: fn(&Path, &Mutex<State>, &Connection)) {
    let invocation = test_invocation::Invocation { marker: "OLO_MIGRATION_PARENT", test, args: &["--exact", test, "--nocapture"] };
    if !invocation.is_child() {
        let scratch = crate::test_dir::TestDir::new("migrate");
        let home = scratch.join(home);
        fs::create_dir_all(&home).unwrap();
        // (As the child finds its working folder: through any link.)
        let dir = home.canonicalize().unwrap();
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        let child = invocation.prepare(cmd.env_clear()).envs(child_env(&dir)).current_dir(&dir).status().unwrap();
        assert!(child.success());
        assert!(dir.join("finished").is_file(), "the migration child ran no test");
        return;
    }
    let dir = PathBuf::from(std::env::var_os("MIGRATION_CHILD").unwrap());
    let env = std::env::vars_os().filter(|(k, _)| k != invocation.marker).collect::<BTreeMap<_, _>>();
    let started = env == child_env(&dir) && std::env::current_dir().is_ok_and(|cwd| cwd == dir);
    assert!(started, "{dir:?}: not a child this test started");
    let (fed, guard) = mpsc::channel::<String>();
    *GUARD.lock().unwrap_or_else(|e| e.into_inner()) = Some(fed);
    let _released = Released;
    std::thread::spawn(move || {
        let mut at = "the start".to_owned();
        loop {
            match guard.recv_timeout(HANG_GUARD) {
                Ok(step) => at = step,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    eprintln!("private migration child stalled at {at}");
                    std::process::exit(1);
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }
        }
    });
    let mut bus = smol::block_on(olo_bus::bus::Bus::for_address(Some(BUS_ADDRESS))).unwrap();
    let _bus = smol::spawn(async move { bus.run().await.unwrap() });
    let state = Arc::new(Mutex::new(State::default()));
    let service = zbus::blocking::connection::Builder::address(BUS_ADDRESS)
        .unwrap()
        .serve_at(ROOT, Peer(state.clone()))
        .unwrap()
        .serve_at(ITEM, Item(state.clone()))
        .unwrap()
        .serve_at(SESSION, Session)
        .unwrap()
        .name(SERVICE)
        .unwrap()
        .build()
        .unwrap();
    let scratch = crate::test_dir::TestDir::new("stores-");
    run(&scratch, &state, &service);
    fs::write(dir.join("finished"), []).unwrap();
    begin("letting the stores, the service and the bus go");
}

fn old_store(dir: &Path, state: &Mutex<State>) -> PathBuf {
    *state.lock().unwrap() = State { present: true, ..State::default() };
    fs::create_dir_all(dir).unwrap();
    let file = dir.join("passwords.vault");
    let mut old = Vault::open_at(file.clone(), None).unwrap();
    super::tests::login(&mut old, "sam");
    old.keep_file("ana", b"notes").unwrap();
    old.keep_file("kim", b"draft").unwrap();
    old.data.next_rev = 13;
    old.save().unwrap();
    file
}

thread_local! {
    static STOP: std::cell::Cell<Option<(&'static str, bool)>> = const { std::cell::Cell::new(None) };
}

/// A migration in this thread has come to `point`: it stops here where [`STOP`]
/// says so. (Each is a step for the hang guard: a case has some 30 fsyncs, and
/// one case took 69 s on a busy disk.)
pub(super) fn checkpoint(point: &str, path: &Path) -> std::io::Result<()> {
    begin(format!("{point} of {}", path.display()));
    let Some((at, corrupt)) = STOP.get() else { return Ok(()) };
    if at != point {
        return Ok(());
    }
    STOP.set(None);
    if corrupt { fs::write(path, b"incomplete") } else { Err(std::io::Error::other("interrupted")) }
}

#[test]
fn retrying_add_after_two_publications_follows_the_chosen_vault() {
    use crate::{edit::Editor, store::Job};

    let dir = crate::test_dir::TestDir::new("add-again");
    let file = dir.join("passwords.vault");
    let key = verified_key();
    let mut v = Vault::verified(file.clone(), &key, None).unwrap();
    let first = v.vaults()[0].id.clone();
    let second = v.create_vault("Trips", "").unwrap().id;
    let mut editor = Editor::new_item(onepassword::ItemCategory::Login, first.clone(), None);
    editor.change(|e| e.title = "Tickets".into());
    let request = |e: &mut Editor| {
        assert!(e.press_save());
        let Some(Job::Create { params, editor: Some((_, creation)), .. }) = e.save_job(None) else { panic!("expected Add") };
        (params, creation)
    };
    let mut draft = None;
    for vault in [&first, &second] {
        editor.change(|e| e.vault_id.clone_from(vault));
        let (params, creation) = request(&mut editor);
        if vault == &second {
            // The lock can seal the draft before the worker writes the item.
            draft = draft::Draft::seal(&v, 1, &editor);
        }
        STOP.set(Some(("Published", false)));
        assert!(v.add(&params, Some(&creation)).is_err());
        assert!(v.unwritten() && v.recover(false).unwrap());
        editor.end_save();
        assert_eq!(v.items(vault).len(), 1);
    }
    let installed = v.items(&second)[0].id.clone();
    // A different Add cannot take away this editor's receipt.
    let other = ItemCreateParams::new(onepassword::ItemCategory::Login, &first, "Maps");
    v.add(&other, Some(&Creation::new(&first))).unwrap();
    drop(v);
    let mut v = Vault::verified(file, &key, None).unwrap();
    let mut editor = draft.unwrap().restore(&v, 2).unwrap();
    editor.change(|e| e.notes = "final".into());
    let (params, creation) = request(&mut editor);
    let saved = v.add(&params, Some(&creation)).unwrap();
    assert_eq!(saved.id, installed);
    assert_eq!(saved.notes, "final");
    assert_eq!(v.items(&first).len(), 1);
    assert_eq!(v.items(&first)[0].title, "Maps");
    assert_eq!(v.items(&second).len(), 1);

    // A move through the list is a separate change, even when it
    // brings the item back to the draft's original vault.
    v.move_items(std::slice::from_ref(&installed), &first, false).unwrap();
    v.entry_mut(&installed).unwrap().item.updated_at = saved.created_at;
    assert!(v.add(&params, Some(&creation)).is_err());
    assert_eq!(v.get(&first, &installed).unwrap().vault_id, first);
}

#[test]
fn retrying_add_cannot_replace_an_edit_in_the_same_clock_tick() {
    let dir = crate::test_dir::TestDir::new("add-tick");
    let file = dir.join("passwords.vault");
    let key = verified_key();
    let mut v = Vault::verified(file.clone(), &key, None).unwrap();
    let vault = v.vaults()[0].id.clone();
    let login = ItemCreateParams::new(onepassword::ItemCategory::Login, &vault, "Tickets");
    let creation = Creation::new(&vault);
    let mut installed = v.add(&login, Some(&creation)).unwrap();
    installed.notes = "later edit".into();
    v.put(&installed).unwrap();
    // Reproduce a clock that returned the same instant for both writes.
    v.entry_mut(&installed.id).unwrap().item.updated_at = installed.created_at;
    v.save().unwrap();
    assert!(v.add(&login, Some(&creation)).is_err(), "Add overwrote an edit made in the same clock tick");
    drop(v);
    let reopened = Vault::verified(file, &key, None).unwrap();
    assert_eq!(reopened.get(&vault, &installed.id).unwrap().notes, "later edit");
}

#[test]
fn retrying_add_after_an_upload_loses_its_directory_sync_keeps_one_login() {
    let dir = crate::test_dir::TestDir::new("add-upload");
    let file = dir.join("passwords.vault");
    let key = verified_key();
    let mut v = Vault::verified(file.clone(), &key, None).unwrap();
    let mut vault = v.vaults().remove(0);
    vault.id = "work".into();
    v.apply(vec![Change::Vaults { account: "sam".into(), vaults: vec![vault.clone()], home: true }]).unwrap();
    let login = ItemCreateParams::new(onepassword::ItemCategory::Login, &vault.id, "Maps");
    let creation = Creation::new(&vault.id);
    let mut item = v.add(&login, Some(&creation)).unwrap();
    let local_id = std::mem::replace(&mut item.id, "uploaded".into());
    let changes = vec![Change::Pushed { local_id, rev: v.data.entries[0].rev, item: Box::new(item), state: ItemState::Active }];
    v.prepare_send().unwrap().unwrap().write(&changes).unwrap();

    // The file now has the uploaded ID. The window saw neither the
    // first Add reply nor confirmation of the upload.
    STOP.set(Some(("Published", false)));
    assert!(v.apply(changes).is_err());
    assert!(v.unwritten() && v.recover(false).unwrap());
    assert_eq!(v.items(&vault.id)[0].id, "uploaded");
    assert!(v.add(&login, Some(&creation)).is_err(), "Add restored the old ID beside the uploaded login");
    drop(v);
    let v = Vault::verified(file, &key, None).unwrap();
    assert_eq!(v.items(&vault.id).len(), 1);
}

#[test]
fn retrying_add_after_publication_preserves_the_login_and_any_later_edit() {
    let dir = crate::test_dir::TestDir::new("add-sync");
    let file = dir.join("passwords.vault");
    let key = verified_key();
    let mut v = Vault::verified(file.clone(), &key, None).unwrap();
    let vault = v.vaults()[0].id.clone();
    let mut login = ItemCreateParams::new(onepassword::ItemCategory::Login, &vault, "Travel");
    let creation = Creation::new(&vault);

    // Before rename there is no login yet. Retry must still insert it.
    STOP.set(Some(("BeforePublish", false)));
    assert!(v.add(&login, Some(&creation)).is_err());
    assert!(v.unwritten() && v.recover(false).unwrap());
    assert!(v.items(&vault).is_empty());

    // Interrupt the save after rename, at the directory sync.
    STOP.set(Some(("Published", false)));
    assert!(v.add(&login, Some(&creation)).is_err());
    assert!(v.unwritten() && v.recover(false).unwrap());
    let first = v.items(&vault).pop().unwrap();
    login.notes = Some("retry".into());
    let mut saved = v.add(&login, Some(&creation)).unwrap();
    assert_eq!(saved.id, first.id);
    assert_eq!(saved.notes, "retry");

    saved.notes = "later edit".into();
    v.put(&saved).unwrap();
    assert!(v.add(&login, Some(&creation)).is_err());
    drop(v);
    let reopened = Vault::verified(file, &key, None).unwrap();
    assert_eq!(reopened.items(&vault).len(), 1);
    assert_eq!(reopened.get(&vault, &first.id).unwrap().notes, "later edit");
}

fn interruptions(dir: &Path, state: &Mutex<State>, _: &Connection) {
    let blob = verified_key();
    let before = ["Decoded", "Marked", "Attachment", "FilesReady", "Written", "Verified"];
    let after = ["Switched", "Reopened", "Removed", "BeforeDelete", "Deleted", "Finished"];
    for step in before.into_iter().chain(after) {
        begin(format!("an interruption at {step}"));
        let file = old_store(&dir.join(step), state);
        let old = fs::read(&file).unwrap();
        STOP.set(Some((step, false)));
        let result = Vault::verified(file.clone(), &blob, None);
        if matches!(step, "Removed" | "BeforeDelete" | "Deleted") {
            assert!(result.unwrap().cleanup_pending());
        } else {
            assert!(result.is_err(), "{step}");
        }
        if step == "Marked" {
            assert!(!fs::read_dir(file.parent().unwrap()).unwrap().flatten().any(|e| e.file_name().as_encoded_bytes().starts_with(b"passwords-files-")), "created a folder before recording its name");
        }
        assert!(STOP.get().is_none(), "did not reach {step}");
        let interrupted = fs::read(&file).unwrap();
        if before.contains(&step) {
            assert_eq!(old, interrupted);
            let v = Vault::open_at(file.clone(), None).unwrap();
            assert_eq!(v.data.next_rev, 13);
            assert_eq!(v.file("ana").unwrap().as_slice(), b"notes");
        } else {
            assert!(interrupted.starts_with(b"TABV\x02"));
            // Run the original open path both before and after retirement.
            let error = Vault::open_at(file.clone(), None).err().expect("old reader accepted v2");
            let expected = if state.lock().unwrap().present { "newer" } else { "missing" };
            assert!(error.to_string().contains(expected), "{error}");
            assert_eq!(fs::read(&file).unwrap(), interrupted);
        }
        let v = Vault::verified(file.clone(), &blob, None).unwrap();
        assert_eq!(v.data.next_rev, 13);
        assert_eq!(v.file("ana").unwrap().as_slice(), b"notes");
        assert_eq!(v.data.entries[0].item.title, "sam");
        assert_eq!(v.file("kim").unwrap().as_slice(), b"draft");
        assert!(!file.with_file_name("passwords-files/ana").exists());
        assert_eq!(state.lock().unwrap().deletes, 1);
        assert!(!state.lock().unwrap().present, "the old key is still in the login keyring");
        let searches = state.lock().unwrap().searches;
        v.save().unwrap();
        drop(v);
        let reopened = Vault::verified(file, &blob, None).unwrap();
        assert_eq!(reopened.data.entries[0].item.fields[0].value, "hunter2");
        assert_eq!(reopened.file("ana").unwrap().as_slice(), b"notes");
        assert_eq!(state.lock().unwrap().searches, searches, "a completed migration used the keyring");
    }
}

fn failures(dir: &Path, state: &Mutex<State>, _: &Connection) {
    use super::migrate::Problem;
    let blob = verified_key();
    let mut next = blob.clone();
    next[17] ^= 1; // A new key for the same salt.
    for step in ["Attachment", "Written"] {
        begin(format!("a bad copy at {step}"));
        let file = old_store(&dir.join(format!("corrupt-{step}")), state);
        let original = fs::read(&file).unwrap();
        STOP.set(Some((step, true)));
        assert!(Vault::verified(file.clone(), &blob, None).is_err());
        assert!(STOP.get().is_none());
        assert_eq!(fs::read(&file).unwrap(), original);
        assert!(state.lock().unwrap().present);
        assert_eq!(Vault::open_at(file.clone(), None).unwrap().file("ana").unwrap().as_slice(), b"notes");
        assert_eq!(Vault::verified(file, &blob, None).unwrap().data.next_rev, 13);
    }
    begin("a damaged copy");
    let file = old_store(&dir.join("switched"), state);
    STOP.set(Some(("Switched", false)));
    assert!(Vault::verified(file.clone(), &blob, None).is_err());
    let installed = fs::read(&file).unwrap();
    let mut damaged = installed.clone();
    *damaged.last_mut().unwrap() ^= 1;
    fs::write(&file, &damaged).unwrap();
    assert!(Vault::verified(file.clone(), &blob, None).is_err());
    assert_eq!(fs::read(&file).unwrap(), damaged);
    assert_eq!(state.lock().unwrap().deletes, 0);
    assert!(file.with_file_name("passwords-files/ana").exists());
    fs::write(&file, installed).unwrap();
    assert_eq!(Vault::verified(file, &blob, None).unwrap().data.next_rev, 13);

    begin("a failed retirement");
    let file = old_store(&dir.join("retry"), state);
    state.lock().unwrap().fail_delete = true;
    assert!(Vault::verified(file.clone(), &blob, None).unwrap().cleanup_pending());
    let installed = fs::read(&file).unwrap();
    assert!(installed.starts_with(b"TABV\x02"));
    assert!(matches!(Vault::verified(file.clone(), &next, None), Err(Problem::Previous)));
    assert_eq!(fs::read(&file).unwrap(), installed);
    state.lock().unwrap().fail_delete = false;
    state.lock().unwrap().acknowledge_only = true;
    assert!(Vault::verified(file.clone(), &blob, None).unwrap().cleanup_pending());
    assert_eq!(fs::read(&file).unwrap(), installed);
    state.lock().unwrap().acknowledge_only = false;
    state.lock().unwrap().replaced = true;
    assert!(Vault::verified(file.clone(), &blob, None).unwrap().cleanup_pending());
    assert_eq!(state.lock().unwrap().deletes, 0);
    state.lock().unwrap().replaced = false;
    state.lock().unwrap().extra = true;
    assert!(Vault::verified(file.clone(), &blob, None).unwrap().cleanup_pending());
    assert_eq!(state.lock().unwrap().deletes, 0);
    state.lock().unwrap().extra = false;
    let v = Vault::verified(file.clone(), &blob, None).unwrap();
    assert_eq!(state.lock().unwrap().deletes, 1);
    assert!(matches!(Vault::verified(file.clone(), &blob, None), Err(Problem::AlreadyOpen)));
    assert!(matches!(Vault::confirmed_alone(file.clone(), &blob), Err(Problem::AlreadyOpen)));
    drop(v);
    let original = fs::read(&file).unwrap();
    let mut other = blob.clone();
    other[1] ^= 1; // A different salt.
    assert!(matches!(Vault::verified(file.clone(), &other, None), Err(Problem::Changed)));
    assert!(matches!(Vault::verified(file.clone(), &next, Some(&other)), Err(Problem::Previous)));
    assert!(matches!(Vault::verified(file.clone(), &next, Some(&next)), Err(Problem::Previous)));
    assert_eq!(fs::read(&file).unwrap(), original);
    drop(Vault::verified(file.clone(), &next, Some(&blob)).unwrap());
    assert!(matches!(Vault::verified(file.clone(), &blob, None), Err(Problem::Previous)));
    assert_eq!(Vault::verified(file, &next, None).unwrap().file("ana").unwrap().as_slice(), b"notes");
}

#[test]
fn a_child_between_fork_and_exec_cannot_keep_a_closed_vault_locked() {
    use std::{
        io::{Read as _, Write as _},
        os::{
            fd::AsRawFd as _,
            unix::{net::UnixStream, process::CommandExt as _},
        },
    };
    let dir = crate::test_dir::TestDir::new("vault-fork");
    let file = dir.join("sample.vault");
    let key = verified_key();
    let vault = Vault::verified(file.clone(), &key, None).unwrap();
    let (mut parent, child) = UnixStream::pair().unwrap();
    for socket in [&parent, &child] {
        socket.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    }
    let launch = std::thread::spawn(move || {
        let mut program = Command::new("/bin/true");
        program.env_clear();
        let fd = child.as_raw_fd();
        // SAFETY: only read and write between fork and exec. The child's
        // socket stays open until the exec completes.
        unsafe {
            program.pre_exec(move || {
                let mut byte = 1u8;
                if libc::write(fd, (&byte as *const u8).cast(), 1) != 1 || libc::read(fd, (&mut byte as *mut u8).cast(), 1) != 1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        program.status().unwrap()
    });
    parent.read_exact(&mut [0]).unwrap();
    drop(vault);
    let reopened = Vault::verified(file, &key, None);
    parent.write_all(&[1]).unwrap();
    assert!(launch.join().unwrap().success());
    reopened.expect("an unrelated child kept the vault locked");
}

#[test]
fn a_sealed_vault_opens_while_cleanup_waits() {
    with_service("vault::migration_tests::a_sealed_vault_opens_while_cleanup_waits", |dir, state, service| {
        let blob = verified_key();
        let mut next = blob.clone();
        next[17] ^= 1; // A new key for the same salt.
        for case in ["missing", "offline", "refused", "unverified", "saving"] {
            begin(format!("a cleanup that waits: {case}"));
            let file = old_store(&dir.join(case), state);
            let old = file.with_file_name("passwords-files/ana");
            let original = fs::read(&old).unwrap();
            STOP.set(Some(("Switched", false)));
            assert!(Vault::verified(file.clone(), &blob, None).is_err());
            assert!(STOP.get().is_none());
            match case {
                "missing" => state.lock().unwrap().present = false,
                "offline" => assert!(service.release_name(SERVICE).unwrap()),
                "unverified" => fs::write(&old, b"incomplete").unwrap(),
                "saving" => fs::write(old.with_extension("tmp"), b"pending").unwrap(),
                _ => state.lock().unwrap().fail_delete = true,
            }
            let unchanged = fs::read(&old).unwrap();
            let v = Vault::verified(file.clone(), &blob, None).unwrap();
            assert!(v.cleanup_pending(), "{case}");
            assert_eq!(v.file("ana").unwrap().as_slice(), b"notes");
            assert_eq!(v.data.entries[0].item.title, "sam");
            v.save().unwrap();
            drop(v);
            if case != "refused" {
                assert_eq!(fs::read(&old).unwrap(), unchanged);
            }
            if case == "unverified" {
                fs::write(&old, original).unwrap();
            }
            if case == "saving" {
                assert_eq!(fs::read(old.with_extension("tmp")).unwrap(), b"pending");
                fs::remove_file(old.with_extension("tmp")).unwrap();
            }
            if case == "offline" {
                let v = Vault::verified(file.clone(), &next, Some(&blob)).unwrap();
                assert!(v.cleanup_pending());
            }
            assert_eq!(state.lock().unwrap().deletes, 0);
            if case == "offline" {
                service.request_name(SERVICE).unwrap();
            }
            state.lock().unwrap().present = true;
            state.lock().unwrap().fail_delete = false;
            let v = Vault::verified(file, if case == "offline" { &next } else { &blob }, None).unwrap();
            assert!(!v.cleanup_pending());
            assert_eq!(v.file("ana").unwrap().as_slice(), b"notes");
            assert!(!old.exists());
            assert_eq!(state.lock().unwrap().deletes, 1);
        }
    });
}

#[test]
fn an_older_writer_cannot_replace_a_sealed_vault() {
    with_service("vault::migration_tests::an_older_writer_cannot_replace_a_sealed_vault", |dir, state, _| {
        let file = old_store(dir, state);
        let mut older = Vault::open_at(file.clone(), None).unwrap();
        let blob = verified_key();
        state.lock().unwrap().fail_delete = true;
        assert!(Vault::verified(file.clone(), &blob, None).unwrap().cleanup_pending());
        let committed = fs::read(&file).unwrap();
        assert!(committed.starts_with(b"TABV\x02"));
        older.data.next_rev += 1;
        assert!(older.save().is_err(), "the older writer replaced v2");
        assert_eq!(fs::read(&file).unwrap(), committed);
        older.keep_file("ana", b"late change").unwrap();
        let late = file.with_file_name("passwords-files/ana");
        let unchanged = fs::read(&late).unwrap();
        state.lock().unwrap().fail_delete = false;
        let mut v = Vault::verified(file.clone(), &blob, None).unwrap();
        assert_eq!(v.data.next_rev, 13);
        assert!(!v.cleanup_pending());
        assert_eq!(state.lock().unwrap().deletes, 1);
        assert_eq!(v.file("ana").unwrap().as_slice(), b"notes");
        assert_eq!(fs::read(&late).unwrap(), unchanged);
        v.reset().unwrap();
        drop(v);
        let guard = file.with_extension("tmp");
        fs::remove_dir(&guard).unwrap();
        let v = Vault::verified(file, &blob, None).unwrap();
        assert!(v.data.entries.is_empty());
        assert!(older.save().is_err());
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(guard.metadata().unwrap().permissions().mode() & 0o777, 0o700);
        assert!(fs::read_dir(guard).unwrap().next().is_none());
    });
}

#[test]
fn an_opening_that_lost_the_salt_race_cannot_replace_the_new_store() {
    use super::migrate::Problem;
    let dir = crate::test_dir::TestDir::new("salt-race");
    let file = dir.join("passwords.vault");
    let first = olo_login_key::vault_key(b"kim", olo_login_key::vault_salt(&file).unwrap());
    let last = olo_login_key::vault_key(b"kim", olo_login_key::vault_salt(&file).unwrap());
    let mut unknown = first.clone();
    unknown[0] = 2;
    assert!(matches!(Vault::verified(file.clone(), &unknown, None), Err(Problem::Newer)));
    assert!(!file.exists());
    let mut v = Vault::verified(file.clone(), &first, None).unwrap();
    let login = super::tests::login(&mut v, "sam");
    v.keep_file("notes", b"draft").unwrap();
    v.save().unwrap();
    drop(v);
    let new_store = fs::read(&file).unwrap();
    assert!(matches!(Vault::verified(file.clone(), &last, None), Err(Problem::Changed)));
    assert_eq!(fs::read(&file).unwrap(), new_store);
    let retry = olo_login_key::vault_key(b"kim", olo_login_key::vault_salt(&file).unwrap());
    let v = Vault::verified(file, &retry, None).unwrap();
    assert_eq!(v.get(&login.vault_id, &login.id).unwrap().title, login.title);
    assert_eq!(v.file("notes").unwrap().as_slice(), b"draft");
}

#[test]
fn a_save_waiting_for_rename_needs_confirmation() {
    with_service("vault::migration_tests::a_save_waiting_for_rename_needs_confirmation", |dir, state, _| {
        use super::migrate::Problem;
        let blob = verified_key();
        for case in ["complete", "cut", "older", "interrupted", "rename"] {
            begin(format!("a save waiting for its rename: {case}"));
            let file = old_store(&dir.join(case), state);
            let mut older = Vault::open_at(file.clone(), None).unwrap();
            let committed = fs::read(&file).unwrap();
            let tmp = file.with_extension("tmp");
            let kept = file.with_extension("uncommitted.tmp");
            older.data.next_rev = if case == "older" { 12 } else { 14 };
            older.data.entries[0].item.title = "ana".into();
            let mut bytes = seal(&older.key, &Zeroizing::new(serde_json::to_vec(&older.data).unwrap()));
            if case == "cut" {
                bytes.pop();
            }
            fs::write(&tmp, &bytes).unwrap();
            let searches = state.lock().unwrap().searches;
            assert!(matches!(Vault::verified(file.clone(), &blob, None), Err(Problem::AlreadyOpen)));
            assert_eq!(state.lock().unwrap().searches, searches);
            assert_eq!(fs::read(&tmp).unwrap(), bytes);
            assert_eq!(fs::read(&file).unwrap(), committed);
            assert_eq!(state.lock().unwrap().deletes, 0);
            let v = match case {
                "rename" => {
                    fs::rename(&tmp, &file).unwrap();
                    Vault::verified(file.clone(), &blob, None).unwrap()
                }
                "older" => {
                    assert!(matches!(Vault::confirmed_alone(file.clone(), &blob), Err(Problem::Changed)));
                    assert_eq!(fs::read(&kept).unwrap(), bytes);
                    assert_eq!(fs::read(&file).unwrap(), committed);
                    assert_eq!(state.lock().unwrap().deletes, 0);
                    continue;
                }
                "interrupted" => {
                    STOP.set(Some(("Exchanged", false)));
                    assert!(Vault::confirmed_alone(file.clone(), &blob).is_err());
                    assert!(STOP.get().is_none());
                    assert_eq!(fs::read(&kept).unwrap(), bytes);
                    assert_eq!(fs::read(&file).unwrap(), committed);
                    Vault::verified(file.clone(), &blob, None).unwrap()
                }
                _ => Vault::confirmed_alone(file.clone(), &blob).unwrap(),
            };
            assert_eq!(v.data.entries[0].item.title, if case == "cut" { "sam" } else { "ana" });
            assert_eq!(state.lock().unwrap().deletes, 1);
            assert!(!v.cleanup_pending());
            assert!(!kept.exists());
            drop(v);
            let sealed = fs::read(&file).unwrap();
            assert!(older.save().is_err());
            assert_eq!(fs::read(&file).unwrap(), sealed);
        }
    });
}

use crate::store::{FromStore, Job, Need, Open, OpenSource, Reply, Store};

fn worker() -> (Store, impl Fn(&Store) -> Reply) {
    let (tx, rx) = mpsc::channel();
    let store = Store::new(olo_kit::Proxy::new(move |message| {
        if let Ok(answer) = message.downcast::<FromStore>() {
            let _ = tx.send(*answer);
        }
    }));
    let next = move |store: &Store| loop {
        let response = rx.recv_timeout(HANG_GUARD).expect("waiting for the store worker");
        if response.generation == store.generation {
            break response.reply;
        }
    };
    (store, next)
}

#[test]
fn a_locked_store_waits_for_a_verified_password() {
    with_service("vault::migration_tests::a_locked_store_waits_for_a_verified_password", |_, state, _| {
        let file = super::path();
        assert!(file.starts_with(std::env::var_os("MIGRATION_CHILD").unwrap()));
        let blob = olo_login_key::vault_key(b"kim", [8; 16]);
        let mut v = Vault::verified(file.clone(), &blob, None).unwrap();
        super::tests::login(&mut v, "ana");
        v.save().unwrap();
        drop(v);
        let before = fs::read(&file).unwrap();
        let (mut store, next) = worker();
        store.connect();
        assert!(matches!(next(&store), Reply::Locked(_, Need::Password)));
        store.open(Open::Cached);
        assert!(matches!(next(&store), Reply::Locked(OpenSource::Biometric, Need::Password)));
        assert_eq!(state.lock().unwrap().searches, 0, "opening a sealed store without a password used the keyring");
        assert_eq!(fs::read(&file).unwrap(), before);

        let opened = |store: &Store, source| {
            assert!(matches!(next(store), Reply::Opened(reply) if reply.source == source));
            while !matches!(next(store), Reply::Loaded) {}
        };
        store.open(Open::Verified(blob, OpenSource::Prompt));
        opened(&store, OpenSource::Prompt);
        store.close(false);
        store.open(Open::Cached);
        opened(&store, OpenSource::Biometric);
        store.close(true);
        store.open(Open::Cached);
        assert!(matches!(next(&store), Reply::Locked(_, Need::Password)));

        let changed = olo_login_key::vault_key(b"ana", [8; 16]);
        store.open(Open::Verified(changed.clone(), OpenSource::Screen));
        assert!(matches!(next(&store), Reply::Locked(OpenSource::Screen, Need::Previous)));
        store.close(true);
        store.open(Open::Previous(Zeroizing::new("kim".into())));
        assert!(matches!(next(&store), Reply::Locked(_, Need::Password)));
        store.open(Open::Verified(changed.clone(), OpenSource::Deskbar));
        assert!(matches!(next(&store), Reply::Locked(_, Need::Previous)));
        store.open(Open::Previous(Zeroizing::new("sam".into())));
        assert!(matches!(next(&store), Reply::Locked(_, Need::Previous)));
        assert_eq!(fs::read(&file).unwrap(), before);
        store.open(Open::Previous(Zeroizing::new("kim".into())));
        opened(&store, OpenSource::Deskbar);
        store.close(true);
        store.open(Open::Verified(changed, OpenSource::Screen));
        opened(&store, OpenSource::Screen);
    });
}

#[test]
fn keeping_the_committed_vault_preserves_the_other_save() {
    with_service("vault::migration_tests::keeping_the_committed_vault_preserves_the_other_save", |dir, state, _| {
        let file = old_store(dir, state);
        let blob = verified_key();
        let mut older = Vault::open_at(file.clone(), None).unwrap();
        older.data.next_rev = 12;
        let bytes = seal(&older.key, &Zeroizing::new(serde_json::to_vec(&older.data).unwrap()));
        fs::write(file.with_extension("tmp"), &bytes).unwrap();
        assert!(matches!(Vault::confirmed_alone(file.clone(), &blob), Err(migrate::Problem::Changed)));
        let save = migrate::Kept::inspect(&file).expect("cannot choose the committed vault");
        assert!(!save.first());
        state.lock().unwrap().replaced = true;
        assert!(matches!(Vault::keep_committed(file.clone(), &blob, &save), Err(migrate::Problem::Changed)));
        assert!(!save.original.exists());
        assert_eq!(state.lock().unwrap().deletes, 0);
        state.lock().unwrap().replaced = false;
        let opened = Vault::keep_committed(file.clone(), &blob, &save).unwrap();
        assert_eq!(fs::read(save.original).unwrap(), bytes);
        assert_eq!(state.lock().unwrap().deletes, 1);
        let other = Vault::verified(save.copy.unwrap(), &blob, None).unwrap();
        assert_ne!(other.id(), opened.id());
        assert_eq!(other.data.next_rev, 12);
        assert_eq!(other.file("ana").unwrap().as_slice(), b"notes");
        assert_eq!(opened.data.next_rev, 13);
        assert_eq!(opened.file("ana").unwrap().as_slice(), b"notes");
    });
}

#[test]
fn an_interrupted_first_save_allows_a_fresh_start() {
    with_service("vault::migration_tests::an_interrupted_first_save_allows_a_fresh_start", |dir, state, _| {
        let file = dir.join("passwords.vault");
        state.lock().unwrap().present = true;
        let blob = verified_key();
        fs::write(file.with_extension("tmp"), b"incomplete").unwrap();
        assert!(matches!(Vault::confirmed_alone(file.clone(), &blob), Err(migrate::Problem::Damaged)));
        let save = migrate::Kept::inspect(&file).expect("cannot start after an interrupted first save");
        assert!(save.first() && save.copy.is_none());
        fs::write(file.with_extension("uncommitted.tmp"), b"changed").unwrap();
        assert!(matches!(Vault::keep_committed(file.clone(), &blob, &save), Err(migrate::Problem::Changed)));
        assert!(!file.exists());
        let save = migrate::Kept::inspect(&file).unwrap();
        let opened = Vault::keep_committed(file.clone(), &blob, &save).unwrap();
        assert_eq!(fs::read(save.original).unwrap(), b"changed");
        assert_eq!(state.lock().unwrap().deletes, 1, "the interrupted first save left its old key behind");
        assert!(file.is_file());
        assert!(opened.data.entries.is_empty());
        assert!(!file.with_extension("uncommitted.tmp").exists());

        let first = dir.join("empty.vault");
        fs::write(first.with_extension("tmp"), b"cut").unwrap();
        assert!(matches!(Vault::confirmed_alone(first.clone(), &blob), Err(migrate::Problem::Missing)));
        let interrupted = migrate::Kept::inspect(&first).unwrap();
        assert!(interrupted.first());
        let new = Vault::keep_committed(first.clone(), &blob, &interrupted).unwrap();
        assert!(new.data.entries.is_empty());
        assert_eq!(fs::read(interrupted.original).unwrap(), b"cut");
        assert!(!first.with_extension("uncommitted.tmp").exists());
        assert_eq!(state.lock().unwrap().deletes, 1);
    });
}

#[test]
fn a_save_in_progress_needs_a_second_answer_before_it_can_move() {
    with_service("vault::migration_tests::a_save_in_progress_needs_a_second_answer_before_it_can_move", |_, state, _| {
        let file = super::path();
        assert!(file.starts_with(std::env::var_os("MIGRATION_CHILD").unwrap()));
        assert_eq!(old_store(file.parent().unwrap(), state), file);
        let committed = fs::read(&file).unwrap();
        let tmp = file.with_extension("tmp");
        let kept = file.with_extension("uncommitted.tmp");
        fs::write(&tmp, &committed).unwrap();
        fs::write(&kept, b"other save").unwrap();
        let key = verified_key();
        let (mut store, next) = worker();
        for proceed in [false, true] {
            store.open(Open::Verified(key.clone(), OpenSource::Prompt));
            assert!(matches!(next(&store), Reply::Locked(_, Need::AlreadyOpen)));
            store.open(Open::Retry);
            assert!(matches!(next(&store), Reply::Locked(_, Need::Confirm)));
            assert_eq!(fs::read(&tmp).unwrap(), committed);
            assert_eq!(fs::read(&file).unwrap(), committed);
            assert_eq!(state.lock().unwrap().deletes, 0);
            store.open(Open::Confirm);
            if !proceed {
                assert!(matches!(next(&store), Reply::Locked(_, Need::Exchange)));
                assert_eq!(fs::read(&tmp).unwrap(), committed);
                assert_eq!(fs::read(&kept).unwrap(), b"other save");
                assert_eq!(fs::read(&file).unwrap(), committed);
                fs::remove_file(&kept).unwrap();
                state.lock().unwrap().fail_delete = true;
            }
        }
        assert!(matches!(next(&store), Reply::Opened(reply) if reply.pending));
        while !matches!(next(&store), Reply::Loaded) {}
        assert!(tmp.is_dir());
        assert!(file.is_file());
        state.lock().unwrap().fail_delete = false;
        store.send(Job::Cleanup);
        assert!(matches!(next(&store), Reply::Cleanup(false)));
        assert_eq!(state.lock().unwrap().deletes, 1);
        store.close(true);
        store.open(Open::Verified(key, OpenSource::Prompt));
        assert!(matches!(next(&store), Reply::Opened(reply) if !reply.pending));
        while !matches!(next(&store), Reply::Loaded) {}
    });
}

#[test]
fn a_newer_vault_is_not_reported_as_damaged() {
    with_service("vault::migration_tests::a_newer_vault_is_not_reported_as_damaged", |_, _, _| {
        let file = super::path();
        assert!(file.starts_with(std::env::var_os("MIGRATION_CHILD").unwrap()));
        let (mut store, next) = worker();
        let key = verified_key();
        for bytes in [b"TABV\x03".as_slice(), b"cut"] {
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(&file, bytes).unwrap();
            store.open(Open::Verified(key.clone(), OpenSource::Prompt));
            let reply = next(&store);
            if bytes == b"cut" {
                assert!(matches!(reply, Reply::Locked(_, Need::Damaged)));
            } else {
                assert!(matches!(reply, Reply::Locked(_, Need::Newer)), "a newer vault was called damaged");
            }
            assert_eq!(fs::read(&file).unwrap(), bytes);
        }
    });
}

#[test]
fn a_lock_protects_a_changed_editor_until_the_next_verified_open() {
    with_service("vault::migration_tests::a_lock_protects_a_changed_editor_until_the_next_verified_open", |_, _, _| {
        use crate::edit::Editor;
        let blob = verified_key();
        let mut editor = Editor::new_item(onepassword::ItemCategory::Login, String::new(), None);
        editor.title = "Maps".to_owned();
        editor.fields[1].value = "unfinished".to_owned();
        editor.fields[1].reveal = true;
        let (mut store, next) = worker();
        let open = |store: &mut Store| {
            store.open(Open::Verified(blob.clone(), OpenSource::Prompt));
            let mut draft = None;
            loop {
                match next(store) {
                    Reply::Draft(editor) => draft = Some(editor),
                    Reply::Loaded => return draft,
                    Reply::Locked(..) => panic!("the verified open failed"),
                    _ => (),
                }
            }
        };
        assert!(open(&mut store).is_none());
        store.close_with_draft(true, Some(Box::new(editor)));
        store.open(Open::Cached);
        assert!(matches!(next(&store), Reply::Locked(OpenSource::Biometric, Need::Password)));
        // The next lock arrives before the UI takes the first reply.
        assert!(open(&mut store).is_some(), "File Lock dropped the draft");
        store.close(false);
        let restored = open(&mut store).expect("a second lock lost the draft");
        assert!(restored.title == "Maps" && restored.fields[1].value == "unfinished");
        assert!(!restored.fields[1].reveal);
        store.send(crate::store::Job::DraftTaken);
        store.close(false);
        assert!(open(&mut store).is_none(), "a discarded edit returned");

        // A different vault under the same login must not inherit an edit.
        store.close_with_draft(true, Some(restored));
        store.open(Open::Cached);
        assert!(matches!(next(&store), Reply::Locked(OpenSource::Biometric, Need::Password)));
        let file = super::path();
        fs::rename(&file, file.with_extension("saved")).unwrap();
        assert!(open(&mut store).is_none(), "a replacement store received the old draft");
    });
}

/// (An upgrade with an editor open: its draft was written by an older
/// Passwords, which had the vault by its place in the list and its id beside
/// the edit, each website as three values, and nothing of what came since.)
#[test]
fn a_draft_an_older_passwords_wrote_still_opens() {
    with_service("vault::migration_tests::a_draft_an_older_passwords_wrote_still_opens", |_, _, _| {
        use onepassword::{ItemCategory, ItemField, ItemFieldType, Website};
        let blob = verified_key();
        let v = Vault::verified(super::path(), &blob, None).unwrap();
        let base = onepassword::Item {
            websites: vec![Website { url: "https://bank.example".into(), label: "website".into(), autofill_behavior: onepassword::AutofillBehavior::ExactDomain }],
            ..crate::test_app::item("bank", ItemCategory::Login, vec![ItemField::new("password", "password", ItemFieldType::Concealed, "first")])
        };
        // (Its vault chosen in the editor: not the one it is saved in.)
        let older = serde_json::json!(["chosen", {
            "base": base, "base_vault": 0, "category": "Login", "vault": 1, "title": "typed",
            "fields": [{"id": "password", "section": null, "label": "password", "kind": "Concealed", "value": "second", "address": {"street": "", "city": "", "country": "", "zip": "", "state": ""}}],
            "sections": [], "websites": [["https://bank.example", "website", "ExactDomain"]], "notes": "", "tags": "", "key_import": null,
        }]);
        let ciphertext = sealed::encrypt(&v.key, &super::draft::Draft::purpose(&v.id(), 1), older.to_string().as_bytes());
        let editor = super::draft::Draft { id: v.id(), generation: 1, ciphertext }.restore(&v, 2).expect("the older draft");
        let mut typed = onepassword::Item { title: "typed".into(), vault_id: "chosen".into(), ..base };
        typed.fields[0].value = "second".into();
        assert_eq!(editor.to_item(), typed);
    });
}

/// (Fault: a send that ended while Passwords was locked gave a vault made
/// here its id in 1Password, and the draft in it, opened again, knew only
/// the one before: it was added to another vault.)
#[test]
fn a_draft_kept_over_a_lock_is_in_its_vault_by_the_id_1password_gave_it() {
    with_service("vault::migration_tests::a_draft_kept_over_a_lock_is_in_its_vault_by_the_id_1password_gave_it", |_, _, _| {
        let blob = verified_key();
        let work = Vault::verified(super::path(), &blob, None).unwrap().create_vault("Work", "").unwrap();
        let (mut store, next) = worker();
        let open = |store: &mut Store| {
            store.open(Open::Verified(blob.clone(), OpenSource::Prompt));
            let mut draft = None;
            loop {
                match next(store) {
                    Reply::Draft(editor) => draft = Some(editor),
                    Reply::Loaded => return draft,
                    Reply::Locked(..) => panic!("the verified open failed"),
                    _ => (),
                }
            }
        };
        assert!(open(&mut store).is_none());
        let editor = crate::edit::Editor::new_item(onepassword::ItemCategory::Login, work.id.clone(), Some("typed".into()));
        store.close_with_draft(true, Some(Box::new(editor)));
        store.open(Open::Cached);
        assert!(matches!(next(&store), Reply::Locked(OpenSource::Biometric, Need::Password)));
        let receipt = Vault::verified(super::path(), &blob, None).unwrap().prepare_send().unwrap().unwrap();
        let made = onepassword::VaultOverview { id: "made".into(), ..work.clone() };
        receipt.write(&[Change::VaultMade { account: "account".into(), local: work.id, vault: made, title: "Work".into(), description: String::new() }]).unwrap();
        // (Locked again before the app has taken it: the same the next time.)
        for _ in 0..2 {
            assert_eq!(open(&mut store).expect("the draft").vault_id, "made");
            store.close(false);
        }
    });
}

#[test]
fn a_reload_preserves_only_a_verified_open_and_its_draft() {
    with_service("vault::migration_tests::a_reload_preserves_only_a_verified_open_and_its_draft", |_, _, _| {
        let key = verified_key();
        let (mut store, next) = worker();
        store.open(Open::Verified(key.clone(), OpenSource::Prompt));
        loop {
            match next(&store) {
                Reply::Loaded => break,
                Reply::Locked(..) => panic!("initial open failed"),
                _ => (),
            }
        }
        let mut editor = crate::edit::Editor::new_item(onepassword::ItemCategory::Login, String::new(), None);
        editor.title = "Maps".to_owned();
        editor.fields[1].value = "unfinished".to_owned();
        let carry = |mut store: Store, draft| {
            use crate::reload::Resume;
            use olo_protocol::passwords_link::{Role, reload::Exchange};
            store.close_with_draft(false, draft);
            let held = store.carry().recv_timeout(HANG_GUARD).expect("worker did not hand off the closed store");
            let x = Exchange { login: [7; 16], serial: 9, old: 3, new: 4, server: std::process::id() as i32, replacing: Role::Server };
            let last_use = std::time::Instant::now();
            let saved = Resume { held, manual: false, last_use };
            let fd = saved.record(x).unwrap();
            drop(store);
            let restored = Resume::read(x, fd).unwrap();
            assert!(restored.last_use <= last_use, "reload reset the idle clock");
            restored.held
        };
        let held = carry(store, Some(Box::new(editor)));
        assert!(held.open, "the replacement lost an open vault");
        let (mut replacement, next) = worker();
        replacement.resume(held);
        replacement.open(Open::Reload);
        let mut drafts = Vec::new();
        loop {
            match next(&replacement) {
                Reply::Loaded => break,
                Reply::Locked(..) => panic!("the replacement lost an open vault"),
                Reply::Draft(e) => drafts.push(e),
                _ => (),
            }
        }
        assert_eq!(drafts.len(), 1);
        assert_eq!(drafts[0].fields[1].value, "unfinished");
        replacement.send(crate::store::Job::DraftTaken);
        replacement.close(false);
        let locked = carry(replacement, None);
        assert!(!locked.open && locked.cached.is_some() && locked.draft.is_none(), "reload undid an idle lock or repeated the edit");
        let (mut last, next) = worker();
        last.resume(locked);
        last.open(Open::Cached);
        assert!(matches!(next(&last), Reply::Opened(_)));
        last.close(true);
        let forgotten = carry(last, None);
        assert!(!forgotten.open && forgotten.cached.is_none(), "File Lock left an opening key behind");
    });
}

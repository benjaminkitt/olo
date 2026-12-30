//! Where backups go and the key that opens them: a store made from the
//! settings (with their speed limits), the key from the login keyring.

use std::{
    path::PathBuf,
    sync::{Arc, atomic::AtomicBool},
};

use olo_diskbackup::{Key, Limit, LocalStore, Store, Throttled};
use olo_protocol::diskbackup::{Settings, Target};
use olo_system::secrets;

/// The speed limits every store paces itself by, changed live; and what
/// stops a store waiting for the network (the service's Stop: it waits as
/// long as it takes; None, a short while).
pub struct Limits {
    pub up: Arc<Limit>,
    pub down: Arc<Limit>,
    pub stop: Option<Arc<AtomicBool>>,
}

impl Limits {
    pub fn new() -> Limits {
        Limits { up: Arc::new(Limit::default()), down: Arc::new(Limit::default()), stop: None }
    }

    /// As `settings` say now.
    pub fn follow(&self, s: &Settings) {
        self.up.set(s.upload_kbs * 1000);
        self.down.set(s.download_kbs * 1000);
    }
}

/// The store `target` names, paced by `limits`.
pub fn store(target: &Target, limits: &Limits) -> Result<Arc<dyn Store>, String> {
    match target {
        Target::None => Err(olo_kit::words::en("not set up yet").into()),
        Target::Folder { path } => {
            let path = expand(path);
            if !path.is_dir() {
                return Err(olo_kit::en!("{} isn't there (a disk not plugged in?)", path.display()));
            }
            Ok(Arc::new(Throttled { inner: LocalStore::new(path), up: limits.up.clone(), down: limits.down.clone() }))
        }
        Target::GoogleDrive { account, folder } => {
            let g = google_for(account)?;
            Ok(Arc::new(
                olo_diskbackup::drive::Drive::new(g.client, g.refresh_token, account.clone(), folder.clone(), limits.up.clone(), limits.down.clone(), endpoints()).stopped_by(limits.stop.clone()),
            ))
        }
    }
}

/// DiskBackup's sign-in to Google Drive: the person's own OAuth client,
/// and the refresh token it was given.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Google {
    pub client: olo_diskbackup::oauth::Client,
    pub refresh_token: String,
}

/// Google's addresses (`OLO_DISKBACKUP_GOOGLE_API`: a test's own Google,
/// its `/auth`, `/token` and APIs).
pub fn endpoints() -> olo_diskbackup::oauth::Endpoints {
    match std::env::var("OLO_DISKBACKUP_GOOGLE_API") {
        Ok(base) => olo_diskbackup::oauth::Endpoints { auth: format!("{base}/auth"), token: format!("{base}/token"), api: base },
        Err(_) => Default::default(),
    }
}

/// The sign-in, from the login keyring (`OLO_DISKBACKUP_GOOGLE`: JSON,
/// for tests).
pub fn google() -> Result<Google, String> {
    let text = match std::env::var("OLO_DISKBACKUP_GOOGLE") {
        Ok(t) => t.into_bytes(),
        Err(_) => match secrets::lookup(secrets::DISKBACKUP_GOOGLE.attributes) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => return Err(olo_kit::words::en("DiskBackup isn't signed in to Google Drive on this computer: set it up again (Back Up To ▸ Google Drive…)").into()),
            Err(e) => return Err(olo_kit::en!("the keyring can't be read: {}", e)),
        },
    };
    let g: Google = serde_json::from_slice(&text).map_err(|_| "DiskBackup's Google sign-in in the keyring is damaged: set it up again".to_string())?;
    // (Disconnected: the client kept, to connect again with.)
    if g.refresh_token.is_empty() {
        return Err(olo_kit::words::en("DiskBackup is disconnected from Google Drive on this computer: connect it again (Connect Google Drive…)").into());
    }
    Ok(g)
}

/// What signs DiskBackup in to `account`'s Drive: the account's own app,
/// where the account is connected to Olo (Preferences ▸ Integrations ▸
/// Google, `olo_google::accounts`: the one sign-in Mail and Calendar use
/// too); else DiskBackup's own sign-in from before ([`google`]). (Tests,
/// `OLO_DISKBACKUP_GOOGLE`: theirs.) Blocks (the keyring).
pub fn google_for(account: &str) -> Result<Google, String> {
    if std::env::var_os("OLO_DISKBACKUP_GOOGLE").is_none()
        && let Some(s) = olo_google::accounts::secret(account).filter(|s| !s.refresh_token.is_empty())
    {
        return Ok(Google { client: s.client, refresh_token: s.refresh_token });
    }
    google()
}

/// Disconnected: DiskBackup's sign-in to Google Drive forgotten on this
/// computer (the refresh token gone from the keyring; the client kept, to
/// connect again). Google isn't asked to revoke it: that would sign out
/// every computer using the same client.
pub fn forget_google() -> Result<(), String> {
    if std::env::var_os("OLO_DISKBACKUP_GOOGLE").is_some() {
        return Ok(());
    }
    match google() {
        Ok(mut g) => {
            g.refresh_token.clear();
            keep_google(&g)
        }
        Err(_) => Ok(()),
    }
}

/// Erase All Backups on Google Drive: its backups' folder deleted whole
/// (one request, however many files: Ben, 2026-11-08: "can we just have it
/// delete the olo backup folder in gdrive then re-create it so it's
/// empty? wouldn't that be much quicker?"), and made again, empty; the
/// target with the new folder.
pub fn erase_drive(account: &str, folder: &str) -> Result<Target, String> {
    let g = google_for(account)?;
    let d = olo_diskbackup::drive::Drive::new(g.client.clone(), g.refresh_token.clone(), account.to_owned(), folder.to_owned(), Arc::default(), Arc::default(), endpoints());
    d.delete_folder().map_err(|e| e.to_string())?;
    let folder = olo_diskbackup::drive::Drive::folder(&g.client, &g.refresh_token, &endpoints())?;
    Ok(Target::GoogleDrive { account: account.to_owned(), folder })
}

/// The backups' folder in `account`'s Google Drive as it is now, if it's
/// another than `folder` (another computer erased them all: a new
/// folder, by the same name).
pub fn drive_folder_moved(account: &str, folder: &str) -> Option<String> {
    let g = google_for(account).ok()?;
    olo_diskbackup::drive::Drive::find_folder(&g.client, &g.refresh_token, &endpoints()).ok().flatten().filter(|f| f != folder)
}

/// Where backups go, as it is now (`look_at`).
pub use olo_diskbackup::host::Where;

/// `t` looked at: a folder's disk, or Google asked whose Drive it is (the
/// sign-in checked). Blocks: a share gone away, Google slow to answer.
pub fn look_at(t: &Target) -> Result<Where, String> {
    match t {
        Target::None => Err(olo_kit::words::en("not set up yet").into()),
        Target::Folder { path } => {
            use std::os::unix::ffi::OsStrExt;
            let p = expand(path);
            if !p.is_dir() {
                return Err(olo_kit::en!("{} isn't there (a disk not plugged in?)", p.display()));
            }
            let c = std::ffi::CString::new(p.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
            // SAFETY: a valid path, and a struct statvfs fills.
            let mut v: libc::statvfs = unsafe { std::mem::zeroed() };
            if unsafe { libc::statvfs(c.as_ptr(), &mut v) } != 0 {
                return Err(std::io::Error::last_os_error().to_string());
            }
            let unit = v.f_frsize;
            Ok(Where::Disk { free: v.f_bavail * unit, total: v.f_blocks * unit })
        }
        Target::GoogleDrive { account, folder } => {
            let g = google_for(account)?;
            let d = olo_diskbackup::drive::Drive::new(g.client, g.refresh_token, account.clone(), folder.clone(), Arc::default(), Arc::default(), endpoints());
            d.about().map(Where::Drive).map_err(|e| e.to_string())
        }
    }
}

/// Keep the sign-in in the login keyring.
pub fn keep_google(g: &Google) -> Result<(), String> {
    if std::env::var_os("OLO_DISKBACKUP_GOOGLE").is_some() {
        return Ok(());
    }
    let json = serde_json::to_vec(g).unwrap_or_default();
    secrets::store(secrets::DISKBACKUP_GOOGLE.label, secrets::DISKBACKUP_GOOGLE.attributes, &json).map_err(|e| olo_kit::en!("the keyring can't keep it: {}", e))
}

/// The OAuth client's item in Passwords (so another computer signs in
/// without making one again).
pub const CLIENT_TITLE: &str = "DiskBackup Google Client";

/// The client kept in Passwords, if one is (Passwords started, unlocked
/// if it asks). Blocks.
pub fn client_in_passwords() -> Result<Option<olo_diskbackup::oauth::Client>, String> {
    let request = olo_keychain::Request::Secrets { title: CLIENT_TITLE.into() };
    match passwords(&request)? {
        olo_keychain::Response::Secrets { ref values } => Ok(values.iter().find_map(|v| serde_json::from_str(v).ok())),
        ref other => Err(format!("Passwords answered {other:?}")),
    }
}

/// Keep the client in Passwords.
pub fn keep_client(client: &olo_diskbackup::oauth::Client) -> Result<(), String> {
    let request = olo_keychain::Request::KeepSecret {
        title: CLIENT_TITLE.into(),
        secret: serde_json::to_string(client).unwrap_or_default(),
        note: "DiskBackup's own sign-in to Google Drive (a Desktop app OAuth client in your Google Cloud project). On another computer, DiskBackup signs in with it, without making another.".into(),
    };
    match passwords(&request)? {
        olo_keychain::Response::Saved { .. } => Ok(()),
        ref other => Err(format!("Passwords answered {other:?}")),
    }
}

/// A shared lock on `repo` (to restore from it), waiting while it's being
/// tidied (`waiting` told why) until `cancel`.
pub fn lock_to_read(repo: &olo_diskbackup::Repo, cancel: &std::sync::atomic::AtomicBool, waiting: impl Fn(&str)) -> Result<olo_diskbackup::Lock, olo_diskbackup::Error> {
    loop {
        match repo.lock(false) {
            Err(olo_diskbackup::Error::Busy(why)) => {
                waiting(&why);
                for _ in 0..20 {
                    if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                        return Err(olo_diskbackup::Error::Cancelled);
                    }
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
            }
            r => return r,
        }
    }
}

/// `f` with `repo`; once more with its index read again if it fails (the
/// backup tidied since it was opened: what moved, found where it went).
pub fn retrying<T>(repo: &std::sync::RwLock<olo_diskbackup::Repo>, f: impl Fn(&olo_diskbackup::Repo) -> olo_diskbackup::Result<T>) -> Result<T, String> {
    fn poisoned<E>(_: E) -> String {
        olo_kit::words::en("the backup isn't open").into()
    }
    match f(&*repo.read().map_err(poisoned)?) {
        Ok(t) => return Ok(t),
        Err(olo_diskbackup::Error::Cancelled) => return Err(olo_diskbackup::Error::Cancelled.to_string()),
        Err(_) => {}
    }
    repo.write().map_err(poisoned)?.refresh().map_err(|e| e.to_string())?;
    f(&*repo.read().map_err(poisoned)?).map_err(|e| e.to_string())
}

/// `~/…` as the home folder.
pub fn expand(p: &str) -> PathBuf {
    match p.strip_prefix('~') {
        Some(rest) => PathBuf::from(format!("{}{rest}", home().display())),
        None => PathBuf::from(p),
    }
}

pub fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"))
}

/// Where what's kept locally goes (the index's copies).
pub fn cache() -> PathBuf {
    olo_xdg::cache_dir().join("diskbackup")
}

/// The key, from the login keyring (where the service finds it with no
/// one there), or `OLO_DISKBACKUP_KEY` (tests).
pub fn key() -> Result<Key, String> {
    if let Ok(hex) = std::env::var("OLO_DISKBACKUP_KEY") {
        return Key::from_hex(&hex).ok_or_else(|| "OLO_DISKBACKUP_KEY isn't a key".into());
    }
    match secrets::lookup(secrets::DISKBACKUP_KEY.attributes) {
        Ok(Some(bytes)) => Key::from_hex(&String::from_utf8_lossy(&bytes)).ok_or_else(|| olo_kit::words::en("the key in the keyring is damaged").into()),
        Ok(None) => Err(olo_kit::words::en("the key isn't in this computer's keyring: set DiskBackup up again, or put its key back from Passwords").into()),
        Err(e) => Err(olo_kit::en!("the keyring can't be read: {}", e)),
    }
}

/// Setup needs to distinguish a missing key from one we can't read.
/// An ambiguous match must not be replaced.
pub fn setup_key() -> Result<Option<Key>, String> {
    if let Some(value) = std::env::var_os("OLO_DISKBACKUP_KEY") {
        return value.to_str().and_then(Key::from_hex).map(Some).ok_or_else(|| "OLO_DISKBACKUP_KEY isn’t a key.".into());
    }
    let value = secrets::find(secrets::DISKBACKUP_KEY.attributes).map_err(|e| olo_kit::tr!("The keyring couldn’t be read ({}).", olo_kit::words::of_said(secrets::trouble(&e))))?;
    value.map(|bytes| Key::from_hex(&String::from_utf8_lossy(&bytes)).ok_or_else(|| olo_kit::tr!("Its key is damaged.").to_owned())).transpose()
}

pub fn lock_setup(file: &std::fs::File) -> Result<(), String> {
    file.try_lock().map_err(|e| match e {
        std::fs::TryLockError::WouldBlock => olo_kit::tr!("DiskBackup is already setting up a backup. Try again when it finishes.").to_owned(),
        std::fs::TryLockError::Error(e) => e.to_string(),
    })
}

/// Every destination uses the same keyring item. Serialize the short
/// read and write even when two different folders are being set up.
pub fn keep_key(key: &Key, before: Option<&Key>) -> Result<(), String> {
    use std::os::unix::fs::OpenOptionsExt;

    if std::env::var_os("OLO_DISKBACKUP_KEY").is_some() {
        return Ok(());
    }
    let path = olo_protocol::diskbackup::socket().with_extension("setup-key.lock");
    let lock = std::fs::OpenOptions::new().write(true).create(true).truncate(false).mode(0o600).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path).map_err(|e| e.to_string())?;
    lock_setup(&lock)?;
    let expected = before.map(Key::to_hex);
    secrets::put(secrets::DISKBACKUP_KEY.label, secrets::DISKBACKUP_KEY.attributes, expected.as_deref().map(str::as_bytes), key.to_hex().as_bytes())
        .map_err(|e| olo_kit::tr!("Couldn’t keep the key in the login keyring: {}", olo_kit::words::of_said(secrets::trouble(&e))))
}

/// The key's item in Passwords.
pub const KEY_TITLE: &str = "DiskBackup Key";

/// The keys Passwords keeps for DiskBackup (one a backup set up anywhere),
/// asked for once Passwords is unlocked (started if it isn't running).
/// Blocks.
pub fn keys_in_passwords() -> Result<Vec<Key>, String> {
    let request = olo_keychain::Request::Secrets { title: KEY_TITLE.into() };
    match passwords(&request)? {
        olo_keychain::Response::Secrets { ref values } => Ok(values.iter().filter_map(|v| Key::from_hex(v)).collect()),
        ref other => Err(format!("Passwords answered {other:?}")),
    }
}

/// `request` to Passwords, starting it first if it isn't running.
pub fn passwords(request: &olo_keychain::Request) -> Result<olo_keychain::Response, String> {
    let mut started = false;
    loop {
        match olo_keychain::call(request) {
            Ok(olo_keychain::Response::Error { ref message }) => return Err(message.clone()),
            Ok(r) => return Ok(r),
            Err(olo_keychain::CallError::NotRunning) if !started => {
                started = true;
                let _ = olo_xdg::spawn_detached("olo-passwords");
                for _ in 0..50 {
                    std::thread::sleep(std::time::Duration::from_millis(200));
                    if olo_keychain::socket_path().exists() {
                        break;
                    }
                }
            }
            Err(e) => return Err(e.to_string()),
        }
    }
}

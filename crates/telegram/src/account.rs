//! What Olo keeps for Telegram. In the login keyring: the API ID and hash
//! the person registered (Preferences ▸ Integrations ▸ Telegram), and
//! the session's secrets, its home datacenter and the authorization keys
//! (whoever has those is signed in as them). On disk, in a folder only
//! they can read (`dir()`, Olo's cache): what isn't secret but is costly
//! to fetch again, the peers' access hashes and the update state, and
//! the cached chats, messages and media. Signing out clears both.
//!
//! `OLO_TELEGRAM_SECRETS=DIR` keeps the secrets as files in DIR instead
//! of the keyring: for tests, which never touch the person's keyring.
//! All of it blocks (the keyring is a D-Bus call): call it off the UI
//! thread.

use olo_sync::{Mutex, MutexGuard};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use grammers_session::{
    BoxFuture, Session, SessionData,
    types::{ChannelState, DcOption, PeerId, PeerInfo, UpdateState, UpdatesState},
};
use serde::{Deserialize, Serialize};

/// The API ID and hash a client signs in with (my.telegram.org).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Api {
    pub id: i32,
    pub hash: String,
}

// (Kept with every other secret of Olo's, which Backup takes along.)
const API: &[(&str, &str)] = olo_system::secrets::TELEGRAM_API.attributes;
const SESSION: &[(&str, &str)] = olo_system::secrets::TELEGRAM_SESSION.attributes;

fn secrets_dir() -> Option<PathBuf> {
    std::env::var_os("OLO_TELEGRAM_SECRETS").map(PathBuf::from)
}

fn kind_of(attrs: &[(&str, &str)]) -> &'static str {
    if attrs == API { "api" } else { "session" }
}

fn lookup(attrs: &[(&str, &str)]) -> Result<Option<Vec<u8>>, String> {
    if let Some(dir) = secrets_dir() {
        return match std::fs::read(dir.join(kind_of(attrs))) {
            Ok(b) => Ok(Some(b)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.to_string()),
        };
    }
    olo_system::secrets::lookup(attrs).map_err(|e| e.to_string())
}

fn store(label: &str, attrs: &[(&str, &str)], secret: &[u8]) -> Result<(), String> {
    if let Some(dir) = secrets_dir() {
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        return private_write(&dir.join(kind_of(attrs)), secret).map_err(|e| e.to_string());
    }
    olo_system::secrets::store(label, attrs, secret).map_err(|e| e.to_string())
}

fn delete(attrs: &[(&str, &str)]) -> Result<(), String> {
    if let Some(dir) = secrets_dir() {
        let _ = std::fs::remove_file(dir.join(kind_of(attrs)));
        return Ok(());
    }
    olo_system::secrets::delete(attrs).map(|_| ()).map_err(|e| e.to_string())
}

/// The API ID and hash kept, if any.
pub fn api() -> Result<Option<Api>, String> {
    Ok(lookup(API)?.and_then(|b| serde_json::from_slice(&b).ok()))
}

pub fn save_api(api: &Api) -> Result<(), String> {
    store(olo_system::secrets::TELEGRAM_API.label, API, &serde_json::to_vec(api).unwrap_or_default())
}

/// Forget the API ID and hash.
pub fn forget_api() -> Result<(), String> {
    delete(API)
}

/// The part of a session kept in the keyring.
#[derive(Serialize, Deserialize)]
struct Secret {
    home_dc: i32,
    dc_options: Vec<DcOption>,
    /// Who it is signed in as, to show without asking Telegram.
    me: Option<crate::model::Me>,
}

/// The part kept on disk.
#[derive(Serialize, Deserialize, Default)]
struct Cached {
    peers: Vec<PeerInfo>,
    updates: UpdatesState,
}

/// Where Olo keeps Telegram's cache: chats, messages, pictures, peers.
pub fn dir() -> PathBuf {
    std::env::var_os("OLO_TELEGRAM_CACHE").map(PathBuf::from).unwrap_or_else(|| olo_xdg::cache_dir().join("telegram"))
}

/// `dir()`, made, readable only by its owner.
pub fn private_dir() -> std::io::Result<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let d = dir();
    std::fs::create_dir_all(&d)?;
    std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700))?;
    Ok(d)
}

/// Write `bytes` to `path` (whole or not at all), readable only by its
/// owner.
pub fn private_write(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    let tmp = path.with_extension("saving");
    let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
    f.write_all(bytes)?;
    f.sync_data()?;
    std::fs::rename(&tmp, path)
}

/// Whether a session is kept (someone is signed in), and as whom.
pub fn signed_in() -> Result<Option<crate::model::Me>, String> {
    Ok(lookup(SESSION)?.and_then(|b| serde_json::from_slice::<Secret>(&b).ok()).map(|s| s.me.unwrap_or_default()))
}

/// Forget the session and everything cached for it.
pub fn forget_session() -> Result<(), String> {
    Store::fresh().forget()
}

#[derive(Debug)]
pub struct Poisoned;

impl std::fmt::Display for Poisoned {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the session's lock is poisoned")
    }
}

impl std::error::Error for Poisoned {}

/// grammers' session, kept as Olo keeps it: in memory while signed in,
/// its secrets saved to the keyring as they change and the rest to disk
/// now and then (`save`).
pub struct Store {
    data: Mutex<SessionData>,
    /// The cache folder this login opened. Hold it until the last
    /// worker finishes, so its inode cannot be reused at the same path.
    folder: Mutex<Option<std::fs::File>>,
    /// The secrets changed since they were saved.
    secret_dirty: AtomicBool,
    /// The cached part changed since it was saved.
    cache_dirty: AtomicBool,
    me: Mutex<Option<crate::model::Me>>,
}

impl Store {
    /// A session with nothing in it (for signing in).
    pub fn fresh() -> Arc<Store> {
        Arc::new(Store { data: Mutex::new(SessionData::default()), folder: Mutex::new(None), secret_dirty: AtomicBool::new(false), cache_dirty: AtomicBool::new(false), me: Mutex::new(None) })
    }

    /// Serialize a cache read or publication with sign-out, including
    /// sign-out in Preferences. Reopen for each lock. A cloned file
    /// descriptor would share the lock with the saved folder handle.
    pub(crate) fn hold_cache(&self) -> Result<std::fs::File, String> {
        use std::os::unix::fs::MetadataExt;
        use std::time::{Duration, Instant};
        let same = |a: &std::fs::Metadata, b: &std::fs::Metadata| a.dev() == b.dev() && a.ino() == b.ino();
        let folder = {
            let mut pin = self.folder.lock().unwrap();
            if pin.is_none() {
                *pin = Some(std::fs::File::open(private_dir().map_err(|e| e.to_string())?).map_err(|e| e.to_string())?);
            }
            pin.as_ref().unwrap().metadata().map_err(|e| e.to_string())?
        };
        let file = std::fs::File::open(dir()).map_err(|e| e.to_string())?;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match file.try_lock() {
                Ok(()) => break,
                Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
                Err(e) => return Err(e.to_string()),
            }
        }
        if !same(&folder, &file.metadata().map_err(|e| e.to_string())?) || !same(&folder, &std::fs::metadata(dir()).map_err(|e| e.to_string())?) {
            return Err("Telegram’s cache folder changed.".into());
        }
        Ok(file)
    }

    pub(crate) fn forget(&self) -> Result<(), String> {
        let _held = self.hold_cache()?;
        delete(SESSION)?;
        std::fs::remove_dir_all(dir()).map_err(|e| e.to_string())
    }

    /// The kept session, if someone is signed in.
    pub fn load() -> Result<Option<Arc<Store>>, String> {
        if !dir().try_exists().map_err(|e| e.to_string())? && lookup(SESSION)?.is_none() {
            return Ok(None);
        }
        let session = Self::fresh();
        let _held = session.hold_cache()?;
        let Some(bytes) = lookup(SESSION)? else { return Ok(None) };
        let secret: Secret = serde_json::from_slice(&bytes).map_err(|e| format!("the kept session couldn’t be read ({e})"))?;
        let cached: Cached = std::fs::read(dir().join("session.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        let mut data = SessionData { home_dc: secret.home_dc, ..SessionData::default() };
        for o in secret.dc_options {
            data.dc_options.insert(o.id, o);
        }
        data.peer_infos = cached.peers.into_iter().map(|p| (p.id(), p)).collect::<HashMap<_, _>>();
        data.updates_state = cached.updates;
        *session.data().map_err(|e| e.to_string())? = data;
        *session.me.lock().unwrap() = secret.me;
        Ok(Some(session))
    }

    fn data(&self) -> Result<MutexGuard<'_, SessionData>, Poisoned> {
        self.data.lock().map_err(|_| Poisoned)
    }

    /// Who it's signed in as (kept with the secrets).
    pub fn set_me(&self, me: crate::model::Me) {
        let mut m = self.me.lock().unwrap();
        if m.as_ref() != Some(&me) {
            *m = Some(me);
            self.secret_dirty.store(true, Ordering::Relaxed);
        }
    }

    pub fn me(&self) -> Option<crate::model::Me> {
        self.me.lock().unwrap().clone()
    }

    /// Save changed secrets to the keyring and the rest to disk.
    /// Signing in requests both writes, even on a clean session.
    pub fn save(&self, always: bool) -> Result<(), String> {
        fn save_part(dirty: &AtomicBool, write: impl FnOnce() -> Result<(), String>) -> Result<(), String> {
            // Claim this change before taking the snapshot. An edit during
            // the write sets the flag again, even when this save succeeds.
            if !dirty.swap(false, Ordering::Relaxed) {
                return Ok(());
            }
            write().inspect_err(|_| dirty.store(true, Ordering::Relaxed))
        }

        if always {
            // The first write can fail before we reach the second.
            self.secret_dirty.store(true, Ordering::Relaxed);
            self.cache_dirty.store(true, Ordering::Relaxed);
        } else if !self.secret_dirty.load(Ordering::Relaxed) && !self.cache_dirty.load(Ordering::Relaxed) {
            return Ok(());
        }
        let _held = self.hold_cache()?;
        save_part(&self.secret_dirty, || {
            let data = self.data().map_err(|e| e.to_string())?;
            let secret = Secret { home_dc: data.home_dc, dc_options: data.dc_options.values().cloned().collect(), me: self.me() };
            drop(data);
            let bytes = serde_json::to_vec(&secret).map_err(|e| e.to_string())?;
            store(olo_system::secrets::TELEGRAM_SESSION.label, SESSION, &bytes)
        })?;
        save_part(&self.cache_dirty, || {
            let data = self.data().map_err(|e| e.to_string())?;
            let cached = Cached { peers: data.peer_infos.values().cloned().collect(), updates: data.updates_state.clone() };
            drop(data);
            let bytes = serde_json::to_vec(&cached).map_err(|e| e.to_string())?;
            private_write(&dir().join("session.json"), &bytes).map_err(|e| e.to_string())
        })
    }

    /// Whether the account itself is among the peers kept (grammers needs
    /// it to start the updates from now rather than catch up).
    pub fn knows_self(&self) -> bool {
        self.data().is_ok_and(|d| d.peer_infos.values().any(|p| matches!(p, PeerInfo::User { is_self: Some(true), .. })))
    }

    /// When the updates were last caught up to (Unix seconds; 0: never).
    pub fn updates_date(&self) -> i64 {
        self.data().map_or(0, |d| i64::from(d.updates_state.date))
    }

    /// What's known of a peer (its access hash), without asking Telegram.
    pub fn peer_info(&self, id: PeerId) -> Option<PeerInfo> {
        self.data().ok()?.peer_infos.get(&id).cloned()
    }
}

impl Session for Store {
    type Error = Poisoned;

    fn home_dc_id(&self) -> Result<i32, Poisoned> {
        Ok(self.data()?.home_dc)
    }

    fn set_home_dc_id(&self, dc_id: i32) -> BoxFuture<'_, Result<(), Poisoned>> {
        Box::pin(async move {
            self.data()?.home_dc = dc_id;
            self.secret_dirty.store(true, Ordering::Relaxed);
            Ok(())
        })
    }

    fn dc_option(&self, dc_id: i32) -> Result<Option<DcOption>, Poisoned> {
        Ok(self.data()?.dc_options.get(&dc_id).cloned())
    }

    fn set_dc_option(&self, dc_option: &DcOption) -> BoxFuture<'_, Result<(), Poisoned>> {
        let dc_option = dc_option.clone();
        Box::pin(async move {
            let mut data = self.data()?;
            if data.dc_options.get(&dc_option.id) != Some(&dc_option) {
                data.dc_options.insert(dc_option.id, dc_option);
                self.secret_dirty.store(true, Ordering::Relaxed);
            }
            Ok(())
        })
    }

    fn peer(&self, peer: PeerId) -> BoxFuture<'_, Result<Option<PeerInfo>, Poisoned>> {
        Box::pin(async move {
            let data = self.data()?;
            // The account itself, asked for by grammers' stand-in id (to
            // start the updates from now, `catch_up` off).
            if peer == PeerId::self_user() {
                return Ok(data.peer_infos.values().find(|p| matches!(p, PeerInfo::User { is_self: Some(true), .. })).cloned());
            }
            Ok(data.peer_infos.get(&peer).cloned())
        })
    }

    fn cache_peer(&self, peer: PeerInfo) -> BoxFuture<'_, Result<(), Poisoned>> {
        Box::pin(async move {
            let mut data = self.data()?;
            data.peer_infos.entry(peer.id()).or_insert_with(|| peer.clone()).extend_info(&peer);
            self.cache_dirty.store(true, Ordering::Relaxed);
            Ok(())
        })
    }

    fn updates_state(&self) -> BoxFuture<'_, Result<UpdatesState, Poisoned>> {
        Box::pin(async move { Ok(self.data()?.updates_state.clone()) })
    }

    fn set_update_state(&self, update: UpdateState) -> BoxFuture<'_, Result<(), Poisoned>> {
        Box::pin(async move {
            let mut data = self.data()?;
            match update {
                UpdateState::All(state) => data.updates_state = state,
                UpdateState::Primary { pts, date, seq } => {
                    data.updates_state.pts = pts;
                    data.updates_state.date = date;
                    data.updates_state.seq = seq;
                }
                UpdateState::Secondary { qts } => data.updates_state.qts = qts,
                UpdateState::Channel { id, pts } => {
                    data.updates_state.channels.retain(|c| c.id != id);
                    data.updates_state.channels.push(ChannelState { id, pts });
                }
            }
            self.cache_dirty.store(true, Ordering::Relaxed);
            Ok(())
        })
    }
}

#[cfg(test)]
#[path = "../../../tools/dev/test_child.rs"]
mod test_child;
#[cfg(test)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;
#[cfg(test)]
#[path = "../../../tools/dev/test_invocation.rs"]
mod test_invocation;

/// Keep account tests on the file backend, even if the parent process
/// has a session bus or its own Telegram settings.
#[cfg(test)]
pub(crate) fn in_private_account(run: impl FnOnce(PathBuf)) {
    let thread = std::thread::current();
    let name = thread.name().unwrap();
    let invocation = test_invocation::Invocation { marker: "OLO_TG_PRIVATE_TEST", test: name, args: &["--exact", name, "--nocapture"] };
    if invocation.is_child() {
        let root = std::env::current_dir().unwrap();
        assert!(root.file_name().unwrap().as_encoded_bytes().starts_with(b"olo-tg-account-"));
        assert_eq!(secrets_dir(), Some(root.join("secrets")));
        assert_eq!(dir(), root.join("cache"));
        run(root.clone());
        std::fs::write(root.join("finished"), []).unwrap();
        return;
    }
    let scratch = test_dir::new("olo-tg-account-");
    let dir = scratch.path();
    let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
    cmd.env_clear().current_dir(dir).env("HOME", dir).env("OLO_TELEGRAM_SECRETS", dir.join("secrets")).env("OLO_TELEGRAM_CACHE", dir.join("cache"));
    cmd.env("OLO_TELEGRAM_DEMO", "1");
    let mut child = invocation.prepare(&mut cmd).spawn().unwrap();
    let status = test_child::wait(&mut child, std::time::Instant::now() + std::time::Duration::from_secs(30));
    assert!(status.success() && dir.join("finished").is_file(), "{name} in the private folder: {status}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn periodic_save_retries_a_failed_session_write() {
        in_private_account(|root| {
            let store = Store::fresh();
            store.set_me(crate::model::Me { id: 7, ..Default::default() });
            let secrets = root.join("secrets");
            std::fs::write(&secrets, b"not a directory").unwrap();
            assert!(store.save(false).is_err());
            std::fs::remove_file(secrets).unwrap();
            store.save(false).unwrap();
            assert_eq!(signed_in().unwrap().map(|me| me.id), Some(7));
        });
    }

    #[test]
    fn periodic_save_retries_the_update_position_without_rewriting_the_session() {
        in_private_account(|root| {
            let store = Store::fresh();
            store.set_me(crate::model::Me { id: 7, ..Default::default() });
            let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
            rt.block_on(store.set_update_state(UpdateState::Primary { pts: 1, date: 42, seq: 1 })).unwrap();
            let cache = root.join("cache/session.json");
            std::fs::create_dir_all(&cache).unwrap();
            assert!(store.save(false).is_err());
            assert_eq!(signed_in().unwrap().unwrap().id, 7);
            std::fs::remove_dir(cache).unwrap();
            // The session write succeeded. Only the cache needs another try.
            let session = root.join("secrets/session");
            let saved = std::fs::File::open(&session).unwrap();
            store.save(false).unwrap();
            use std::os::unix::fs::MetadataExt;
            assert_eq!(std::fs::metadata(session).unwrap().ino(), saved.metadata().unwrap().ino());
            assert_eq!(Store::load().unwrap().unwrap().updates_date(), 42);
        });
    }

    #[test]
    fn periodic_save_retries_both_files_after_a_forced_save_fails_early() {
        in_private_account(|root| {
            let store = Store::fresh();
            store.set_me(crate::model::Me { id: 7, ..Default::default() });
            let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
            rt.block_on(store.set_update_state(UpdateState::Primary { pts: 1, date: 42, seq: 1 })).unwrap();
            store.save(false).unwrap();
            let loaded = Store::load().unwrap().unwrap();
            // Neither part has changed in memory. A forced save must
            // restore both missing files even if the first attempt fails.
            let session = root.join("secrets/session");
            std::fs::remove_file(&session).unwrap();
            std::fs::remove_file(root.join("cache/session.json")).unwrap();
            std::fs::create_dir(&session).unwrap();
            assert!(loaded.save(true).is_err());
            std::fs::remove_dir(session).unwrap();
            loaded.save(false).unwrap();
            let restored = Store::load().unwrap().expect("the session was never retried");
            assert_eq!(restored.me().unwrap().id, 7);
            assert_eq!(restored.updates_date(), 42);
        });
    }

    #[test]
    fn sessions_round_trip_through_files() {
        in_private_account(session_files);
    }

    fn session_files(dir: PathBuf) {
        assert_eq!(api().unwrap(), None);
        save_api(&Api { id: 12345, hash: "abc".into() }).unwrap();
        assert_eq!(api().unwrap(), Some(Api { id: 12345, hash: "abc".into() }));
        assert!(Store::load().unwrap().is_none());
        let s = Store::fresh();
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        rt.block_on(async {
            s.set_home_dc_id(4).await.unwrap();
            let mut o = s.dc_option(4).unwrap().unwrap();
            o.auth_key = Some([7u8; 256]);
            s.set_dc_option(&o).await.unwrap();
            s.set_update_state(UpdateState::Primary { pts: 10, date: 20, seq: 30 }).await.unwrap();
        });
        s.set_me(crate::model::Me { id: 1, name: "Ann".into(), ..Default::default() });
        s.save(false).unwrap();
        let back = Store::load().unwrap().unwrap();
        assert_eq!(back.home_dc_id().unwrap(), 4);
        assert_eq!(back.dc_option(4).unwrap().unwrap().auth_key, Some([7u8; 256]));
        assert_eq!(rt.block_on(back.updates_state()).unwrap().pts, 10);
        assert_eq!(signed_in().unwrap().unwrap().name, "Ann");
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(dir.join("cache")).unwrap().permissions().mode() & 0o777, 0o700);
        // The account itself, by grammers' stand-in id.
        assert!(!back.knows_self());
        rt.block_on(back.cache_peer(PeerInfo::User { id: 77, auth: None, bot: Some(false), is_self: Some(true) })).unwrap();
        rt.block_on(back.cache_peer(PeerInfo::User { id: 78, auth: None, bot: Some(false), is_self: Some(false) })).unwrap();
        assert!(back.knows_self());
        assert_eq!(rt.block_on(back.peer(PeerId::self_user())).unwrap().map(|p| p.id()), PeerId::user(77));
        // A failed write is still pending when Preferences signs out.
        let cache = dir.join("cache/session.json");
        std::fs::remove_file(&cache).unwrap();
        std::fs::create_dir(cache).unwrap();
        assert!(back.save(false).is_err());
        forget_session().unwrap();
        assert!(Store::load().unwrap().is_none() && !dir.join("cache").exists());

        // The app's periodic save may still be queued when Preferences
        // signs out. It must not put the old account back.
        assert!(back.save(false).is_err());
        assert!(!dir.join("cache").exists(), "a late save recreated the signed-out account's cache");
        let other = Store::fresh();
        other.set_me(crate::model::Me { id: 2, name: "Lee".into(), ..Default::default() });
        other.save(true).unwrap();
        assert!(back.save(false).is_err());
        assert!(back.save(true).is_err());
        assert_eq!(signed_in().unwrap().unwrap().name, "Lee");
        assert!(!Store::load().unwrap().unwrap().knows_self(), "the old peers crossed into a new login");
    }
}

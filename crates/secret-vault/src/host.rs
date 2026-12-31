//! A protected Rex service can restart without the desktop. The service
//! supplies its own key and two preopened private directory handles. Keep
//! the second directory outside backups of the host copy.

use std::{fmt, fs::File, os::unix::fs::MetadataExt, sync::Mutex};

use serde::de::{self, Deserializer, Visitor};

use super::*;
use journal::{Journal, Version};
use sealed::Purpose;

pub struct HostState {
    pub key: Box<Key>,
    pub owner: String,
    pub host: String,
    pub revision: u64,
    pub sealed: Vec<u8>,
    /// The largest Unix time observed by the broker.
    pub time: u64,
    /// Rex's stable server ID. Session keys still include the instance.
    pub server: String,
}

// Only the private store encoder can include the key. Borrow the live
// key in place when saving and lock the destination before restoring it.
#[derive(Serialize)]
struct Stored<'a> {
    owner: &'a str,
    host: &'a str,
    server: &'a str,
    #[serde(with = "serde_bytes")]
    key: &'a [u8],
    #[serde(with = "serde_bytes")]
    sealed: &'a [u8],
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Recovered {
    owner: String,
    host: String,
    server: String,
    #[serde(deserialize_with = "locked_key")]
    key: Box<Key>,
    #[serde(with = "serde_bytes")]
    sealed: Vec<u8>,
}

fn locked_key<'de, D: Deserializer<'de>>(input: D) -> std::result::Result<Box<Key>, D::Error> {
    struct Load;

    impl<'de> Visitor<'de> for Load {
        type Value = Box<Key>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a protected host key")
        }

        fn visit_bytes<E: de::Error>(self, mut bytes: &[u8]) -> std::result::Result<Box<Key>, E> {
            if bytes.len() != 32 {
                return Err(E::custom("invalid host key"));
            }
            let mut key = Box::new(Key::new(Zeroizing::new([0; 32])));
            // SAFETY: the Box owns this allocation. Lock it before loading
            // the key and keep it locked for the broker process's lifetime.
            unsafe { rustix::mm::mlock(key.0.as_mut_ptr().cast(), 32) }.map_err(|_| E::custom("could not lock the host key"))?;
            key.load(&mut bytes).map_err(|_| E::custom("invalid host key"))?;
            Ok(key)
        }
    }

    input.deserialize_bytes(Load)
}

#[derive(PartialEq, Eq)]
struct Binding {
    owner: String,
    host: String,
    server: String,
    key_id: [u8; 32],
}

#[derive(Default)]
struct Current {
    loaded: bool,
    needs_read: bool,
    version: Version,
    binding: Option<Binding>,
    capsule: [u8; 32],
}

impl Current {
    fn verify(&self, state: &HostState) -> Result<(Binding, [u8; 32])> {
        text(&state.server)?;
        let replica = Replica::open(&state.sealed, &state.owner, &state.host, &state.key)?;
        if state.revision != replica.revision() || state.time < replica.issued() {
            return Err(Error::Corrupt);
        }
        if state.revision < self.version.revision() || state.time < self.version.time() {
            return Err(Error::Conflict);
        }
        let binding = Binding { owner: state.owner.clone(), host: state.host.clone(), server: state.server.clone(), key_id: Sha256::digest(state.key.bytes()).into() };
        let capsule = Sha256::digest(&state.sealed).into();
        if let Some(old) = &self.binding {
            if old != &binding {
                return Err(Error::Denied);
            }
            if state.revision == self.version.revision() && self.capsule != capsule {
                return Err(Error::Conflict);
            }
        }
        Ok((binding, capsule))
    }
}

pub struct HostStorage {
    dir: File,
    floor: File,
    master: Box<Key>,
    context: String,
    current: Mutex<Current>,
}

impl HostStorage {
    /// Open after dropping privileges. Use a stable service context and
    /// distinct private directories owned by the service account. This
    /// handle takes an exclusive lock on both until it closes.
    pub fn with_floor(dir: File, floor_dir: File, master: Box<Key>, context: &str) -> Result<Self> {
        text(context)?;
        master.check()?;
        let body = journal::directory(&dir)?;
        let floor = journal::directory(&floor_dir)?;
        if body.dev() == floor.dev() && body.ino() == floor.ino() {
            return Err(Error::Denied);
        }
        journal::lock(&dir)?;
        journal::lock(&floor_dir)?;
        Ok(Self { dir, floor: floor_dir, master, context: context.into(), current: Mutex::default() })
    }

    fn journal(&self) -> Journal<'_> {
        Journal { dir: &self.dir, floor_dir: &self.floor, key: &self.master, owner: &self.context, data_kind: Purpose::Broker, floor_kind: Purpose::BrokerFloor }
    }

    fn load(&self, current: &mut Current) -> Result<Option<HostState>> {
        let (version, saved) = self.journal().load::<Recovered>(current.version.generation())?;
        let Some(saved) = saved else {
            current.loaded = true;
            current.version = version;
            return Ok(None);
        };
        let state = HostState { key: saved.key, owner: saved.owner, host: saved.host, server: saved.server, sealed: saved.sealed, revision: version.revision(), time: version.time() };
        let (binding, capsule) = current.verify(&state)?;
        *current = Current { loaded: true, needs_read: false, version, binding: Some(binding), capsule };
        Ok(Some(state))
    }

    /// A missing, damaged or older copy with an existing floor fails closed.
    /// None means that the service has never accepted a copy.
    pub fn read(&self) -> Result<Option<HostState>> {
        let mut current = self.current.lock().map_err(|_| Error::Unavailable)?;
        let result = self.load(&mut current);
        current.needs_read = result.is_err();
        result
    }

    /// Acknowledge the update only after this returns success. A failed
    /// persistence operation requires a fresh read before serving again.
    pub fn save(&self, state: &HostState) -> Result<()> {
        let mut current = self.current.lock().map_err(|_| Error::Unavailable)?;
        if current.needs_read {
            return Err(Error::Unavailable);
        }
        if !current.loaded {
            let _ = self.load(&mut current)?;
        }
        let (binding, capsule) = current.verify(state)?;
        // A failed save leaves the caller unsure which copy committed.
        // Require a reload before serving another read from this handle.
        current.needs_read = true;
        if current.binding.is_some() && current.version.revision() == state.revision {
            current.version = self.journal().advance(&current.version, state.time)?;
            current.needs_read = false;
            return Ok(());
        }
        let content = Stored { owner: &state.owner, host: &state.host, server: &state.server, key: state.key.bytes(), sealed: &state.sealed };
        let version = self.journal().save(&current.version, &content, state.revision, state.time, None)?;
        *current = Current { loaded: true, needs_read: false, version, binding: Some(binding), capsule };
        Ok(())
    }

    /// Persist the high-water time before a read without rewriting the
    /// encrypted copy. A backward clock must never extend a grant.
    pub fn advance(&self, time: u64) -> Result<()> {
        let mut current = self.current.lock().map_err(|_| Error::Unavailable)?;
        if current.needs_read {
            return Err(Error::Unavailable);
        }
        if !current.loaded {
            let _ = self.load(&mut current)?;
        }
        if time < current.version.time() {
            return Err(Error::Conflict);
        }
        current.needs_read = true;
        current.version = self.journal().advance(&current.version, time)?;
        current.needs_read = false;
        Ok(())
    }
}

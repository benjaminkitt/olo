//! Vault fields are encrypted with XChaCha20-Poly1305. The project and item identify the
//! ciphertext, and the account that owns a Vault keeps its key in a `0600` file.
//!
//! On a configured host, the Vault service owns the key, database and audit log. The
//! daemon and the agents share a UID and have the same access to its socket. The service
//! applies project sharing to the identity the daemon reports. Its database and keys
//! stay in the service's account. A legacy host still keeps its Vault in the daemon's
//! state directory until an administrator approves Set Up.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use chacha20poly1305::{
    XChaCha20Poly1305, XNonce,
    aead::{Aead, KeyInit, Payload},
};
use olo_armada_proto::VaultFieldPayload;
use zeroize::Zeroizing;

pub(crate) const KEY_FILE: &str = "vault.key";
const NONCE_LEN: usize = 24;

/// AEAD sealer backed by a `0600` 32-byte key in `$STATE_DIR/vault.key`.
pub struct VaultCrypto {
    key: Zeroizing<[u8; 32]>,
}

impl VaultCrypto {
    pub fn open(state_dir: &Path) -> Result<Self, String> {
        std::fs::create_dir_all(state_dir).map_err(|e| format!("create vault state dir: {e}"))?;
        let key_path = state_dir.join(KEY_FILE);
        match Self::load_key(state_dir) {
            Ok(key) => return Ok(Self::from_key(key)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("read Vault key: {e}")),
        }
        let mut key = Zeroizing::new([0u8; 32]);
        getrandom::fill(&mut *key).map_err(|e| format!("generate vault key: {e}"))?;
        let publish = || -> io::Result<()> {
            let mut f = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&key_path)?;
            f.write_all(&*key)?;
            f.sync_all()?;
            File::open(state_dir)?.sync_all()
        };
        match publish() {
            Ok(()) => Ok(Self::from_key(key)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Self::load_key(state_dir).map(Self::from_key).map_err(|e| format!("read Vault key: {e}")),
            Err(e) => Err(format!("keep Vault key: {e}")),
        }
    }

    pub(crate) fn load_key(state_dir: &Path) -> io::Result<Zeroizing<[u8; 32]>> {
        let mut file = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(state_dir.join(KEY_FILE))?;
        if !file.metadata()?.is_file() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "the Vault key is not a regular file"));
        }
        Self::read_key(&mut file)
    }

    pub(crate) fn read_key(file: &mut impl Read) -> io::Result<Zeroizing<[u8; 32]>> {
        let mut key = Zeroizing::new([0u8; 32]);
        file.read_exact(&mut *key)?;
        let mut extra = Zeroizing::new([0]);
        if file.read(&mut *extra)? != 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "the Vault key must be 32 bytes"));
        }
        Ok(key)
    }

    pub(crate) fn from_key(key: Zeroizing<[u8; 32]>) -> Self {
        Self { key }
    }

    /// Seal credential fields with fresh random 192-bit nonce and `(tree_id, item_id)` AAD.
    pub fn seal_fields(&self, tree_id: &str, item_id: &str, fields: &[VaultFieldPayload]) -> Result<Vec<u8>, String> {
        let plain = Zeroizing::new(serde_json::to_vec(fields).map_err(|e| format!("serialize vault fields: {e}"))?);
        let mut nonce_bytes = [0u8; NONCE_LEN];
        getrandom::fill(&mut nonce_bytes).map_err(|e| format!("generate vault nonce: {e}"))?;
        let aad = format!("olo-armada-vault:v1:{tree_id}:{item_id}");
        let cipher = XChaCha20Poly1305::new((&*self.key).into());
        let ct = cipher.encrypt(&XNonce::from(nonce_bytes), Payload { msg: plain.as_slice(), aad: aad.as_bytes() }).map_err(|_| "vault encryption failed".to_owned())?;
        let mut out = Vec::with_capacity(NONCE_LEN + ct.len());
        out.extend_from_slice(&nonce_bytes);
        out.extend_from_slice(&ct);
        Ok(out)
    }

    /// Unseal credential fields, verifying `(tree_id, item_id)` AAD.
    pub fn unseal_fields(&self, tree_id: &str, item_id: &str, sealed: &[u8]) -> Result<Vec<VaultFieldPayload>, String> {
        if sealed.len() <= NONCE_LEN {
            return Err("corrupt vault ciphertext".into());
        }
        let mut nonce_bytes = [0u8; NONCE_LEN];
        nonce_bytes.copy_from_slice(&sealed[..NONCE_LEN]);
        let aad = format!("olo-armada-vault:v1:{tree_id}:{item_id}");
        let cipher = XChaCha20Poly1305::new((&*self.key).into());
        let plain = Zeroizing::new(
            cipher.decrypt(&XNonce::from(nonce_bytes), Payload { msg: &sealed[NONCE_LEN..], aad: aad.as_bytes() }).map_err(|_| "vault decryption failed (wrong key or tampered item)".to_owned())?,
        );
        serde_json::from_slice(&plain).map_err(|e| format!("parse decrypted vault fields: {e}"))
    }
}

/// Look up a field by key, then by label if that label names only one field.
pub(crate) fn field_named(mut fields: Vec<VaultFieldPayload>, name: &str) -> Option<VaultFieldPayload> {
    if let Some(at) = fields.iter().position(|f| f.key.eq_ignore_ascii_case(name)) {
        return Some(fields.swap_remove(at));
    }
    let mut labelled = fields.into_iter().filter(|f| f.label.eq_ignore_ascii_case(name));
    let one = labelled.next()?;
    labelled.next().is_none().then_some(one)
}

/// Replace each private key with its public key, if the format has an SSH public key.
pub(crate) fn without_private_keys(mut fields: Vec<VaultFieldPayload>) -> Vec<VaultFieldPayload> {
    for field in fields.iter_mut().filter(|f| olo_ssh_sign::looks_like_private_key(&f.value)) {
        let public = olo_ssh_sign::derived(&field.value).map(|d| d.public).unwrap_or_default();
        field.key = format!("{}_public", field.key);
        field.label = format!("{} (public)", field.label);
        zeroize::Zeroize::zeroize(&mut field.value);
        field.value = public;
        field.secret = false;
    }
    fields
}

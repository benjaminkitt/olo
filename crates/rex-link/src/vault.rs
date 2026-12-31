//! The desktop gives `olo-rex-link vault-sync` one upload over a private
//! authenticated stream. Only that stream carries the key. On the host, an
//! existing broker receives the signed replacement and proves it accepted
//! that particular upload. A fresh seal has a new random nonce.

use std::time::{SystemTime, UNIX_EPOCH};

use hmac::{Hmac, KeyInit, Mac};
use olo_secret_vault::{Error, Key, MAX_SEALED_BYTES, Replica, Result};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use zeroize::Zeroizing;

/// From the live desktop control connection. A missing socket selects the
/// account's default. The server process and instance must still match.
pub struct Server<'a> {
    pub socket: Option<&'a str>,
    pub instance_id: &'a str,
    pub pid: u32,
}

const MAC_LEN: usize = 32;
pub const REPLY_LEN: usize = MAC_LEN + 1;
const CONFLICT: u8 = 2;
const HEAD_LEN: usize = 8 + 16;
pub const MAX_REPLY_LEN: usize = REPLY_LEN + HEAD_LEN;

/// A host can report a divergent copy without acknowledging any change.
/// Only a confirmed empty copy can precede a new sharing decision.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Receipt {
    Stored { protected: bool },
    Conflict { revision: u64, transaction: [u8; 16] },
}

pub fn reply_len(kind: u8) -> Option<usize> {
    match kind {
        0 | 1 => Some(REPLY_LEN),
        CONFLICT => Some(MAX_REPLY_LEN),
        _ => None,
    }
}
const HEADER_LIMIT: usize = 4096;
pub const MAX_PACKET: usize = 4 + HEADER_LIMIT + MAX_SEALED_BYTES + MAC_LEN;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    owner: String,
    host: String,
    pid: u32,
    instance: String,
    socket: Option<String>,
    at: u64,
}

impl Header {
    fn validate(&self) -> Result<()> {
        if self.pid < 2
            || self.pid > i32::MAX as u32
            || self.instance.trim().is_empty()
            || self.instance.len() > 256
            || self.instance.chars().any(char::is_control)
            || self.socket.as_ref().is_some_and(|p| !p.starts_with('/') || p.len() > 107 || p.as_bytes().contains(&0))
        {
            return Err(Error::Invalid);
        }
        Ok(())
    }
}

fn mac(key: &[u8], domain: &[u8], data: &[u8]) -> Hmac<Sha256> {
    let mut derived = Zeroizing::new([0; 32]);
    hkdf::Hkdf::<Sha256>::new(None, key).expand(domain, &mut *derived).expect("32 bytes");
    let mut mac = Hmac::<Sha256>::new_from_slice(&*derived).expect("HMAC accepts a 32-byte key");
    mac.update(data);
    mac
}

const REPLACE: &[u8] = b"olo-rex-vault-v1/replace";
const MEMORY: &[u8] = b"olo-rex-vault-v1/memory";
const PROTECTED: &[u8] = b"olo-rex-vault-v1/protected";
const DIVERGED: &[u8] = b"olo-rex-vault-v1/conflict";

/// The key and a framed packet for the exact carried helper on this host.
/// Keep these bytes out of command lines, logs and files.
pub struct Upload(Zeroizing<Vec<u8>>);

impl Upload {
    pub fn bytes(&self) -> &[u8] {
        &self.0
    }

    pub fn accepted(&self, reply: &[u8]) -> bool {
        matches!(self.receipt(reply), Some(Receipt::Stored { .. }))
    }

    /// True only after the protected service confirmed durable storage.
    pub fn protected(&self, reply: &[u8]) -> bool {
        reply.first() == Some(&1) && self.accepted(reply)
    }

    /// Bind both the host's response and any reported version to the
    /// exact upload. A delayed response cannot pause a later grant.
    pub fn receipt(&self, reply: &[u8]) -> Option<Receipt> {
        let kind = *reply.first()?;
        if reply.len() != reply_len(kind)? {
            return None;
        }
        let domain = match kind {
            0 => MEMORY,
            1 => PROTECTED,
            CONFLICT => DIVERGED,
            _ => return None,
        };
        let (head, tag) = reply[1..].split_at(reply.len() - REPLY_LEN);
        let mut auth = mac(&self.0[..32], domain, &self.0[self.0.len() - MAC_LEN..]);
        auth.update(head);
        auth.verify_slice(tag).ok()?;
        if kind == CONFLICT {
            let revision = u64::from_be_bytes(head[..8].try_into().ok()?);
            Some(Receipt::Conflict { revision, transaction: head[8..].try_into().ok()? })
        } else {
            Some(Receipt::Stored { protected: kind == 1 })
        }
    }
}

pub fn upload(replica: &Replica, key: &Key, server: Server<'_>) -> Result<Upload> {
    let header = Header {
        owner: replica.owner().to_owned(),
        host: replica.host().to_owned(),
        pid: server.pid,
        instance: server.instance_id.to_owned(),
        socket: server.socket.map(|s| s.strip_prefix("unix://").unwrap_or(s).to_owned()),
        at: SystemTime::now().duration_since(UNIX_EPOCH).map_err(|_| Error::Unavailable)?.as_secs(),
    };
    header.validate()?;
    let header = serde_json::to_vec(&header).map_err(|_| Error::Invalid)?;
    if header.len() > HEADER_LIMIT {
        return Err(Error::Limit);
    }
    let sealed = replica.seal(key)?;
    let len = 4 + header.len() + sealed.len() + MAC_LEN;
    // Allocate once before copying the key. A growing Vec can leave old
    // allocations in the desktop's heap.
    let mut bytes = Zeroizing::new(Vec::with_capacity(36 + len));
    bytes.extend_from_slice(key.bytes());
    bytes.extend_from_slice(&(len as u32).to_be_bytes());
    bytes.extend_from_slice(&(header.len() as u32).to_be_bytes());
    bytes.extend_from_slice(&header);
    bytes.extend_from_slice(&sealed);
    let tag = mac(key.bytes(), REPLACE, &bytes[36..]).finalize().into_bytes();
    bytes.extend_from_slice(&tag);
    Ok(Upload(bytes))
}

/// The broker retains only the sealed bytes and their authenticated binding.
pub struct Packet {
    header: Header,
    sealed: Vec<u8>,
    tag: [u8; MAC_LEN],
}

impl Packet {
    /// Check the whole packet before interpreting the server or time.
    pub fn verify(data: &[u8], key: &Key) -> Result<Self> {
        if !(4 + MAC_LEN..=MAX_PACKET).contains(&data.len()) {
            return Err(Error::Invalid);
        }
        let (signed, tag) = data.split_at(data.len() - MAC_LEN);
        mac(key.bytes(), REPLACE, signed).verify_slice(tag).map_err(|_| Error::Corrupt)?;
        let len = u32::from_be_bytes(signed[..4].try_into().unwrap()) as usize;
        if len > HEADER_LIMIT || 4 + len >= signed.len() || signed.len() - 4 - len > MAX_SEALED_BYTES {
            return Err(Error::Invalid);
        }
        let header: Header = serde_json::from_slice(&signed[4..4 + len]).map_err(|_| Error::Invalid)?;
        header.validate()?;
        Ok(Self { header, sealed: signed[4 + len..].to_vec(), tag: tag.try_into().unwrap() })
    }

    pub fn server(&self) -> Server<'_> {
        Server { socket: self.header.socket.as_deref(), instance_id: &self.header.instance, pid: self.header.pid }
    }

    pub fn sent_at(&self) -> u64 {
        self.header.at
    }

    pub fn owner(&self) -> &str {
        &self.header.owner
    }

    pub fn host(&self) -> &str {
        &self.header.host
    }

    pub fn receipt(&self, key: &Key, protected: bool) -> [u8; REPLY_LEN] {
        let mut reply = [0; REPLY_LEN];
        reply[0] = u8::from(protected);
        let domain = if protected { PROTECTED } else { MEMORY };
        reply[1..].copy_from_slice(&mac(key.bytes(), domain, &self.tag).finalize().into_bytes());
        reply
    }

    /// Report the current version without returning any row or grant.
    pub fn conflict(&self, key: &Key, current: &Replica) -> [u8; MAX_REPLY_LEN] {
        let mut reply = [0; MAX_REPLY_LEN];
        reply[0] = CONFLICT;
        let (head, tag) = reply[1..].split_at_mut(HEAD_LEN);
        head[..8].copy_from_slice(&current.revision().to_be_bytes());
        head[8..].copy_from_slice(&current.transaction());
        let mut auth = mac(key.bytes(), DIVERGED, &self.tag);
        auth.update(head);
        tag.copy_from_slice(&auth.finalize().into_bytes());
        reply
    }

    pub fn into_sealed(self) -> Vec<u8> {
        self.sealed
    }

    pub fn open(&self, key: &Key) -> Result<Replica> {
        Replica::open(&self.sealed, &self.header.owner, &self.header.host, key)
    }
}

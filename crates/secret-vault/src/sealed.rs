//! Authenticate the file type, format version and owner. A host copy is
//! also bound to the intended host. Neither identifier appears on disk.

use std::io::{self, Write};

use chacha20poly1305::{
    XChaCha20Poly1305, XNonce,
    aead::{Aead, KeyInit, Payload},
};
use serde::de::DeserializeOwned;

use super::*;

pub(super) const MAX_FILE_BYTES: usize = MAX_SEALED_BYTES + 4096;
const NONCE: usize = 24;
const TAG: usize = 16;

#[derive(Clone, Copy)]
pub(super) enum Purpose<'a> {
    Desktop,
    DesktopFloor,
    Host(&'a str),
    Broker,
    BrokerFloor,
}

impl Purpose<'_> {
    fn context(self, owner: &str) -> Result<(&'static [u8; 5], Vec<u8>)> {
        text(owner)?;
        let (format, target) = match self {
            Self::Desktop => (b"OSVD\x01", ""),
            Self::DesktopFloor => (b"OSVF\x01", ""),
            Self::Host(host) => {
                text(host)?;
                (b"OSVR\x01", host)
            }
            Self::Broker => (b"OSVB\x01", ""),
            Self::BrokerFloor => (b"OSVH\x01", ""),
        };
        Ok((format, [format.as_slice(), owner.as_bytes(), b"\0", target.as_bytes()].concat()))
    }

    fn limit(self) -> usize {
        match self {
            Self::Broker => MAX_FILE_BYTES,
            Self::DesktopFloor | Self::BrokerFloor => 512,
            _ => MAX_SEALED_BYTES,
        }
    }
}

// Size the buffer before writing a secret. A growing Vec can leave a
// previous allocation behind that Zeroizing can no longer reach.
struct Size(usize);

impl Write for Size {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 += bytes.len();
        if self.0 > MAX_FILE_BYTES {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(super) fn size(data: &impl Serialize) -> Result<usize> {
    let mut size = Size(0);
    ciborium::ser::into_writer(data, &mut size).map_err(|_| Error::Limit)?;
    Ok(size.0)
}

pub(super) fn seal(data: &impl Serialize, owner: &str, purpose: Purpose<'_>, key: &Key) -> Result<Vec<u8>> {
    key.check()?;
    let (format, aad) = purpose.context(owner)?;
    let size = size(data)?;
    if size + format.len() + NONCE + TAG > purpose.limit() {
        return Err(Error::Limit);
    }
    let mut plain = Zeroizing::new(Vec::with_capacity(size));
    ciborium::ser::into_writer(data, &mut *plain).map_err(|_| Error::Corrupt)?;
    let mut nonce = [0; NONCE];
    getrandom::fill(&mut nonce).map_err(|_| Error::Unavailable)?;
    let encrypted = XChaCha20Poly1305::new(key.bytes().into()).encrypt(&XNonce::from(nonce), Payload { msg: &plain, aad: &aad }).map_err(|_| Error::Unavailable)?;
    Ok([format.as_slice(), &nonce, &encrypted].concat())
}

pub(super) fn open<T: DeserializeOwned>(bytes: &[u8], owner: &str, purpose: Purpose<'_>, key: &Key) -> Result<T> {
    key.check()?;
    let (format, aad) = purpose.context(owner)?;
    if bytes.len() > purpose.limit() {
        return Err(Error::Limit);
    }
    let (nonce, msg) = bytes.strip_prefix(format.as_slice()).and_then(|rest| rest.split_at_checked(NONCE)).ok_or(Error::Corrupt)?;
    let nonce = XNonce::try_from(nonce).map_err(|_| Error::Corrupt)?;
    let plain = Zeroizing::new(XChaCha20Poly1305::new(key.bytes().into()).decrypt(&nonce, Payload { msg, aad: &aad }).map_err(|_| Error::Corrupt)?);
    let mut scratch = Zeroizing::new(vec![0; MAX_SECRET_BYTES]);
    let mut input = plain.as_slice();
    let data = ciborium::de::from_reader_with_buffer(&mut input, &mut scratch).map_err(|_| Error::Corrupt)?;
    if !input.is_empty() {
        return Err(Error::Corrupt);
    }
    Ok(data)
}

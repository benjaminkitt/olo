//! Attachments on their way into the Vault: their parts, held in memory by the daemon from
//! the first part until the import that names them ([`Request::VaultImportWhole`]). A
//! request line is at most 4 MiB, so an attachment comes in parts of 2 MiB.
//!
//! What is held is bounded: 8 MiB an attachment, 64 MiB in all. Each part is wiped from
//! memory as it is let go of: by the import, whatever comes of it, or as its sender says
//! ([`Request::VaultUploadsDrop`]). One nobody finishes is let go of when it has had no part
//! for five minutes: the Vault's worker wakes for that alone, at that time (no polling).
//!
//! [`Request::VaultImportWhole`]: olo_armada_proto::Request::VaultImportWhole
//! [`Request::VaultUploadsDrop`]: olo_armada_proto::Request::VaultUploadsDrop

use std::collections::HashMap;

use olo_armada_proto::{VAULT_FILE_MOST, VAULT_FILE_PART, VAULT_FILES_BYTES_MOST};
use zeroize::Zeroizing;

use crate::vault_backend::Refusal;

/// How long an upload is kept with no part coming.
pub(crate) const IDLE_MS: i64 = 5 * 60_000;

#[derive(Default)]
pub(crate) struct Uploads {
    /// By who sent it and its id.
    held: HashMap<(String, String), Upload>,
    bytes: usize,
}

struct Upload {
    parts: Vec<Zeroizing<Vec<u8>>>,
    size: usize,
    done: bool,
    touched: i64,
}

fn refused(code: &str, words: &str) -> Refusal {
    (code.into(), words.into())
}

impl Uploads {
    /// Part `index` of upload `upload` of `who`'s. Parts come in order, from 0. Whether
    /// nothing was held before it (the Vault's worker then has a time to wake at).
    pub(crate) fn part(&mut self, who: &str, upload: &str, index: u32, last: bool, data: Zeroizing<Vec<u8>>, at: i64) -> Result<bool, Refusal> {
        if upload.is_empty() || upload.len() > 64 {
            return Err(refused("invalid_request", "An attachment’s upload needs an id."));
        }
        if data.len() > VAULT_FILE_PART {
            return Err(refused("invalid_request", "A part of an attachment can hold up to 2 MB."));
        }
        let was_empty = self.held.is_empty();
        let key = (who.to_owned(), upload.to_owned());
        let held = self.held.get(&key);
        let expected = held.map_or(0, |u| u.parts.len());
        if held.is_some_and(|u| u.done) || index as usize != expected {
            return Err(refused("invalid_request", "The parts of an attachment came out of order. Import the item again."));
        }
        if held.map_or(0, |u| u.size) + data.len() > VAULT_FILE_MOST as usize {
            self.forget(&key);
            return Err(refused("vault_file_too_large", "An attachment can hold up to 8 MB."));
        }
        if (self.bytes + data.len()) as u64 > VAULT_FILES_BYTES_MOST {
            return Err(refused("vault_busy", "The Vault is taking in too many attachments at once. Try again in a few minutes."));
        }
        self.bytes += data.len();
        let upload = self.held.entry(key).or_insert_with(|| Upload { parts: Vec::new(), size: 0, done: false, touched: at });
        upload.size += data.len();
        upload.parts.push(data);
        upload.done = last;
        upload.touched = at;
        Ok(was_empty)
    }

    /// Upload `upload` of `who`'s, whole, let go of here. Refused where it isn't all here.
    pub(crate) fn take(&mut self, who: &str, upload: &str) -> Result<Zeroizing<Vec<u8>>, Refusal> {
        let key = (who.to_owned(), upload.to_owned());
        if !self.held.get(&key).is_some_and(|u| u.done) {
            return Err(refused("vault_upload_missing", "An attachment of the item didn’t all arrive. Import the item again."));
        }
        let upload = self.forget(&key).expect("held");
        let mut whole = Zeroizing::new(Vec::with_capacity(upload.size));
        for part in &upload.parts {
            whole.extend_from_slice(part);
        }
        Ok(whole)
    }

    /// Every upload of `who`'s named in `uploads` let go of (an import that failed, or that
    /// its sender ended).
    pub(crate) fn drop_all(&mut self, who: &str, uploads: &[String]) {
        for upload in uploads {
            self.forget(&(who.to_owned(), upload.clone()));
        }
    }

    fn forget(&mut self, key: &(String, String)) -> Option<Upload> {
        let upload = self.held.remove(key)?;
        self.bytes -= upload.size;
        Some(upload)
    }

    /// The uploads that have had no part for [`IDLE_MS`] let go of. When the next one is
    /// due, if any is held.
    pub(crate) fn sweep(&mut self, at: i64) -> Option<i64> {
        let stale: Vec<_> = self.held.iter().filter(|(_, u)| at - u.touched >= IDLE_MS).map(|(k, _)| k.clone()).collect();
        for key in stale {
            self.forget(&key);
        }
        self.due()
    }

    /// When the oldest upload is to be let go of, if any is held.
    pub(crate) fn due(&self) -> Option<i64> {
        self.held.values().map(|u| u.touched + IDLE_MS).min()
    }
}

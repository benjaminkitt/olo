//! The attachments of a Vault item, as every program that sends or reads one holds to the
//! same rules: how many an item has and how much they hold (the Vault, the daemon, the app
//! and `oa`), and how one is put together from the parts the host gives.

use zeroize::Zeroizing;

use crate::{Request, VAULT_FILE_MOST, VaultFileContent, VaultFileRef, VaultFileSummary};

/// The most attachments one item may have.
pub const VAULT_FILES_MOST: usize = 100;
/// The most all of one item's attachments may hold together: 64 MiB, and the most the
/// daemon holds of attachments on their way in.
pub const VAULT_FILES_BYTES_MOST: u64 = 64 << 20;

/// Why attachments of these sizes can't be one item's, if they can't.
pub fn vault_files_refusal(sizes: impl IntoIterator<Item = u64>) -> Option<&'static str> {
    let (mut count, mut total, mut large) = (0, 0u64, false);
    for size in sizes {
        count += 1;
        total = total.saturating_add(size);
        large |= size > VAULT_FILE_MOST;
    }
    if count > VAULT_FILES_MOST {
        Some(/* words */ "A Vault item can have up to 100 attachments.")
    } else if large {
        Some(/* words */ "An attachment can hold up to 8 MB.")
    } else if total > VAULT_FILES_BYTES_MOST {
        Some(/* words */ "A Vault item’s attachments can hold up to 64 MB in all.")
    } else {
        None
    }
}

/// Why attachments with these names can't be one item's, if they can't.
pub fn vault_file_names_refusal<'a>(names: impl IntoIterator<Item = &'a str>) -> Option<&'static str> {
    let bad = |name: &str| name.trim().is_empty() || name.trim().chars().count() > 255 || name.trim().chars().any(char::is_control);
    names.into_iter().any(bad).then_some(/* words */ "An attachment needs a name of one line, up to 255 characters.")
}

/// An attachment read back from the Vault, part by part: which part to ask for next
/// ([`Self::asks`]), and each answer checked as it comes ([`Self::take`]). The first answer
/// says which attachment of which item it is and how large, and every later one has to be
/// the next bytes of that one.
pub struct VaultFileReceiver {
    tree: String,
    item: String,
    /// As it was asked for, then by its ID once the first part gives it: a name two
    /// attachments share, or one put in its place meanwhile, can't change which it is.
    file: VaultFileRef,
    size: Option<u64>,
    /// None until the first part.
    data: Option<Zeroizing<Vec<u8>>>,
}

/// Why a part can't be one of the attachment's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BadPart {
    /// The host has no more of it, and it isn't whole.
    Short,
    /// It is another attachment's, or not the next bytes, or more than there are.
    Wrong,
}

impl VaultFileReceiver {
    /// Attachment `file` of `item`, of `size` where it is known.
    pub fn new(tree: &str, item: &str, file: VaultFileRef, size: Option<u64>) -> Self {
        Self { tree: tree.into(), item: item.into(), file, size, data: None }
    }

    /// The part to ask for next, or none once it is whole.
    pub fn asks(&self) -> Option<Request> {
        let offset = self.got();
        let whole = self.data.is_some() && self.size == Some(offset);
        (!whole).then(|| Request::VaultReadFile { tree_id: self.tree.clone(), item_id: self.item.clone(), file: self.file.clone(), offset })
    }

    /// The bytes that have come.
    pub fn got(&self) -> u64 {
        self.data.as_ref().map_or(0, |data| data.len() as u64)
    }

    pub fn take(&mut self, part: VaultFileContent) -> Result<(), BadPart> {
        let VaultFileSummary { id, name, size, .. } = part.file;
        let asked = match &self.file {
            VaultFileRef::Id(asked) => id == *asked,
            VaultFileRef::Named(asked) => id == *asked || name == *asked,
        };
        if part.item_id != self.item || !asked || self.size.is_some_and(|known| known != size) || size > VAULT_FILE_MOST || part.offset != self.got() {
            return Err(BadPart::Wrong);
        }
        let bytes = part.data.decode().ok_or(BadPart::Wrong)?;
        let left = size - part.offset;
        if bytes.len() as u64 > left {
            return Err(BadPart::Wrong);
        }
        if bytes.is_empty() && left > 0 {
            return Err(BadPart::Short);
        }
        self.file = VaultFileRef::Id(id);
        self.size = Some(size);
        // (Room for it whole from the start, so no copy of it is left behind as it grows.)
        self.data.get_or_insert_with(|| Zeroizing::new(Vec::with_capacity(size as usize))).extend_from_slice(&bytes);
        Ok(())
    }

    /// Its bytes, once [`Self::asks`] asks for no more.
    pub fn whole(self) -> Zeroizing<Vec<u8>> {
        self.data.unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::VaultFileData;

    /// An attachment is put together only from its own parts, in their order, to its exact
    /// size. (Fault: a part given twice, or one of another attachment, was taken for the
    /// next, and the file saved had the right size and the wrong bytes.)
    #[test]
    fn an_attachment_is_put_together_only_from_its_own_parts_in_order() {
        let part = |item: &str, id: &str, size, offset, bytes: &[u8]| VaultFileContent {
            item_id: item.into(),
            offset,
            data: VaultFileData::encode(bytes),
            file: VaultFileSummary { id: id.into(), name: "a.key".into(), size, section: None },
        };
        // (Asked by its name; what `parts` come to, or the part refused and why.)
        let read = |parts: Vec<VaultFileContent>| {
            let mut file = VaultFileReceiver::new("t", "vi-1", VaultFileRef::Named("a.key".into()), None);
            for (at, part) in parts.into_iter().enumerate() {
                assert!(file.asks().is_some(), "whole before part {at}");
                file.take(part).map_err(|why| (at, why))?;
            }
            Ok(file.asks().is_none().then(|| file.whole().to_vec()))
        };
        let first = || part("vi-1", "vf-1", 6, 0, b"abc");
        assert_eq!(read(vec![first(), part("vi-1", "vf-1", 6, 3, b"def")]), Ok(Some(b"abcdef".to_vec())));
        assert_eq!(read(vec![part("vi-1", "vf-1", 0, 0, b"")]), Ok(Some(Vec::new())), "an empty attachment");
        assert_eq!(read(vec![first()]), Ok(None), "half of it is whole");
        for (what, second, why) in [
            ("the first part again", first(), BadPart::Wrong),
            ("another attachment's", part("vi-1", "vf-2", 6, 3, b"def"), BadPart::Wrong),
            ("another item's", part("vi-2", "vf-1", 6, 3, b"def"), BadPart::Wrong),
            ("another size", part("vi-1", "vf-1", 7, 3, b"def"), BadPart::Wrong),
            ("past its end", part("vi-1", "vf-1", 6, 3, b"defg"), BadPart::Wrong),
            ("no more of it", part("vi-1", "vf-1", 6, 3, b""), BadPart::Short),
        ] {
            assert_eq!(read(vec![first(), second]), Err((1, why)), "{what}");
        }
        assert_eq!(read(vec![part("vi-1", "vf-1", VAULT_FILE_MOST + 1, 0, b"abc")]), Err((0, BadPart::Wrong)), "one larger than the Vault keeps");
        let by_id = |id: &str, size| VaultFileReceiver::new("t", "vi-1", VaultFileRef::Id(id.into()), size).take(first());
        assert_eq!(by_id("vf-1", Some(7)), Err(BadPart::Wrong), "not the size its item lists");
        assert_eq!(by_id("vf-1", Some(6)), Ok(()));
        assert_eq!(by_id("a.key", Some(6)), Err(BadPart::Wrong), "another, with the ID asked for as its name");
    }
}

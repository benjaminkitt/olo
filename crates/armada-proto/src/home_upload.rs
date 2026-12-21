//! File Manager uploads, on FILES after the operator's HomePut is accepted.
//!
//! The app sends Entry frames and EndManifest. The host returns one Conflict
//! per conflicting root and EndConflicts. The app sends one Choice. The host
//! sends Take for each admitted root and Ready. For each file in an admitted
//! root, in manifest order, the app sends its raw bytes then Digest. The host
//! answers Prepared after validating and staging the batch. Only TAKEN permits
//! publication. The host sends Committed once it has published all roots.
//! Refused can end the stream at any stage.

use serde::{Deserialize, Serialize};

pub const MAX_ENTRIES: usize = 100_000;
pub const MAX_DEPTH: usize = 128;
pub const MAX_NAME: usize = crate::folders::MAX_NAME;
pub const MAX_PATH: usize = crate::folders::MAX_PATH;
pub const MAX_PATH_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_BYTES: u64 = 16 * 1024 * 1024 * 1024 * 1024;
/// A 4,096-byte path as JSON numbers, plus the fields around it.
pub const MAX_FRAME: usize = 20 * 1024;
/// Room an upload leaves free on the destination file system.
pub const ROOM_KEPT: u64 = 512 * 1024 * 1024;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Kind {
    Folder,
    File { size: u64, executable: u32 },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    /// Each selected root starts a new group. IDs are consecutive from zero.
    pub root: usize,
    /// The root's name and any descendant components joined with /. Raw Unix bytes.
    /// The directory for an entry must precede it in the manifest. Accepts either a
    /// base64 string (compact wire form) or a JSON array of byte integers (legacy form).
    #[serde(deserialize_with = "deserialize_path_bytes")]
    pub path: Vec<u8>,
    #[serde(flatten)]
    pub kind: Kind,
}

fn deserialize_path_bytes<'de, D>(deserializer: D) -> Result<Vec<u8>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct Visitor;

    impl<'de> serde::de::Visitor<'de> for Visitor {
        type Value = Vec<u8>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a base64 string or a byte array")
        }

        fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
            use base64::Engine as _;
            base64::engine::general_purpose::STANDARD.decode(value).map_err(E::custom)
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut out = Vec::with_capacity(seq.size_hint().unwrap_or(0));
            while let Some(b) = seq.next_element::<u8>()? {
                out.push(b);
            }
            Ok(out)
        }
    }

    deserializer.deserialize_any(Visitor)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Choice {
    Replace,
    KeepBoth,
    Skip,
    Stop,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "upload", rename_all = "snake_case")]
pub enum Ask {
    Entry(Entry),
    EndManifest,
    Choice { choice: Choice },
    Digest { sha256: String },
}

impl Ask {
    /// Serializes this upload frame as JSON. When `compact` is true (host wire level at least
    /// `COMPACT_BYTES_WIRE`), `Ask::Entry::path` is encoded as base64 instead of a JSON integer
    /// array, shrinking manifest frames by roughly half.
    pub fn to_json_line(&self, compact: bool) -> Result<String, serde_json::Error> {
        if compact && let Self::Entry(entry) = self {
            use base64::Engine as _;

            #[derive(Serialize)]
            struct CompactEntry<'a> {
                upload: &'static str,
                root: usize,
                path: String,
                #[serde(flatten)]
                kind: &'a Kind,
            }
            return serde_json::to_string(&CompactEntry { upload: "entry", root: entry.root, path: base64::engine::general_purpose::STANDARD.encode(&entry.path), kind: &entry.kind });
        }
        serde_json::to_string(self)
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "upload", rename_all = "snake_case")]
pub enum Reply {
    Conflict { root: usize, replaceable: bool },
    EndConflicts,
    Take { root: usize, name: Vec<u8> },
    Ready,
    Prepared,
    Committed,
    Refused { code: String, error: String },
}

/// Give the same refusal on the desktop, before sending the manifest, and
/// on the host, before receiving any file data.
#[derive(Default)]
pub struct Bounds {
    entries: usize,
    path_bytes: usize,
    pub bytes: u64,
}

impl Bounds {
    pub fn add(&mut self, entry: &Entry) -> Result<(), &'static str> {
        self.entries += 1;
        if self.entries > MAX_ENTRIES {
            return Err("This upload has more than 100,000 items. Upload the folder in smaller groups.");
        }
        if entry.path.len() > MAX_PATH {
            return Err("An upload path exceeds 4,096 bytes. Shorten its folder or file names.");
        }
        self.path_bytes += entry.path.len();
        if self.path_bytes > MAX_PATH_BYTES {
            return Err("This upload has more than 32 MiB of path names. Upload the folder in smaller groups.");
        }
        let mut depth = 0;
        for name in entry.path.split(|&b| b == b'/') {
            depth += 1;
            if name.len() > MAX_NAME {
                return Err("An upload name exceeds 255 bytes. Shorten the name and try again.");
            }
            if name.is_empty() || name == b"." || name == b".." || name.contains(&0) {
                return Err("An upload path contains an invalid name. Choose the files again.");
            }
        }
        if depth > MAX_DEPTH {
            return Err("An upload contains more than 128 folder levels. Upload a folder farther down the tree.");
        }
        if let Kind::File { size, executable } = entry.kind {
            if executable & !0o111 != 0 {
                return Err("An upload specifies invalid file permissions. Choose the files again.");
            }
            self.bytes = self.bytes.saturating_add(size);
            if self.bytes > MAX_BYTES {
                return Err("This upload exceeds 16 TiB. Upload the files in smaller groups.");
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upload_entry_path_dual_accepts_compact_base64_and_legacy_byte_array() {
        let entry = Entry { root: 0, path: b"project/crates/armada-core/src/home_files.rs".to_vec(), kind: Kind::File { size: 2048, executable: 0 } };
        let ask = Ask::Entry(entry.clone());
        let compact = ask.to_json_line(true).expect("compact upload entry");
        let legacy = ask.to_json_line(false).expect("legacy upload entry");
        assert!(compact.len() < legacy.len(), "compact upload frame must be smaller ({} vs {})", compact.len(), legacy.len());

        let compact_val: serde_json::Value = serde_json::from_str(&compact).unwrap();
        assert!(compact_val["path"].is_string());
        let legacy_val: serde_json::Value = serde_json::from_str(&legacy).unwrap();
        assert!(legacy_val["path"].is_array());

        let decoded_compact: Ask = serde_json::from_str(&compact).expect("decode compact");
        let decoded_legacy: Ask = serde_json::from_str(&legacy).expect("decode legacy");
        match (decoded_compact, decoded_legacy) {
            (Ask::Entry(a), Ask::Entry(b)) => {
                assert_eq!(a, entry);
                assert_eq!(b, entry);
            }
            other => panic!("unexpected decoded upload frames: {other:?}"),
        }
    }
}

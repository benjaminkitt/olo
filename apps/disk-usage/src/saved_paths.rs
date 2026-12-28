//! Older versions read only UTF-8 paths. A replacement character is a
//! legal filename, so never put a lossy label in a saved path.

use super::{ReviewItem, Saved, scan::Identity};
use serde::{Deserialize, Serialize};
use std::{ffi::OsString, os::unix::ffi::OsStringExt, path::PathBuf};

#[derive(Serialize, Deserialize, Default)]
pub(super) struct Stored {
    root: Option<PathBuf>,
    folder: Option<PathBuf>,
    collected: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    identities: Vec<Identity>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    review: Vec<ReviewItem>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    raw_paths: Vec<RawPath>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RawPath {
    Root(Vec<u8>),
    Folder(Vec<u8>),
    Collected(usize, Vec<u8>, Identity),
    Review(usize, Vec<u8>, bool),
}

impl From<Saved> for Stored {
    fn from(mut s: Saved) -> Self {
        let mut paths = s.root.iter().chain(&s.folder).chain(&s.collected).chain(s.review.iter().map(|item| &item.path));
        if paths.all(|p| p.to_str().is_some()) {
            return Self { root: s.root, folder: s.folder, collected: s.collected, identities: s.identities, review: s.review, raw_paths: Vec::new() };
        }
        s.separate_unverified();
        let mut out = Self::default();
        let raw_root = s.root.as_ref().is_some_and(|p| p.to_str().is_none());
        if let Some(root) = s.root.take_if(|_| raw_root) {
            out.raw_paths.push(RawPath::Root(root.into_os_string().into_vec()));
        }
        out.root = s.root;
        if let Some(folder) = s.folder.take_if(|p| raw_root || p.to_str().is_none()) {
            out.raw_paths.push(RawPath::Folder(folder.into_os_string().into_vec()));
        }
        out.folder = s.folder;
        for (at, (path, id)) in s.collected.into_iter().zip(s.identities).enumerate() {
            if raw_root || path.to_str().is_none() {
                out.raw_paths.push(RawPath::Collected(at, path.into_os_string().into_vec(), id));
            } else {
                out.collected.push(path);
                out.identities.push(id);
            }
        }
        for (at, item) in s.review.into_iter().enumerate() {
            if raw_root || item.path.to_str().is_none() {
                out.raw_paths.push(RawPath::Review(at, item.path.into_os_string().into_vec(), item.changed));
            } else {
                out.review.push(item);
            }
        }
        out
    }
}

impl From<Stored> for Saved {
    fn from(s: Stored) -> Self {
        let mut out = Saved { root: s.root, folder: s.folder, collected: s.collected, identities: s.identities, review: s.review };
        if s.raw_paths.is_empty() {
            return out;
        }
        out.separate_unverified();
        // Merge each saved position once, keeping paths and identities together.
        let mut collected = std::mem::take(&mut out.collected).into_iter();
        let mut ids = std::mem::take(&mut out.identities).into_iter();
        let mut review = std::mem::take(&mut out.review).into_iter();
        let path = |bytes| PathBuf::from(OsString::from_vec(bytes));
        for raw in s.raw_paths {
            match raw {
                RawPath::Root(bytes) => out.root = Some(path(bytes)),
                RawPath::Folder(bytes) => out.folder = Some(path(bytes)),
                RawPath::Collected(at, bytes, id) => {
                    let n = at.saturating_sub(out.collected.len());
                    out.collected.extend(collected.by_ref().take(n));
                    out.identities.extend(ids.by_ref().take(n));
                    out.collected.push(path(bytes));
                    out.identities.push(id);
                }
                RawPath::Review(at, bytes, changed) => {
                    out.review.extend(review.by_ref().take(at.saturating_sub(out.review.len())));
                    out.review.push(ReviewItem { path: path(bytes), changed, directory: false });
                }
            }
        }
        out.collected.extend(collected);
        out.identities.extend(ids);
        out.review.extend(review);
        out
    }
}

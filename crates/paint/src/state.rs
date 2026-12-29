//! The kit's private upgrade handoff contains the edited pixels, even
//! when the document has never had a name. Only a layered document
//! can carry the identity a subsequent Save checks before replacing it.

use std::{
    collections::HashMap,
    ffi::OsString,
    os::unix::ffi::OsStringExt as _,
    path::{Component, PathBuf},
    sync::Arc,
};

use olo_kit::files::Identity;
use serde::Deserialize as _;

use serde_json::{Value, json};

use super::bitmap::{Document, Layer, SIDE, Tile};

/// A PNG import and older snapshots carry only a suggested name. Never
/// look up a new identity here. A replacement during restart belongs
/// to the other writer and must still make Save fail.
pub(super) fn restored_file(state: &Value) -> Option<(PathBuf, Option<Identity>)> {
    let (bytes, identity) = if let Some(file) = state.get("file") {
        let [name, stamp] = file.as_array()?.as_slice() else { return None };
        if name.as_array()?.len() > 4096 {
            return None;
        }
        (Vec::<u8>::deserialize(name).ok()?, Option::<Identity>::deserialize(stamp).ok()?)
    } else {
        let name = state.get("path")?.as_str().filter(|name| name.len() <= 4096)?;
        (name.as_bytes().to_vec(), None)
    };
    if bytes.contains(&0) || bytes.ends_with(b"/") || bytes.ends_with(b"/.") {
        return None;
    }
    let path = PathBuf::from(OsString::from_vec(bytes));
    if !path.is_absolute() || path.file_name().is_none() || path.components().any(|c| c == Component::ParentDir) {
        return None;
    }
    Some((path, identity))
}

impl Document {
    pub fn snapshot(&self) -> Value {
        let mut by_tile = HashMap::new();
        let mut tiles = Vec::new();
        let mut layers = Vec::new();
        for layer in &self.layers {
            let refs: Vec<_> = layer
                .tiles
                .iter()
                .map(|tile| {
                    *by_tile.entry(Arc::as_ptr(tile)).or_insert_with(|| {
                        tiles.push(Value::String(tile.text().to_owned()));
                        tiles.len() - 1
                    })
                })
                .collect();
            layers.push(json!({"number":layer.number,"label":layer.label,"opacity":layer.opacity,"visible":layer.visible,"tiles":refs}));
        }
        let mut result = json!({"width":self.width,"height":self.height,"active":self.active,"layers":layers});
        result["tiles"] = Value::Array(tiles);
        result
    }

    pub fn restored(state: &Value) -> Option<Self> {
        let width = usize::try_from(state.get("width")?.as_u64()?).ok()?;
        let height = usize::try_from(state.get("height")?.as_u64()?).ok()?;
        let active = usize::try_from(state.get("active")?.as_u64()?).ok()?;
        let list = state.get("layers")?.as_array()?;
        let raw = state.get("tiles")?.as_array()?;
        if !Self::fits(width, height, list.len()) || active >= list.len() {
            return None;
        }
        let count = width.div_ceil(SIDE) * height.div_ceil(SIDE);
        if raw.len() > count * list.len() {
            return None;
        }
        let tiles = raw.iter().map(|tile| Tile::from_text(tile.as_str()?).map(Arc::new)).collect::<Option<Vec<_>>>()?;
        let mut layers = Vec::<Layer>::new();
        for layer in list {
            let number = u32::try_from(layer.get("number")?.as_u64()?).ok()?;
            let label = layer.get("label").and_then(Value::as_str).unwrap_or_default();
            if !Layer::valid_label(label) {
                return None;
            }
            let opacity = u8::try_from(layer.get("opacity")?.as_u64()?).ok()?;
            let visible = layer.get("visible")?.as_bool()?;
            let refs = layer.get("tiles")?.as_array()?;
            if opacity > 100 || layers.iter().any(|l| l.number == number) || refs.len() != count {
                return None;
            }
            let blocks = refs.iter().map(|id| tiles.get(usize::try_from(id.as_u64()?).ok()?).cloned()).collect::<Option<Vec<_>>>()?;
            layers.push(Layer { number, label: label.to_owned(), opacity, visible, tiles: blocks });
        }
        Some(Self { width, height, active, layers })
    }
}

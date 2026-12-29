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

use super::{
    Workspace,
    bitmap::{Document, History, Layer, MAX_BLOCKS, MAX_SLOTS, MAX_TILES, SIDE, Step, Tile},
    layers::Properties,
    selection::Selection,
};
use olo_kit::{Cx, WindowCx, style};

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

// One dictionary for the whole history. Only pixel blocks that changed
// need another entry. Keep the open document independently readable,
// even if a future version changes the history format.
#[derive(Default)]
struct Dictionary {
    ids: HashMap<*const Tile, usize>,
    blocks: Vec<Arc<Tile>>,
}

impl Dictionary {
    fn index(&mut self, tile: &Arc<Tile>) -> usize {
        *self.ids.entry(Arc::as_ptr(tile)).or_insert_with(|| {
            self.blocks.push(tile.clone());
            self.blocks.len() - 1
        })
    }

    fn encoded(&self) -> Value {
        Value::Array(self.blocks.iter().map(|t| Value::String(t.text().to_owned())).collect())
    }
}

const EXTRA_TILES: usize = 512;
const HISTORY_ROOM: usize = 12 << 20;

impl Document {
    pub fn snapshot(&self) -> Value {
        let mut dictionary = Dictionary::default();
        let mut state = self.indexed(&mut dictionary, true);
        state["tiles"] = dictionary.encoded();
        state
    }

    pub fn handoff(&self, history: &History) -> Value {
        let mut dictionary = Dictionary::default();
        let mut state = self.indexed(&mut dictionary, true);
        let base = dictionary.blocks.len();
        let mut room = HISTORY_ROOM;
        let mut undo = Vec::new();
        let mut redo = Vec::new();
        // Keep the nearest edits on either side of the current picture.
        // A large newly discarded layer cannot evict the document.
        'take: for i in 0..history.undo.len().max(history.redo.len()) {
            for (stack, packed) in [(&history.undo, &mut undo), (&history.redo, &mut redo)] {
                let Some(step) = stack.iter().rev().nth(i) else {
                    continue;
                };
                let start = dictionary.blocks.len();
                let same = match (&self.selection, &step.document.selection) {
                    (Some(a), Some(b)) => self.width == step.document.width && self.height == step.document.height && a.same(b),
                    (None, None) => true,
                    _ => false,
                };
                let mut record = step.document.indexed(&mut dictionary, !same);
                record["same_selection"] = Value::Bool(same);
                record["name"] = Value::String(step.name.clone());
                record["revision"] = Value::from(step.revision);
                // Reserve the worst-case Base64 size before encoding an
                // extra block. Include JSON container storage in the cap.
                let charge = (dictionary.blocks.len() - start) * 21900 + state_size(&record);
                if dictionary.blocks.len() > base + EXTRA_TILES || charge > room {
                    dictionary.blocks.truncate(start);
                    break 'take;
                }
                room -= charge;
                packed.push(record);
            }
        }
        state["tiles"] = dictionary.encoded();
        state["history"] = json!({"current":history.revision,"serial":history.seq,"saved":history.saved});
        state["history"]["undo"] = Value::Array(undo);
        state["history"]["redo"] = Value::Array(redo);
        state
    }

    fn indexed(&self, dictionary: &mut Dictionary, include_selection: bool) -> Value {
        let mut layers = Vec::new();
        for layer in &self.layers {
            let mut indices = |plane: &[Arc<Tile>]| plane.iter().map(|tile| dictionary.index(tile)).collect::<Vec<_>>();
            let refs = indices(&layer.tiles);
            let mask = layer.mask.as_deref().map(indices);
            layers.push(json!({"number":layer.number,"label":layer.label,"opacity":layer.opacity,"visible":layer.visible,"tiles":refs,"mask":mask,"props":layer.props}));
        }
        let mut result = json!({"width":self.width,"height":self.height,"active":self.active,"layers":layers});
        if include_selection && let Some(selection) = &self.selection {
            result["selection"] = selection.snapshot();
        }
        result
    }

    fn dictionary(state: &Value, limit: usize) -> Option<Vec<Arc<Tile>>> {
        let raw = state.get("tiles")?.as_array()?;
        if raw.len() > limit {
            return None;
        }
        raw.iter().map(|tile| Tile::from_text(tile.as_str()?)).collect()
    }

    pub fn restored(state: &Value) -> Option<Self> {
        let tiles = Self::dictionary(state, MAX_BLOCKS)?;
        Self::read_indexed(state, &tiles)
    }

    pub fn resume(state: &Value, dirty: bool) -> Option<(Self, History)> {
        let tiles = Self::dictionary(state, MAX_BLOCKS + EXTRA_TILES)?;
        let doc = Self::read_indexed(state, &tiles)?;
        let history = History::resume(&state["history"], &doc, &tiles, dirty).unwrap_or_else(|| History::new(dirty));
        Some((doc, history))
    }

    fn read_indexed(state: &Value, tiles: &[Arc<Tile>]) -> Option<Self> {
        let width = usize::try_from(state.get("width")?.as_u64()?).ok()?;
        let height = usize::try_from(state.get("height")?.as_u64()?).ok()?;
        let active = usize::try_from(state.get("active")?.as_u64()?).ok()?;
        let list = state.get("layers")?.as_array()?;
        if !Self::fits(width, height, list.len()) || active >= list.len() {
            return None;
        }
        let count = width.div_ceil(SIDE) * height.div_ceil(SIDE);
        let planes = list.len() + list.iter().filter(|l| !l["mask"].is_null()).count();
        if planes * count > MAX_SLOTS {
            return None;
        }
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
            let resolve = |refs: &[Value]| refs.iter().map(|id| tiles.get(usize::try_from(id.as_u64()?).ok()?).cloned()).collect::<Option<Vec<_>>>();
            let blocks = resolve(refs)?;
            let mask = if layer["mask"].is_null() {
                None
            } else {
                let refs = layer["mask"].as_array()?;
                if refs.len() != count {
                    return None;
                }
                Some(resolve(refs)?)
            };
            let props = if let Some(value) = layer.get("props") { Properties::deserialize(value).ok()? } else { Properties::default() };
            if !props.valid(mask.is_some()) {
                return None;
            }
            layers.push(Layer { number, label: label.to_owned(), opacity, visible, tiles: blocks, mask, props });
        }
        let selection = Selection::restore(width, height, &state["selection"]);
        let doc = Self { width, height, active, layers, selection, composite: Default::default() };
        doc.fits_pixels().then_some(doc)
    }
}

fn state_size(v: &Value) -> usize {
    24 + match v {
        Value::String(s) => s.len(),
        Value::Array(items) => items.iter().map(state_size).sum(),
        Value::Object(map) => map.iter().map(|(k, v)| k.len() + state_size(v)).sum(),
        _ => 0,
    }
}

impl History {
    fn resume(value: &Value, current: &Document, tiles: &[Arc<Tile>], dirty: bool) -> Option<Self> {
        let revision = value["current"].as_u64()?;
        let seq = value["serial"].as_u64()?;
        let saved = if dirty { value["saved"].as_u64().filter(|id| *id != revision) } else { Some(revision) };
        let before = value["undo"].as_array()?;
        let after = value["redo"].as_array()?;
        if seq < revision || seq > u64::MAX / 2 || before.len() + after.len() > 80 || state_size(value) > HISTORY_ROOM + 1024 {
            return None;
        }
        let mut history = Self { revision, seq, saved, ..Self::default() };
        let mut used = 0;
        for (records, stack, forward) in [(before, &mut history.undo, false), (after, &mut history.redo, true)] {
            for record in records {
                let name = record["name"].as_str().filter(|n| !n.is_empty() && n.len() <= 64 && Layer::valid_label(n))?.to_owned();
                let mut document = Document::read_indexed(record, tiles)?;
                if record["same_selection"].as_bool()? {
                    if current.selection.is_some() && (current.width, current.height) != (document.width, document.height) {
                        return None;
                    }
                    document.selection = current.selection.clone();
                }
                let (other, previous) = stack.last().map_or((current, revision), |s| (&s.document, s.revision));
                let step_revision = record["revision"].as_u64()?;
                if step_revision > seq || (forward && step_revision <= previous) || (!forward && step_revision >= previous) {
                    return None;
                }
                let cost = other.difference(&document).max(document.difference(other));
                used += cost;
                if used > MAX_TILES && before.len() + after.len() > 1 {
                    return None;
                }
                stack.push(Step { document, name, revision: step_revision, cost });
            }
            stack.reverse();
        }
        Some(history)
    }
}

impl Workspace {
    pub fn document_paths(&self) -> Vec<PathBuf> {
        self.path.iter().cloned().collect()
    }

    pub fn recovery_revision(&self, cx: &WindowCx) -> Option<u64> {
        // A rename or a text layer can be the only unsaved work. Compare
        // it with the layer so opening the field alone makes no copy.
        let name = self.naming.as_ref().and_then(|field| {
            let field = field.read(cx);
            (field.text() != self.doc.current().name()).then(|| style::key(field.text()))
        });
        let lettering = match &self.options {
            Some(super::Form::Text { field, size, text, new, .. }) => {
                let field = field.read(cx);
                let size = size.read(cx);
                let changed = if *new {
                    !field.text().is_empty()
                } else {
                    self.doc.current().props.text.as_ref() != Some(text) || field.text() != text.text || size.text().parse::<u16>().ok() != Some(text.size)
                };
                changed.then(|| style::key((field.text(), size.text(), &text.family, text.bold, text.italic, text.ink, text.placement.map(f32::to_bits), new)))
            }
            _ => None,
        };
        (self.history.dirty() || name.is_some() || lettering.is_some()).then(|| style::key((self.generation, self.history.revision(), name, lettering)))
    }

    pub fn recovery(&self, cx: &WindowCx) -> Box<dyn FnOnce() -> Value + Send> {
        let document = self.doc.clone();
        let draft = self.naming.as_ref().map(|f| f.read(cx).text().to_owned());
        let options = self.options.as_ref().filter(|form| matches!(form, super::Form::Text { .. })).map(|form| form.snapshot(cx));
        Box::new(move || {
            let mut state = document.snapshot();
            if let Some(name) = draft {
                state["draft"] = Value::String(name);
            }
            if let Some(form) = options {
                state["options"] = form;
            }
            state
        })
    }

    pub fn recover(&mut self, state: &Value, cx: &mut Cx<Self>) -> bool {
        if !self.ready() || self.dirty() || self.path.is_some() {
            return false;
        }
        let Some(doc) = Document::restored(state) else {
            return false;
        };
        self.install(doc, None, None, true);
        self.restore_draft(state, cx);
        cx.invalidate();
        true
    }

    pub fn distraction_free(&mut self, enabled: bool, cx: &mut Cx<Self>) {
        self.distraction_free = enabled;
        cx.invalidate();
    }
}

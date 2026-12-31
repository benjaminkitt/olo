//! The host grants access per request. This interface works on the
//! open painting, with no filenames, clipboard or filesystem commands.

use olo_kit::{Cx, WindowCx, style};
use serde_json::{Value, json};

use super::{
    Area, Dot, Nib, Tool, Workspace,
    bitmap::{Layer, Pixel},
    layers::Blend,
};

const OPS: &[&str] = &[
    "stroke",
    "line",
    "rectangle",
    "erase",
    "select",
    "deselect",
    "add_layer",
    "duplicate_layer",
    "remove_layer",
    "reorder_layer",
    "rename_layer",
    "opacity",
    "visibility",
    "blend",
    "lock_alpha",
    "undo",
    "redo",
];

impl Workspace {
    /// The same canvas can have a different edit target after switching
    /// layers, editing a mask or reshaping a selection. A freshly opened
    /// painting starts its own history at zero.
    pub fn agent_revision(&self, _: &WindowCx) -> u64 {
        let layer = self.doc.current();
        let target = (
            self.generation,
            self.history.revision(),
            self.history.seq,
            self.doc.active,
            layer.props.edit_mask,
            layer.opacity,
            self.doc.selection.as_ref().map(|s| s.target()),
            self.drag.is_some(),
            self.opacity_start.is_some(),
            self.ready(),
        );
        // Keep the opaque number exactly representable in JSON clients.
        style::key(target) & ((1_u64 << 53) - 1)
    }

    pub fn agent_document(&mut self, request: &Value, cx: &mut Cx<Self>) -> Result<Value, String> {
        let index = |key: &str| request.get(key).and_then(Value::as_u64).and_then(|n| usize::try_from(n).ok());
        let dot = |key: &str| serde_json::from_value::<Dot>(request[key].clone()).ok();
        let active = self.doc.active;
        let n = self.doc.layers.len();
        let at = index("layer").unwrap_or(active);
        let invalid = "Invalid Paint edit.";
        if at >= n || (request.get("layer").is_some() && index("layer").is_none()) {
            return Err(invalid.into());
        }
        match request.get("action").and_then(Value::as_str) {
            Some("inspect") => {
                let layers = self
                    .doc
                    .layers
                    .iter()
                    .enumerate()
                    .map(|(i, l)| {
                        json!({
                            "layer":i,"name":l.name(),"visible":l.visible,"opacity":l.opacity,"blend":l.props.blend,
                            "alpha_locked":l.props.lock_alpha,"mask":l.mask.is_some(),"editing_mask":l.props.edit_mask,
                            "text":l.props.text
                        })
                    })
                    .collect::<Vec<_>>();
                let mut answer = json!({"kind":"paint","width":self.doc.width,"height":self.doc.height,
                    "active":active,"layers":layers,"modified":self.dirty(),"busy":!self.ready(),
                    "selection":self.doc.selection.as_ref().map(|s|json!({"bounds":s.area,"rectangular":s.rectangular()})),
                    "revision":self.agent_revision(cx),"operations":OPS,"undo":self.history.can_undo(),"redo":self.history.can_redo()});
                if let Some(range) = request.get("range") {
                    let area = serde_json::from_value::<Area>(range.clone()).map_err(|_| invalid)?;
                    if !self.doc.area().contains(area.first) || !self.doc.area().contains(area.last) || area != Area::between(area.first, area.last) || area.width() * area.height() > 4096 {
                        return Err("Choose a range of up to 4096 canvas pixels.".into());
                    }
                    let mut pixels = Vec::with_capacity(area.width() * area.height());
                    for y in area.first.1..=area.last.1 {
                        for x in area.first.0..=area.last.0 {
                            let p = Dot(x, y);
                            pixels.push(if request.get("layer").is_some() { self.doc.layers[at].pixel(self.doc.cols(), p) } else { self.doc.sample(p) });
                        }
                    }
                    answer["rgba"] = json!(pixels);
                }
                Ok(answer)
            }
            Some("edit") => {
                if !self.ready() || self.drag.is_some() || self.opacity_start.is_some() || self.deferred {
                    return Err("Paint is busy.".into());
                }
                if request.get("revision").is_some() && request["revision"].as_u64() != Some(self.agent_revision(cx)) {
                    return Err("The painting changed. Inspect it again.".into());
                }
                let op = request.get("op").and_then(Value::as_str).ok_or(invalid)?;
                match op {
                    "stroke" | "line" | "rectangle" | "erase" | "select" => {
                        let from = dot("from").ok_or(invalid)?;
                        let to = if request.get("to").is_some() { dot("to").ok_or(invalid)? } else { from };
                        if !self.doc.area().contains(from) || !self.doc.area().contains(to) {
                            return Err(invalid.into());
                        }
                        if op == "select" {
                            self.doc.selection = Some(Area::between(from, to).into());
                        } else {
                            let layer = &self.doc.layers[at];
                            if !layer.editable() || (op == "erase" && !layer.erasable()) {
                                return Err(invalid.into());
                            }
                            let ink: Pixel = if op == "erase" { [0; 4] } else { serde_json::from_value(request["rgba"].clone()).map_err(|_| invalid)? };
                            let width = if request.get("width").is_some() { index("width").filter(|n| super::WIDTHS.contains(n)).ok_or(invalid)? } else { 1 };
                            let tool = match op {
                                "erase" => Tool::Erase,
                                "rectangle" => Tool::Box,
                                "line" => Tool::Line,
                                _ => Tool::Brush,
                            };
                            let old = self.doc.clone();
                            self.doc.active = at;
                            self.doc.stroke(from, to, Nib { tool, width, ink, clip: self.doc.bounds() });
                            if !self.doc.fits_pixels() {
                                self.doc = old;
                                return Err(super::bitmap::TOO_LARGE.into());
                            }
                            self.history.record(old, &self.doc, tool.label());
                        }
                    }
                    "deselect" => self.doc.selection = None,
                    "add_layer" | "duplicate_layer" if self.doc.can_add() && (op != "duplicate_layer" || self.doc.can_duplicate(at)) => {
                        self.edit(if op == "duplicate_layer" { "Duplicate Layer" } else { "Add Layer" }, |doc| {
                            doc.active = at;
                            doc.add(op == "duplicate_layer");
                        });
                    }
                    "remove_layer" if n > 1 => self.edit("Remove Layer", |doc| {
                        doc.layers.remove(at);
                        doc.active = at.min(n - 2);
                    }),
                    "reorder_layer" => self.reorder_layer(at, index("to").filter(|i| *i < n).ok_or(invalid)?),
                    "rename_layer" => {
                        let name = request["name"].as_str().map(str::trim).filter(|s| !s.is_empty() && Layer::valid_label(s)).ok_or(invalid)?;
                        self.edit("Rename Layer", |doc| doc.layers[at].label = name.to_owned());
                    }
                    "opacity" => {
                        let value = index("value").filter(|v| *v <= 100).ok_or(invalid)?;
                        self.edit("Opacity", |doc| doc.layers[at].opacity = value as u8);
                    }
                    "visibility" | "lock_alpha" if op == "visibility" || !self.doc.layers[at].props.edit_mask => {
                        let value = request["value"].as_bool().ok_or(invalid)?;
                        if op == "visibility" {
                            self.edit("Visible", |doc| doc.layers[at].visible = value);
                        } else {
                            self.edit("Lock Alpha", |doc| doc.layers[at].props.lock_alpha = value);
                        }
                    }
                    "blend" => {
                        let value = serde_json::from_value::<Blend>(request["value"].clone()).map_err(|_| invalid)?;
                        self.edit("Blend Mode", |doc| doc.layers[at].props.blend = value);
                    }
                    "undo" if self.history.can_undo() => self.jump_to(self.history.position() - 1),
                    "redo" if self.history.can_redo() => self.jump_to(self.history.position() + 1),
                    _ => return Err(invalid.into()),
                }
                cx.invalidate();
                Ok(json!({"revision":self.agent_revision(cx),"modified":self.dirty(),"active":self.doc.active}))
            }
            _ => Err(invalid.into()),
        }
    }
}

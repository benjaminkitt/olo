//! The host grants document access per request. The operations here edit
//! only this document, with the same bounds and history as pointer edits.

use super::{
    Workspace,
    document::{Ink, Kind, MAX_OBJECTS, Object, Pt, TypeStyle, valid_label},
    paths::Contour,
};
use olo_kit::{Cx, WindowCx};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::hash::{DefaultHasher, Hash, Hasher};

const OPS: &[&str] = &[
    "add",
    "path",
    "select",
    "label",
    "move",
    "transform",
    "style",
    "delete",
    "duplicate",
    "group",
    "ungroup",
    "align-left",
    "align-center",
    "align-right",
    "align-top",
    "align-middle",
    "align-bottom",
    "space-x",
    "space-y",
    "front",
    "back",
    "page",
    "page-add",
    "page-copy",
    "layer",
    "layer-add",
    "layer-move",
    "layer-lock",
    "layer-visible",
    "undo",
    "redo",
];

fn pt(value: &Value) -> Option<Pt> {
    let point = if let Some([x, y]) = value.as_array().map(Vec::as_slice) { Pt::new(x.as_f64()? as f32, y.as_f64()? as f32) } else { serde_json::from_value(value.clone()).ok()? };
    point.finite().then_some(point)
}

// A style edit should leave all unspecified fields alone, even when the
// selection contains objects with different colors or text styles.
fn patched<T: Serialize + DeserializeOwned>(current: T, properties: Option<&Value>) -> Option<T> {
    let Some(patch) = properties else { return Some(current) };
    let mut value = serde_json::to_value(current).ok()?;
    value.as_object_mut()?.extend(patch.as_object()?.clone());
    serde_json::from_value(value).ok()
}

impl Workspace {
    /// A selection is a target even when no file content changed. Include
    /// it in the grant check and in the revision returned by inspection.
    pub fn agent_revision(&self, cx: &WindowCx) -> u64 {
        let page = self.editor.committed();
        let mut hash = DefaultHasher::new();
        self.editor.revision.hash(&mut hash);
        page.drawing.active.hash(&mut hash);
        page.layer.hash(&mut hash);
        page.selection.hash(&mut hash);
        self.default_ink.hash(&mut hash);
        self.recovery_revision(cx).hash(&mut hash);
        self.editor.dragging().hash(&mut hash);
        // Keep the opaque revision exact for JSON clients using doubles.
        hash.finish() & ((1_u64 << 53) - 1)
    }

    pub fn agent_document(&mut self, request: &Value, cx: &mut Cx<Self>) -> Result<Value, String> {
        let page = self.editor.committed();
        let d = &page.drawing;
        let invalid = "Invalid Draw operation or selection.";
        let index = |key: &str| request[key].as_u64().map(|x| x as usize);
        let busy = self.pending.busy() || self.editor.dragging() || self.editing.is_some() || !self.pen.nodes.is_empty() || !self.inspector.drafts.is_empty();
        match request["action"].as_str() {
            Some("inspect") => {
                let start = index("start").unwrap_or(0).min(d.objects.len());
                let count = index("count").unwrap_or(32).min(64);
                let objects: Vec<_> = d
                    .objects
                    .iter()
                    .enumerate()
                    .skip(start)
                    .take(count)
                    .map(|(i, o)| {
                        let mut obj = json!({"id":i,"kind":o.kind,"layer":o.layer,"groups":o.groups,"hidden":o.hidden,"locked":o.locked,"editable":d.editable(i),"visible":d.visible(i),
                        "a":o.a,"b":o.b,"angle":o.angle,"label":o.label,"ink":o.ink,"text":o.text,"links":o.links,
                        "node_count":o.path.iter().map(|c|c.nodes.len()).sum::<usize>()});
                        if o.kind.line() {
                            obj["route"] = json!(d.route_at(i));
                        }
                        if request["nodes"] == true && count == 1 && o.kind == Kind::Path {
                            let first = index("node_start").unwrap_or_default();
                            let frame = o.frame();
                            let nodes = o.path.iter().enumerate().flat_map(|(j, c)| c.nodes.iter().map(move |k| (j, k))).skip(first).take(256);
                            obj["nodes"] = json!(nodes.map(|(j, k)| (j, k.map(|p| o.rotate(frame.0 + p.scaled(frame.size()))))).collect::<Vec<_>>());
                        }
                        obj
                    })
                    .collect();
                return Ok(json!({"kind":"draw","revision":self.agent_revision(cx),"busy":busy,"modified":self.editor.dirty(),
                    "active":d.active,"pages":d.pages.iter().map(|p|json!({"width":p.width,"height":p.height,"name":p.name})).collect::<Vec<_>>(),
                    "layers":d.layers,"guides":d.guides,"active_layer":page.layer,"selection":page.selection,"total":d.objects.len(),"objects":objects,
                    "operations":OPS,"undo":self.editor.undo_name(),"redo":self.editor.redo_name()}));
            }
            Some("edit") if busy => return Err("Finish the active Draw edit first.".into()),
            Some("edit") => {}
            _ => return Err(invalid.into()),
        }
        if request.get("revision").is_some() && request["revision"].as_u64() != Some(self.agent_revision(cx)) {
            return Err("The drawing changed. Inspect it again.".into());
        }
        let op = request["op"].as_str().filter(|s| OPS.contains(s)).ok_or(invalid)?;
        let was = self.editor.revision;
        match op {
            "select" => {
                let ids = serde_json::from_value::<Vec<usize>>(request["ids"].clone()).map_err(|_| invalid)?;
                if ids.len() > MAX_OBJECTS || ids.iter().any(|&i| i >= d.objects.len() || !d.editable(i)) {
                    return Err(invalid.into());
                }
                let p = &mut self.editor.page;
                p.selection.clear();
                let inside = request["inside_groups"] == true;
                for i in ids {
                    if !p.selection.contains(&i) {
                        p.pick_object(i, true, inside);
                    }
                }
            }
            "add" | "path" if page.can_add() => {
                let text = request["label"].as_str().unwrap_or_default();
                if !valid_label(text) {
                    return Err(invalid.into());
                }
                let ink = if let Some(value) = request.get("ink") { serde_json::from_value::<Ink>(value.clone()).map_err(|_| invalid)? } else { self.default_ink };
                if !ink.valid() {
                    return Err(invalid.into());
                }
                let mut obj = if op == "path" {
                    let paths: Vec<Contour> = serde_json::from_value(request["contours"].clone()).map_err(|_| invalid)?;
                    if paths.iter().map(|p| p.nodes.len()).sum::<usize>() > 1024 {
                        return Err(invalid.into());
                    }
                    Object::from_contours(ink, paths).ok_or(invalid)?
                } else {
                    let kind = request["kind"].as_str().and_then(Kind::tool).ok_or(invalid)?;
                    let a = pt(&request["a"]).ok_or(invalid)?;
                    let b = pt(&request["b"]).ok_or(invalid)?;
                    let mut o = Object::new(kind, ink, a, b);
                    if let Some(links) = request.get("links") {
                        o.links = serde_json::from_value(links.clone()).map_err(|_| invalid)?;
                        if !kind.connector() || o.links.iter().flatten().any(|&i| i >= d.objects.len() || !d.visible(i) || d.objects[i].kind.line()) {
                            return Err(invalid.into());
                        }
                    }
                    o
                };
                if obj.a != d.clamp(obj.a) || obj.b != d.clamp(obj.b) {
                    return Err(invalid.into());
                }
                obj.label = text.into();
                self.editor.edit("Draw Shape", |p| p.append(obj));
            }
            "label" if page.single().is_some() => {
                let label = request["label"].as_str().filter(|s| valid_label(s)).ok_or(invalid)?;
                self.editor.change("Edit Label", |o| o.label = label.into());
            }
            "style" if page.selected().is_some() => {
                let ink = request.get("ink");
                let text = request.get("text");
                let mut changes = Vec::with_capacity(page.selection.len());
                for &i in &page.selection {
                    let obj = &d.objects[i];
                    let mut paint: Ink = patched(obj.ink, ink).filter(|v| v.valid()).ok_or(invalid)?;
                    if let Some(ink) = ink
                        && ink.get("color").is_some()
                        && ink.get("stroke_rgb").is_none()
                    {
                        paint.stroke_rgb = None;
                    }
                    let mut style: TypeStyle = patched(obj.text.clone(), text).ok_or(invalid)?;
                    if let Some(text) = text {
                        if text.get("weight").is_some() && style.weight != 0 {
                            style.set_weight(style.weight);
                        } else if text.get("bold").is_some() {
                            style.set_weight(if style.bold { 700 } else { 400 });
                        }
                        if text.get("mono").is_some() && text.get("family").is_none() {
                            style.family.clear();
                        }
                    }
                    if !style.valid() {
                        return Err(invalid.into());
                    }
                    changes.push((i, paint, style));
                }
                self.editor.edit("Appearance", |p| {
                    let objects = &mut p.revise().objects;
                    for (i, ink, text) in changes {
                        objects[i].ink = ink;
                        objects[i].text = text;
                    }
                });
            }
            "move" => self.editor.nudge(pt(&request["by"]).ok_or(invalid)?),
            "transform" => {
                self.editor.property(request["field"].as_str().ok_or(invalid)?, request["value"].as_f64().ok_or(invalid)? as f32);
            }
            "page" | "layer" => {
                let i = index("index").ok_or(invalid)?;
                if !self.panel_action(&format!("{op}:{i}"), cx) {
                    return Err(invalid.into());
                }
            }
            "add" | "path" | "label" | "style" => return Err(invalid.into()),
            "undo" => self.editor.undo(),
            "redo" => self.editor.redo(),
            _ => {
                if !self.action(op, cx) {
                    return Err(invalid.into());
                }
            }
        }
        if !matches!(op, "select" | "page" | "layer") && was == self.editor.revision {
            return Err("No objects changed. Check the selection, bounds and layer locks.".into());
        }
        self.node = None;
        cx.invalidate();
        Ok(json!({"revision":self.agent_revision(cx),"active":self.editor.page.drawing.active,"selection":self.editor.page.selection}))
    }
}

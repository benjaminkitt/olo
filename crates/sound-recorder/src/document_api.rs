//! This endpoint has no transport or file commands. Every accepted edit
//! produces one reversible change in the same history as a pointer edit.

use crate::{
    Workspace,
    timeline::{Channels, Cue, Document, Effect},
};
use olo_kit::{Cx, WindowCx};
use serde_json::{Value, json};

const OPS: &[&str] = &[
    "trim",
    "delete",
    "split",
    "marker",
    "remove-marker",
    "mute",
    "solo",
    "new-track",
    "remove-track",
    "fade-in",
    "fade-out",
    "reset-fx",
    "gain",
    "equalizer",
    "compress",
    "reduce-noise",
    "route",
    "mix",
    "rename-track",
    "metadata",
    "move-clip",
    "undo",
    "redo",
];

fn integer(request: &Value, key: &str, min: i64, max: i64) -> Result<i64, String> {
    request[key].as_i64().filter(|n| (min..=max).contains(n)).ok_or_else(|| format!("Expected {key} between {min} and {max}."))
}

fn text(request: &Value, key: &str, limit: usize) -> Result<String, String> {
    request[key].as_str().filter(|s| s.len() <= limit && !s.chars().any(char::is_control)).map(str::to_owned).ok_or_else(|| format!("Expected a short {key} without control characters."))
}

fn describe(doc: &Document, request: &Value, revision: u64) -> Value {
    let start = request["offset"].as_u64().unwrap_or(0) as usize;
    let count = request["limit"].as_u64().unwrap_or(32).clamp(1, 64) as usize;
    let track = request["track"].as_u64().map_or(doc.track, |n| n as usize).min(doc.scene.tracks.len() - 1);
    let tracks: Vec<_> = doc
        .scene
        .tracks
        .iter()
        .enumerate()
        .map(|(i, t)| {
            json!({
                "index":i,"name":t.name,"parts":t.parts.len(),"frames":t.end(),"gain":t.gain,"pan":t.pan,"channels":t.channels,"mute":t.mute,"solo":t.solo
            })
        })
        .collect();
    let parts: Vec<_> = doc.scene.tracks[track]
        .parts
        .iter()
        .skip(start)
        .take(count)
        .map(|p| {
            json!({
                "start":p.at,"end":p.end(),"source":p.source,"sourceOffset":p.offset,"effects":p.fx
            })
        })
        .collect();
    let cues = |points: &[Cue]| points.iter().skip(start).take(count).map(|p| json!({"at":p.at,"text":p.text.chars().take(512).collect::<String>()})).collect::<Vec<_>>();
    json!({
        "title":doc.scene.title,"notes":doc.scene.notes.chars().take(2048).collect::<String>(),"rate":doc.scene.rate,
        "frames":doc.scene.end(),"selection":[doc.edit.anchor,doc.edit.cursor],"master":doc.scene.master,
        "track":track,"tracks":tracks,"parts":parts,"markers":cues(&doc.scene.markers),"transcript":cues(&doc.scene.words),
        "markerCount":doc.scene.markers.len(),"segmentCount":doc.scene.words.len(),"revision":revision,"version":doc.version,
        "dirty":doc.dirty(),"canUndo":!doc.undo.is_empty(),"canRedo":!doc.redo.is_empty(),
        "operations":OPS,"units":"Project sample frames. The end frame is excluded."
    })
}

pub(super) fn apply(doc: &mut Document, r: &Value) -> Result<(), String> {
    let op = r["op"].as_str().filter(|op| OPS.contains(op)).ok_or("Unknown audio edit.")?;
    if let Some(expected) = r.get("version")
        && expected.as_u64() != Some(doc.version)
    {
        return Err("The project changed. Inspect it again.".into());
    }
    let before = doc.clone();
    let mut next = before.clone();
    if r.get("track").is_some() {
        next.track = integer(r, "track", 0, next.scene.tracks.len() as i64 - 1)? as usize;
    }
    if r.get("start").is_some() || r.get("end").is_some() {
        let start = integer(r, "start", 0, next.scene.end() as i64)? as usize;
        let end = if r.get("end").is_some() { integer(r, "end", start as i64, next.scene.end() as i64)? as usize } else { start };
        next.edit.anchor = start;
        next.edit.cursor = end;
    }
    let edited = match op {
        "gain" => next.effect("Apply gain", Some(Effect::Gain(integer(r, "db", -96, 24)? as f32))),
        "equalizer" => next.effect("Equalizer", Some(Effect::Tone { low: integer(r, "low", -24, 24)? as i8, middle: integer(r, "middle", -24, 24)? as i8, high: integer(r, "high", -24, 24)? as i8 })),
        "compress" => next.effect("Compress", Some(Effect::Compressor { threshold: integer(r, "threshold", -80, 0)? as i8, ratio: integer(r, "ratio", 1, 20)? as u8 })),
        "reduce-noise" => next.effect("Reduce noise", Some(Effect::ReduceNoise { floor: integer(r, "floor", -96, -12)? as i8 })),
        "route" => {
            let route: Channels = serde_json::from_value(r["channels"].clone()).map_err(|_| "Choose Stereo, Left, Right, Swap or Mono.")?;
            next.effect("Channel routing", Some(Effect::Channels(route)))
        }
        "mix" => {
            let gain = integer(r, "gain", -96, 24)? as i8;
            let pan = integer(r, "pan", -100, 100)? as i8;
            next.change("Track mix", |s, i| {
                s.tracks[i].gain = gain;
                s.tracks[i].pan = pan;
            })
        }
        "rename-track" => {
            let name = text(r, "name", 800)?;
            next.change("Rename track", |s, i| s.tracks[i].name = name)
        }
        "marker" if r.get("text").is_some() => next.mark(Some(text(r, "text", 512)?)),
        "metadata" => {
            let title = text(r, "title", 800)?;
            let notes = text(r, "notes", 4096)?;
            next.change("Edit metadata", |s, _| {
                s.title = title;
                s.notes = notes;
            })
        }
        "move-clip" => {
            let at = integer(r, "at", 0, crate::timeline::FRAME_LIMIT as i64)? as usize;
            let dest = integer(r, "destination", 0, next.scene.tracks.len() as i64 - 1)? as usize;
            next.move_clip(next.edit.cursor, dest, at)
        }
        _ => next.edit(op),
    };
    if !edited {
        return Err("The selected audio does not support that edit.".into());
    }
    if !matches!(op, "undo" | "redo")
        && let Some(step) = next.undo.last_mut()
    {
        step.edit = before.edit;
        step.track = before.track;
    }
    *doc = next;
    Ok(())
}

impl Workspace {
    /// Match a pending review to the document and range the person saw.
    /// The serial distinguishes a freshly opened document with the same
    /// edit number. Undo and a subsequent branch have different versions.
    pub fn agent_revision(&self, cx: &WindowCx) -> u64 {
        let target = self.doc.as_ref().map(|d| (d.version, d.next, d.track, d.edit.anchor, d.edit.cursor, d.view.clone()));
        olo_kit::style::key((self.serial, target, self.recovery_revision(cx))) & ((1u64 << 53) - 1)
    }

    pub fn agent_document(&mut self, request: &Value, cx: &mut Cx<Self>) -> Result<Value, String> {
        let revision = self.agent_revision(cx);
        if request["action"] == "inspect" {
            return Ok(self.doc.as_ref().map_or_else(|| json!({"tracks":[],"frames":0,"operations":[],"revision":revision}), |d| describe(d, request, revision)));
        }
        if let Some(expected) = request.get("revision")
            && expected.as_u64() != Some(revision)
        {
            return Err("The project changed. Inspect it again.".into());
        }
        if request["action"] != "edit" || !self.idle() {
            return Err("An audio edit requires an idle project.".into());
        }
        let doc = self.doc.as_mut().ok_or("Open an audio project first.")?;
        apply(doc, request)?;
        self.last_adjustment = None;
        self.inspector.sync(doc, cx);
        cx.invalidate();
        Ok(describe(self.doc.as_ref().unwrap(), &Value::Null, self.agent_revision(cx)))
    }
}

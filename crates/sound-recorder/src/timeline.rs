//! Frame positions are in the project's sample rate. Cuts change ranges
//! into immutable takes, so even a small edit to a long recording is cheap.

use std::{ops::Range, path::PathBuf, sync::Arc};

use olo_kit::tr;
use serde::{Deserialize, Serialize};

use crate::{
    Edit,
    audio::{Clip, MAX_BYTES, Result},
};

pub const TRACK_LIMIT: usize = 64;
pub const SOURCE_LIMIT: usize = 256;
pub const PROJECT_BYTES: usize = 1024 * 1024 * 1024;
pub const HISTORY_LIMIT: usize = 64;
pub const FRAME_LIMIT: usize = 384_000 * 60 * 60 * 8;
pub const PART_LIMIT: usize = 8192;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Channels {
    #[default]
    Stereo,
    Left,
    Right,
    Swap,
    Mono,
}

impl Channels {
    pub const ALL: [Self; 5] = [Self::Stereo, Self::Left, Self::Right, Self::Swap, Self::Mono];

    pub fn name(self) -> &'static str {
        match self {
            Self::Stereo => "Stereo",
            Self::Left => "Left only",
            Self::Right => "Right only",
            Self::Swap => "Swap channels",
            Self::Mono => "Mono",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Effect {
    Gain(f32),
    Fade { start: i64, length: usize, rising: bool },
    Tone { low: i8, middle: i8, high: i8 },
    Compressor { threshold: i8, ratio: u8 },
    ReduceNoise { floor: i8 },
    Channels(Channels),
}

impl Effect {
    pub fn valid(&self) -> bool {
        match *self {
            Self::Gain(db) => (-96.0..=96.0).contains(&db),
            Self::Fade { start, length, .. } => start.unsigned_abs() <= FRAME_LIMIT as u64 && length != 0 && length <= FRAME_LIMIT,
            Self::Tone { low, middle, high } => [low, middle, high].iter().all(|x| (-24..=24).contains(x)),
            Self::Compressor { threshold, ratio } => (-80..=0).contains(&threshold) && (1..=20).contains(&ratio),
            Self::ReduceNoise { floor } => (-96..=-12).contains(&floor),
            Self::Channels(_) => true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Part {
    pub source: usize,
    pub at: usize,
    pub offset: usize,
    pub len: usize,
    pub fx: Vec<Effect>,
}

impl Part {
    pub fn new(source: usize, at: usize, len: usize) -> Self {
        Self { source, at, len, offset: 0, fx: Vec::new() }
    }

    pub fn end(&self) -> usize {
        self.at + self.len
    }

    pub fn within(&self, span: Range<usize>) -> Option<Self> {
        let at = self.at.max(span.start);
        let end = self.end().min(span.end);
        (at < end).then(|| Self { at, offset: self.offset + at - self.at, len: end - at, ..self.clone() })
    }

    pub fn source_frames(&self, span: Range<usize>, rate: u32, source_rate: u32) -> Range<usize> {
        let at = self.offset + span.start - self.at;
        let to = at + span.len();
        at * source_rate as usize / rate as usize..(to * source_rate as usize).div_ceil(rate as usize)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Track {
    pub name: String,
    pub parts: Vec<Part>,
    pub gain: i8,
    pub pan: i8,
    pub mute: bool,
    pub solo: bool,
    pub channels: Channels,
}

impl Track {
    pub fn new(name: String, parts: Vec<Part>) -> Self {
        Self { name, parts, gain: 0, pan: 0, mute: false, solo: false, channels: Channels::Stereo }
    }

    pub fn end(&self) -> usize {
        self.parts.last().map_or(0, Part::end)
    }

    pub fn split(&mut self, at: usize) -> bool {
        let Some(i) = self.parts.iter().position(|p| p.at < at && at < p.end()) else { return false };
        let right = self.parts[i].within(at..self.parts[i].end()).unwrap();
        self.parts[i].len = at - self.parts[i].at;
        self.parts.insert(i + 1, right);
        true
    }

    /// Lift the time between the cuts and move later material by the
    /// difference between the old duration and the inserted duration.
    pub fn splice(&mut self, span: Range<usize>, insert: Vec<Part>, width: usize) {
        self.split(span.start);
        self.split(span.end);
        self.parts.retain(|p| !span.contains(&p.at));
        for p in &mut self.parts {
            if p.at >= span.end {
                p.at = p.at - span.len() + width;
            }
        }
        self.parts.extend(insert);
        self.parts.sort_by_key(|p| p.at);
    }

    pub fn region(&self, at: usize) -> Option<Range<usize>> {
        self.parts.iter().find(|p| p.at <= at && at < p.end()).map(|p| p.at..p.end())
    }

    pub fn apply(&mut self, range: Range<usize>, fx: Option<Effect>) -> bool {
        let mut changed = false;
        self.split(range.start);
        self.split(range.end);
        for part in self.parts.iter_mut().filter(|p| range.contains(&p.at)) {
            match fx.clone() {
                Some(mut effect) => {
                    if part.fx.len() >= 24 {
                        return false;
                    }
                    // Anchor fades in the source. A later split retains
                    // the gain at the cut on both sides.
                    if let Effect::Fade { ref mut start, .. } = effect {
                        *start = (range.start + part.offset) as i64 - part.at as i64;
                    }
                    part.fx.push(effect);
                    changed = true;
                }
                None => {
                    changed |= !part.fx.is_empty();
                    part.fx.clear();
                }
            }
        }
        changed
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Cue {
    pub at: usize,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Scene {
    pub rate: u32,
    pub tracks: Vec<Track>,
    pub markers: Vec<Cue>,
    #[serde(serialize_with = "serialize_arc", deserialize_with = "deserialize_arc")]
    pub words: Arc<Vec<Cue>>,
    pub title: String,
    pub notes: String,
    pub master: i8,
}

impl Scene {
    pub fn end(&self) -> usize {
        self.tracks.iter().map(Track::end).max().unwrap_or(0)
    }

    pub fn trim(&mut self, span: Range<usize>) {
        for track in &mut self.tracks {
            track.parts = track
                .parts
                .iter()
                .filter_map(|part| {
                    let mut p = part.within(span.clone())?;
                    p.at -= span.start;
                    Some(p)
                })
                .collect();
        }
        for points in [&mut self.markers, Arc::make_mut(&mut self.words)] {
            points.retain(|p| span.contains(&p.at));
            for p in points {
                p.at -= span.start;
            }
        }
    }

    // A worst-case allowance for JSON escaping and fixed field names.
    // Reserve room for the current scene and one complete undo step.
    fn estimate(&self) -> usize {
        8192 + 6 * (self.title.len() + self.notes.len())
            + self.tracks.iter().map(|t| 256 + 6 * t.name.len() + t.parts.iter().map(|p| 128 + p.fx.len() * 112).sum::<usize>()).sum::<usize>()
            + self.words.iter().chain(&self.markers).map(|c| 48 + 6 * c.text.len()).sum::<usize>()
    }

    pub fn limits(&self) -> bool {
        !self.tracks.is_empty()
            && self.tracks.len() <= TRACK_LIMIT
            && self.tracks.iter().map(|t| t.parts.len()).sum::<usize>() <= PART_LIMIT
            && self.markers.len() <= 2048
            && self.words.len() <= 32768
            && self.end() <= FRAME_LIMIT
            && self.estimate() <= 12 * 1024 * 1024
    }

    /// Reject malformed project and recovery data before any frame
    /// arithmetic, allocation based on a duration or audio read.
    pub fn validate(&self, assets: &[Arc<Clip>]) -> bool {
        if !(1..=384_000).contains(&self.rate)
            || !(-96..=24).contains(&self.master)
            || self.title.len() > 1024
            || self.notes.len() > 65536
            || self.words.iter().chain(&self.markers).any(|m| m.at > FRAME_LIMIT || m.text.len() > 8192)
        {
            return false;
        }
        for track in &self.tracks {
            if track.name.len() > 1024 || !(-96..=24).contains(&track.gain) || !(-100..=100).contains(&track.pan) {
                return false;
            }
            let mut previous = 0;
            for p in &track.parts {
                let Some(audio) = assets.get(p.source) else { return false };
                if p.at < previous
                    || p.at > FRAME_LIMIT
                    || p.len == 0
                    || p.len > FRAME_LIMIT
                    || p.offset > FRAME_LIMIT
                    || p.offset + p.len > duration(audio, self.rate)
                    || p.fx.len() > 24
                    || !p.fx.iter().all(Effect::valid)
                {
                    return false;
                }
                previous = p.end();
            }
        }
        self.limits()
    }
}

pub fn duration(clip: &Clip, rate: u32) -> usize {
    (clip.waveform.frames * rate as usize).div_ceil(clip.take.spec.sample_rate as usize)
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Step {
    pub action: String,
    #[serde(serialize_with = "serialize_arc", deserialize_with = "deserialize_arc")]
    pub scene: Arc<Scene>,
    pub edit: Edit,
    pub track: usize,
    pub version: u64,
}

#[derive(Clone)]
pub struct Document {
    pub assets: Vec<Arc<Clip>>,
    pub scene: Arc<Scene>,
    pub track: usize,
    pub edit: Edit,
    pub saved: Option<u64>,
    pub path: Option<PathBuf>,
    pub opened: Option<olo_kit::files::Identity>,
    pub restored_name: Option<String>,
    pub undo: Vec<Step>,
    pub redo: Vec<Step>,
    pub version: u64,
    pub next: u64,
    pub view: Range<usize>,
}

impl Document {
    pub fn new(clip: Clip, path: Option<PathBuf>) -> Self {
        let title = path.as_deref().and_then(|p| p.file_stem()).map(olo_kit::files::display_basename).unwrap_or_else(|| tr!("Recording").to_owned());
        let rate = clip.take.spec.sample_rate;
        let n = clip.waveform.frames;
        let scene = Scene { rate, tracks: vec![Track::new(title.clone(), vec![Part::new(0, 0, n)])], title, notes: String::new(), markers: vec![], words: Arc::default(), master: 0 };
        let saved = path.as_ref().map(|_| 1);
        Self {
            assets: vec![Arc::new(clip)],
            scene: Arc::new(scene),
            track: 0,
            edit: Edit::new(0..n),
            view: 0..n,
            saved,
            path,
            opened: None,
            restored_name: None,
            undo: vec![],
            redo: vec![],
            version: 1,
            next: 2,
        }
    }

    pub fn recorded(current: Option<Self>, clip: Clip, title: String) -> Result<Self> {
        if let Some(mut doc) = current {
            doc.add(clip, title, Placement::Track)?;
            return Ok(doc);
        }
        let mut doc = Self::new(clip, None);
        let scene = Arc::make_mut(&mut doc.scene);
        scene.tracks[0].name = title.clone();
        scene.title = title;
        Ok(doc)
    }

    pub fn dirty(&self) -> bool {
        self.saved != Some(self.version)
    }

    pub fn name(&self) -> String {
        self.path.as_deref().and_then(|path| path.file_name()).map(olo_kit::files::display_basename).or_else(|| self.restored_name.clone()).unwrap_or_else(|| self.scene.title.clone())
    }

    pub fn selected(&self) -> &Track {
        &self.scene.tracks[self.track]
    }

    pub fn target(&self) -> Range<usize> {
        let selection = self.edit.selection();
        if selection.is_empty() { self.edit.frames.clone() } else { selection }
    }

    pub fn snapshot(&self, action: String) -> Step {
        Step { action, scene: self.scene.clone(), edit: self.edit.clone(), track: self.track, version: self.version }
    }

    /// No audio or waveform is copied into an undo step. Keep a bounded
    /// number of edit lists and cap their aggregate complexity as well.
    pub fn commit(&mut self, label: &str, scene: Scene, selected: usize, selection: Range<usize>) -> bool {
        if !scene.limits() || *self.scene == scene || selected >= scene.tracks.len() {
            return false;
        }
        self.undo.push(self.snapshot(label.to_string()));
        let branching = !self.redo.is_empty();
        self.redo.clear();
        let mut budget = 30 * 1024 * 1024 - scene.estimate();
        let keep = self
            .undo
            .iter()
            .rev()
            .take(HISTORY_LIMIT)
            .take_while(|s| {
                let cost = s.scene.estimate();
                if cost > budget {
                    return false;
                }
                budget -= cost;
                true
            })
            .count();
        let forgotten = self.undo.len() - keep;
        self.undo.drain(..forgotten);
        let old = self.edit.frames.clone();
        self.scene = Arc::new(scene);
        if branching || forgotten > 0 {
            self.prune();
        }
        self.track = selected;
        self.version = self.next;
        self.next += 1;
        self.edit.frames = 0..self.scene.end();
        self.edit.anchor = selection.start.min(self.scene.end());
        self.edit.cursor = selection.end.min(self.scene.end());
        if self.view == old || self.view.end > self.scene.end() || self.view.is_empty() {
            self.view = self.edit.frames.clone();
        }
        self.reveal();
        true
    }

    pub fn change(&mut self, label: &str, f: impl FnOnce(&mut Scene, usize)) -> bool {
        let mut scene = (*self.scene).clone();
        f(&mut scene, self.track);
        self.commit(label, scene, self.track, self.edit.selection())
    }

    pub fn restore_step(&mut self, redo: bool) -> bool {
        let Some(s) = (if redo { self.redo.pop() } else { self.undo.pop() }) else { return false };
        let reverse = self.snapshot(s.action);
        if redo {
            self.undo.push(reverse);
        } else {
            self.redo.push(reverse);
        }
        self.scene = s.scene;
        self.track = s.track;
        self.edit = s.edit;
        self.version = s.version;
        self.view = self.edit.frames.clone();
        true
    }

    pub fn seek(&mut self, frame: usize, extend: bool) {
        self.edit.cursor = frame.min(self.scene.end());
        if !extend {
            self.edit.anchor = self.edit.cursor;
        }
        self.reveal();
    }

    pub fn reveal(&mut self) {
        if self.edit.cursor < self.view.start || self.edit.cursor > self.view.end {
            self.pan(self.edit.cursor.saturating_sub(self.view.len() / 2));
        }
    }

    pub fn pan(&mut self, at: usize) {
        let len = self.view.len().min(self.scene.end());
        let at = at.min(self.scene.end() - len);
        self.view = at..at + len;
    }

    pub fn zoom(&mut self, factor: f64, anchor: usize) {
        let end = self.scene.end();
        if end == 0 {
            return;
        }
        let len = ((self.view.len() as f64 * factor).round() as usize).clamp(1, end);
        let fraction = anchor.saturating_sub(self.view.start) as f64 / self.view.len().max(1) as f64;
        let start = anchor.saturating_sub((len as f64 * fraction.clamp(0., 1.)).round() as usize).min(end - len);
        self.view = start..start + len;
    }

    /// Undo retains complete takes. After a different edit replaces
    /// Redo, no file or private backup should retain abandoned samples.
    fn prune(&mut self) {
        let mut keep = vec![false; self.assets.len()];
        for scene in std::iter::once(&self.scene).chain(self.undo.iter().chain(&self.redo).map(|s| &s.scene)) {
            for p in scene.tracks.iter().flat_map(|t| &t.parts) {
                keep[p.source] = true;
            }
        }
        if keep.iter().all(|&yes| yes) {
            return;
        }
        let mut ids = vec![0; keep.len()];
        for (i, a) in std::mem::take(&mut self.assets).into_iter().enumerate() {
            if keep[i] {
                ids[i] = self.assets.len();
                self.assets.push(a);
            }
        }
        if keep[..self.assets.len()].iter().all(|&yes| yes) {
            return;
        }
        for scene in std::iter::once(&mut self.scene).chain(self.undo.iter_mut().chain(&mut self.redo).map(|s| &mut s.scene)) {
            for p in Arc::make_mut(scene).tracks.iter_mut().flat_map(|t| &mut t.parts) {
                p.source = ids[p.source];
            }
        }
    }

    pub fn source_bytes(&self) -> usize {
        self.assets.iter().map(|c| c.waveform.frames * (c.take.spec.channels * c.take.spec.bits_per_sample / 8) as usize).sum()
    }

    pub fn room(&self) -> bool {
        if !self.redo.is_empty() && (self.assets.len() >= SOURCE_LIMIT || self.source_bytes() + MAX_BYTES > PROJECT_BYTES) {
            let mut next = self.clone();
            next.redo.clear();
            next.prune();
            return next.room();
        }
        self.edit.selection().start.saturating_add(MAX_BYTES / 2 * self.scene.rate as usize / 48_000) < FRAME_LIMIT
            && self.scene.estimate() + 8192 < 12 * 1024 * 1024
            && self.assets.len() < SOURCE_LIMIT
            && self.scene.tracks.len() < TRACK_LIMIT
            && self.scene.tracks.iter().map(|t| t.parts.len()).sum::<usize>() < PART_LIMIT
            && self.source_bytes() + MAX_BYTES <= PROJECT_BYTES
    }

    pub fn add(&mut self, clip: Clip, title: String, where_to: Placement) -> Result<()> {
        let source = self.assets.len();
        let len = duration(&clip, self.scene.rate);
        let mut scene = (*self.scene).clone();
        let bytes = clip.waveform.frames * (clip.take.spec.channels * clip.take.spec.bits_per_sample / 8) as usize;
        if !self.redo.is_empty() && (source >= SOURCE_LIMIT || self.source_bytes() + bytes > PROJECT_BYTES) {
            let mut next = self.clone();
            next.redo.clear();
            next.prune();
            next.add(clip, title, where_to)?;
            *self = next;
            return Ok(());
        }
        if source >= SOURCE_LIMIT || self.source_bytes() + bytes > PROJECT_BYTES || len == 0 || len > FRAME_LIMIT {
            return Err(tr!("This project has no room for another take.").into());
        }
        let range = self.edit.selection();
        let mut track = self.track;
        let (at, action) = match where_to {
            Placement::Track => {
                track = scene.tracks.len();
                scene.tracks.push(Track::new(title, vec![Part::new(source, range.start, len)]));
                (range.start, tr!("Add track"))
            }
            Placement::Join => {
                let span = self.target();
                scene.tracks[track].splice(span.clone(), vec![Part::new(source, span.start, len)], len);
                (span.start, tr!("Join Clips"))
            }
            Placement::Paste => {
                scene.tracks[track].splice(range.clone(), vec![Part::new(source, range.start, len)], len);
                if scene.tracks.len() == 1 {
                    scene.move_cues(range.clone(), len);
                }
                (range.start, tr!("Paste"))
            }
        };
        self.assets.push(Arc::new(clip));
        if !self.commit(action, scene, track, at..at + len) {
            self.assets.pop();
            return Err(tr!("This project has no room for another take.").into());
        }
        Ok(())
    }

    pub fn move_clip(&mut self, from: usize, to_track: usize, to_frame: usize) -> bool {
        if to_track >= self.scene.tracks.len() || to_frame > FRAME_LIMIT {
            return false;
        }
        let mut scene = (*self.scene).clone();
        let source = &mut scene.tracks[self.track];
        let Some(i) = source.parts.iter().position(|p| from >= p.at && from < p.end()) else { return false };
        let mut part = source.parts.remove(i);
        part.at = to_frame;
        let span = part.at..part.end();
        let target = &mut scene.tracks[to_track];
        if target.parts.iter().any(|p| p.at < span.end && p.end() > span.start) {
            return false;
        }
        target.parts.push(part);
        target.parts.sort_by_key(|p| p.at);
        self.commit(tr!("Move clip"), scene, to_track, span)
    }

    pub fn effect(&mut self, label: &str, fx: Option<Effect>) -> bool {
        let mut scene = (*self.scene).clone();
        if !scene.tracks[self.track].apply(self.target(), fx) {
            return false;
        }
        self.commit(label, scene, self.track, self.edit.selection())
    }

    pub fn mark(&mut self, name: Option<String>) -> bool {
        let at = self.edit.cursor;
        if let Some(i) = self.scene.markers.iter().position(|m| m.at == at) {
            let Some(text) = name else { return false };
            return self.change(tr!("Edit marker"), move |s, _| s.markers[i].text = text);
        }
        self.change(tr!("Add marker"), move |s, _| {
            let text = name.unwrap_or_else(|| tr!("Marker {}", s.markers.len() + 1));
            let i = s.markers.partition_point(|m| m.at < at);
            s.markers.insert(i, Cue { at, text });
        })
    }

    pub fn edit(&mut self, command: &str) -> bool {
        if command == "marker" {
            return self.mark(None);
        }
        let mut scene = (*self.scene).clone();
        let index = self.track;
        let range = self.edit.selection();
        let at = self.edit.cursor;
        let count = scene.tracks.len();
        let track = &mut scene.tracks[index];
        match command {
            "trim" if self.edit.can_trim() => {
                scene.trim(range);
                self.commit(tr!("Trim"), scene, index, 0..0)
            }
            "delete" | "cut" if !range.is_empty() => {
                track.splice(range.clone(), vec![], 0);
                if scene.tracks.len() == 1 {
                    scene.move_cues(range.clone(), 0);
                }
                self.commit(if command == "cut" { tr!("Cut") } else { tr!("Delete") }, scene, index, range.start..range.start)
            }
            "split" => {
                let right = track.split(range.end);
                if !track.split(range.start) && !right {
                    return false;
                }
                self.commit(tr!("Split"), scene, index, range)
            }
            "remove-marker" => {
                scene.markers.retain(|m| m.at != at);
                self.commit(tr!("Remove marker"), scene, index, range)
            }
            "mute" => {
                track.mute = !track.mute;
                self.commit(tr!("Mute"), scene, index, range)
            }
            "solo" => {
                track.solo = !track.solo;
                self.commit(tr!("Solo"), scene, index, range)
            }
            "remove-track" if count > 1 => {
                scene.tracks.remove(index);
                let next = index.min(scene.tracks.len() - 1);
                self.commit(tr!("Remove track"), scene, next, range)
            }
            "new-track" => {
                let i = scene.tracks.len();
                scene.tracks.push(Track::new(tr!("Track {}", i + 1), vec![]));
                self.commit(tr!("Add track"), scene, i, range)
            }
            "undo" => self.restore_step(false),
            "redo" => self.restore_step(true),
            "select-all" => {
                self.edit.anchor = 0;
                self.edit.cursor = self.scene.end();
                true
            }
            "zoom-in" => {
                self.zoom(0.5, at);
                true
            }
            "zoom-out" => {
                self.zoom(2., at);
                true
            }
            "zoom-selection" if !range.is_empty() => {
                self.view = range;
                true
            }
            "zoom-fit" => {
                self.view = self.edit.frames.clone();
                true
            }
            "previous-marker" => {
                let target = self.scene.markers.iter().rev().find(|m| m.at < at).map_or(0, |m| m.at);
                self.seek(target, false);
                true
            }
            "next-marker" => {
                let target = self.scene.markers.iter().find(|m| m.at > at).map_or(self.scene.end(), |m| m.at);
                self.seek(target, false);
                true
            }
            "fade-in" | "fade-out" => {
                let rising = command == "fade-in";
                self.effect(if rising { tr!("Fade in") } else { tr!("Fade out") }, Some(Effect::Fade { start: 0, length: self.target().len(), rising }))
            }
            "reset-fx" => self.effect(tr!("Remove effects"), None),
            _ => false,
        }
    }
}

#[derive(Clone, Copy)]
pub enum Placement {
    Track,
    Paste,
    Join,
}

impl Scene {
    pub fn move_cues(&mut self, span: Range<usize>, inserted: usize) {
        for points in [&mut self.markers, Arc::make_mut(&mut self.words)] {
            points.retain(|p| !span.contains(&p.at));
            for p in points {
                if p.at >= span.end {
                    p.at = p.at - span.len() + inserted;
                }
            }
        }
    }
}

fn serialize_arc<T: Serialize, S: serde::Serializer>(scene: &Arc<T>, s: S) -> std::result::Result<S::Ok, S::Error> {
    scene.as_ref().serialize(s)
}
fn deserialize_arc<'d, T: Deserialize<'d>, D: serde::Deserializer<'d>>(d: D) -> std::result::Result<Arc<T>, D::Error> {
    T::deserialize(d).map(Arc::new)
}

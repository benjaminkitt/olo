//! A project carries every take referenced by the edit history. It never
//! asks the filesystem for a path supplied by a project or a recovery file.
//! A small first record lets Tracker read the overview without the audio.

use hound::{SampleFormat, WavSpec};
use olo_kit::{
    files::{Identity, entry::Entry},
    tr,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs::File,
    io::{Read, Write},
    ops::Range,
    os::unix::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::{
    audio::{self, Clip, MAX_BYTES, Peak, Result, Take},
    timeline::{Document, FRAME_LIMIT, HISTORY_LIMIT, PROJECT_BYTES, SOURCE_LIMIT, Step, TRACK_LIMIT},
};

pub const EXT: &str = "olorec";
pub const RECOVERY: &str = "project.olorec";
const MAGIC: &[u8; 8] = b"OLREC1\r\n";
const SUMMARY_LIMIT: usize = 32 * 1024;
const INDEX_LIMIT: usize = 32 * 1024 * 1024;
const COLUMNS: usize = 256;

fn error(e: impl std::fmt::Display) -> String {
    e.to_string()
}
fn invalid() -> String {
    tr!("This Sound Recorder project is damaged or incomplete.").into()
}

#[derive(Serialize, Deserialize)]
pub struct Summary {
    pub title: String,
    pub notes: String,
    pub tracks: usize,
    frames: usize,
    rate: u32,
    waveform: Vec<[i8; 2]>,
}

impl Summary {
    fn new(doc: &Document) -> Self {
        let s = &doc.scene;
        let frames = s.end();
        let mut waveform = vec![[0i8; 2]; COLUMNS];
        let solo = s.tracks.iter().any(|t| t.solo);
        for track in &s.tracks {
            if track.mute || solo && !track.solo {
                continue;
            }
            let gain = crate::mix::gain(track.gain as f32 + s.master as f32);
            for part in &track.parts {
                let clip = &doc.assets[part.source];
                let from = part.at * COLUMNS / frames;
                let to = (part.end() * COLUMNS).div_ceil(frames);
                for (x, column) in waveform.iter_mut().enumerate().take(to).skip(from) {
                    let left = (x * frames / COLUMNS).max(part.at);
                    let right = ((x + 1) * frames).div_ceil(COLUMNS).min(part.end());
                    let Peak { low, high } = clip.waveform.peak(part.source_frames(left..right, s.rate, clip.take.spec.sample_rate));
                    column[0] = column[0].min((low * gain * 127.) as i8);
                    column[1] = column[1].max((high * gain * 127.) as i8);
                }
            }
        }
        Self { title: s.title.clone(), notes: s.notes.chars().take(512).collect(), tracks: s.tracks.len(), frames, rate: s.rate, waveform }
    }

    pub fn read(input: &mut impl Read) -> Result<Self> {
        let mut signature = [0; 8];
        input.read_exact(&mut signature).map_err(|_| invalid())?;
        if &signature != MAGIC {
            return Err(invalid());
        }
        let s: Self = serde_json::from_slice(&read_blob(input, SUMMARY_LIMIT)?).map_err(|_| invalid())?;
        if !(1..=384000).contains(&s.rate) || s.frames > FRAME_LIMIT || !(1..=TRACK_LIMIT).contains(&s.tracks) || s.title.len() > 1024 || s.notes.len() > 2048 || s.waveform.len() != COLUMNS {
            return Err(invalid());
        }
        Ok(s)
    }

    pub fn description(&self) -> String {
        let seconds = self.frames / self.rate as usize;
        format!("{}:{:02} · {} Hz · {} {}", seconds / 60, seconds % 60, self.rate, self.tracks, if self.tracks == 1 { tr!("track") } else { tr!("tracks") })
    }
}

pub fn preview(mut bytes: &[u8], edge: u32) -> Option<(Vec<u8>, u32, u32, String)> {
    let summary = Summary::read(&mut bytes).ok()?;
    let width = edge.clamp(1, 2048) as usize;
    let height = (width * 5 / 8).max(1);
    let mut rgba = Vec::with_capacity(width * height * 4);
    for y in 0..height {
        for x in 0..width {
            let [low, high] = summary.waveform[x * COLUMNS / width];
            let centre = (height / 2) as i32;
            let amplitude = height as i32 * 3 / 8;
            let top = centre - (high as i32 * amplitude / 127);
            let bottom = centre - (low as i32 * amplitude / 127);
            rgba.extend_from_slice(if (top..=bottom).contains(&(y as i32)) {
                &[101, 212, 225, 255]
            } else if (x * 8) % width < 8 {
                &[41, 65, 91, 255]
            } else {
                &[25, 43, 63, 255]
            });
        }
    }
    Some((rgba, width as u32, height as u32, summary.description()))
}

#[derive(Serialize, Deserialize)]
struct Source {
    channels: u16,
    rate: u32,
    bits: u16,
    float: bool,
    frames: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stamp: Option<[u8; 24]>,
}

impl Source {
    fn new(clip: &Arc<Clip>) -> Self {
        let spec = clip.take.spec;
        Self { channels: spec.channels, rate: spec.sample_rate, bits: spec.bits_per_sample, float: spec.sample_format == SampleFormat::Float, frames: clip.waveform.frames, stamp: None }
    }

    fn spec(&self) -> Result<WavSpec> {
        let spec = WavSpec { channels: self.channels, sample_rate: self.rate, bits_per_sample: self.bits, sample_format: if self.float { SampleFormat::Float } else { SampleFormat::Int } };
        audio::validate(spec)?;
        if self.frames == 0 || self.frames > MAX_BYTES / audio::stride(spec) {
            return Err(invalid());
        }
        Ok(spec)
    }
}

#[derive(Serialize, Deserialize)]
struct Index {
    sources: Vec<Source>,
    current: Step,
    undo: Vec<Step>,
    redo: Vec<Step>,
    view: Range<usize>,
}

impl Index {
    fn new(doc: &Document) -> Self {
        Self { sources: doc.assets.iter().map(Source::new).collect(), current: doc.snapshot(String::new()), undo: doc.undo.clone(), redo: doc.redo.clone(), view: doc.view.clone() }
    }

    fn size(&self) -> Result<usize> {
        if self.sources.len() > SOURCE_LIMIT || self.undo.len() + self.redo.len() > HISTORY_LIMIT {
            return Err(invalid());
        }
        let mut size = 0;
        for source in &self.sources {
            size += source.frames * audio::stride(source.spec()?);
            if size > PROJECT_BYTES {
                return Err(invalid());
            }
        }
        Ok(size)
    }

    fn document(self, assets: Vec<Arc<Clip>>) -> Result<Document> {
        if self.sources.len() != assets.len() {
            return Err(invalid());
        }
        let mut versions = std::collections::HashSet::new();
        for s in self.undo.iter().chain(&self.redo).chain([&self.current]) {
            if !s.scene.validate(&assets)
                || s.track >= s.scene.tracks.len()
                || s.action.len() > 1024
                || s.edit.frames != (0..s.scene.end())
                || s.edit.anchor > s.scene.end()
                || s.edit.cursor > s.scene.end()
                || !versions.insert(s.version)
                || s.version > u64::MAX / 2
            {
                return Err(invalid());
            }
        }
        let end = self.current.scene.end();
        if self.view.start > self.view.end || self.view.end > end || self.view.is_empty() && end != 0 {
            return Err(invalid());
        }
        Ok(Document {
            assets,
            scene: self.current.scene,
            edit: self.current.edit,
            track: self.current.track,
            version: self.current.version,
            next: versions.into_iter().max().unwrap() + 1,
            saved: None,
            path: None,
            opened: None,
            restored_name: None,
            view: self.view,
            undo: self.undo,
            redo: self.redo,
        })
    }
}

fn read_blob(reader: &mut impl Read, max: usize) -> Result<Vec<u8>> {
    let mut size = [0; 4];
    reader.read_exact(&mut size).map_err(|_| invalid())?;
    let len = u32::from_le_bytes(size) as usize;
    if len == 0 || len > max {
        return Err(invalid());
    }
    let mut data = vec![0; len];
    reader.read_exact(&mut data).map_err(|_| invalid())?;
    Ok(data)
}

fn write_blob(out: &mut impl Write, data: &[u8], max: usize) -> Result<()> {
    if data.len() > max {
        return Err(tr!("The edit history is too large for one project.").into());
    }
    out.write_all(&(data.len() as u32).to_le_bytes()).map_err(error)?;
    out.write_all(data).map_err(error)
}

fn write_index(doc: &Document, index: &Index, out: &mut impl Write) -> Result<()> {
    out.write_all(MAGIC).map_err(error)?;
    write_blob(out, &serde_json::to_vec(&Summary::new(doc)).map_err(error)?, SUMMARY_LIMIT)?;
    write_blob(out, &serde_json::to_vec(index).map_err(error)?, INDEX_LIMIT)?;
    Ok(())
}

pub fn write(doc: &Document, out: &mut impl Write, mut progress: impl FnMut(usize, usize) -> Result<()>) -> Result<()> {
    let total = doc.source_bytes();
    progress(0, total)?;
    write_index(doc, &Index::new(doc), out)?;
    let mut done = 0;
    let mut buffer = vec![0u8; 128 * 1024];
    for asset in &doc.assets {
        let bytes = asset.waveform.frames * audio::stride(asset.take.spec);
        for at in (0..bytes).step_by(buffer.len()) {
            let count = buffer.len().min(bytes - at);
            asset.take.read_at(&mut buffer[..count], at).map_err(error)?;
            out.write_all(&buffer[..count]).map_err(error)?;
            done += count;
            progress(done, total)?;
        }
    }
    Ok(())
}

pub fn read(input: impl Read, progress: impl FnMut(usize, usize) -> Result<()>) -> Result<Document> {
    read_from(input, None, progress)
}

fn read_from(mut input: impl Read, private: Option<(&Path, u32)>, mut progress: impl FnMut(usize, usize) -> Result<()>) -> Result<Document> {
    let summary = Summary::read(&mut input)?;
    let index: Index = serde_json::from_slice(&read_blob(&mut input, INDEX_LIMIT)?).map_err(|_| invalid())?;
    let total = index.size()?;
    let mut assets = Vec::with_capacity(index.sources.len());
    let mut done = 0;
    let mut buffer = vec![0u8; 128 * 1024];
    for (i, source) in index.sources.iter().enumerate() {
        if source.stamp.is_some() && private.is_none() {
            return Err(invalid());
        }
        let mut block = None;
        let take = Take::new(source.spec()?)?;
        let bytes = source.frames * audio::stride(take.spec);
        for at in (0..bytes).step_by(buffer.len()) {
            let count = buffer.len().min(bytes - at);
            progress(done + at / 2, total)?;
            if at.is_multiple_of(CHUNK)
                && let Some(stamp) = source.stamp
            {
                let (dir, uid) = private.ok_or_else(invalid)?;
                block = Some(Block::new(i, at, bytes, stamp).open(dir, uid)?);
            }
            if let Some(reader) = &mut block { reader.read_exact(&mut buffer[..count]) } else { input.read_exact(&mut buffer[..count]) }.map_err(|_| invalid())?;
            take.append(&buffer[..count]).map_err(error)?;
        }
        let waveform = take.waveform(source.frames, |n, frames| progress(done + bytes / 2 + bytes * n / frames / 2, total))?;
        done += bytes;
        assets.push(Arc::new(Clip { take, waveform }));
    }
    let doc = index.document(assets)?;
    if doc.scene.rate != summary.rate || doc.scene.end() != summary.frames || doc.scene.tracks.len() != summary.tracks || doc.scene.title != summary.title || input.read(&mut [0]).map_err(error)? != 0
    {
        return Err(invalid());
    }
    progress(total, total)?;
    Ok(doc)
}

pub fn open(path: &Path, progress: impl FnMut(usize, usize) -> Result<()>) -> Result<Document> {
    let input = Entry::open_to_read(path).map_err(error)?.ok_or_else(invalid)?.read_file().map_err(error)?;
    let before = Identity::of(&input.metadata().map_err(error)?);
    let mut doc = read(&input, progress)?;
    if before != Identity::of(&input.metadata().map_err(error)?) {
        return Err(tr!("This file changed while it was opening. Choose it again.").into());
    }
    doc.path = Some(path.into());
    doc.saved = Some(doc.version);
    doc.opened = Some(before);
    Ok(doc)
}

// Only complete blocks are shared with the previous snapshot. A take
// that is growing always writes a fresh tail. Every snapshot can be
// moved or deleted without affecting another snapshot's data.
const CHUNK: usize = 4 * 1024 * 1024;
const BLOCK_MAGIC: &[u8; 8] = b"OLPCM1\r\n";

fn private_directory(dir: &Path) -> Result<u32> {
    use std::os::unix::fs::MetadataExt;
    let here = std::fs::symlink_metadata(dir).map_err(error)?;
    let uid = std::fs::metadata(olo_xdg::runtime_dir()).map_err(error)?.uid();
    if !here.is_dir() || here.uid() != uid || here.mode() & 0o077 != 0 {
        return Err(invalid());
    }
    Ok(uid)
}

fn private_file(dir: &Path, name: &str, uid: u32, single: bool) -> Result<File> {
    use std::os::unix::fs::MetadataExt;
    let input = Entry::leaf(dir, name.as_ref()).map_err(error)?.read_file().map_err(error)?;
    let m = input.metadata().map_err(error)?;
    if !m.is_file() || m.uid() != uid || m.mode() & 0o7777 != 0o600 || single && m.nlink() != 1 {
        return Err(invalid());
    }
    Ok(input)
}

fn new_file(dir: &Path, name: &str) -> Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    File::options().write(true).create_new(true).mode(0o600).open(dir.join(name)).map_err(error)
}

struct Block {
    index: usize,
    number: usize,
    bytes: usize,
    stamp: [u8; 24],
}

impl Block {
    fn new(index: usize, at: usize, total: usize, stamp: [u8; 24]) -> Self {
        Self { index, number: at / CHUNK, bytes: (total - at).min(CHUNK), stamp }
    }

    fn name(&self) -> String {
        format!("take-{}-{}.pcm", self.index, self.number)
    }

    fn header(&self) -> [u8; 40] {
        let mut head = [0; 40];
        head[..8].copy_from_slice(BLOCK_MAGIC);
        head[8..12].copy_from_slice(&(self.index as u32).to_le_bytes());
        head[12..16].copy_from_slice(&(self.number as u32).to_le_bytes());
        head[16..].copy_from_slice(&self.stamp);
        head
    }

    fn open(&self, dir: &Path, uid: u32) -> Result<File> {
        let mut file = private_file(dir, &self.name(), uid, false)?;
        let mut head = [0; 40];
        if file.metadata().map_err(error)?.len() != (head.len() + self.bytes) as u64 {
            return Err(invalid());
        }
        file.read_exact(&mut head).map_err(|_| invalid())?;
        if head != self.header() {
            return Err(invalid());
        }
        Ok(file)
    }

    fn write(&self, take: &Take, dir: &Path, previous: Option<&Path>, uid: u32, buffer: &mut [u8]) -> Result<()> {
        let name = self.name();
        if self.bytes == CHUNK
            && let Some(old) = previous
            && let Ok(before) = self.open(old, uid)
            && std::fs::hard_link(old.join(&name), dir.join(&name)).is_ok()
        {
            let after = self.open(dir, uid)?;
            if Identity::of(&before.metadata().map_err(error)?) != Identity::of(&after.metadata().map_err(error)?) {
                return Err(invalid());
            }
            return Ok(());
        }
        let mut out = new_file(dir, &name)?;
        out.write_all(&self.header()).map_err(error)?;
        for offset in (0..self.bytes).step_by(buffer.len()) {
            let count = (self.bytes - offset).min(buffer.len());
            take.read_at(&mut buffer[..count], self.number * CHUNK + offset).map_err(error)?;
            out.write_all(&buffer[..count]).map_err(error)?;
        }
        out.sync_all().map_err(error)
    }
}

pub fn recover(dir: &Path, progress: impl FnMut(usize, usize) -> Result<()>) -> Result<Document> {
    let uid = private_directory(dir)?;
    let input = private_file(dir, RECOVERY, uid, true)?;
    read_from(input, Some((dir, uid)), progress)
}

fn snapshot(dir: &Path, previous: Option<&Path>, doc: &Document) -> Result<()> {
    let uid = private_directory(dir)?;
    let previous = previous.filter(|old| old.parent() == dir.parent() && private_directory(old) == Ok(uid));
    let mut out = new_file(dir, RECOVERY)?;
    let mut index = Index::new(doc);
    let mut buffer = vec![0; 128 * 1024];
    for (i, asset) in doc.assets.iter().enumerate() {
        let bytes = asset.waveform.frames * audio::stride(asset.take.spec);
        let stamp = asset.take.stamp()?;
        index.sources[i].stamp = Some(stamp);
        for at in (0..bytes).step_by(CHUNK) {
            Block::new(i, at, bytes, stamp).write(&asset.take, dir, previous, uid, &mut buffer)?;
        }
    }
    write_index(doc, &index, &mut out)?;
    out.sync_all().map_err(error)
}

pub fn backup(dir: &Path, previous: Option<&Path>, doc: &Document) -> Value {
    if snapshot(dir, previous, doc).is_ok() { json!({"version":2}) } else { Value::Null }
}
pub fn handoff(doc: &Document) -> Value {
    let takes: Vec<_> = doc.assets.iter().map(|a| a.take.handoff()).collect();
    // A flat string keeps the upgrade payload bounded even for long
    // transcripts. Audio remains in the private process holds.
    json!({"index":serde_json::to_string(&Index::new(doc)).expect("finite edit list"),
        "takes":takes,"name":doc.name(),"dirty":doc.dirty(),"savedVersion":doc.saved,
        "file":doc.path.as_ref().map(|p|(p.as_os_str().as_bytes(),doc.opened))})
}

pub fn restore(saved: &Value, mut progress: impl FnMut(usize, usize) -> Result<()>) -> Result<Document> {
    let mut doc = if saved["take"].is_object() {
        // Original Recorder kept a single take and absolute trim points.
        let clip = Clip::restore(&saved["take"], &mut progress)?;
        let mut doc = Document::new(clip, None);
        if let Ok([start, end, anchor, cursor]) = serde_json::from_value::<[usize; 4]>(saved["edit"].clone())
            && start < end
            && end <= doc.scene.end()
        {
            doc.edit.anchor = start;
            doc.edit.cursor = end;
            doc.edit("trim");
            doc.edit.anchor = anchor.clamp(start, end) - start;
            doc.edit.cursor = cursor.clamp(start, end) - start;
        }
        doc
    } else {
        let index: Index = if let Some(text) = saved["index"].as_str().filter(|s| s.len() <= INDEX_LIMIT) {
            serde_json::from_str(text).map_err(|_| invalid())?
        } else {
            serde_json::from_value(saved["index"].clone()).map_err(|_| invalid())?
        };
        index.size()?;
        let takes = saved["takes"].as_array().ok_or_else(invalid)?;
        if takes.len() != index.sources.len() {
            return Err(invalid());
        }
        let mut assets = Vec::new();
        for (raw, source) in takes.iter().zip(&index.sources) {
            let clip = Clip::restore(raw, &mut progress)?;
            if clip.waveform.frames < source.frames || clip.take.spec != source.spec()? {
                return Err(invalid());
            }
            assets.push(Arc::new(clip));
        }
        index.document(assets)?
    };
    doc.restored_name = saved["name"].as_str().filter(|s| !s.is_empty() && s.len() <= 255 && !s.contains('/') && !s.chars().any(char::is_control)).map(str::to_owned);
    if saved["dirty"] == false {
        doc.saved = Some(doc.version)
    } else {
        doc.saved = saved["savedVersion"].as_u64().filter(|&v| doc.undo.iter().chain(&doc.redo).any(|s| s.version == v));
    }
    // Only a private, same-process upgrade can carry the destination.
    // No path is read from a public project or a recovery copy.
    if saved["index"].is_string()
        && let Ok((bytes, identity)) = serde_json::from_value::<(Vec<u8>, Option<Identity>)>(saved["file"].clone())
        && bytes.first() == Some(&b'/')
        && bytes.len() <= 4096
        && !bytes.contains(&0)
    {
        let path = PathBuf::from(std::ffi::OsString::from_vec(bytes));
        if path.extension().is_some_and(|e| e.eq_ignore_ascii_case(EXT)) {
            doc.opened = identity;
        }
        doc.path = Some(path);
    }
    if saved["pending"].is_object() {
        // Capture can append after the last display update. Read every
        // complete frame from the hold once the old worker is gone.
        let clip = Clip::restore(&saved["pending"], &mut progress)?;
        let title = saved["title"].as_str().filter(|s| s.len() <= 1024).unwrap_or(tr!("Recording"));
        return Document::recorded(Some(doc), clip, title.to_owned());
    }
    Ok(doc)
}

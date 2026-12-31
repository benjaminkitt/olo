//! A playback reader renders the same edit list as Export. The untouched
//! single-clip path preserves the source samples bit for bit.

use hound::{SampleFormat, WavSpec};
use olo_kit::tr;
use olo_preview::input::Input;
use std::{
    f32::consts::{PI, TAU},
    io::{self, Read, Seek, SeekFrom},
    ops::Range,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use crate::{
    audio::{self, Clip, MAX_BYTES, Result, Take},
    timeline::{Channels, Document, Effect, PART_LIMIT, Part, Scene, Track},
};

const BLOCK: usize = 2048;
type Frame = [f32; 2];

/// A block reads one coherent set of faders. Playback holds no lock
/// while it opens a file, runs filters or talks to the audio server.
#[derive(Clone)]
pub struct Console {
    scene: Arc<Mutex<Arc<Scene>>>,
    repeat: Arc<AtomicBool>,
}

impl Console {
    pub fn update(&self, doc: &Document) {
        *self.scene.lock().unwrap() = doc.scene.clone();
    }

    pub fn repeat(&self, on: bool) {
        self.repeat.store(on, Ordering::Release);
    }
}

#[derive(Clone)]
pub struct Mix {
    pub scene: Arc<Scene>,
    pub assets: Vec<Arc<Clip>>,
    // A clip edit is baked before the track fader. Faders and routing
    // must still apply exactly once after joining or pasting the result.
    track: Option<usize>,
    console: Option<Console>,
}

impl Mix {
    pub fn of(doc: &Document) -> Self {
        Self { scene: doc.scene.clone(), assets: doc.assets.clone(), track: None, console: None }
    }

    pub fn live(doc: &Document) -> (Self, Console) {
        let console = Console { scene: Arc::new(Mutex::new(doc.scene.clone())), repeat: Arc::new(AtomicBool::new(false)) };
        (Self { console: Some(console.clone()), ..Self::of(doc) }, console)
    }

    pub fn isolated(doc: &Document) -> Self {
        Self { track: Some(doc.track), ..Self::of(doc) }
    }

    pub fn direct(&self, span: Range<usize>) -> Option<(Arc<Take>, Range<usize>)> {
        if self.console.is_some() {
            return None;
        }
        let track = if let Some(i) = self.track {
            &self.scene.tracks[i]
        } else {
            let [track] = self.scene.tracks.as_slice() else { return None };
            if track.pan != 0 || track.gain != 0 || track.mute || track.channels != Channels::Stereo || self.scene.master != 0 {
                return None;
            }
            track
        };
        let part = track.parts.iter().find(|p| p.at <= span.start && span.end <= p.end() && p.fx.is_empty())?;
        let source = &self.assets[part.source];
        if self.scene.rate != source.take.spec.sample_rate || span.is_empty() {
            return None;
        }
        let at = part.offset + span.start - part.at;
        Some((source.take.clone(), at..at + span.len()))
    }

    pub fn input(&self, span: Range<usize>) -> Input {
        if let Some((take, frames)) = self.direct(span.clone()) {
            return take.input(frames);
        }
        self.stream(span, false)
    }

    /// A live source can stop at any loop boundary. Exports and clipboard
    /// readers always have the exact length of the selected interval.
    pub fn playback(&self, span: Range<usize>) -> Input {
        self.stream(span, true)
    }

    fn stream(&self, span: Range<usize>, playback: bool) -> Input {
        let mix = self.clone();
        Input::new("wav", "Sound Recorder", move || {
            let stream = Stream::new(mix.clone(), span.clone(), playback)?;
            let len = stream.len();
            Ok((Box::new(stream), len))
        })
    }

    pub fn walk(&self, span: Range<usize>, mut block: impl FnMut(usize, &[Frame]) -> Result<()>) -> Result<()> {
        let mut renderer = Renderer::new(self.clone());
        for at in (span.start..span.end).step_by(BLOCK) {
            let rendered = renderer.render(at..(at + BLOCK).min(span.end)).map_err(|e| e.to_string())?;
            block(at, &rendered)?;
        }
        Ok(())
    }

    pub fn join(&self, span: Range<usize>, progress: impl FnMut(usize, usize) -> Result<()>) -> Result<Clip> {
        if span.len() > MAX_BYTES / 8 {
            return Err(tr!("Select a shorter section to join.").into());
        }
        Clip::read(self.input(span).open()?.0, progress)
    }

    pub fn normalization(&self, span: Range<usize>, mut progress: impl FnMut(usize, usize) -> Result<()>) -> Result<f32> {
        let mut peak = 0f32;
        self.walk(span.clone(), |at, block| {
            for sample in block.iter().flatten() {
                peak = peak.max(sample.abs());
            }
            progress(at + block.len() - span.start, span.len())
        })?;
        if peak == 0. {
            return Err(tr!("The selection is silent.").into());
        }
        Ok((-1. - 20. * peak.log10()).clamp(-96., 96.))
    }

    /// A sustained quiet interval is cut at both ends with 20 ms of
    /// breathing room. Keep very short inter-word gaps.
    pub fn silences(&self, span: Range<usize>, threshold: i8, millis: usize, mut progress: impl FnMut(usize, usize) -> Result<()>) -> Result<Vec<Range<usize>>> {
        let rate = self.scene.rate as usize;
        let pad = rate / 50;
        let min = (millis * rate / 1000).max(2 * pad + 1);
        let level = gain(threshold as f32);
        let mut cuts = Vec::new();
        let mut start = span.start;
        self.walk(span.clone(), |at, block| {
            for (i, frame) in block.iter().enumerate() {
                if frame[0].abs().max(frame[1].abs()) >= level {
                    let end = at + i;
                    if end - start >= min {
                        if cuts.len() >= PART_LIMIT {
                            return Err(tr!("Select a shorter section to remove silence.").into());
                        }
                        cuts.push(start + pad..end - pad);
                    }
                    start = end + 1;
                }
            }
            progress(at + block.len() - span.start, span.len())
        })?;
        if span.end - start >= min {
            cuts.push(start + pad..span.end - pad);
        }
        Ok(cuts)
    }
}

pub fn gain(db: f32) -> f32 {
    10f32.powf(db / 20.)
}

fn channels([l, r]: Frame, route: Channels) -> Frame {
    match route {
        Channels::Stereo => [l, r],
        Channels::Left => [l, l],
        Channels::Right => [r, r],
        Channels::Swap => [r, l],
        Channels::Mono => [(l + r) * 0.5; 2],
    }
}

fn sample(raw: &[u8], spec: WavSpec) -> f32 {
    match (spec.bits_per_sample, spec.sample_format) {
        (8, _) => (raw[0] as f32 - 128.) / 128.,
        (16, _) => i16::from_le_bytes([raw[0], raw[1]]) as f32 / 32768.,
        (24, _) => i32::from_le_bytes([0, raw[0], raw[1], raw[2]]) as f32 / 2147483648.,
        (32, SampleFormat::Float) => f32::from_le_bytes(raw[..4].try_into().unwrap()),
        _ => i32::from_le_bytes(raw[..4].try_into().unwrap()) as f32 / 2147483648.,
    }
}

fn read(clip: &Clip, span: Range<usize>) -> io::Result<Vec<Frame>> {
    let spec = clip.take.spec;
    let width = audio::stride(spec);
    let mut raw = vec![0; span.len() * width];
    clip.take.read_at(&mut raw, span.start * width)?;
    Ok(raw
        .chunks_exact(width)
        .map(|bytes| {
            let left = sample(bytes, spec);
            [left, if spec.channels == 1 { left } else { sample(&bytes[width / 2..], spec) }]
        })
        .collect())
}

/// Interpolate at absolute source positions so a cut or block boundary
/// cannot accumulate a fractional-frame timing error.
fn samples(clip: &Clip, span: Range<usize>, rate: u32) -> io::Result<Vec<Frame>> {
    let from = clip.take.spec.sample_rate as usize;
    let to = rate as usize;
    if from == to {
        return read(clip, span);
    }
    let width = (BLOCK * to / from).clamp(1, BLOCK);
    let end = clip.waveform.frames;
    let mut output = Vec::with_capacity(span.len());
    let cutoff = (to as f32 / from as f32).min(1.);
    for first in (span.start..span.end).step_by(width) {
        let last = (first + width).min(span.end);
        let start = (first * from / to).saturating_sub(8);
        let source = read(clip, start..(((last - 1) * from / to) + 9).min(end))?;
        for frame in first..last {
            let at = frame * from / to - start;
            let fraction = (frame * from % to) as f32 / to as f32;
            let mut sum = [0.; 2];
            let mut total = 0.;
            for i in at.saturating_sub(7)..(at + 9).min(source.len()) {
                let d = i as f32 - at as f32 - fraction;
                let x = d * PI * cutoff;
                let w = if x.abs() < 1e-6 { 1. } else { x.sin() / x } * (0.5 + 0.5 * (PI * d / 8.).cos());
                total += w;
                sum[0] += source[i][0] * w;
                sum[1] += source[i][1] * w;
            }
            output.push([sum[0] / total, sum[1] / total]);
        }
    }
    Ok(output)
}

enum Filter {
    Gain(f32),
    Fade(i64, usize, bool),
    Channels(Channels),
    Tone { a: f32, b: f32, low: Frame, mid: Frame, gains: [f32; 3] },
    Dynamics { floor: f32, exponent: f32, attack: f32, release: f32, envelope: f32 },
}

impl Filter {
    fn new(fx: &Effect, rate: f32) -> Self {
        match *fx {
            Effect::Gain(db) => Self::Gain(gain(db)),
            Effect::Fade { start, length, rising } => Self::Fade(start, length, rising),
            Effect::Channels(c) => Self::Channels(c),
            Effect::Tone { low, middle, high } => {
                Self::Tone { a: 1. - (-TAU * 250. / rate).exp(), b: 1. - (-TAU * 4000. / rate).exp(), low: [0.; 2], mid: [0.; 2], gains: [low, middle, high].map(|db| gain(db as f32)) }
            }
            Effect::Compressor { threshold, ratio } => {
                Self::Dynamics { floor: gain(threshold as f32), exponent: 1. / ratio as f32 - 1., attack: (-1. / (0.004 * rate)).exp(), release: (-1. / (0.1 * rate)).exp(), envelope: 0. }
            }
            Effect::ReduceNoise { floor } => Self::Dynamics { floor: gain(floor as f32), exponent: 1., attack: (-1. / (0.001 * rate)).exp(), release: (-1. / (0.05 * rate)).exp(), envelope: 0. },
        }
    }

    fn process(&mut self, mut input: Frame, offset: usize) -> Frame {
        let volume = match self {
            Self::Gain(v) => *v,
            Self::Fade(start, len, rising) => {
                let fraction = ((offset as i64 - *start) as f32 / len.saturating_sub(1).max(1) as f32).clamp(0., 1.);
                if *rising { fraction } else { 1. - fraction }
            }
            Self::Channels(c) => return channels(input, *c),
            Self::Tone { a, b, low, mid, gains: g } => {
                for i in 0..2 {
                    low[i] += *a * (input[i] - low[i]);
                    mid[i] += *b * (input[i] - mid[i]);
                    input[i] = low[i] * g[0] + (mid[i] - low[i]) * g[1] + (input[i] - mid[i]) * g[2];
                }
                return input;
            }
            Self::Dynamics { floor, exponent, attack, release, envelope } => {
                let peak = input[0].abs().max(input[1].abs());
                let decay = if peak > *envelope { *attack } else { *release };
                *envelope = peak + decay * (*envelope - peak);
                if *exponent > 0. {
                    // Downward expansion below the noise floor.
                    (*envelope / *floor).clamp(0.03, 1.)
                } else {
                    (*envelope / *floor).max(1.).powf(*exponent)
                }
            }
        };
        input.map(|x| (x * volume).clamp(-1e12, 1e12))
    }
}

#[derive(Default)]
struct Chain {
    next: Option<(usize, usize, usize)>,
    program: Vec<Effect>,
    effects: Vec<Filter>,
}

impl Chain {
    fn mix(&mut self, part: &Part, clip: &Clip, rate: u32, span: Range<usize>, volume: Frame, route: Channels, out: &mut [Frame]) -> io::Result<()> {
        let start = part.at.max(span.start);
        let end = part.end().min(span.end);
        let offset = part.offset + start - part.at;
        // A split alone must not reset the filters. A gap, seek,
        // different take or new effect program starts a new chain.
        if self.next != Some((part.source, start, offset)) || self.program != part.fx {
            self.program.clone_from(&part.fx);
            self.effects = part.fx.iter().map(|fx| Filter::new(fx, rate as f32)).collect();
        }
        self.next = Some((part.source, end, offset + end - start));
        let signal = samples(clip, offset..offset + end - start, rate)?;
        for (i, mut frame) in signal.into_iter().enumerate() {
            for effect in &mut self.effects {
                frame = effect.process(frame, offset + i);
            }
            let sample = channels(frame, route);
            let output = &mut out[start + i - span.start];
            for c in 0..2 {
                output[c] += sample[c] * volume[c];
            }
        }
        Ok(())
    }
}

struct Renderer {
    mix: Mix,
    chains: Vec<Chain>,
}

impl Renderer {
    fn new(mix: Mix) -> Self {
        let chains = mix.scene.tracks.iter().map(|_| Chain::default()).collect();
        Self { mix, chains }
    }

    fn route(track: &Track, master: i8) -> Frame {
        let fader = gain(track.gain as f32 + master as f32);
        let pan = track.pan as f32 / 100.;
        [fader * (1. - pan.max(0.)), fader * (1. + pan.min(0.))]
    }

    fn render(&mut self, span: Range<usize>) -> io::Result<Vec<Frame>> {
        let scene = &self.mix.scene;
        let live = self.mix.console.as_ref().map(|c| c.scene.lock().unwrap().clone());
        let faders = live.as_ref().unwrap_or(scene);
        let solo = faders.tracks.iter().any(|t| t.solo);
        let mut out = vec![[0.; 2]; span.len()];
        for (i, track) in scene.tracks.iter().enumerate() {
            let (volume, route) = if let Some(only) = self.mix.track {
                if only != i {
                    continue;
                }
                ([1.; 2], Channels::Stereo)
            } else {
                let controls = &faders.tracks[i];
                if controls.mute || (solo && !controls.solo) {
                    continue;
                }
                (Self::route(controls, faders.master), controls.channels)
            };
            let skip = track.parts.partition_point(|p| p.end() <= span.start);
            for part in track.parts[skip..].iter().take_while(|p| p.at < span.end) {
                self.chains[i].mix(part, &self.mix.assets[part.source], scene.rate, span.clone(), volume, route, &mut out)?;
            }
        }
        Ok(out)
    }
}

struct Stream {
    renderer: Renderer,
    span: Range<usize>,
    frames: usize,
    header: Vec<u8>,
    at: u64,
    block: u64,
    cache: Vec<u8>,
}

impl Stream {
    fn new(mix: Mix, span: Range<usize>, playback: bool) -> io::Result<Self> {
        if span.is_empty() || span.end > mix.scene.end() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let spec = WavSpec { sample_rate: mix.scene.rate, channels: 2, bits_per_sample: 32, sample_format: SampleFormat::Float };
        // The live WAV header describes the most complete turns that
        // fit in RIFF. End earlier on the first boundary after Loop is
        // cleared. No storage depends on this upper bound.
        let turns = if playback && mix.console.is_some() { ((u32::MAX as usize - 128) / 8 / span.len()).max(1) } else { 1 };
        let frames = span.len() * turns;
        let header = audio::header(spec, frames as u64 * 8)?;
        Ok(Self { renderer: Renderer::new(mix), span, frames, header, at: 0, block: 0, cache: vec![] })
    }

    fn len(&self) -> u64 {
        self.header.len() as u64 + self.frames as u64 * 8
    }

    fn fill(&mut self, relative: usize, repeat: bool) -> io::Result<()> {
        let cycle = self.span.len();
        let mut at = relative % cycle;
        let wanted = (self.frames - relative).min(BLOCK);
        self.block = self.header.len() as u64 + relative as u64 * 8;
        self.cache.clear();
        while self.cache.len() < wanted * 8 {
            let before = self.cache.len();
            let count = (cycle - at).min(wanted - before / 8);
            let start = self.span.start + at;
            for x in self.renderer.render(start..start + count)?.into_iter().flatten() {
                // Join and Copy render before the track fader. A quieter
                // fader can bring a boosted sample back below full scale.
                let value = if self.renderer.mix.track.is_some() { x } else { x.clamp(-1., 1.) };
                self.cache.extend_from_slice(&value.to_le_bytes());
            }
            if !repeat {
                break;
            }
            if count == cycle {
                // Even a loop one sample long costs one render per block.
                while self.cache.len() < wanted * 8 {
                    let end = (before + wanted * 8 - self.cache.len()).min(self.cache.len());
                    self.cache.extend_from_within(before..end);
                }
            }
            at = 0;
        }
        Ok(())
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.at >= self.len() || buf.is_empty() {
            return Ok(0);
        }
        let n = if self.at < self.header.len() as u64 {
            (&self.header[self.at as usize..]).read(buf)?
        } else {
            let relative = (self.at - self.header.len() as u64) as usize;
            let turn = self.span.len() * 8;
            let repeat = self.frames > self.span.len() && self.renderer.mix.console.as_ref().is_some_and(|c| c.repeat.load(Ordering::Acquire));
            if !repeat && relative != 0 && relative % turn == 0 {
                return Ok(0);
            }
            if self.at < self.block || self.at >= self.block + self.cache.len() as u64 {
                self.fill(relative / 8, repeat)?;
            }
            let available = if repeat { buf.len() } else { buf.len().min(turn - relative % turn) };
            (&self.cache[(self.at - self.block) as usize..]).read(&mut buf[..available])?
        };
        self.at += n as u64;
        Ok(n)
    }
}

impl Seek for Stream {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        self.at = match from {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::Current(d) => self.at.checked_add_signed(d),
            SeekFrom::End(d) => self.len().checked_add_signed(d),
        }
        .ok_or(io::ErrorKind::InvalidInput)?;
        Ok(self.at)
    }
}

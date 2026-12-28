//! A video's pictures read in order (an MP4's video track: H.264 by
//! OpenH264, HEVC and AV1 by `olo_images`), for what's made from a
//! recording: a GIF (`gif.rs`) and an export with edits (`export.rs`).
//! Each sample is decoded once, as the file holds them (Olo's recordings
//! and these encoders' have no reordered frames), across later sample
//! entries (another encoder's stream, where a recording's failed).

use std::{
    path::Path,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

/// An MP4's video track (H.264, HEVC or AV1), read sample by sample.
pub struct Video {
    reader: Mutex<crate::trim::Reader>,
    track: u32,
    pub width: u32,
    pub height: u32,
    timescale: u32,
    samples: u32,
    duration: u64,
    /// What its decoder starts from.
    start: Start,
    /// Each later decoder configuration and its first sample.
    later: Vec<(u32, Start)>,
}

#[derive(Clone, PartialEq)]
enum Start {
    H264 { sets: Vec<u8>, nal_len: usize },
    Hevc(Vec<u8>),
    Av1(Vec<u8>),
}

impl Start {
    fn from_entry(entry: &[u8]) -> Option<Self> {
        let boxes = entry.get(86..)?;
        let config = |kind| crate::trim::find(boxes, kind);
        match entry.get(4..8)? {
            b"avc1" | b"avc3" => {
                let c = config(b"avcC")?;
                let nal_len = usize::from(*c.get(4)? & 3) + 1;
                let mut sets = Vec::new();
                crate::trim::avc_sets(c, |set| {
                    sets.extend_from_slice(&[0, 0, 0, 1]);
                    sets.extend_from_slice(set);
                })?;
                Some(Self::H264 { sets, nal_len })
            }
            b"av01" => Some(Self::Av1(config(b"av1C")?.get(4..)?.to_vec())),
            b"hvc1" | b"hev1" => Some(Self::Hevc(config(b"hvcC")?.to_vec())),
            _ => None,
        }
    }
}

const RESOLUTION_CHANGE: &str = "the video changes resolution";

impl Video {
    pub fn open(path: &Path) -> Result<Video, String> {
        let crate::trim::Movie { reader, track, entries, .. } = crate::trim::Movie::open(path)?;
        let t = &reader.tracks()[&track];
        let mut entries = entries.into_iter();
        let (_, first) = entries.next().ok_or("no video entry")?;
        let (width, height) = crate::trim::dimensions(&first);
        let start = Start::from_entry(&first).ok_or("invalid video sample configuration")?;
        let mut later = Vec::new();
        for (from, e) in entries {
            if crate::trim::dimensions(&e) != (width, height) {
                return Err(RESOLUTION_CHANGE.into());
            }
            let next = Start::from_entry(&e).ok_or("invalid video sample configuration")?;
            // The HEVC decoder keeps its configuration for the entire stream.
            if std::mem::discriminant(&start) != std::mem::discriminant(&next) || (matches!(start, Start::Hevc(_)) && start != next) {
                return Err("the video changes codec or HEVC configuration".into());
            }
            later.push((from, next));
        }
        if t.timescale() == 0 {
            return Err("a movie or track clock is missing".into());
        }
        let (timescale, samples, duration) = (t.timescale(), t.sample_count(), t.duration_ticks());
        Ok(Video { reader: Mutex::new(reader), track, width, height, timescale, samples, duration, start, later })
    }

    /// Inspect the selected video and its companion tracks before encoding.
    pub(crate) fn with_tracks<T>(&self, f: impl FnOnce(&crate::trim::Reader, &mp4::Mp4Track) -> T) -> T {
        let reader = self.reader.lock().unwrap_or_else(|e| e.into_inner());
        f(&reader, &reader.tracks()[&self.track])
    }

    pub(crate) fn into_reader(self) -> crate::trim::Reader {
        self.reader.into_inner().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether sample `i` starts a stream with new parameter sets.
    fn fresh(&self, dec: &mut Decoder, i: u32) -> bool {
        match self.later.binary_search_by_key(&i, |&(from, _)| from) {
            Ok(at) => {
                dec.restart(&self.later[at].1);
                true
            }
            Err(_) => i == 1,
        }
    }

    /// Its clock's ticks a second (its samples' times are in them).
    pub fn timescale(&self) -> u32 {
        self.timescale
    }

    pub fn seconds(&self) -> f64 {
        self.duration as f64 / f64::from(self.timescale)
    }

    /// Each picture in order, full size (RGB), with when it shows from
    /// and till (seconds; the last held to the video's end).
    pub fn each_picture(&self, cancel: &AtomicBool, f: &mut dyn FnMut(f64, f64, &[u8]) -> Result<(), String>) -> Result<(), String> {
        let mut dec = Decoder::new(&self.start)?;
        let mut rgb = vec![0u8; self.width as usize * self.height as usize * 3];
        let scale = f64::from(self.timescale.max(1));
        // A picture waiting for the next to say when it ends (a sample's
        // own duration ends it otherwise).
        let mut pending: Option<(f64, f64, Vec<u8>)> = None;
        for i in 1..=self.samples {
            if cancel.load(Ordering::Relaxed) {
                return Err("cancelled".into());
            }
            let s = self.sample(i)?;
            let fresh = self.fresh(&mut dec, i);
            let (from, to) = (s.start_time as f64 / scale, (s.start_time + u64::from(s.duration)) as f64 / scale);
            if dec.decode(&s.bytes, fresh, (self.width, self.height), &mut rgb)? {
                if let Some((a, _, p)) = pending.take() {
                    f(a, from, &p)?;
                }
                pending = Some((from, to, rgb.clone()));
            } else if let Some(p) = pending.as_mut() {
                // (A sample that showed nothing new: the last picture on.)
                p.1 = to;
            }
        }
        // A picture the decoder still held: on from where the last ends.
        if dec.finish((self.width, self.height), &mut rgb)? {
            let at = pending.as_ref().map_or(0.0, |p| p.1);
            if let Some((a, b, p)) = pending.take() {
                f(a, b, &p)?;
            }
            pending = Some((at, self.seconds().max(at), rgb.clone()));
        }
        if let Some((a, b, p)) = pending {
            f(a, b.max(self.seconds()), &p)?;
        }
        Ok(())
    }

    /// The picture showing at each of `times` (seconds, in order), made
    /// `w` × `h` (RGBA, area averages) and given with its index as it
    /// comes: an editor's pictures along its timeline, in one pass.
    pub fn pictures_near(&self, times: &[f64], w: u32, h: u32, cancel: &AtomicBool, f: &mut dyn FnMut(usize, &[u8]) -> Result<(), String>) -> Result<(), String> {
        let mut small = vec![0u8; w as usize * h as usize * 4];
        let mut k = 0usize;
        self.each_picture(cancel, &mut |a, b, rgb| {
            let mut made = false;
            while k < times.len() && times[k] < b {
                if times[k] + 1e-9 >= a || k == 0 || !made {
                    if !made {
                        shrink(rgb, self.width as usize, self.height as usize, &mut small, w as usize, h as usize);
                        made = true;
                    }
                    f(k, &small)?;
                }
                k += 1;
            }
            Ok(())
        })
    }

    /// Each moment shown at `fps` (`k`, from 0), its picture `ow` × `oh`
    /// (RGBA), in order: a sample is decoded once and given for every
    /// moment it's on screen.
    pub fn each_shown(&self, fps: u32, ow: u32, oh: u32, cancel: &AtomicBool, f: &mut dyn FnMut(usize, &[u8]) -> Result<(), String>) -> Result<(), String> {
        let mut dec = Decoder::new(&self.start)?;
        let shown = ((self.seconds() * f64::from(fps)).ceil() as usize).max(1);
        let mut rgb = vec![0u8; self.width as usize * self.height as usize * 3];
        let mut small = vec![0u8; ow as usize * oh as usize * 4];
        let mut have = false;
        let mut k = 0usize;
        for i in 1..=self.samples {
            if cancel.load(Ordering::Relaxed) {
                return Err("cancelled".into());
            }
            let s = self.sample(i)?;
            let fresh = self.fresh(&mut dec, i);
            if dec.decode(&s.bytes, fresh, (self.width, self.height), &mut rgb)? {
                shrink(&rgb, self.width as usize, self.height as usize, &mut small, ow as usize, oh as usize);
                have = true;
            }
            // The moments this sample is on screen till the next starts.
            let end = (s.start_time + u64::from(s.duration)) as f64 / f64::from(self.timescale.max(1));
            while have && k < shown && (k as f64 / f64::from(fps)) < end {
                f(k, &small)?;
                k += 1;
            }
        }
        // (A picture the decoder still held, then the last held to the end.)
        if dec.finish((self.width, self.height), &mut rgb)? {
            shrink(&rgb, self.width as usize, self.height as usize, &mut small, ow as usize, oh as usize);
            have = true;
        }
        while have && k < shown {
            f(k, &small)?;
            k += 1;
        }
        Ok(())
    }

    // A read seeks to the sample. Release the reader before decoding or calling the client.
    fn sample(&self, i: u32) -> Result<mp4::Mp4Sample, String> {
        self.reader.lock().unwrap_or_else(|e| e.into_inner()).read_sample(self.track, i).map_err(|e| e.to_string())?.ok_or_else(|| format!("missing video sample {i}"))
    }
}

/// A video's decoder, of its codec.
enum Decoder {
    /// (With its parameter sets, and the colour they say.)
    H264(Box<openh264::decoder::Decoder>, Vec<u8>, usize, (u8, bool)),
    Hevc(Box<olo_images::hevc::Decoder>),
    Av1(olo_images::av1::Decoder, Vec<u8>),
}

impl Decoder {
    fn new(start: &Start) -> Result<Decoder, String> {
        Ok(match start {
            Start::H264 { sets, nal_len } => Decoder::H264(Box::new(openh264::decoder::Decoder::new().map_err(|e| e.to_string())?), sets.clone(), *nal_len, colour_of(sets)),
            Start::Hevc(record) => {
                let config = olo_images::hevc::config(record).ok_or("an HEVC configuration Olo can't read")?;
                // (One thread: each sample's picture out at once, none held.)
                Decoder::Hevc(Box::new(olo_images::hevc::Decoder::new(config, olo_images::hevc::Colour::default(), 1)))
            }
            // (No frames held back: each sample's picture out at once.)
            Start::Av1(obus) => Decoder::Av1(olo_images::av1::Decoder::new(0, 1)?, obus.clone()),
        })
    }

    /// Decode a sample into `rgb`. Supply the parameter sets on the
    /// first sample of each stream. A decoder can hold a picture for
    /// later, but every picture it returns must fit the same buffer.
    fn decode(&mut self, sample: &[u8], first: bool, size: (u32, u32), rgb: &mut [u8]) -> Result<bool, String> {
        let pictures = match self {
            Decoder::H264(dec, params, nal_len, colour) => {
                let mut annex_b = if first { params.clone() } else { Vec::new() };
                let mut b = sample;
                while !b.is_empty() {
                    let (prefix, rest) = b.split_at_checked(*nal_len).ok_or("missing H.264 NAL length")?;
                    let n = prefix.iter().fold(0usize, |n, &byte| n << 8 | usize::from(byte));
                    let (nal, rest) = rest.split_at_checked(n).ok_or("incomplete H.264 NAL unit")?;
                    annex_b.extend_from_slice(&[0, 0, 0, 1]);
                    annex_b.extend_from_slice(nal);
                    b = rest;
                }
                use openh264::formats::YUVSource as _;
                let Some(yuv) = dec.decode(&annex_b).map_err(|e| e.to_string())? else { return Ok(false) };
                if yuv.dimensions() != (size.0 as usize, size.1 as usize) {
                    return Err(RESOLUTION_CHANGE.into());
                }
                match *colour {
                    // (BT.601 in limited range: OpenH264's own, fast.)
                    (5 | 6, false) => yuv.write_rgb8(rgb),
                    (matrix, full) => yuv_to_rgb(&yuv, matrix, full, rgb),
                }
                return Ok(true);
            }
            Decoder::Hevc(dec) => {
                let mut out = Vec::new();
                dec.decode(sample, &mut out)?;
                out
            }
            Decoder::Av1(dec, config) => {
                let mut out = Vec::new();
                let unit = if first { [config.as_slice(), sample].concat() } else { sample.to_vec() };
                dec.decode(&unit, &mut out)?;
                out
            }
        };
        into_rgb(pictures, size, rgb)
    }

    /// Another stream's parameter sets from the next sample (`fresh`).
    fn restart(&mut self, next: &Start) {
        match (self, next) {
            (Decoder::H264(_, params, len, colour), Start::H264 { sets, nal_len }) => {
                params.clone_from(sets);
                *len = *nal_len;
                *colour = colour_of(sets);
            }
            (Decoder::Av1(_, config), Start::Av1(sets)) => config.clone_from(sets),
            _ => {}
        }
    }

    /// At the end: a picture the decoder still held, into `rgb`.
    fn finish(&mut self, size: (u32, u32), rgb: &mut [u8]) -> Result<bool, String> {
        let mut out = Vec::new();
        match self {
            Decoder::H264(..) => return Ok(false),
            Decoder::Hevc(dec) => dec.flush(&mut out),
            Decoder::Av1(dec, _) => dec.flush(&mut out),
        }
        into_rgb(out, size, rgb)
    }
}

/// The colour H.264's parameter sets say: H.273's matrix and whether
/// it's full range. One not said is BT.601's (6), as Olo's H.264 from
/// OpenH264 and NVENC is, where the VA-API encoder's says BT.709.
fn colour_of(params: &[u8]) -> (u8, bool) {
    match olo_vaapi::h264::colour(params) {
        Some((2, full)) => (6, full),
        Some(c) => c,
        None => (6, false),
    }
}

/// An 8-bit 4:2:0 picture into `rgb` (RGB) by H.273's `matrix`
/// (BT.709's for 1, else BT.601's), limited range or `full`.
fn yuv_to_rgb(yuv: &impl openh264::formats::YUVSource, matrix: u8, full: bool, rgb: &mut [u8]) {
    let (w, h) = yuv.dimensions();
    let (ys, us, vs) = yuv.strides();
    let (y, u, v) = (yuv.y(), yuv.u(), yuv.v());
    let (kr, kb) = if matrix == 1 { (0.2126f32, 0.0722f32) } else { (0.299, 0.114) };
    let kg = 1.0 - kr - kb;
    let (luma, chroma) = if full { (1.0f32, 1.0f32) } else { (255.0 / 219.0, 255.0 / 224.0) };
    let base = if full { 0.0f32 } else { 16.0 };
    for row in 0..h {
        for col in 0..w {
            let yy = (f32::from(y[row * ys + col]) - base) * luma;
            let cb = (f32::from(u[(row / 2) * us + col / 2]) - 128.0) * chroma;
            let cr = (f32::from(v[(row / 2) * vs + col / 2]) - 128.0) * chroma;
            let r = yy + 2.0 * (1.0 - kr) * cr;
            let b = yy + 2.0 * (1.0 - kb) * cb;
            let g = (yy - kr * r - kb * b) / kg;
            let o = (row * w + col) * 3;
            rgb[o] = r.round().clamp(0.0, 255.0) as u8;
            rgb[o + 1] = g.round().clamp(0.0, 255.0) as u8;
            rgb[o + 2] = b.round().clamp(0.0, 255.0) as u8;
        }
    }
}

/// A decode or flush can return several pictures. Check each one
/// before copying the last into the fixed-size RGB buffer.
fn into_rgb(pictures: Vec<olo_images::av1::Frame>, size: (u32, u32), rgb: &mut [u8]) -> Result<bool, String> {
    if pictures.iter().any(|f| (f.width, f.height) != size) {
        return Err(RESOLUTION_CHANGE.into());
    }
    let Some(f) = pictures.last() else { return Ok(false) };
    for (o, i) in rgb.as_chunks_mut::<3>().0.iter_mut().zip(f.to_rgba().as_chunks::<4>().0) {
        o.copy_from_slice(&i[..3]);
    }
    Ok(true)
}

/// `src` (RGB, `sw` × `sh`) into `dst` (RGBA, `dw` × `dh`): each pixel the
/// average of the source pixels it covers.
pub fn shrink(src: &[u8], sw: usize, sh: usize, dst: &mut [u8], dw: usize, dh: usize) {
    if (sw, sh) == (dw, dh) {
        for (o, i) in dst.chunks_exact_mut(4).zip(src.chunks_exact(3)) {
            o[..3].copy_from_slice(i);
            o[3] = 255;
        }
        return;
    }
    for y in 0..dh {
        let (y0, y1) = (y * sh / dh, ((y + 1) * sh / dh).max(y * sh / dh + 1));
        for x in 0..dw {
            let (x0, x1) = (x * sw / dw, ((x + 1) * sw / dw).max(x * sw / dw + 1));
            let mut sum = [0u32; 3];
            for sy in y0..y1 {
                let row = &src[(sy * sw + x0) * 3..(sy * sw + x1) * 3];
                for p in row.chunks_exact(3) {
                    sum[0] += u32::from(p[0]);
                    sum[1] += u32::from(p[1]);
                    sum[2] += u32::from(p[2]);
                }
            }
            let n = ((y1 - y0) * (x1 - x0)) as u32;
            let o = &mut dst[(y * dw + x) * 4..(y * dw + x) * 4 + 4];
            o[0] = (sum[0] / n) as u8;
            o[1] = (sum[1] / n) as u8;
            o[2] = (sum[2] / n) as u8;
            o[3] = 255;
        }
    }
}

/// For tests: a video opened, and each of its pictures decoded (RGB, its
/// size), in order.
#[cfg(test)]
pub(crate) struct Opened(Video);

#[cfg(test)]
pub(crate) fn tests_open(path: &Path) -> Result<Opened, String> {
    Video::open(path).map(Opened)
}

#[cfg(test)]
impl Opened {
    pub(crate) fn each_decoded(&self, f: &mut dyn FnMut(&[u8]) -> Result<(), String>) -> Result<(), String> {
        let v = &self.0;
        let mut dec = Decoder::new(&v.start)?;
        let mut rgb = vec![0u8; v.width as usize * v.height as usize * 3];
        for i in 1..=v.samples {
            let s = v.sample(i)?;
            let fresh = v.fresh(&mut dec, i);
            if dec.decode(&s.bytes, fresh, (v.width, v.height), &mut rgb)? {
                f(&rgb)?;
            }
        }
        Ok(())
    }
}

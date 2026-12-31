//! Audio and video: tags, cover art and facts (lofty), and a poster frame
//! for H.264 video decoded in process (mp4 / Matroska demuxing, OpenH264);
//! `video` plays it.
//! Playback lives in `audio.rs`.

use std::{
    fs::File,
    io::{BufReader, Seek},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use crate::{Bitmap, video::Codec};
use lofty::prelude::*;
use olo_kit_base::{numbers, tr};
use openh264::formats::YUVSource;

use super::load::{Body, Image, Update, color_image, open_held_regular_file};

#[derive(Clone)]
pub struct Media {
    /// Cover art or the video's poster frame.
    pub picture: Option<Image>,
    pub title: String,
    pub subtitle: String,
    pub rows: Vec<(String, String)>,
    pub duration: Option<f64>,
    /// Audio that can be played in the preview.
    pub playable: bool,
    pub video: bool,
    pub note: String,
    /// Its chapters (an MP4's `chpl`: Olo's recordings' marks): where
    /// each starts (seconds) and its title.
    pub chapters: Vec<(f64, String)>,
    /// The file these facts were read from, for its player: another file
    /// put at its name later isn't what plays.
    pub source: Option<crate::input::Input>,
}

pub fn format_duration(secs: f64) -> String {
    let s = secs.max(0.0).round() as u64;
    if s >= 3600 { format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60) } else { format!("{}:{:02}", s / 60, s % 60) }
}

pub fn audio(path: &Path) -> Result<Update, String> {
    let (file, metadata, entry) = open_held_regular_file(path)?;
    let mut probe = lofty::probe::Probe::new(BufReader::new(file));
    if let Some(kind) = lofty::file::FileType::from_path(path) {
        probe = probe.set_file_type(kind);
    }
    let name = path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
    let source = Some(crate::input::Input::held(path, entry, &metadata));
    let mut m = Media { picture: None, title: name, subtitle: String::new(), rows: Vec::new(), duration: None, playable: true, video: false, note: tr!("Audio").into(), chapters: Vec::new(), source };
    if let Ok(f) = probe.read() {
        let p = f.properties();
        let d = p.duration().as_secs_f64();
        if d > 0.0 {
            m.duration = Some(d);
            m.rows.push(("Length".into(), format_duration(d)));
        }
        if let Some(tag) = f.primary_tag().or_else(|| f.first_tag()) {
            if let Some(t) = tag.title().filter(|t| !t.trim().is_empty()) {
                m.title = t.into_owned();
            }
            let artist = tag.artist().map(|a| a.into_owned()).unwrap_or_default();
            let album = tag.album().map(|a| a.into_owned()).unwrap_or_default();
            m.subtitle = match (artist.is_empty(), album.is_empty()) {
                (false, false) => format!("{artist} — {album}"),
                (false, true) => artist,
                (true, false) => album,
                _ => String::new(),
            };
            if let Some(y) = tag.date() {
                m.rows.push(("Year".into(), y.year.to_string()));
            }
            if let Some(g) = tag.genre() {
                m.rows.push(("Genre".into(), g.into_owned()));
            }
            m.picture = tag.pictures().iter().find_map(|pic| image::load_from_memory(pic.data()).ok()).map(|img| {
                let img = if img.width().max(img.height()) > 1200 { img.thumbnail(1200, 1200) } else { img };
                color_image(img.to_rgba8())
            });
        }
        let codec = match f.file_type() {
            lofty::file::FileType::Mpeg => "MP3",
            lofty::file::FileType::Flac => "FLAC",
            lofty::file::FileType::Opus => "Opus",
            lofty::file::FileType::Vorbis => "Ogg Vorbis",
            lofty::file::FileType::Wav => "WAV",
            lofty::file::FileType::Mp4 => "MPEG-4",
            lofty::file::FileType::Aiff => "AIFF",
            lofty::file::FileType::Aac => "AAC",
            _ => "Audio",
        };
        if codec != "Audio" {
            m.note = tr!("{} audio", codec);
        }
        let mut fmt = match codec {
            "Audio" | "MPEG-4" => m.note.clone(),
            _ => codec.to_owned(),
        };
        if let Some(k) = p.audio_bitrate().filter(|&k| k > 0) {
            fmt += &format!(", {} kbps", numbers::integer(k));
        }
        if let Some(hz) = p.sample_rate() {
            fmt += &format!(", {} kHz", numbers::fixed(f64::from(hz) / 1000.0, 1));
        }
        m.rows.push(("Format".into(), fmt));
    }
    Ok(Update::Body(Body::Media(m)))
}

pub fn video(path: &Path, cancel: &Arc<AtomicBool>) -> Result<Update, String> {
    video_from(path, cancel, open_held_regular_file(path)?, false)
}

/// Screenshot can save a GIF or an MP4 under another extension.
/// Verify the opened file before reading its format or its contents.
#[cfg(feature = "kit")]
pub(crate) fn recording(path: &Path, cancel: &Arc<AtomicBool>, check: impl FnOnce(&std::fs::Metadata) -> Result<(), String>) -> Result<Update, String> {
    let (file, metadata, entry) = open_held_regular_file(path)?;
    check(&metadata)?;
    use std::os::unix::fs::FileExt as _;
    let mut signature = [0; 6];
    if file.read_exact_at(&mut signature, 0).is_ok() && matches!(&signature, b"GIF87a" | b"GIF89a") {
        return crate::load::recording_gif(file, &metadata, path);
    }
    video_from(path, cancel, (file, metadata, entry), true)
}

fn video_from(path: &Path, cancel: &Arc<AtomicBool>, (file, metadata, entry): (File, std::fs::Metadata, File), recording: bool) -> Result<Update, String> {
    let name = path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
    let mut input = crate::input::Input::held(path, entry, &metadata);
    if recording {
        input.ext = "mp4".into();
    }
    let matroska = matches!(input.ext.as_str(), "mkv" | "webm");
    let source = Some(input);
    let mut m = Media { picture: None, title: name, subtitle: String::new(), rows: Vec::new(), duration: None, playable: false, video: true, note: tr!("Video").into(), chapters: Vec::new(), source };
    let res = if matroska { mkv(file, &mut m, cancel) } else { mp4(file, metadata.len(), &mut m, cancel) };
    if let Err(e) = res {
        tracing::debug!("video {}: {e}", path.display());
    }
    if let Some(d) = m.duration {
        m.rows.insert(0, ("Length".into(), format_duration(d)));
    }
    Ok(Update::Body(Body::Media(m)))
}

fn mp4(file: File, size: u64, m: &mut Media, cancel: &Arc<AtomicBool>) -> Result<(), String> {
    let mut reader: Box<dyn crate::input::ReadSeek> = Box::new(file);
    let header = moov(&mut reader, size);
    if let Some(bytes) = &header {
        m.chapters = mp4_chapters(bytes);
    }
    reader.rewind().map_err(|e| e.to_string())?;
    let mut r = mp4::Mp4Reader::read_header(BufReader::new(reader), size).map_err(|e| e.to_string())?;
    let audio = r.tracks().values().any(|t| t.media_type().ok() == Some(mp4::MediaType::AAC));
    m.duration = movie_seconds(&r);
    let Some(video) = mp4_video(&r, || header)? else {
        m.note = tr!("MPEG-4 file").into();
        return Ok(());
    };
    let (id, codec, w, h) = (video.id, video.codec, video.width, video.height);
    let t = &r.tracks()[&id];
    m.duration = m.duration.or_else(|| video.edit.fragment_seconds(t));
    let name = match codec {
        Codec::H264 => "H.264",
        Codec::Hevc => "HEVC",
        Codec::Av1 => "AV1",
        Codec::Vp9 => "VP9",
    };
    let fps = t.frame_rate();
    m.rows.push(("Size".into(), format!("{w} × {h}")));
    let mut fmt = name.to_string();
    if fps > 0.0 {
        let rate = numbers::fixed(fps, 3);
        fmt.push_str(", ");
        fmt.push_str(&tr!("{} fps", rate.trim_end_matches('0').trim_end_matches(numbers::decimal_mark())));
    }
    if audio {
        fmt.push_str("; ");
        fmt.push_str(&tr!("{} audio", "AAC"));
    }
    let display_colour = video.hevc.as_ref().map_or(video.colour, |config| olo_images::hevc::colour_of(config, video.colour));
    m.rows.push(("Format".into(), fmt));
    m.rows.extend(colour_row(&display_colour));
    m.note = tr!("{} video, {} × {}", name, w, h);
    if t.trak.edts.is_some() {
        // A trim keeps earlier pictures that its decoder needs. Ask
        // playback which picture actually shows within the edit.
        m.playable = true;
        m.picture = Some(crate::video::edited_poster(r, video, cancel)?);
        return Ok(());
    }
    let Mp4Video { entries, hevc, colour, .. } = video;
    let count = t.sample_count();
    let target = (count / 10).max(1);
    let syncs = t.sync_samples().map_err(|e| e.to_string())?;
    let start = syncs.as_deref().unwrap_or(&[1]).iter().copied().filter(|&s| s <= target).max().unwrap_or(1);
    if codec == Codec::Av1 {
        m.playable = true;
        // The first picture that decodes, a tenth of the way in.
        let mut dec = olo_images::av1::Decoder::new(1, 1)?;
        let mut out = Vec::new();
        for sid in start..=(start + 120).min(count) {
            if cancel.load(Ordering::Relaxed) || !out.is_empty() {
                break;
            }
            let Ok(Some(sample)) = r.read_sample(id, sid) else { continue };
            let data = if sample.is_sync { [entries.at(sid).sets.as_slice(), &sample.bytes].concat() } else { sample.bytes.to_vec() };
            dec.decode(&data, &mut out)?;
        }
        if let Some(f) = out.into_iter().next().map(|f| f.with_colour(&colour)) {
            m.picture = Some(Arc::new(Bitmap::from_rgba_unmultiplied([f.width as usize, f.height as usize], &f.to_rgba())));
        }
        return Ok(());
    }
    if let Some(config) = hevc {
        m.playable = true;
        // A key frame a tenth of the way in.
        let mut dec = olo_images::hevc::Decoder::new(config, colour, 1);
        let mut out = Vec::new();
        for sid in start..=(start + 120).min(count) {
            if cancel.load(Ordering::Relaxed) || !out.is_empty() {
                break;
            }
            let Ok(Some(sample)) = r.read_sample(id, sid) else { continue };
            let _ = dec.decode(&sample.bytes, &mut out);
        }
        if out.is_empty() {
            dec.flush(&mut out);
        }
        if let Some(f) = out.first() {
            m.picture = Some(Arc::new(Bitmap::from_rgba_unmultiplied([f.width as usize, f.height as usize], &f.to_rgba())));
        }
        return Ok(());
    }
    if codec == Codec::Vp9 {
        m.playable = true;
        // A key frame a tenth of the way in, which decodes on its own.
        let mut dec = olo_images::vp9::Decoder::new(1);
        let mut out = Vec::new();
        for sid in start..=(start + 120).min(count) {
            if cancel.load(Ordering::Relaxed) || !out.is_empty() {
                break;
            }
            let Ok(Some(sample)) = r.read_sample(id, sid) else { continue };
            dec.decode(&sample.bytes, 0, &mut out)?;
        }
        if let Some((_, f)) = out.first() {
            m.picture = Some(Arc::new(Bitmap::from_rgba_unmultiplied([f.width as usize, f.height as usize], &f.to_rgba())));
        }
        return Ok(());
    }
    m.playable = true;
    let mut dec = openh264::decoder::Decoder::new().map_err(|e| e.to_string())?;
    let mut annexb = Vec::new();
    for sid in start..=(start + 60).min(count) {
        if cancel.load(Ordering::Relaxed) {
            return Ok(());
        }
        let Ok(Some(sample)) = r.read_sample(id, sid) else { continue };
        annexb.clear();
        let entry = entries.at(sid);
        if sample.is_sync {
            annexb.extend_from_slice(&entry.sets);
        }
        if avcc_to_annexb(&sample.bytes, entry.nal_len, &mut annexb).is_err() {
            continue;
        }
        if let Ok(Some(yuv)) = dec.decode(&annexb) {
            m.picture = Some(yuv_image(&yuv));
            break;
        }
    }
    Ok(())
}

fn mkv(file: File, m: &mut Media, cancel: &Arc<AtomicBool>) -> Result<(), String> {
    let mut mk = matroska_demuxer::MatroskaFile::open(BufReader::new(file)).map_err(|e| e.to_string())?;
    let scale = mk.info().timestamp_scale().get() as f64;
    if let Some(d) = mk.info().duration() {
        m.duration = Some(d * scale / 1e9);
    }
    let mut video = None;
    let mut audio = None;
    for t in mk.tracks() {
        let id = t.codec_id();
        if let Some(v) = t.video()
            && video.is_none()
        {
            video = Some((t.track_number().get(), id.to_owned(), v.pixel_width().get(), v.pixel_height().get(), t.codec_private().map(<[u8]>::to_vec), mkv_colour(v)));
        } else if audio.is_none() && id.starts_with("A_") {
            audio = Some(codec_name(id).map_or_else(|| tr!("Audio").to_owned(), |name| tr!("{} audio", name)));
        }
    }
    let Some((track, id, w, h, private, colour)) = video else {
        m.note = tr!("Matroska file").into();
        return Ok(());
    };
    // (HEVC's as its stream says too, where the track doesn't.)
    let colour = match private.as_deref().filter(|_| id == "V_MPEGH/ISO/HEVC").and_then(olo_images::hevc::config) {
        Some(c) => olo_images::hevc::colour_of(&c, colour),
        None => colour,
    };
    let size = format!("{w} × {h}");
    let codec = match codec_name(&id) {
        Some(codec) => {
            m.note = tr!("{} video, {} × {}", codec, w, h);
            codec
        }
        None => {
            m.note = super::load::counted(tr!("Video"), &size);
            tr!("Video")
        }
    };
    m.rows.push(("Size".into(), size));
    m.rows.push((
        "Format".into(),
        match audio {
            Some(a) => format!("{codec}; {a}"),
            None => codec.to_string(),
        },
    ));
    m.rows.extend(colour_row(&colour));
    if id == "V_AV1" {
        m.playable = true;
        return av1_poster(&mut mk, track, colour, m, cancel);
    }
    if id == "V_VP9" {
        m.playable = true;
        return vp9_poster(&mut mk, track, colour, m, cancel);
    }
    if id == "V_MPEGH/ISO/HEVC" {
        let Some(config) = private.as_deref().and_then(olo_images::hevc::config) else { return Ok(()) };
        m.playable = true;
        return hevc_poster(&mut mk, track, config, colour, m, cancel);
    }
    if id != "V_MPEG4/ISO/AVC" {
        return Ok(());
    }
    let Some((len, sets)) = private.as_deref().and_then(parse_avcc) else { return Ok(()) };
    m.playable = true;
    let mut dec = openh264::decoder::Decoder::new().map_err(|e| e.to_string())?;
    let mut frame = matroska_demuxer::Frame::default();
    let mut annexb = Vec::new();
    let mut first = true;
    let mut tries = 0;
    while mk.next_frame(&mut frame).unwrap_or(false) {
        if cancel.load(Ordering::Relaxed) || tries > 120 {
            break;
        }
        if frame.track != track {
            continue;
        }
        tries += 1;
        annexb.clear();
        if first {
            for ps in &sets {
                annexb.extend_from_slice(&[0, 0, 0, 1]);
                annexb.extend_from_slice(ps);
            }
        }
        if avcc_to_annexb(&frame.data, len, &mut annexb).is_err() {
            continue;
        }
        first = false;
        if let Ok(Some(yuv)) = dec.decode(&annexb) {
            m.picture = Some(yuv_image(&yuv));
            break;
        }
    }
    Ok(())
}

/// The first AV1 picture.
fn av1_poster<R: std::io::Read + std::io::Seek>(
    mk: &mut matroska_demuxer::MatroskaFile<R>,
    track: u64,
    colour: olo_images::hevc::Colour,
    m: &mut Media,
    cancel: &Arc<AtomicBool>,
) -> Result<(), String> {
    let mut dec = olo_images::av1::Decoder::new(1, 1)?;
    let mut frame = matroska_demuxer::Frame::default();
    let mut out = Vec::new();
    let mut tries = 0;
    while out.is_empty() && tries < 120 && mk.next_frame(&mut frame).unwrap_or(false) {
        if cancel.load(Ordering::Relaxed) {
            return Ok(());
        }
        if frame.track == track {
            tries += 1;
            dec.decode(&frame.data, &mut out)?;
        }
    }
    if let Some(f) = out.into_iter().next().map(|f| f.with_colour(&colour)) {
        m.picture = Some(Arc::new(Bitmap::from_rgba_unmultiplied([f.width as usize, f.height as usize], &f.to_rgba())));
    }
    Ok(())
}

/// The first VP9 picture.
fn vp9_poster<R: std::io::Read + std::io::Seek>(
    mk: &mut matroska_demuxer::MatroskaFile<R>,
    track: u64,
    colour: olo_images::hevc::Colour,
    m: &mut Media,
    cancel: &Arc<AtomicBool>,
) -> Result<(), String> {
    let mut dec = olo_images::vp9::Decoder::new(1);
    let mut frame = matroska_demuxer::Frame::default();
    let mut out = Vec::new();
    let mut tries = 0;
    while out.is_empty() && tries < 120 && mk.next_frame(&mut frame).unwrap_or(false) {
        if cancel.load(Ordering::Relaxed) {
            return Ok(());
        }
        if frame.track == track {
            tries += 1;
            dec.decode(&frame.data, 0, &mut out)?;
        }
    }
    if let Some(f) = out.into_iter().next().map(|(_, f)| f.with_colour(&colour)) {
        m.picture = Some(Arc::new(Bitmap::from_rgba_unmultiplied([f.width as usize, f.height as usize], &f.to_rgba())));
    }
    Ok(())
}

/// The first HEVC picture.
fn hevc_poster<R: std::io::Read + std::io::Seek>(
    mk: &mut matroska_demuxer::MatroskaFile<R>,
    track: u64,
    config: olo_images::hevc::Config,
    colour: olo_images::hevc::Colour,
    m: &mut Media,
    cancel: &Arc<AtomicBool>,
) -> Result<(), String> {
    let mut dec = olo_images::hevc::Decoder::new(config, colour, 1);
    let mut frame = matroska_demuxer::Frame::default();
    let mut out = Vec::new();
    let mut tries = 0;
    while out.is_empty() && tries < 120 && mk.next_frame(&mut frame).unwrap_or(false) {
        if cancel.load(Ordering::Relaxed) {
            return Ok(());
        }
        if frame.track == track {
            tries += 1;
            let _ = dec.decode(&frame.data, &mut out);
        }
    }
    if out.is_empty() {
        dec.flush(&mut out);
    }
    if let Some(f) = out.first() {
        m.picture = Some(Arc::new(Bitmap::from_rgba_unmultiplied([f.width as usize, f.height as usize], &f.to_rgba())));
    }
    Ok(())
}

/// "Color" among a video's facts, when it's more than SDR's sRGB-ish:
/// "HDR (PQ), BT.2020, mastered to 1,000 cd/m²", "HDR (HLG), BT.2020",
/// "Display P3". (From the container; a stream that says it only in
/// itself, AV1's sequence header, is shown right all the same.)
pub(crate) fn colour_row(c: &olo_images::hevc::Colour) -> Option<(String, String)> {
    use olo_images::hdr::{PRI_BT2020, PRI_P3_D65, TRC_HLG, TRC_PQ};
    let mut parts = Vec::new();
    match c.transfer {
        Some(TRC_PQ) => parts.push("HDR (PQ)".to_owned()),
        Some(TRC_HLG) => parts.push("HDR (HLG)".to_owned()),
        _ => {}
    }
    match c.primaries {
        Some(PRI_BT2020) => parts.push("BT.2020".into()),
        Some(PRI_P3_D65) => parts.push("Display P3".into()),
        _ => {}
    }
    if !parts.is_empty()
        && let Some(peak) = c.peak.filter(|_| matches!(c.transfer, Some(TRC_PQ | TRC_HLG)))
    {
        parts.push(tr!("mastered to {} cd/m²", numbers::integer(peak.round() as u64)));
    }
    (!parts.is_empty()).then(|| ("Color".into(), parts.join(", ")))
}

/// A Matroska video track's colour (H.273's codes: matrix, primaries,
/// transfer; full range; how bright it was mastered: MaxCLL, else the
/// mastering display's peak).
pub(crate) fn mkv_colour(v: &matroska_demuxer::Video) -> olo_images::hevc::Colour {
    use matroska_demuxer::{MatrixCoefficients as M, Range};
    let Some(c) = v.colour() else { return Default::default() };
    // (Back to H.273's codes, those that change how it's shown.)
    use matroska_demuxer::{Primaries as P, TransferCharacteristics as T};
    let primaries = c.primaries().and_then(|p| match p {
        P::Bt709 => Some(1),
        P::Bt2020 => Some(9),
        P::SmpteRp432_2 => Some(11),
        P::SmpteEg432_2 => Some(12),
        _ => None,
    });
    let transfer = c.transfer_characteristics().and_then(|t| match t {
        T::Bt709 => Some(1),
        T::Smpte170 => Some(6),
        T::Iec61966_2_1 => Some(13),
        T::Bt220_10 => Some(14),
        T::Bt220_12 => Some(15),
        T::Bt2100 => Some(16),
        T::Hlg => Some(18),
        _ => None,
    });
    let peak = c.max_cll().map(|v| v as f32).filter(|&v| v > 0.0).or_else(|| c.mastering_metadata().and_then(|m| m.luminance_max()).map(|v| v as f32).filter(|&v| v > 0.0));
    let matrix = c.matrix_coefficients().and_then(|m| match m {
        M::Identity => Some(0),
        M::Bt709 => Some(1),
        M::Fcc73682 => Some(4),
        M::Bt470bg => Some(5),
        M::Smpte170 => Some(6),
        M::Smpte240 => Some(7),
        M::YCoCg => Some(8),
        M::Bt2020Ncl => Some(9),
        M::Bt2020Cl => Some(10),
        M::SmpteSt2085 => Some(11),
        M::ChromaDerivedNcl => Some(12),
        M::ChromaDerivedCl => Some(13),
        M::Bt2100 => Some(14),
        M::Unknown => None,
    });
    olo_images::hevc::Colour { matrix, full_range: c.range() == Some(Range::Full), primaries, transfer, peak }
}

/// A visual sample entry's colour, from its boxes (`boxes`, after its 78
/// bytes of fields): `colr` (nclx, ISO's, or nclc, QuickTime's, limited
/// range: H.273's primaries, transfer and matrix, then nclx's range flag)
/// and how bright it was mastered, `clli`'s MaxCLL, else `mdcv`'s
/// display peak (in 1/10,000 cd/m²).
fn entry_colour(boxes: &[u8]) -> olo_images::hevc::Colour {
    let mut colour = olo_images::hevc::Colour::default();
    let code = |c: &[u8], at: usize| c.get(at..at + 2).map(|b| u16::from_be_bytes([b[0], b[1]]) as u32).filter(|&v| v != 2);
    if let Some(c) = children(boxes, b"colr").next()
        && matches!(c.get(0..4), Some(b"nclx" | b"nclc"))
    {
        colour.primaries = code(c, 4);
        colour.transfer = code(c, 6);
        colour.matrix = code(c, 8);
        colour.full_range = &c[0..4] == b"nclx" && c.get(10).is_some_and(|b| b & 0x80 != 0);
    }
    let cll = children(boxes, b"clli").next().and_then(|c| c.get(0..2)).map(|b| u16::from_be_bytes([b[0], b[1]]) as f32).filter(|&v| v > 0.0);
    let mastered = children(boxes, b"mdcv").next().and_then(|c| c.get(16..20)).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as f32 / 10_000.0).filter(|&v| v > 0.0);
    colour.peak = cll.or(mastered);
    colour
}

pub(crate) fn movie_seconds<R: std::io::Read + Seek>(reader: &mp4::Mp4Reader<R>) -> Option<f64> {
    let header = &reader.moov.mvhd;
    (header.duration > 0 && header.timescale != 0).then(|| header.duration as f64 / f64::from(header.timescale))
}

/// One continuous interval of media, after any leading gap. Track
/// ticks decide which pictures overlap it. Movie seconds give its
/// exact length when the end falls between two track ticks.
#[derive(Default)]
pub(crate) struct Mp4Edit {
    pub gap: f64,
    pub start: u64,
    end: Option<u64>,
    pub limit: Option<f64>,
}

impl Mp4Edit {
    pub(crate) fn visible(&self, tick: i64, until: i64) -> bool {
        i128::from(until) > i128::from(self.start) && self.end.is_none_or(|end| end > self.start && i128::from(tick) < i128::from(end))
    }

    fn of(track: &mp4::Mp4Track, movie_scale: u32) -> Result<Self, &'static str> {
        const UNSUPPORTED: &str = "Preview needs a continuous video edit at normal speed";
        let Some(list) = track.trak.edts.as_ref().and_then(|e| e.elst.as_ref()) else { return Ok(Self::default()) };
        let (empty, max) = match list.version {
            0 => (u64::from(u32::MAX), i32::MAX as u64),
            1 => (u64::MAX, i64::MAX as u64),
            _ => return Err(UNSUPPORTED),
        };
        if movie_scale == 0 || track.timescale() == 0 {
            return Err("a movie or track clock is missing");
        }
        let scale = u128::from(movie_scale);
        let ticks = u128::from(track.timescale());
        let mut gap = 0u64;
        let mut start = None;
        let mut duration = 0u64;
        for e in &list.entries {
            if e.media_rate != 1 || e.media_rate_fraction != 0 {
                return Err(UNSUPPORTED);
            }
            if e.media_time == empty && start.is_none() {
                gap = gap.checked_add(e.segment_duration).ok_or(UNSUPPORTED)?;
                continue;
            }
            // Compare the two clocks before rounding. Rounding each
            // boundary can hide a gap or a repeated picture.
            let first = *start.get_or_insert(e.media_time);
            if e.media_time > max || u128::from(e.media_time) * scale != u128::from(first) * scale + u128::from(duration) * ticks {
                return Err(UNSUPPORTED);
            }
            duration = duration.checked_add(e.segment_duration).ok_or(UNSUPPORTED)?;
        }
        let start = start.ok_or(UNSUPPORTED)?;
        let mut edit = Self { start, gap: gap as f64 / f64::from(movie_scale), ..Self::default() };
        if !track.has_open_edit() {
            if duration == 0 {
                return Err("the video edit is empty");
            }
            edit.limit = Some(duration as f64 / f64::from(movie_scale));
            let end = u128::from(start) + (u128::from(duration) * ticks).div_ceil(scale);
            edit.end = Some(u64::try_from(end).map_err(|_| UNSUPPORTED)?);
        }
        Ok(edit)
    }

    /// Both duration headers can be zero in a fragmented movie.
    pub(crate) fn fragment_seconds(&self, t: &mp4::Mp4Track) -> Option<f64> {
        if t.trafs.is_empty() || t.timescale() == 0 || t.sample_durations().is_err() {
            return None;
        }
        let ticks = t.duration_ticks().saturating_sub(self.start);
        let seconds = self.gap + (ticks as f64 / f64::from(t.timescale())).min(self.limit.unwrap_or(f64::INFINITY));
        (seconds > 0.0).then_some(seconds)
    }
}

/// The decoder needs the active entry's parameter sets at each key frame
/// and its NAL length width on every H.264 packet.
#[derive(Default)]
pub(crate) struct Parameters {
    pub sets: Vec<u8>,
    pub nal_len: usize,
}

pub(crate) struct Mp4Entries {
    runs: Vec<(u32, u32)>,
    entries: Vec<Parameters>,
}

impl Mp4Entries {
    pub(crate) fn at(&self, sample: u32) -> &Parameters {
        let run = self.runs.partition_point(|&(start, _)| start <= sample);
        let index = if run == 0 { 1 } else { self.runs[run - 1].1 };
        &self.entries[index as usize - 1]
    }
}

pub(crate) struct Mp4Video {
    pub edit: Mp4Edit,
    pub id: u32,
    pub codec: Codec,
    pub width: u16,
    pub height: u16,
    pub colour: olo_images::hevc::Colour,
    pub hevc: Option<olo_images::hevc::Config>,
    pub entries: Mp4Entries,
}

/// The poster, probe and player all use the first description referenced
/// by the selected track. An unused entry can name a different codec.
pub(crate) fn mp4_video<R: std::io::Read + Seek>(reader: &mp4::Mp4Reader<R>, header: impl FnOnce() -> Option<Vec<u8>>) -> Result<Option<Mp4Video>, String> {
    let header = std::cell::LazyCell::new(header);
    for trak in &reader.moov.traks {
        let id = trak.tkhd.track_id;
        let Some(track) = reader.tracks().get(&id) else { continue };
        if track.track_type().ok() != Some(mp4::TrackType::Video) {
            continue;
        }
        let runs = track.sample_description_runs().map_err(|e| e.to_string())?;
        let Some(&(_, first)) = runs.first() else { continue };
        // A short composition table makes playback impossible. Ask the
        // reader before the poster and probe advertise a playable video.
        track.sample_durations().map_err(|e| e.to_string())?;
        // For VP9 the reader has the dimensions but lacks the color boxes.
        // Read those like any other VP9 description, unless the movie
        // header exceeds the size we can read whole.
        if first == 1 && runs.len() == 1 {
            let stsd = &track.trak.mdia.minf.stbl.stsd;
            let mut params = Parameters::default();
            let parsed = if let Some(a) = &stsd.avc1 {
                let c = &a.avcc;
                params.nal_len = usize::from(c.length_size_minus_one & 3) + 1;
                for ps in c.sequence_parameter_sets.iter().chain(&c.picture_parameter_sets) {
                    params.sets.extend_from_slice(&[0, 0, 0, 1]);
                    params.sets.extend_from_slice(&ps.bytes);
                }
                Some((Codec::H264, a.width, a.height))
            } else {
                stsd.vp09.as_ref().filter(|_| header.is_none()).map(|v| (Codec::Vp9, v.width, v.height))
            };
            if let Some((codec, width, height)) = parsed {
                let entries = Mp4Entries { runs, entries: vec![params] };
                return Ok(Some(Mp4Video { edit: Mp4Edit::of(track, reader.timescale())?, id, codec, width, height, colour: Default::default(), hevc: None, entries }));
            }
        }
        let moov = header.as_deref().ok_or("missing movie header")?;
        let trak = children(moov, b"trak")
            .find(|trak| {
                let Some(tkhd) = children(trak, b"tkhd").next() else { return false };
                let at = if tkhd.first() == Some(&1) { 20 } else { 12 };
                tkhd.get(at..at + 4) == Some(id.to_be_bytes().as_slice())
            })
            .ok_or("missing video track")?;
        let stsd = within(trak, &[b"mdia", b"minf", b"stbl", b"stsd"]).ok_or("missing sample descriptions")?;
        let count = u32::from_be_bytes(stsd.get(4..8).ok_or("missing description count")?.try_into().unwrap());
        let raw: Vec<_> = boxes(&stsd[8..]).take(count as usize).collect();
        let (kind, entry) = raw.get(first as usize - 1).ok_or("unknown sample description")?;
        let codec = match kind {
            b"avc1" | b"avc3" => Codec::H264,
            b"vp09" => Codec::Vp9,
            b"av01" => Codec::Av1,
            b"hvc1" | b"hev1" => Codec::Hevc,
            _ => continue,
        };
        let inner = entry.get(78..).ok_or("incomplete video sample entry")?;
        let width = u16::from_be_bytes([entry[24], entry[25]]);
        let height = u16::from_be_bytes([entry[26], entry[27]]);
        let colour = entry_colour(inner);
        let record = children(inner, b"hvcC").next();
        let hevc = if codec == Codec::Hevc { Some(record.and_then(olo_images::hevc::config).ok_or("no hvcC")?) } else { None };
        let mut needed = vec![false; raw.len()];
        for &(_, index) in &runs {
            *needed.get_mut(index as usize - 1).ok_or("unknown sample description")? = true;
        }
        let mut entries = Vec::with_capacity(raw.len());
        for ((kind, entry), used) in raw.into_iter().zip(needed) {
            let mut params = Parameters::default();
            if used {
                let inner = entry.get(78..).ok_or("incomplete video sample entry")?;
                match (&kind, codec) {
                    (b"avc1" | b"avc3", Codec::H264) => {
                        let (len, sets) = children(inner, b"avcC").next().and_then(parse_avcc).ok_or("invalid avcC")?;
                        params.nal_len = len;
                        for set in sets {
                            params.sets.extend_from_slice(&[0, 0, 0, 1]);
                            params.sets.extend(set);
                        }
                    }
                    (b"av01", Codec::Av1) => {
                        params.sets = children(inner, b"av1C").next().and_then(|c| c.get(4..)).ok_or("invalid av1C")?.to_vec();
                    }
                    (b"vp09", Codec::Vp9) => {}
                    (b"hvc1" | b"hev1", Codec::Hevc) if children(inner, b"hvcC").next() == record => {}
                    _ => return Err("the video changes codec or HEVC configuration".into()),
                }
            }
            entries.push(params);
        }
        let entries = Mp4Entries { runs, entries };
        return Ok(Some(Mp4Video { edit: Mp4Edit::of(track, reader.timescale())?, id, codec, width, height, colour, hevc, entries }));
    }
    Ok(None)
}

/// An MPEG-4 file's chapters, from Nero's `chpl` in `moov`'s `udta`
/// (version 1: four reserved bytes, a count, then each start in 100 ns
/// units and a title of up to 255 bytes).
fn mp4_chapters(moov: &[u8]) -> Vec<(f64, String)> {
    let Some(chpl) = within(moov, &[b"udta", b"chpl"]) else { return Vec::new() };
    let mut out = Vec::new();
    let (Some(&count), mut at) = (chpl.get(8), 9usize) else { return out };
    for _ in 0..count {
        let Some(start) = chpl.get(at..at + 8).and_then(|b| b.try_into().ok()).map(u64::from_be_bytes) else { break };
        let Some(&n) = chpl.get(at + 8) else { break };
        let Some(title) = chpl.get(at + 9..at + 9 + n as usize) else { break };
        out.push((start as f64 / 1e7, String::from_utf8_lossy(title).into_owned()));
        at += 9 + n as usize;
    }
    out
}

/// An MPEG-4 file's `moov` box (`r`, `len` bytes long), read whole: it
/// holds only tables, and is small next to the pictures.
pub(crate) fn moov<R: std::io::Read + std::io::Seek>(r: &mut R, len: u64) -> Option<Vec<u8>> {
    use std::io::SeekFrom;
    // The top-level boxes, as far as `moov` (read whole: it holds only
    // tables, and is small next to the pictures).
    let mut at = 0u64;
    loop {
        if at + 8 > len {
            return None;
        }
        r.seek(SeekFrom::Start(at)).ok()?;
        let mut h = [0u8; 16];
        r.read_exact(&mut h[..8]).ok()?;
        let (mut size, mut head) = (u32::from_be_bytes(h[0..4].try_into().ok()?) as u64, 8);
        if size == 1 {
            r.read_exact(&mut h[8..16]).ok()?;
            (size, head) = (u64::from_be_bytes(h[8..16].try_into().ok()?), 16);
        } else if size == 0 {
            size = len - at;
        }
        if size < head {
            return None;
        }
        if &h[4..8] == b"moov" {
            if size > 64 << 20 {
                return None;
            }
            let mut b = vec![0; (size - head) as usize];
            r.read_exact(&mut b).ok()?;
            return Some(b);
        }
        at += size;
    }
}

/// The boxes laid end to end in `b`: each one's type and contents.
fn boxes(b: &[u8]) -> impl Iterator<Item = ([u8; 4], &[u8])> {
    let mut at = 0;
    std::iter::from_fn(move || {
        let h = b.get(at..at + 8)?;
        let size = u32::from_be_bytes(h[0..4].try_into().ok()?) as usize;
        let kind: [u8; 4] = h[4..8].try_into().ok()?;
        let (head, size) = match size {
            1 => (16, u64::from_be_bytes(b.get(at + 8..at + 16)?.try_into().ok()?) as usize),
            0 => (8, b.len() - at),
            n => (8, n),
        };
        if size < head || size > b.len() - at {
            return None;
        }
        let body = &b[at + head..at + size];
        at += size;
        Some((kind, body))
    })
}

fn children<'a>(b: &'a [u8], kind: &'a [u8; 4]) -> impl Iterator<Item = &'a [u8]> {
    boxes(b).filter(move |(k, _)| k == kind).map(|(_, body)| body)
}

/// The box at `path` (each the first of its type) inside `b`.
fn within<'a>(mut b: &'a [u8], path: &[&'a [u8; 4]]) -> Option<&'a [u8]> {
    for k in path {
        b = children(b, k).next()?;
    }
    Some(b)
}

fn codec_name(id: &str) -> Option<&'static str> {
    Some(match id {
        "V_MPEG4/ISO/AVC" => "H.264",
        "V_MPEGH/ISO/HEVC" => "HEVC",
        "V_VP8" => "VP8",
        "V_VP9" => "VP9",
        "V_AV1" => "AV1",
        "A_AAC" => "AAC",
        "A_OPUS" => "Opus",
        "A_VORBIS" => "Vorbis",
        "A_FLAC" => "FLAC",
        "A_AC3" | "A_EAC3" => "Dolby Digital",
        "A_MPEG/L3" => "MP3",
        _ => return None,
    })
}

/// The NAL length size and parameter sets in an avcC record.
pub(crate) fn parse_avcc(b: &[u8]) -> Option<(usize, Vec<Vec<u8>>)> {
    if b.len() < 7 || b[0] != 1 {
        return None;
    }
    let len = (b[4] & 3) as usize + 1;
    let mut sets = Vec::new();
    let mut at = 5;
    for mask in [0x1f, 0xff] {
        let n = (*b.get(at)? & mask) as usize;
        at += 1;
        for _ in 0..n {
            let l = u16::from_be_bytes([*b.get(at)?, *b.get(at + 1)?]) as usize;
            sets.push(b.get(at + 2..at + 2 + l)?.to_vec());
            at += 2 + l;
        }
    }
    Some((len, sets))
}

/// Length-prefixed NAL units (as stored in mp4/mkv) to start-code form.
pub(crate) fn avcc_to_annexb(data: &[u8], len: usize, out: &mut Vec<u8>) -> Result<(), &'static str> {
    olo_images::visit_nals(data, len, |nal| {
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(nal);
    })
}

pub(crate) fn yuv_image(yuv: &openh264::decoder::DecodedYUV<'_>) -> Image {
    let (w, h) = yuv.dimensions();
    let mut rgba = vec![0u8; w * h * 4];
    yuv.write_rgba8(&mut rgba);
    Arc::new(Bitmap::from_rgba_unmultiplied([w, h], &rgba))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_audio_format_uses_the_window_language_for_both_rates() {
        crate::test_language::in_language("de", || {
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("Take 48.0.wav");
            // Ten milliseconds of stereo silence at 48 kHz, 16 bits per channel.
            let mut wav = b"RIFF\xa4\x07\0\0WAVEfmt \x10\0\0\0\x01\0\x02\0\x80\xbb\0\0\0\xee\x02\0\x04\0\x10\0data\x80\x07\0\0".to_vec();
            wav.resize(44 + 1920, 0);
            std::fs::write(&file, wav).unwrap();
            for (language, expected) in [("en", "WAV, 1,536 kbps, 48.0 kHz"), ("de", "WAV, 1.536 kbps, 48,0 kHz"), ("fr", "WAV, 1\u{202f}536 kbps, 48,0 kHz")] {
                olo_kit_base::words::set(language);
                let Update::Body(Body::Media(media)) = audio(&file).unwrap() else { panic!() };
                assert_eq!(media.title, "Take 48.0");
                assert!(media.rows.iter().any(|(name, value)| name == "Format" && value == expected), "{language}: {:?}", media.rows);
            }
        });
    }

    /// An HDR10 sample entry's boxes (as phones and encoders write them:
    /// `colr` nclx BT.2020, PQ, BT.2020's matrix, limited range; `clli`;
    /// `mdcv`) read as the picture's colour; MaxCLL over the mastering
    /// display's peak, which counts only when there's no MaxCLL.
    #[test]
    fn hdr10_sample_entry_colour() {
        let mk = |kind: &[u8; 4], body: &[u8]| [&((body.len() + 8) as u32).to_be_bytes()[..], kind, body].concat();
        let colr = mk(b"colr", &[b"nclx".as_slice(), &[0, 9, 0, 16, 0, 9, 0x00]].concat());
        let clli = mk(b"clli", &[0x03, 0xE8, 0x01, 0x90]);
        let mut mdcv = vec![0u8; 24];
        mdcv[16..20].copy_from_slice(&(4000u32 * 10_000).to_be_bytes());
        let mdcv = mk(b"mdcv", &mdcv);
        let c = entry_colour(&[colr.clone(), clli, mdcv.clone()].concat());
        assert_eq!((c.primaries, c.transfer, c.matrix, c.full_range, c.peak), (Some(9), Some(16), Some(9), false, Some(1000.0)));
        assert_eq!(entry_colour(&[colr, mdcv].concat()).peak, Some(4000.0));
        // HLG, full range, QuickTime's nclc (no range byte: limited).
        let hlg = entry_colour(&mk(b"colr", &[b"nclx".as_slice(), &[0, 9, 0, 18, 0, 9, 0x80]].concat()));
        assert_eq!((hlg.transfer, hlg.full_range), (Some(18), true));
        // Unspecified (2) says nothing.
        let none = entry_colour(&mk(b"colr", &[b"nclc".as_slice(), &[0, 2, 0, 2, 0, 2]].concat()));
        assert_eq!((none.primaries, none.transfer, none.matrix), (None, None, None));
        // Among the facts.
        assert_eq!(colour_row(&c).map(|r| r.1).as_deref(), Some("HDR (PQ), BT.2020, mastered to 1,000 cd/m²"));
        assert_eq!(colour_row(&hlg).map(|r| r.1).as_deref(), Some("HDR (HLG), BT.2020"));
        assert_eq!(colour_row(&none), None);
    }

    #[test]
    fn avcc_conversion() {
        let mut out = Vec::new();
        avcc_to_annexb(&[0, 0, 0, 2, 0x65, 0xaa, 0, 0, 0, 1, 0x41], 4, &mut out).unwrap();
        assert_eq!(out, vec![0, 0, 0, 1, 0x65, 0xaa, 0, 0, 0, 1, 0x41]);
        let rec = [1, 0x64, 0, 0x1f, 0xff, 0xe1, 0, 2, 0x67, 1, 1, 0, 1, 0x68];
        let (len, sets) = parse_avcc(&rec).unwrap();
        assert_eq!(len, 4);
        assert_eq!(sets, vec![vec![0x67, 1], vec![0x68]]);
        assert_eq!(format_duration(3725.0), "1:02:05");
        assert_eq!(format_duration(65.4), "1:05");
    }
}

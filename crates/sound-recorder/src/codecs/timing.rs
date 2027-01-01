//! A single forward edit identifies the audible interval in an M4A.
//! Leave the encoded media intact so the AAC decoder has its preroll.

use std::{fs::File, ops::Range, os::unix::fs::FileExt};

// Read only the requested header fields. Positional reads leave the media
// stream's offset untouched even when both handles share a descriptor.
trait At {
    fn bytes<const N: usize>(&self, pos: usize) -> Option<[u8; N]>;
}
impl At for File {
    fn bytes<const N: usize>(&self, pos: usize) -> Option<[u8; N]> {
        let mut bytes = [0; N];
        self.read_exact_at(&mut bytes, pos as u64).ok()?;
        Some(bytes)
    }
}
impl At for Vec<u8> {
    fn bytes<const N: usize>(&self, pos: usize) -> Option<[u8; N]> {
        self.get(pos..)?.get(..N)?.try_into().ok()
    }
}

#[derive(Clone, Copy)]
struct Atom {
    start: usize,
    body: usize,
    end: usize,
}

impl Atom {
    fn root(end: usize) -> Self {
        Self { start: 0, body: 0, end }
    }

    fn bytes<const N: usize>(&self, src: &impl At, offset: usize) -> Option<[u8; N]> {
        let pos = self.body.checked_add(offset)?;
        if pos.checked_add(N)? > self.end {
            return None;
        }
        src.bytes(pos)
    }

    fn word(&self, src: &impl At, offset: usize) -> Option<u32> {
        Some(u32::from_be_bytes(self.bytes(src, offset)?))
    }

    fn child(self, src: &impl At, kind: &[u8; 4], mut index: u32) -> Option<Self> {
        let mut start = self.body;
        // Even a file consisting solely of eight-byte atoms has a bounded
        // lookup cost. Unsupported layouts play without the optional edit.
        for _ in 0..4096 {
            if self.end - start < 8 {
                return None;
            }
            let header: [u8; 8] = src.bytes(start)?;
            let size = u32::from_be_bytes(header[..4].try_into().ok()?);
            let (head, len) = match size {
                0 => (8, self.end - start),
                1 if self.end - start >= 16 => (16, usize::try_from(u64::from_be_bytes(src.bytes(start + 8)?)).ok()?),
                1 => return None,
                _ => (8, size as usize),
            };
            if len < head || len > self.end - start {
                return None;
            }
            if &header[4..] == kind {
                if index == 0 {
                    return Some(Self { start, body: start + head, end: start + len });
                }
                index -= 1;
            }
            start += len;
        }
        None
    }

    fn scale(self, src: &impl At) -> Option<u32> {
        let offset = match self.bytes::<1>(src, 0)? {
            [0] => 12,
            [1] => 20,
            _ => return None,
        };
        self.word(src, offset).filter(|&n| n != 0)
    }

    fn set(self, buf: &mut [u8], offset: usize, value: u32) -> Option<()> {
        let start = self.body + offset;
        if start + 4 > self.end {
            return None;
        }
        buf.get_mut(start..start + 4)?.copy_from_slice(&value.to_be_bytes());
        Some(())
    }

    fn grow(self, buf: &mut [u8], extra: usize) -> Option<()> {
        if self.body != self.start + 8 {
            return None;
        }
        let size = u32::try_from(self.end - self.start + extra).ok()?;
        buf.get_mut(self.start..self.body)?.get_mut(..4)?.copy_from_slice(&size.to_be_bytes());
        Some(())
    }
}

/// Symphonia identifies tracks by their position among the movie's trak
/// atoms. Its ISO MP4 reader reports the raw media duration and leaves
/// the edit list to the caller. A sequence of edits needs a full timeline.
pub(super) fn audible(file: &File, size: usize, track: u32, rate: u32, media_duration: usize) -> Option<Range<usize>> {
    let movie = Atom::root(size).child(file, b"moov", 0)?;
    let movie_scale = movie.child(file, b"mvhd", 0)?.scale(file)?;
    let track = movie.child(file, b"trak", track)?;
    let media = track.child(file, b"mdia", 0)?;
    let media_scale = media.child(file, b"mdhd", 0)?.scale(file)?;
    let edit = track.child(file, b"edts", 0)?.child(file, b"elst", 0)?;
    let version_flags = edit.word(file, 0)?;
    if version_flags & 0x00ff_ffff != 0 || edit.word(file, 4)? != 1 {
        return None;
    }
    let (duration, start, speed) = match version_flags >> 24 {
        0 => (u64::from(edit.word(file, 8)?), u64::try_from(i32::from_be_bytes(edit.bytes(file, 12)?)).ok()?, 16),
        1 => (u64::from_be_bytes(edit.bytes(file, 8)?), u64::try_from(i64::from_be_bytes(edit.bytes(file, 16)?)).ok()?, 24),
        _ => return None,
    };
    if edit.word(file, speed)? != 1 << 16 {
        return None;
    }
    let frames = |n: u64, scale: u32| {
        let scaled = (u128::from(n) * u128::from(rate) + u128::from(scale) / 2) / u128::from(scale);
        usize::try_from(scaled).ok()
    };
    let first = frames(start, media_scale)?;
    let end = first.checked_add(frames(duration, movie_scale)?)?;
    let limit = frames(media_duration as u64, media_scale)?;
    (first < end && end <= limit).then_some(first..end)
}

/// mp4 finishes by seeking past mdat and writing one movie atom. The
/// writer's final buffer contains only that atom. Validate its shape
/// before inserting the edit list and AAC roll groups. All chunk offsets
/// point into the earlier mdat and therefore stay unchanged.
pub(super) fn finish(buf: &mut Vec<u8>, delay: u32, frames: u32, units: u32) -> Option<()> {
    let movie = Atom::root(buf.len()).child(buf, b"moov", 0)?;
    if movie.start != 0 || movie.end != buf.len() {
        return None;
    }
    let mvhd = movie.child(buf, b"mvhd", 0)?;
    let track = movie.child(buf, b"trak", 0)?;
    let tkhd = track.child(buf, b"tkhd", 0)?;
    let media = track.child(buf, b"mdia", 0)?;
    let mdhd = media.child(buf, b"mdhd", 0)?;
    let info = media.child(buf, b"minf", 0)?;
    let samples = info.child(buf, b"stbl", 0)?;
    if mvhd.scale(buf)? != mdhd.scale(buf)? || mvhd.bytes::<1>(buf, 0)? != [0] || tkhd.bytes::<1>(buf, 0)? != [0] || track.child(buf, b"edts", 0).is_some() || tkhd.end > media.start {
        return None;
    }

    // Both timebases equal the sample rate. Only the movie and track
    // durations exclude delay and tail padding. mdhd counts all packets.
    mvhd.set(buf, 16, frames)?;
    tkhd.set(buf, 20, frames)?;
    let edit = [36u32.to_be_bytes(), *b"edts", 28u32.to_be_bytes(), *b"elst", 0u32.to_be_bytes(), 1u32.to_be_bytes(), frames.to_be_bytes(), delay.to_be_bytes(), (1u32 << 16).to_be_bytes()].concat();
    // AAC-LC requires the preceding access unit for decoder overlap.
    // All samples share one roll description with a distance of -1.
    let mut group = [26u32.to_be_bytes(), *b"sgpd", (1u32 << 24).to_be_bytes(), *b"roll", 2u32.to_be_bytes(), 1u32.to_be_bytes()].concat();
    group.extend_from_slice(&(-1i16).to_be_bytes());
    group.extend([28u32.to_be_bytes(), *b"sbgp", 0u32.to_be_bytes(), *b"roll", 1u32.to_be_bytes(), units.to_be_bytes(), 1u32.to_be_bytes()].into_iter().flatten());
    for parent in [movie, track] {
        parent.grow(buf, edit.len() + group.len())?
    }
    for parent in [media, info, samples] {
        parent.grow(buf, group.len())?
    }
    buf.splice(samples.end..samples.end, group);
    buf.splice(tkhd.end..tkhd.end, edit);
    Some(())
}

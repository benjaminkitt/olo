//! Shared screen frame codecs with no GUI or Wayland dependencies.
//!
//! Used by both `olo-screen-pane` (local playback, scrubbing, export) and
//! `olo-rex-link` (static musl host helper serving recorded frames and live
//! tile streams over Rex).
//!
//! - [`olof`]: the on-disk `.olof` recording format (`OLOFRM1\n`), segment
//!   indexing, [`FrameIndex`], [`Writer`], and incremental [`Player`] /
//!   [`OwnedPlayer`].
//! - [`tiles`]: 64×64 RGBA tile delta encoding/decoding for live streams,
//!   supporting both per-tile and single-stream-per-frame zstd compression.

use std::cell::RefCell;
use std::io::Read as _;

#[cfg(test)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

#[cfg(target_os = "linux")]
pub mod history_files;
pub mod olof;
pub mod tiles;

pub use olof::{Entry, Frame, FrameIndex, FrameMark, OwnedPlayer, Player, Segment, Writer};
pub use tiles::{DeltaDecoder, DeltaEncoder, EncodeSummary, EncodedDelta, TileEncoding, TileRect};

/// Maximum allowed local `.olof` frame width or height in pixels (`7680 × 3 = 23040`,
/// fitting in `u16` tile coordinates and preserving every screen size `screens::start`
/// allows).
pub(crate) const MAX_LOCAL_DIM: usize = 24_576;
/// Maximum allowed RGBA buffer size for a local `.olof` frame (1.25 GiB, covering
/// `7680 × 4320 @ 3×` = `23040 × 12960 × 4` ≈ 1.11 GiB).
pub(crate) const MAX_LOCAL_FRAME_BYTES: usize = 1_280 * 1024 * 1024;
/// Maximum allowed byte length of a single `.olof` record on disk.
pub(crate) const MAX_RECORD_BYTES: usize = MAX_LOCAL_FRAME_BYTES + 1024 * 1024;
/// Maximum allowed network `OLOT` frame width or height in pixels.
pub(crate) const MAX_NET_DIM: usize = 16_384;
/// Maximum allowed RGBA buffer size for a single network `OLOT` frame (256 MiB).
pub(crate) const MAX_NET_FRAME_BYTES: usize = 256 * 1024 * 1024;
/// Maximum allowed compressed payload bytes inside a single `OLOT` frame.
pub(crate) const MAX_OLOT_DATA_BYTES: usize = MAX_NET_FRAME_BYTES + 1024 * 1024;
/// Maximum zstd decoder sliding window (`1 << 25` = 32 MiB) so a crafted header
/// cannot make libzstd allocate an unbounded window before yielding bytes.
pub(crate) const MAX_WINDOW_LOG: u32 = 25;

fn checked_frame_bytes_with(width: usize, height: usize, max_dim: usize, max_bytes: usize) -> Result<usize, String> {
    if width == 0 || height == 0 {
        return Err(format!("frame dimensions {width}x{height} must be non-zero"));
    }
    if width > max_dim || height > max_dim {
        return Err(format!("frame dimensions {width}x{height} exceed limit {max_dim}"));
    }
    let bytes = width.checked_mul(height).and_then(|p| p.checked_mul(4)).ok_or_else(|| "frame dimensions overflow".to_owned())?;
    if bytes > max_bytes {
        return Err(format!("frame size {bytes} bytes exceeds limit {max_bytes}"));
    }
    Ok(bytes)
}

/// Validate local recording/playback frame dimensions and return `width * height * 4`.
pub fn checked_local_frame_bytes(width: usize, height: usize) -> Result<usize, String> {
    checked_frame_bytes_with(width, height, MAX_LOCAL_DIM, MAX_LOCAL_FRAME_BYTES)
}

/// Validate untrusted network `OLOT` frame dimensions and return `width * height * 4`.
pub fn checked_net_frame_bytes(width: usize, height: usize) -> Result<usize, String> {
    checked_frame_bytes_with(width, height, MAX_NET_DIM, MAX_NET_FRAME_BYTES)
}

/// Number of canonical `64 × 64` grid cells covering a `width × height` frame.
pub(crate) fn canonical_grid_count(width: usize, height: usize) -> usize {
    width.div_ceil(olof::TILE) * height.div_ceil(olof::TILE)
}

/// Validate that `(x, y, tw, th)` sits on the canonical `64 × 64` tile grid for a
/// `w × h` frame without duplicating an earlier tile in `seen`, returning its
/// exact RGBA byte length.
pub(crate) fn validate_canonical_tile(w: usize, h: usize, x: usize, y: usize, tw: usize, th: usize, seen: &mut [u64]) -> Result<usize, String> {
    let tile = olof::TILE;
    if tw == 0 || th == 0 {
        return Err(format!("empty tile ({x},{y} {tw}x{th})"));
    }
    if x >= w || y >= h || x.checked_add(tw).is_none_or(|e| e > w) || y.checked_add(th).is_none_or(|e| e > h) {
        return Err(format!("tile ({x},{y} {tw}x{th}) out of bounds for {w}x{h}"));
    }
    if !x.is_multiple_of(tile) || !y.is_multiple_of(tile) {
        return Err(format!("tile ({x},{y} {tw}x{th}) is not aligned to {tile}px grid"));
    }
    let expect_w = tile.min(w - x);
    let expect_h = tile.min(h - y);
    if tw != expect_w || th != expect_h {
        return Err(format!("tile ({x},{y} {tw}x{th}) size differs from canonical {expect_w}x{expect_h}"));
    }
    let cols = w.div_ceil(tile);
    let idx = (y / tile) * cols + (x / tile);
    let word = idx / 64;
    let bit = 1u64 << (idx % 64);
    if seen[word] & bit != 0 {
        return Err(format!("duplicate tile at ({x},{y})"));
    }
    seen[word] |= bit;
    tw.checked_mul(th).and_then(|p| p.checked_mul(4)).ok_or_else(|| "tile byte length overflow".to_owned())
}

thread_local! {
    static ZSTD_ENC: RefCell<Option<(i32, zstd::bulk::Compressor<'static>)>> = const { RefCell::new(None) };
    static ZSTD_DEC: RefCell<Option<zstd::bulk::Decompressor<'static>>> = const { RefCell::new(None) };
}

pub(crate) fn new_bounded_compressor(level: i32) -> std::io::Result<zstd::bulk::Compressor<'static>> {
    let mut c = zstd::bulk::Compressor::new(level)?;
    c.set_parameter(zstd::zstd_safe::CParameter::WindowLog(MAX_WINDOW_LOG))?;
    Ok(c)
}

pub(crate) fn new_bounded_decompressor() -> std::io::Result<zstd::bulk::Decompressor<'static>> {
    let mut d = zstd::bulk::Decompressor::new()?;
    d.set_parameter(zstd::zstd_safe::DParameter::WindowLogMax(MAX_WINDOW_LOG))?;
    Ok(d)
}

pub(crate) fn compress_with_compressor(c: &mut zstd::bulk::Compressor<'static>, raw: &[u8], dst: &mut Vec<u8>) -> std::io::Result<()> {
    let bound = zstd::zstd_safe::compress_bound(raw.len());
    dst.clear();
    dst.reserve(bound);
    c.compress_to_buffer(raw, dst)?;
    Ok(())
}

/// Compress `raw` with zstd at `level` into `dst` while capping the encoder's
/// sliding window at [`MAX_WINDOW_LOG`] so the decoder always accepts the output.
pub(crate) fn encode_zstd_bounded_into(raw: &[u8], level: i32, dst: &mut Vec<u8>) -> std::io::Result<()> {
    ZSTD_ENC.with(|cell| {
        let mut slot = cell.borrow_mut();
        let c = match slot.as_mut() {
            Some((cur_level, c)) => {
                if *cur_level != level {
                    c.set_compression_level(level)?;
                    *cur_level = level;
                }
                c
            }
            None => {
                let c = new_bounded_compressor(level)?;
                &mut slot.insert((level, c)).1
            }
        };
        compress_with_compressor(c, raw, dst)
    })
}

fn decode_zstd_exact_stream(compressed: &[u8], expect: usize, dst: &mut Vec<u8>) -> Result<(), String> {
    let mut decoder = zstd::stream::read::Decoder::with_buffer(compressed).map_err(|e| format!("zstd decoder init: {e}"))?;
    let _ = decoder.window_log_max(MAX_WINDOW_LOG);
    dst.clear();
    // Reserve only a bounded hint proportional to the input so a tiny corrupt
    // block cannot force a large upfront allocation before failing.
    let hint = compressed.len().saturating_mul(8).min(expect).min(4 * 1024 * 1024);
    let _ = dst.try_reserve_exact(hint);
    let limit = (expect as u64).checked_add(1).ok_or_else(|| "expected length overflow".to_owned())?;
    decoder.take(limit).read_to_end(dst).map_err(|e| format!("zstd decode: {e}"))?;
    if dst.len() > expect {
        return Err(format!("decompressed data exceeds expected {expect} bytes"));
    }
    if dst.len() != expect {
        return Err(format!("decompressed pixel length {} != expected {expect}", dst.len()));
    }
    Ok(())
}

pub(crate) fn decompress_exact_with_decompressor(d: &mut zstd::bulk::Decompressor<'static>, compressed: &[u8], expect: usize, dst: &mut Vec<u8>) -> Result<(), String> {
    let declared = zstd::stream::decompressed_size(compressed);
    if let Some(declared) = declared
        && declared > expect as u64
    {
        return Err(format!("zstd frame declares {declared} bytes, exceeds expected {expect}"));
    }
    // Avoid pre-allocating a huge buffer for a tiny corrupt or streaming packet;
    // only use bulk decode when `dst` already has capacity or `expect` is bounded
    // relative to the compressed input size.
    let safe_bulk = expect > 0
        && (expect <= dst.capacity() || expect <= compressed.len().saturating_mul(64).max(4 * 1024 * 1024));
    if !safe_bulk {
        return decode_zstd_exact_stream(compressed, expect, dst);
    }
    if dst.len() < expect {
        dst.resize(expect, 0);
    }
    let n = d.decompress_to_buffer(compressed, &mut dst[..expect]).map_err(|e| {
        let msg = e.to_string();
        if msg.contains("Destination buffer is too small") {
            format!("decompressed data exceeds expected {expect} bytes")
        } else {
            format!("zstd decode: {msg}")
        }
    })?;
    if n != expect {
        return Err(format!("decompressed pixel length {n} != expected {expect}"));
    }
    dst.truncate(expect);
    Ok(())
}

/// Decompress a zstd block into `dst` that must expand to exactly `expect` bytes,
/// refusing immediately if the header declares more or the stream expands past
/// `expect` bytes.
pub(crate) fn decode_zstd_exact_into(compressed: &[u8], expect: usize, dst: &mut Vec<u8>) -> Result<(), String> {
    ZSTD_DEC.with(|cell| {
        let mut slot = cell.borrow_mut();
        let d = match slot.as_mut() {
            Some(d) => d,
            None => {
                let d = new_bounded_decompressor().map_err(|e| format!("zstd decoder init: {e}"))?;
                slot.insert(d)
            }
        };
        decompress_exact_with_decompressor(d, compressed, expect, dst)
    })
}

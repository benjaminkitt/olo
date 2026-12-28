//! Visible lead terminals on a dedicated, ordered connection. The index of a
//! tile is local to one watch. Never include terminal text in diagnostics.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};

pub const HELM_PREVIEW_HEADER: &str = "HELM_PREVIEW";
pub const VERSION: u8 = 3;
/// A fresh operator stream can carry one scoped attach instead of a watch.
pub const LIVE_VERSION: u8 = 4;
pub const BLOCK: usize = 256 * 1024;
pub const WHOLE_VERSION: u8 = 2;
pub const CREDIT: usize = 2;
pub const FRAME_LIMIT: usize = 8 * 1024;
pub const MAX_TILES: usize = 64;
pub const LEGACY: (u16, u16) = (160, 60);
pub const WHOLE: (u16, u16) = (500, 300);

#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Tile {
    pub tree_id: String,
    pub lead_id: String,
    pub run: u64,
    pub pty_id: String,
    pub max_cols: u16,
    pub max_rows: u16,
}

impl Tile {
    // Starting with v2, clients request the full Rex grid. A v1 client on a
    // newer host still receives ordinary, single-line frames.
    pub fn whole(&self) -> bool {
        (self.max_cols, self.max_rows) == WHOLE
    }

    pub fn valid_terminal(&self) -> bool {
        self.run == 0 && self.whole() && [&self.tree_id, &self.lead_id, &self.pty_id].iter().all(|id| (1..=256).contains(&id.len()))
    }

    pub fn valid(&self) -> bool {
        self.run != 0
            && (self.whole() || ((1..=LEGACY.0).contains(&self.max_cols) && (1..=LEGACY.1).contains(&self.max_rows)))
            && [&self.tree_id, &self.lead_id, &self.pty_id].iter().all(|id| (1..=256).contains(&id.len()))
    }
}

#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Terminal {
    pub tree_id: String,
    pub agent_id: String,
    pub pty_id: String,
}

impl Terminal {
    pub fn whole(self) -> Tile {
        Tile { tree_id: self.tree_id, lead_id: self.agent_id, run: 0, pty_id: self.pty_id, max_cols: WHOLE.0, max_rows: WHOLE.1 }
    }
}

impl From<&Tile> for Terminal {
    fn from(t: &Tile) -> Self {
        Self { tree_id: t.tree_id.clone(), agent_id: t.lead_id.clone(), pty_id: t.pty_id.clone() }
    }
}

/// The daemon and client retain the Ghostty snapshot format inside this envelope.
pub fn pack(snapshot: &[u8]) -> String {
    STANDARD.encode(lz4_flex::block::compress_prepend_size(snapshot))
}

pub fn unpack(encoded: &str, limit: usize) -> Option<Vec<u8>> {
    let bytes = STANDARD.decode(encoded).ok()?;
    let (size, block) = lz4_flex::block::uncompressed_size(&bytes).ok()?;
    if size > limit || size > block.len().saturating_mul(255) {
        return None;
    }
    let mut out = vec![0; size];
    (lz4_flex::block::decompress_into(block, &mut out).ok()? == size).then_some(out)
}

/// An attach uses the authenticated stream's identity. The PTY ID binds
/// the preview, live copy and history to one run. Jobs use the RPC path.
#[derive(Serialize, Deserialize)]
pub struct Attach {
    pub target: Terminal,
    pub present: u64,
    pub view_seq: u64,
    pub cols: u16,
    pub rows: u16,
}

/// One JSON line precedes two sections of the same capture. Each section
/// consists of independent LZ4 blocks of BLOCK bytes except its final
/// block. The client sends Received before each block of history.
#[derive(Serialize, Deserialize)]
pub struct Base {
    pub pty_id: String,
    pub seq: u64,
    pub ended: bool,
    pub cols: u16,
    pub rows: u16,
    pub ready: usize,
    pub total: usize,
}

pub type Start = Result<Base, (String, String)>;

pub fn write_block(out: &mut impl std::io::Write, raw: &[u8]) -> std::io::Result<()> {
    if raw.is_empty() || raw.len() > BLOCK {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    let compressed = lz4_flex::block::compress(raw);
    out.write_all(&(compressed.len() as u32).to_le_bytes())?;
    out.write_all(&compressed)
}

pub fn read_block(input: &mut impl std::io::Read, size: usize) -> std::io::Result<Vec<u8>> {
    use std::io::ErrorKind::InvalidData;
    let mut header = [0; 4];
    input.read_exact(&mut header)?;
    let len = u32::from_le_bytes(header) as usize;
    if size == 0 || size > BLOCK || len > lz4_flex::block::get_maximum_output_size(size) || size > len * 255 {
        return Err(InvalidData.into());
    }
    let mut compressed = vec![0; len];
    input.read_exact(&mut compressed)?;
    let mut bytes = vec![0; size];
    if lz4_flex::block::decompress_into(&compressed, &mut bytes).ok() != Some(size) {
        return Err(InvalidData.into());
    }
    Ok(bytes)
}

#[derive(Serialize, Deserialize)]
pub enum Request {
    Attach(Attach),
    /// Replace the whole set. A watch starts at one and increases on this connection.
    Watch { watch: u64, tiles: Vec<Tile> },
    /// v3 binds a PTY by project, agent ID and PTY ID. No lead or spawn is required.
    Terminals { watch: u64, terminals: Vec<Terminal> },
    /// Acknowledge one line, including an intermediate part. Credit spans watch changes.
    Received,
    /// Reorder an unchanged watch without taking all its snapshots again.
    Priority { watch: u64, visible: Vec<u16>, channels: Vec<u64> },
    /// Send applied=false if the receiver lost the base and needs a full frame.
    Consumed { watch: u64, tile: u16, revision: u64, applied: bool },
}

#[derive(Serialize, Deserialize)]
pub enum Reply {
    Watching { watch: u64 },
    Unavailable { watch: u64, tile: u16 },
    TooDense { watch: u64, tile: u16 },
    Frame(Frame),
    Part { watch: u64, tile: u16, revision: u64, offset: usize, more: bool, data: String },
}

impl Reply {
    /// The newline belongs to both the frame and the host's byte budget.
    pub fn encode(&self) -> Option<Vec<u8>> {
        let mut bytes = Vec::with_capacity(512);
        serde_json::to_writer(&mut bytes, self).ok()?;
        bytes.push(b'\n');
        (bytes.len() <= FRAME_LIMIT).then_some(bytes)
    }
}

// Keep the existing line limit and the rolling host budget. A busy screen
// can take several turns. Only its final part earns a receipt.
const PART: usize = 6000;
// Allow a 500 by 300 ASCII screen even if its text barely compresses.
const MAX_PACKED: usize = 192 * 1024;
const MAX_PLAIN: usize = 4 * 1024 * 1024;

#[derive(Default)]
struct Buffer(Vec<u8>);

impl std::io::Write for Buffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if self.0.len() + bytes.len() > MAX_PLAIN {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Frame {
    pub fn packets(self) -> Option<VecDeque<Vec<u8>>> {
        let (watch, tile, revision) = (self.watch, self.tile, self.revision);
        let mut buf = Buffer::default();
        serde_json::to_writer(&mut buf, &Reply::Frame(self)).ok()?;
        if buf.0.len() < FRAME_LIMIT {
            buf.0.push(b'\n');
            return Some(VecDeque::from([buf.0]));
        }
        let packed = lz4_flex::block::compress_prepend_size(&buf.0);
        if packed.len() > MAX_PACKED {
            return None;
        }
        packed
            .chunks(PART)
            .enumerate()
            .map(|(i, chunk)| {
                let offset = i * PART;
                let more = offset + chunk.len() < packed.len();
                Reply::Part { watch, tile, revision, offset, more, data: STANDARD.encode(chunk) }.encode()
            })
            .collect()
    }

    // Bound the retained screen too. A sequence of small deltas could
    // otherwise accumulate much more text than any one packet carries.
    pub fn fits_memory(&self) -> bool {
        fits_memory(self.changed.iter())
    }

    pub fn complete(&self) -> bool {
        self.top == 0 && self.rows == self.source_rows && self.cols == self.source_cols
    }
}

fn fits_memory<'a>(rows: impl Iterator<Item = &'a Row>) -> bool {
    // What a run counts as: its size when v3 came, whatever it is now. If a viewer counted
    // more than its host, it would refuse a screen that the host then sends again and again.
    const RUN: usize = 48;
    let mut used = 0;
    for row in rows {
        used += row.runs.capacity() * RUN + row.runs.iter().map(|run| run.text.capacity()).sum::<usize>();
        if used > 2 * 1024 * 1024 {
            return false;
        }
    }
    true
}

/// One ordered connection. Keep at most one unfinished revision per slot.
/// A new watch or loss of access discards the corresponding partial data.
#[derive(Default)]
pub struct Decoder {
    parts: HashMap<u16, (u64, u64, Vec<u8>)>,
}

impl Decoder {
    pub fn accept(&mut self, reply: Reply) -> Result<Option<Reply>, &'static str> {
        const BAD: &str = "invalid preview part";
        match reply {
            Reply::Watching { .. } => self.parts.clear(),
            Reply::Unavailable { tile, .. } | Reply::TooDense { tile, .. } => {
                self.parts.remove(&tile);
            }
            Reply::Frame(ref f) if self.parts.contains_key(&f.tile) => return Err(BAD),
            Reply::Frame(_) => (),
            Reply::Part { watch, tile, revision, offset, more, data } => {
                if tile as usize >= MAX_TILES || data.len() > PART * 4 / 3 {
                    return Err(BAD);
                }
                let (w, r, buf) = self.parts.entry(tile).or_insert_with(|| (watch, revision, Vec::new()));
                if (*w, *r, buf.len()) != (watch, revision, offset) {
                    return Err(BAD);
                }
                let chunk = STANDARD.decode(data).map_err(|_| BAD)?;
                if chunk.is_empty() || (more && chunk.len() != PART) || offset + chunk.len() > MAX_PACKED {
                    return Err(BAD);
                }
                buf.extend_from_slice(&chunk);
                if more {
                    return Ok(None);
                }
                let (_, _, bytes) = self.parts.remove(&tile).ok_or(BAD)?;
                let (size, block) = bytes.split_first_chunk::<4>().ok_or(BAD)?;
                let len = u32::from_le_bytes(*size) as usize;
                if len > MAX_PLAIN {
                    return Err(BAD);
                }
                let mut plain = vec![0; len];
                if lz4_flex::block::decompress_into(block, &mut plain).map_err(|_| BAD)? != len {
                    return Err(BAD);
                }
                let frame = serde_json::from_slice(&plain).map_err(|_| BAD)?;
                return match frame {
                    Reply::Frame(ref f) if (f.watch, f.tile, f.revision) == (watch, tile, revision) => Ok(Some(frame)),
                    _ => Err(BAD),
                };
            }
        }
        Ok(Some(reply))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Ink {
    pub fg: Option<[u8; 3]>,
    pub bg: Option<[u8; 3]>,
    pub marks: u8,
    /// The palette's entries `fg` and `bg` are, for a viewer that draws them in its own
    /// palette. None for a colour the program chose itself, by its value or by changing the
    /// entry, and from a host that says no index: then `fg` and `bg` are drawn as they are.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub palette: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bg_palette: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub underline: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub underline_color: Option<[u8; 3]>,
    /// The entry `underline_color` is, as `palette` is `fg`'s.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub underline_palette: Option<u8>,
}

impl Ink {
    pub const BOLD: u8 = 1;
    pub const FAINT: u8 = 2;
    pub const ITALIC: u8 = 4;
    pub const UNDERLINE: u8 = 8;
    pub const STRIKE: u8 = 16;
    pub const INVERSE: u8 = 32;
    pub const OVERLINE: u8 = 64;
}

/// A run of single-column ASCII cells or one complete grapheme at its native width.
/// A gap is blank. No hyperlink target, image, or concealed cell crosses this boundary.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Run {
    pub x: u16,
    pub width: u16,
    pub text: String,
    pub ink: Ink,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Row {
    pub y: u16,
    pub runs: Vec<Run>,
}

/// A complete description of the current screen, even on a delta.
/// Each pair gives a soft-wrapped row and its used width. A wide
/// glyph at the right margin can leave the last cell empty.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Layout {
    pub wrapped: Vec<(u16, u16)>,
    pub cursor: Option<(u16, u16)>,
    pub alternate: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub appearance: Option<Appearance>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Appearance {
    /// Whether the host tells the program's own colours from the palette's. Then no run has the
    /// index of an entry the program changed, and the three colours below are the program's.
    /// False from an older host: a run's `palette` can be an entry the program changed, its
    /// ground has no index, and `cursor` can be from the scheme of the last window that showed
    /// the terminal.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub own_colors: bool,
    /// The default letters, the ground and the cursor in the colours the program set itself.
    /// None: the viewer's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub foreground: Option<[u8; 3]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background: Option<[u8; 3]>,
    pub cursor: Option<[u8; 3]>,
    pub shape: u8,
    pub wide: bool,
    pub blinking: bool,
    pub password: bool,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Frame {
    pub watch: u64,
    pub tile: u16,
    pub revision: u64,
    pub frame_base: Option<u64>,
    pub seq: u64,
    pub source_cols: u16,
    pub source_rows: u16,
    pub top: u16,
    pub cols: u16,
    pub rows: u16,
    pub omitted_right: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout: Option<Layout>,
    pub changed: Vec<Row>,
}

impl Row {
    fn fits(&self, cols: u16) -> bool {
        let mut end = 0;
        for run in &self.runs {
            if run.x < end || run.width == 0 || run.width > cols.saturating_sub(run.x) || run.text.is_empty() || run.text.chars().any(char::is_control) {
                return false;
            }
            if run.text.is_ascii() {
                if run.text.len() != usize::from(run.width) {
                    return false;
                }
            } else if run.width > 2 || run.text.len() > 256 {
                return false;
            }
            end = run.x + run.width;
        }
        true
    }
}

impl Frame {
    /// Install a complete frame or patch its acknowledged rows in place.
    /// The caller discards old connection and watch IDs before this step.
    /// A missing base leaves the previous screen intact and needs a NACK.
    pub fn apply(self, screen: &mut Option<Self>, bounds: &Tile) -> bool {
        if (bounds.whole() && !self.complete())
            || self.cols == 0
            || self.rows == 0
            || self.cols > bounds.max_cols
            || self.rows > bounds.max_rows
            || self.cols > self.source_cols
            || self.omitted_right != (self.cols < self.source_cols)
            || self.top.checked_add(self.rows).is_none_or(|bottom| bottom > self.source_rows)
            || self.layout.as_ref().is_some_and(|layout| {
                !self.complete()
                    || layout.cursor.is_some_and(|(x, y)| x >= self.cols || y >= self.rows)
                    || layout.wrapped.windows(2).any(|pair| pair[0].0 >= pair[1].0)
                    || layout.wrapped.iter().any(|&(y, w)| y >= self.rows || w == 0 || !(self.cols.saturating_sub(1)..=self.cols).contains(&w))
            })
            || self.changed.windows(2).any(|pair| pair[0].y >= pair[1].y)
            || self.changed.iter().any(|row| row.y >= self.rows || !row.fits(self.cols))
        {
            return false;
        }
        if let Some(base) = self.frame_base {
            let Some(old) = screen.as_mut() else { return false };
            if !self.same_bounds(old) || self.watch != old.watch || self.tile != old.tile || old.revision != base || self.revision <= base || old.changed.len() != self.rows as usize {
                return false;
            }
            let mut changes = self.changed.iter().peekable();
            if !fits_memory(old.changed.iter().map(|r| changes.next_if(|new| new.y == r.y).unwrap_or(r))) {
                return false;
            }
            for row in self.changed {
                let index = row.y as usize;
                old.changed[index] = row;
            }
            old.layout = self.layout;
            old.seq = self.seq;
            old.revision = self.revision;
        } else {
            if !self.fits_memory() || self.changed.len() != self.rows as usize || screen.as_ref().is_some_and(|old| old.watch == self.watch && self.revision <= old.revision) {
                return false;
            }
            *screen = Some(self);
        }
        true
    }

    /// For a v1 viewer, keep the latest rows and entire glyphs. Fit the full frame first so
    /// a receiver can request it again without changing the crop.
    pub fn bounded(mut self) -> Option<Self> {
        self.layout = None;
        if self.frame_base.is_some()
            || self.changed.len() != self.rows as usize
            || self.top.checked_add(self.rows).is_none_or(|bottom| bottom > self.source_rows)
            || self.changed.iter().enumerate().any(|(i, row)| row.y as usize != i)
        {
            return None;
        }
        // Reserve the longest possible base revision. A delta can then
        // replace null with a number without crossing the frame limit.
        self.frame_base = Some(u64::MAX);
        let mut bytes = [0_u8; FRAME_LIMIT - 1];
        #[derive(Serialize)]
        enum Measure<'a> {
            Frame(&'a Frame),
        }
        while serde_json::to_writer(&mut bytes[..], &Measure::Frame(&self)).is_err() {
            if self.rows > 1 && (self.rows > 5 || self.cols <= 38) {
                let skip = self.rows.div_ceil(2);
                self.changed.drain(..skip as usize);
                self.rows -= skip;
                self.top += skip;
                for row in &mut self.changed {
                    row.y -= skip;
                }
            } else if self.cols > 1 {
                self.cols /= 2;
                self.omitted_right = true;
                for row in &mut self.changed {
                    row.runs.retain_mut(|run| {
                        if run.x >= self.cols {
                            return false;
                        }
                        let room = self.cols - run.x;
                        if run.width > room {
                            if !run.text.is_ascii() || run.width as usize != run.text.len() {
                                return false;
                            }
                            run.text.truncate(room.into());
                            run.width = room;
                        }
                        true
                    });
                }
            } else {
                return None;
            }
        }
        self.frame_base = None;
        Some(self)
    }

    fn same_bounds(&self, old: &Self) -> bool {
        (self.source_cols, self.source_rows, self.top, self.cols, self.rows) == (old.source_cols, old.source_rows, old.top, old.cols, old.rows)
    }

    /// Only an acknowledged frame from this watch can be a base. A PTY
    /// sequence can skip any number of writes between two visible changes.
    pub fn changes(&self, old: Option<&Self>) -> Option<Self> {
        let mut next = self.clone();
        if let Some(old) = old.filter(|old| self.same_bounds(old) && old.watch == self.watch && old.tile == self.tile) {
            next.frame_base = Some(old.revision);
            next.changed.retain(|row| old.changed.get(row.y as usize) != Some(row));
            if next.changed.is_empty() && self.layout == old.layout {
                return None;
            }
        }
        Some(next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_blocks_are_independent_and_must_fit_the_remaining_bytes() {
        let mut out = Vec::new();
        let page = vec![42; BLOCK];
        write_block(&mut out, &page).unwrap();
        let split = out.len();
        write_block(&mut out, b"last").unwrap();
        assert_eq!(read_block(&mut &out[split..], 4).unwrap(), b"last");
        assert_eq!(read_block(&mut &out[..], BLOCK).unwrap(), page);
        assert!(read_block(&mut &out[..], BLOCK + 1).is_err());
        assert!(read_block(&mut &out[..split - 1], BLOCK).is_err());
        assert!(read_block(&mut &out[split..], 3).is_err());
        assert!(read_block(&mut &u32::MAX.to_le_bytes()[..], 5).is_err());
    }

    #[test]
    fn a_full_size_screen_of_random_ascii_round_trips() {
        let (cols, rows) = WHOLE;
        let mut seed = 19_u32;
        let changed = (0..rows)
            .map(|y| {
                let text = (0..cols)
                    .map(|_| {
                        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                        char::from(33 + ((seed >> 16) % 94) as u8)
                    })
                    .collect();
                Row { y, runs: vec![Run { x: 0, width: cols, text, ink: Ink::default() }] }
            })
            .collect();
        let frame = Frame { watch: 1, tile: 0, revision: 1, frame_base: None, seq: 1, source_cols: cols, source_rows: rows, top: 0, cols, rows, omitted_right: false, layout: None, changed };
        let mut decoder = Decoder::default();
        let mut screen = None;
        for bytes in frame.clone().packets().expect("a plain 500 by 300 terminal") {
            assert!(screen.is_none());
            screen = decoder.accept(serde_json::from_slice(&bytes).unwrap()).unwrap();
        }
        assert!(matches!(screen, Some(Reply::Frame(f)) if f == frame));
    }

    /// A v3 host has always been free to send a screen this dense. If a viewer refuses it, the
    /// host sends it again and again. It comes as packets here, because a row read from them
    /// has room for more runs than it holds, and the limit counts that room.
    #[test]
    fn a_screen_as_dense_as_an_older_host_sends_is_taken() {
        let (cols, rows) = (500, 80);
        let tile = Tile { run: 1, tree_id: "t".into(), lead_id: "l".into(), pty_id: "p".into(), max_cols: WHOLE.0, max_rows: WHOLE.1 };
        let runs = (0..cols).map(|x| Run { x, width: 1, text: "a".into(), ink: Ink { marks: (x % 2) as u8, ..Default::default() } }).collect::<Vec<_>>();
        let changed = (0..rows).map(|y| Row { y, runs: runs.clone() }).collect();
        let frame = Frame { watch: 1, tile: 0, revision: 1, frame_base: None, seq: 1, source_cols: cols, source_rows: rows, top: 0, cols, rows, omitted_right: false, layout: None, changed };
        let mut decoder = Decoder::default();
        let mut received = None;
        for bytes in frame.packets().expect("the packets' own limits leave room for it") {
            received = decoder.accept(serde_json::from_slice(&bytes).unwrap()).unwrap();
        }
        let Some(Reply::Frame(frame)) = received else { panic!("the packets ended without a frame") };
        assert!(frame.apply(&mut None, &tile));
    }

    #[test]
    fn preview_rejects_oversize_or_interrupted_transfers() {
        let mut decoder = Decoder::default();
        let part = |offset, more, data| Reply::Part { watch: 1, tile: 0, revision: 1, offset, more, data };
        assert!(decoder.accept(part(0, false, STANDARD.encode(u32::MAX.to_le_bytes()))).is_err());
        assert!(decoder.accept(part(0, true, STANDARD.encode([0; PART]))).unwrap().is_none());
        decoder.accept(Reply::Watching { watch: 2 }).unwrap();
        assert!(decoder.accept(part(PART, false, STANDARD.encode([1]))).is_err());
    }

    #[test]
    fn preview_budget_counts_json_escapes_without_splitting_a_wide_glyph() {
        let line = (0..80).map(|i| Run { x: 2 * i, width: 2, text: if i % 2 == 0 { "界" } else { "\"\\" }.into(), ink: Ink::default() }).collect::<Vec<_>>();
        let frame = Frame {
            watch: 1,
            tile: 0,
            revision: u64::MAX,
            seq: 4,
            frame_base: None,
            source_cols: 160,
            source_rows: 6,
            cols: 160,
            rows: 6,
            top: 0,
            omitted_right: false,
            layout: None,
            changed: (0..6).map(|y| Row { y, runs: line.clone() }).collect(),
        }
        .bounded()
        .unwrap();
        assert!(Reply::Frame(frame.clone()).encode().is_some(), "frame exceeded the per-tile budget");
        assert!(frame.omitted_right && frame.top + frame.rows == 6);
        assert!(frame.changed.iter().all(|row| !row.runs.is_empty() && row.runs.iter().all(|r| r.x + r.width <= frame.cols && (r.text == "界" || r.text.is_ascii()))));
    }
}

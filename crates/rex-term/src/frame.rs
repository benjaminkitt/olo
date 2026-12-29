//! A complete frame per terminal. Multiple workspace windows consume the same
//! dirty rows at different times, so each row carries its own paint revision.
use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use olo_kit::RenderImage;
use olo_rex_vt::{CursorInfo, DirtyState, GhosttyTerminal, ImagePlacement, RenderColors, RenderRow, RenderState, RowId, VtError};

pub struct FrameRow {
    pub revision: u64,
    seen: u64,
    pub row: RenderRow,
}

#[derive(Default)]
pub struct Frame {
    pub owner: u64,
    pub revision: u64,
    /// The terminal revision this frame shows. Compare only for the same owner.
    pub terminal_revision: Option<u64>,
    pub order: Vec<RowId>,
    pub rows: olo_rex_vt::RowMap<FrameRow>,
    pub header: Option<(RenderColors, CursorInfo)>,
    pub placements: Vec<ImagePlacement>,
    generation: Option<u64>,
    // None while the worker prepares this generation.
    pub textures: HashMap<(u32, u64), Option<Arc<RenderImage>>>,
    retry_full: bool,
    /// (The tests'.) Every row the engine marks dirty has its cells
    /// taken from it, as before rows known by their packed cells were
    /// passed over (rows it says are clean are left alone, then as
    /// now): what a frame that passes them over is held to.
    #[cfg(test)]
    every_row: bool,
    /// (The tests'.) How many rows the engine marked dirty were passed
    /// over, known by their packed cells.
    #[cfg(test)]
    passed_over: usize,
}

impl Frame {
    pub fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self { owner: NEXT.fetch_add(1, Ordering::Relaxed), ..Default::default() }
    }

    /// A read-only picture for the same painter that draws a live terminal.
    pub fn from_rows(header: (RenderColors, CursorInfo), rows: impl IntoIterator<Item = RenderRow>) -> Self {
        let mut frame = Self { revision: 1, header: Some(header), ..Self::new() };
        for row in rows {
            frame.order.push(row.id);
            frame.rows.insert(row.id, FrameRow { revision: 1, seen: 1, row });
        }
        frame
    }

    /// A failed capture leaves every part of the last good frame available.
    pub fn capture(&mut self, state: &mut RenderState, term: &GhosttyTerminal) -> Result<Vec<(u32, u64)>, VtError> {
        let retry = std::mem::replace(&mut self.retry_full, true);
        state.begin_update(term)?;
        state.end_update()?;
        let missing = self.extract(state, retry)?;
        self.terminal_revision = state.terminal_revision();
        Ok(missing)
    }

    /// Read an owned render state saved at a synchronized output boundary.
    /// Several updates may have passed since the last paint. Check every
    /// row against the frame, including changes from those skipped updates.
    pub fn capture_updated(&mut self, state: &mut RenderState) -> Result<Vec<(u32, u64)>, VtError> {
        let retry = std::mem::replace(&mut self.retry_full, true);
        state.mark_full_dirty()?;
        let missing = self.extract(state, retry)?;
        self.terminal_revision = state.terminal_revision();
        Ok(missing)
    }

    fn extract(&mut self, state: &mut RenderState, retry: bool) -> Result<Vec<(u32, u64)>, VtError> {
        let dirty = state.dirty();
        let cursor = state.cursor();
        // Palette edits mark the rows dirty. OSC 10, 11 and 12 and their
        // resets can change the defaults while the grid stays clean.
        if !retry
            && dirty == DirtyState::Clean
            && let Some((old, _)) = &self.header
            && state.same_default_colors(old)?
        {
            let generation = state.image_placements_generation();
            let placements = if self.generation != Some(generation) { Some(state.extract_image_placements()?) } else { None };
            if placements.is_some() {
                state.clean()?;
            }
            self.retry_full = false;
            if let Some((_, old_cursor)) = &mut self.header {
                *old_cursor = cursor;
            }
            return Ok(self.apply_placements(placements, generation));
        }
        let colors = state.colors();
        let recoloured = self.header.as_ref().is_none_or(|(old, _)| old != &colors);
        let full = retry || recoloured || dirty == DirtyState::Full;
        let changed = full || dirty != DirtyState::Clean;
        // A scroll marks every row dirty, and all but the new line are
        // as they were: a row kept from the last frame whose packed
        // cells are the same isn't taken again (its glyph run is kept
        // too). Not after a capture that failed, nor when the colours
        // changed: a cell's colours are resolved through them.
        let rows = &self.rows;
        let known = (!retry && !recoloured && !self.every_row()).then_some(|id: &RowId| rows.get(id).map(|r| (&r.row.raw, r.row.cells.as_slice())).filter(|(raw, _)| !raw.cells.is_empty()));
        let mut extracted = if changed { state.extract_rows_known(&colors.palette, !full, known)? } else { Vec::new() };
        if extracted.iter().any(|r| r.cells.is_empty() && !self.rows.contains_key(&r.id)) {
            extracted = state.extract_rows(&colors.palette, false)?;
        }
        let generation = state.image_placements_generation();
        let placements = if self.generation != Some(generation) { Some(state.extract_image_placements()?) } else { None };
        if changed || placements.is_some() {
            state.clean()?;
        }
        self.retry_full = false;
        self.header = Some((colors, cursor));
        if changed {
            self.revision += 1;
            self.order.clear();
            for mut row in extracted {
                self.order.push(row.id);
                match self.rows.entry(row.id) {
                    std::collections::hash_map::Entry::Occupied(mut entry) => {
                        let cached = entry.get_mut();
                        cached.seen = self.revision;
                        // Scrolling can mark the entire viewport dirty. Row IDs
                        // survive a scroll, and an unchanged row keeps its glyph run.
                        if row.selection != cached.row.selection || (!row.cells.is_empty() && row.cells != cached.row.cells) {
                            cached.revision = self.revision;
                        }
                        if row.cells.is_empty() {
                            #[cfg(test)]
                            {
                                self.passed_over += usize::from(row.dirty);
                            }
                            row.cells = std::mem::take(&mut cached.row.cells);
                            row.raw = std::mem::take(&mut cached.row.raw);
                        }
                        cached.row = row;
                    }
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        entry.insert(FrameRow { row, revision: self.revision, seen: self.revision });
                    }
                }
            }
            self.rows.retain(|_, r| r.seen == self.revision);
        }
        Ok(self.apply_placements(placements, generation))
    }

    fn apply_placements(&mut self, placements: Option<Vec<ImagePlacement>>, generation: u64) -> Vec<(u32, u64)> {
        let mut missing = Vec::new();
        if let Some(placements) = placements {
            let mut previous = std::mem::take(&mut self.textures);
            for p in &placements {
                let key = (p.image_id, p.image_generation);
                self.textures.entry(key).or_insert_with(|| {
                    previous.remove(&key).unwrap_or_else(|| {
                        missing.push(key);
                        None
                    })
                });
            }
            self.placements = placements;
            self.generation = Some(generation);
        }
        missing
    }

    pub fn placements_generation(&self) -> Option<u64> {
        self.generation
    }

    fn every_row(&self) -> bool {
        #[cfg(test)]
        return self.every_row;
        #[cfg(not(test))]
        false
    }
}

/// Find a possible final DECSET 2026, including a parameter list split
/// across reads. This is only a hint for where to split the write. The
/// terminal interprets every byte, including incomplete UTF-8 and escapes.
pub fn sync_start(bytes: &[u8]) -> Option<usize> {
    sync_candidates(bytes)[1]
}

/// Check the possible end of a split DECSET as well as the final complete
/// marker. If both set mode 2026, only the first starts the hold. If the
/// leading bytes were text, the complete marker can still start it.
pub fn sync_candidates(bytes: &[u8]) -> [Option<usize>; 2] {
    let suffix = matches!(bytes.first(), Some(b'h' | b'0'..=b'9' | b';'));
    if !bytes.contains(&b'h') || (!suffix && !bytes.contains(&b'?')) {
        return [None, None];
    }
    let mut start = None;
    for (i, &byte) in bytes.iter().enumerate().rev() {
        if !matches!(byte, b'h' | b'l') {
            continue;
        }
        let from = bytes[..i].iter().rposition(|b| !b.is_ascii_digit() && *b != b';');
        if let Some(j) = from {
            // A printed "?2026h" in text or a title is ordinary data.
            // Accept a partial CSI prefix only at the start of a read.
            if bytes[j] != b'?' || !b"\x1b[".ends_with(&bytes[j.saturating_sub(2)..j]) {
                continue;
            }
            let mut params = bytes[j + 1..i].split(|&b| b == b';');
            if !params.any(|p| p.strip_suffix(b"2026").is_some_and(|zeros| zeros.iter().all(|&b| b == b'0'))) {
                continue;
            }
        }
        if start.is_some() && from.is_none_or(|j| j < 2) {
            return [(byte == b'h').then_some(i), start];
        }
        if byte == b'l' {
            break;
        }
        // Repeating DECSET while held does not begin another frame.
        start = Some(i);
    }
    [None, start]
}

#[cfg(test)]
mod tests;

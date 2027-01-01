//! Compare both files against the same ancestor. Edits in disjoint
//! ranges compose. Conflicting alternatives stay available until the
//! person selects a result for each range.

use std::{
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use olo_kit::tr;
use serde::{Deserialize, Serialize};
use similar::{DiffTag, TextDiff};

use crate::files::TEXT_BYTES;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Conflict {
    pub result: Range<usize>,
    pub sources: [Range<usize>; 2],
    pub versions: Arc<[String; 3]>,
    pub resolved: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Merge {
    pub conflicts: Vec<Conflict>,
    pub selected: usize,
}

#[derive(Clone, Copy)]
pub(crate) enum Choice {
    Left,
    Right,
    Both,
    Base,
}

impl Merge {
    pub fn remaining(&self) -> usize {
        self.conflicts.iter().filter(|c| !c.resolved).count()
    }

    pub fn valid(&self, output: &str) -> bool {
        let mut end = 0;
        self.selected < self.conflicts.len().max(1)
            && (self.remaining() == 0
                || self.conflicts.iter().all(|c| {
                    let ordered = end <= c.result.start && output.get(c.result.clone()).is_some();
                    end = c.result.end;
                    ordered
                }))
    }

    pub fn next(&mut self, forward: bool) {
        let n = self.conflicts.len();
        if n == 0 {
            return;
        }
        let pending = self.remaining() > 0;
        for _ in 0..n {
            self.selected = (self.selected + if forward { 1 } else { n - 1 }) % n;
            if !pending || !self.conflicts[self.selected].resolved {
                break;
            }
        }
    }

    pub fn resolve(&mut self, choice: Choice, text: &[Arc<String>; 3]) -> Result<(Range<usize>, String), String> {
        let conflict = self.conflicts.get_mut(self.selected).ok_or_else(|| tr!("No conflict selected.").to_owned())?;
        if conflict.resolved {
            return Err(tr!("Undo this resolution to choose another version.").to_owned());
        }
        let [left, right, base] = conflict.versions.as_ref();
        let chosen = match choice {
            Choice::Left => left.clone(),
            Choice::Right => right.clone(),
            Choice::Both => {
                let separator = if left.is_empty() || right.is_empty() || left.ends_with('\n') {
                    ""
                } else {
                    // A final line may have no terminator. Follow the
                    // sources when keeping both versions on separate lines.
                    [text[0].as_str(), text[1].as_str(), base.as_str()].into_iter().find_map(|s| s.split_once('\n').map(|(line, _)| if line.ends_with('\r') { "\r\n" } else { "\n" })).unwrap_or("\n")
                };
                format!("{left}{separator}{right}")
            }
            Choice::Base => base.clone(),
        };
        let before = conflict.result.clone();
        if text[2].len() - before.len() + chosen.len() > TEXT_BYTES as usize {
            return Err(tr!("The merged text exceeds 8 MiB.").into());
        }
        self.set_resolution(self.selected, &before, chosen.len(), true);
        self.next(true);
        Ok((before, chosen))
    }

    /// Undo and redo shift the same later ranges as the original choice.
    /// The conflicting source text never needs to be copied into history.
    pub fn set_resolution(&mut self, index: usize, old: &Range<usize>, replacement: usize, resolved: bool) -> bool {
        let Some(change) = self.conflicts.get_mut(index) else {
            return false;
        };
        if change.result != *old || change.resolved == resolved {
            return false;
        }
        let delta = replacement as isize - old.len() as isize;
        change.resolved = resolved;
        change.result.end = old.start + replacement;
        for c in &mut self.conflicts[index + 1..] {
            c.result.start = c.result.start.saturating_add_signed(delta);
            c.result.end = c.result.end.saturating_add_signed(delta);
        }
        true
    }
}

struct Change {
    side: usize,
    base: Range<usize>,
    replacement: String,
}

/// Return pairs of zero-based line ranges, one pair per change. An empty
/// range on either side marks where lines were inserted or deleted.
/// Run on a worker. The editor's size and cancellation limits apply.
pub fn changed_lines(before: &str, after: &str, stop: &AtomicBool) -> Result<Vec<[Range<usize>; 2]>, String> {
    crate::files::check(stop)?;
    line_ranges(&crate::files::checked_lines(before)?, &crate::files::checked_lines(after)?, stop)
}

fn line_ranges(base: &[&str], lines: &[&str], stop: &AtomicBool) -> Result<Vec<[Range<usize>; 2]>, String> {
    let diff = TextDiff::configure().timeout(Duration::from_millis(450)).diff_slices(base, lines);
    let mut out = Vec::new();
    for op in diff.ops() {
        if stop.load(Ordering::Relaxed) {
            return Err(tr!("Stopped").into());
        }
        if op.tag() != DiffTag::Equal {
            out.push([op.old_range(), op.new_range()]);
        }
    }
    Ok(out)
}

fn changes(base: &[&str], text: &str, side: usize, stop: &AtomicBool) -> Result<Vec<Change>, String> {
    crate::files::check(stop)?;
    let lines = crate::files::checked_lines(text)?;
    Ok(line_ranges(base, &lines, stop)?.into_iter().map(|[base, other]| Change { side, base, replacement: lines[other].concat() }).collect())
}

pub(crate) fn three_way(base: &str, sides: [&str; 2], stop: &AtomicBool) -> Result<(String, Merge), String> {
    crate::files::check(stop)?;
    let lines = crate::files::checked_lines(base)?;
    let mut edits = changes(&lines, sides[0], 0, stop)?;
    edits.extend(changes(&lines, sides[1], 1, stop)?);
    // At a replacement boundary, insertion precedes the following line.
    // Two insertions at the same boundary compete even though both ranges are empty.
    edits.sort_by_key(|e| (e.base.start, e.base.end));
    let mut output = String::new();
    let mut conflicts = vec![];
    let mut index = 0;
    let mut cursor = 0;
    let mut source_offsets = [0usize; 2];
    while index < edits.len() {
        if stop.load(Ordering::Relaxed) {
            return Err(tr!("Stopped").into());
        }
        let first = index;
        let start = edits[first].base.start;
        let mut end = edits[first].base.end;
        index += 1;
        while index < edits.len() && (edits[index].base.start < end || (start == end && edits[index].base == (start..start))) {
            end = end.max(edits[index].base.end);
            index += 1;
        }
        // An append needs the old final newline. If the other side
        // removed it, accepting both changes would fuse two lines.
        if end == lines.len() && start < end && index < edits.len() && edits[first..index].iter().any(|e| e.base.end == end && !e.replacement.is_empty() && !e.replacement.ends_with('\n')) {
            while index < edits.len() && edits[index].base == (end..end) {
                index += 1;
            }
        }
        let before = output.len();
        output.extend(lines[cursor..start].iter().copied());
        for offset in &mut source_offsets {
            *offset += output.len() - before;
        }
        let render = |side| {
            let mut at = start;
            let mut changed = String::new();
            for edit in edits[first..index].iter().filter(|e| e.side == side) {
                changed.extend(lines[at..edit.base.start].iter().copied());
                changed.push_str(&edit.replacement);
                at = edit.base.end;
            }
            changed.extend(lines[at..end].iter().copied());
            changed
        };
        let original = lines[start..end].concat();
        let left = render(0);
        let right = render(1);
        let sources = [source_offsets[0]..source_offsets[0] + left.len(), source_offsets[1]..source_offsets[1] + right.len()];
        source_offsets = sources.each_ref().map(|range| range.end);
        if left == right || right == original {
            output.push_str(&left);
        } else if left == original {
            output.push_str(&right);
        } else {
            let at = output.len();
            let section = |s: &str| if s.ends_with('\n') || s.is_empty() { s.to_owned() } else { format!("{s}\n") };
            let (local, ancestor, incoming) = (tr!("Left"), tr!("Base"), tr!("Right"));
            output.push_str(&format!("<<<<<<< {local}\n{}||||||| {ancestor}\n{}=======\n{}>>>>>>> {incoming}\n", section(&left), section(&original), section(&right)));
            conflicts.push(Conflict { result: at..output.len(), sources, versions: Arc::new([left, right, original]), resolved: false });
        }
        if output.len() > TEXT_BYTES as usize || conflicts.len() > 10_000 {
            return Err(tr!("The merge exceeds 8 MiB or 10,000 conflicts.").into());
        }
        cursor = end;
    }
    output.extend(lines[cursor..].iter().copied());
    crate::files::checked_lines(&output)?;
    crate::files::check(stop)?;
    Ok((output, Merge { conflicts, selected: 0 }))
}

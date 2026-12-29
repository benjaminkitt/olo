use std::{
    fmt::Write as _,
    fs::File,
    io::{Read, Seek as _},
    path::PathBuf,
    time::Duration,
};

use olo_kit::tr;
use similar::TextDiff;

use crate::engine::{Job, open};

const TEXT_BYTES: u64 = 8 << 20;
const TEXT_LINES: usize = 100_000;
const BLOCK: usize = 64 << 10;

pub(crate) struct Lines {
    pub rows: Vec<Row>,
    pub hunks: Vec<usize>,
    pub sizes: [u64; 2],
    /// The first byte that differs. Large files and binary files get a
    /// bounded hex view because line numbers have no useful meaning there.
    pub first_byte: Option<u64>,
    pub binary: bool,
}

pub(crate) struct Row {
    pub cells: [Option<Cell>; 2],
    pub changed: bool,
}

pub(crate) struct Cell {
    pub number: u64,
    pub text: String,
}

impl Lines {
    fn push(&mut self, row: Row) {
        if row.changed && self.rows.last().is_none_or(|previous| !previous.changed) {
            self.hunks.push(self.rows.len());
        }
        self.rows.push(row);
    }
}

pub(crate) fn compare(paths: &[PathBuf; 2], job: &mut Job<'_>) -> Result<Lines, String> {
    let mut files = [open(&paths[0])?, open(&paths[1])?];
    let size = |file: &File| file.metadata().map(|m| m.len()).map_err(|e| e.to_string());
    let sizes = [size(&files[0])?, size(&files[1])?];
    let mut lines = Lines { rows: vec![], hunks: vec![], sizes, first_byte: None, binary: false };
    if sizes.iter().all(|n| *n <= TEXT_BYTES) {
        let mut input = [String::new(), String::new()];
        for i in 0..2 {
            job.progress(|| tr!("Reading “{}”…", paths[i].display()))?;
            let mut buf = Vec::with_capacity(sizes[i] as usize);
            (&mut files[i]).take(sizes[i] + 1).read_to_end(&mut buf).map_err(|e| tr!("Couldn’t read “{}”. {}", paths[i].display(), e))?;
            if buf.len() as u64 != sizes[i] {
                return Err(tr!("The file changed during comparison.").into());
            }
            let Ok(text) = String::from_utf8(buf) else { return binary(files, lines, job) };
            if text.contains('\0') || text.split_inclusive('\n').take(TEXT_LINES + 1).count() > TEXT_LINES || text.lines().any(|s| s.len() > 4096) {
                return binary(files, lines, job);
            }
            input[i] = text;
        }
        job.progress(|| tr!("Aligning lines…").to_owned())?;
        let [left, right] = input.each_ref().map(|s| s.split_inclusive('\n').collect::<Vec<_>>());
        let diff = TextDiff::configure().timeout(Duration::from_millis(350)).diff_slices(&left, &right);
        for op in diff.ops() {
            let mut a = op.old_range();
            let mut b = op.new_range();
            while a.len() + b.len() > 0 {
                job.progress(|| tr!("Comparing line {}…", lines.rows.len() + 1))?;
                let pair = [a.next().map(|n| (n, left[n])), b.next().map(|n| (n, right[n]))];
                let changed = pair[0].map(|(_, s)| s) != pair[1].map(|(_, s)| s);
                let cells = pair.map(|cell| cell.map(|(n, text)| Cell { number: n as u64 + 1, text: display(text, changed) }));
                lines.push(Row { cells, changed });
            }
        }
        return Ok(lines);
    }
    binary(files, lines, job)
}

fn display(s: &str, changed: bool) -> String {
    let (body, ending) = if let Some(body) = s.strip_suffix("\r\n") {
        (body, "  ⟨CRLF⟩")
    } else if let Some(body) = s.strip_suffix('\n') {
        (body, "")
    } else {
        (s, "  ⟨EOF⟩")
    };
    let mut out = body.replace('\t', "→   ").replace('\r', "␍");
    if changed {
        let tail = out.trim_end_matches(' ').len();
        let spaces = out.len() - tail;
        out.truncate(tail);
        out.extend(std::iter::repeat_n('·', spaces));
        out.push_str(ending);
    }
    out
}

fn binary(mut files: [File; 2], mut lines: Lines, job: &mut Job<'_>) -> Result<Lines, String> {
    lines.binary = true;
    for file in &mut files {
        file.rewind().map_err(|e| e.to_string())?;
    }
    let mut block = [vec![0; BLOCK], vec![0; BLOCK]];
    let mut pos = 0;
    let end = lines.sizes[0].max(lines.sizes[1]);
    while pos < end {
        job.progress(|| tr!("Comparing bytes · {} MiB", pos >> 20))?;
        let lengths = lines.sizes.map(|len| len.saturating_sub(pos).min(BLOCK as u64) as usize);
        for i in 0..2 {
            files[i].read_exact(&mut block[i][..lengths[i]]).map_err(|e| e.to_string())?;
        }
        let a = &block[0][..lengths[0]];
        let b = &block[1][..lengths[1]];
        if a != b {
            let first = a.iter().zip(b).position(|(l, r)| l != r).unwrap_or(a.len().min(b.len()));
            lines.first_byte = Some(pos + first as u64);
            let from = (first / 16).saturating_sub(4) * 16;
            for offset in (from..(from + 256).min(a.len().max(b.len()))).step_by(16) {
                let bytes = [a, b].map(|s| s.get(offset..(offset + 16).min(s.len())).unwrap_or_default());
                let cells = bytes.map(|slice| {
                    if slice.is_empty() {
                        return None;
                    }
                    let mut text = String::new();
                    for byte in slice {
                        let _ = write!(text, "{byte:02X} ");
                    }
                    Some(Cell { number: pos + offset as u64, text })
                });
                lines.push(Row { cells, changed: bytes[0] != bytes[1] });
            }
            break;
        }
        pos += BLOCK as u64;
    }
    Ok(lines)
}

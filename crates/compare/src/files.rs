use std::{
    fmt::Write as _,
    fs::{File, Metadata},
    io::{Read, Seek as _, SeekFrom},
    ops::Range,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use olo_kit::tr;
use regex::Regex;
use serde::{Deserialize, Serialize};
use similar::{Algorithm, DiffTag, TextDiff, capture_diff_slices_deadline};
use unicode_segmentation::UnicodeSegmentation;

use crate::engine::{Job, open};

pub(crate) const TEXT_BYTES: u64 = 8 << 20;
pub(crate) const TEXT_LINES: usize = 100_000;
pub(crate) const LINE_BYTES: usize = 16_384;
const BLOCK: usize = 64 << 10;
pub(crate) const PAGE: u64 = 4096;

#[derive(Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub(crate) struct Filters {
    pub spaces: bool,
    pub case: bool,
    pub endings: bool,
    pub pattern: String,
    pub words: bool,
    pub plain: bool,
    pub exclude: String,
    pub include: String,
}

impl Filters {
    pub fn expression(&self) -> Result<Option<Regex>, String> {
        if self.pattern.is_empty() {
            return Ok(None);
        }
        if self.pattern.len() > 1024 {
            return Err(tr!("Use a pattern of at most 1,024 bytes.").into());
        }
        regex::RegexBuilder::new(&self.pattern).size_limit(2 << 20).case_insensitive(self.case).build().map(Some).map_err(|error| {
            let message = error.to_string();
            let reason = message.lines().last().unwrap_or_default().trim_start_matches("error: ");
            format!("{} · {reason}", tr!("Ignore pattern"))
        })
    }

    pub fn ignoring(&self) -> bool {
        self.spaces || self.case || self.endings || !self.pattern.is_empty()
    }
    fn normalize(&self, line: &str, regex: Option<&Regex>) -> String {
        let body = line.strip_suffix("\r\n").or_else(|| line.strip_suffix('\n')).unwrap_or(line);
        let mut normalized = match regex {
            Some(re) => re.replace_all(body, "").into_owned(),
            None => body.to_owned(),
        };
        if self.spaces {
            normalized.retain(|ch| !ch.is_whitespace());
        }
        if self.case {
            normalized = normalized.to_lowercase();
        }
        if !self.endings {
            normalized.push_str(&line[body.len()..]);
        }
        normalized
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Version {
    pub id: (u64, u64),
    pub size: u64,
    pub modified: (i64, i64),
    pub changed: (i64, i64),
    pub mode: u32,
}

impl Version {
    pub fn of(m: &Metadata) -> Self {
        Self { id: (m.dev(), m.ino()), size: m.len(), modified: (m.mtime(), m.mtime_nsec()), changed: (m.ctime(), m.ctime_nsec()), mode: m.mode() }
    }
    pub fn file(f: &File) -> Result<Self, String> {
        f.metadata().map(|m| Self::of(&m)).map_err(|e| e.to_string())
    }
}

#[derive(Default)]
pub(crate) struct Lines {
    pub rows: Vec<Row>,
    pub hunks: Vec<usize>,
    pub ranges: Vec<[Range<usize>; 2]>,
    pub offsets: [Vec<usize>; 2],
    pub alignment: [Vec<usize>; 2],
    pub sizes: [u64; 2],
    pub first_byte: Option<u64>,
    pub binary: bool,
    pub page: u64,
    pub source: Option<[Arc<String>; 2]>,
    pub versions: [Option<Version>; 2],
    pub compact: Vec<usize>,
    pub unified: Vec<(usize, usize)>,
    pub unified_at: Vec<usize>,
    pub colors: [Vec<olo_syntax::Stretches>; 2],
}

pub(crate) struct Row {
    pub cells: [Option<Cell>; 2],
    pub changed: bool,
}

pub(crate) struct Cell {
    pub number: u64,
    pub text: String,
    pub marks: Vec<Range<usize>>,
}

impl Lines {
    fn push(&mut self, row: Row) {
        if row.changed && self.rows.last().is_none_or(|prev| !prev.changed) {
            self.hunks.push(self.rows.len());
        }
        self.rows.push(row);
    }

    pub fn row_for(&self, side: usize, byte: usize) -> usize {
        let i = self.offsets[side].partition_point(|n| *n <= byte).saturating_sub(1);
        self.alignment[side].get(i).copied().unwrap_or(self.rows.len())
    }
    pub fn offset_at(&self, side: usize, row: usize) -> usize {
        let i = self.alignment[side].partition_point(|n| *n < row);
        self.offsets[side].get(i).copied().unwrap_or(self.sizes[side] as usize)
    }
    pub fn range_at(&self, row: usize) -> Option<&[Range<usize>; 2]> {
        if !self.rows.get(row)?.changed {
            return None;
        }
        self.ranges.get(self.hunks.partition_point(|n| *n <= row).saturating_sub(1))
    }
}

pub(crate) fn check(stop: &AtomicBool) -> Result<(), String> {
    if stop.load(Ordering::Relaxed) { Err(tr!("Stopped").into()) } else { Ok(()) }
}

pub(crate) fn checked_lines(text: &str) -> Result<Vec<&str>, String> {
    if text.len() as u64 > TEXT_BYTES || text.contains('\0') {
        return Err(tr!("Choose UTF-8 text up to 8 MiB.").into());
    }
    let lines = text.split_inclusive('\n').take(TEXT_LINES + 1).collect::<Vec<_>>();
    if lines.len() > TEXT_LINES || lines.iter().any(|s| s.len() > LINE_BYTES) {
        return Err(tr!("Text comparison supports 100,000 lines and 16 KiB per line.").into());
    }
    Ok(lines)
}

fn read_text(file: &mut File, version: Version, stop: &AtomicBool) -> Result<Arc<String>, String> {
    if version.size > TEXT_BYTES {
        return Err(tr!("Choose UTF-8 text up to 8 MiB.").into());
    }
    let mut bytes = vec![0; version.size as usize];
    for chunk in bytes.chunks_mut(BLOCK) {
        check(stop)?;
        file.read_exact(chunk).map_err(|e| e.to_string())?;
    }
    if file.read(&mut [0]).map_err(|e| e.to_string())? != 0 || Version::file(file)? != version {
        return Err(tr!("The file changed during comparison.").into());
    }
    Ok(Arc::new(String::from_utf8(bytes).map_err(|_| tr!("Choose a UTF-8 text file.").to_owned())?))
}

pub(crate) fn load(path: &Path, stop: &AtomicBool) -> Result<(Arc<String>, Version), String> {
    let mut f = open(path)?;
    let version = Version::file(&f)?;
    let text = read_text(&mut f, version, stop)?;
    checked_lines(&text)?;
    Ok((text, version))
}

pub(crate) fn compare(paths: &[PathBuf; 2], filters: &Filters, job: &mut Job<'_>) -> Result<Lines, String> {
    let mut files = [open(&paths[0])?, open(&paths[1])?];
    let versions = [Version::file(&files[0])?, Version::file(&files[1])?];
    if versions.iter().all(|v| v.size <= TEXT_BYTES) {
        let mut input: [Arc<String>; 2] = Default::default();
        for i in 0..2 {
            job.progress(|| tr!("Reading “{}”…", paths[i].display()))?;
            match read_text(&mut files[i], versions[i], job.stop) {
                Ok(text) if checked_lines(&text).is_ok() => input[i] = text,
                _ => return binary(files, versions, None, job),
            }
        }
        job.progress(|| tr!("Aligning lines…").to_owned())?;
        let mut lines = analyze(input, paths, filters, job.stop)?;
        lines.versions = versions.map(Some);
        return Ok(lines);
    }
    binary(files, versions, None, job)
}

pub(crate) fn analyze(input: [Arc<String>; 2], paths: &[PathBuf; 2], filters: &Filters, stop: &AtomicBool) -> Result<Lines, String> {
    check(stop)?;
    let regex = filters.expression()?;
    let original = [checked_lines(&input[0])?, checked_lines(&input[1])?];
    let normalized = filters.ignoring().then(|| original.each_ref().map(|lines| lines.iter().map(|s| filters.normalize(s, regex.as_ref())).collect::<Vec<_>>()));
    let cleaned = normalized.as_ref().map(|pair| pair.each_ref().map(|lines| lines.iter().map(String::as_str).collect::<Vec<_>>()));
    let compare = cleaned.as_ref().unwrap_or(&original);
    check(stop)?;
    let diff = TextDiff::configure().timeout(Duration::from_millis(350)).diff_slices(&compare[0], &compare[1]);
    let mut result = Lines { source: Some(input.clone()), sizes: input.each_ref().map(|s| s.len() as u64), ..Default::default() };
    let mut offsets = [0, 0];
    let mut current = None;
    for op in diff.ops() {
        let mut ranges = [op.old_range(), op.new_range()];
        while !ranges.iter().all(|range| range.is_empty()) {
            check(stop)?;
            let pair = ranges.each_mut().map(|range| range.next());
            let changed = pair[0].map(|n| compare[0][n]) != pair[1].map(|n| compare[1][n]);
            if !changed && let Some(start) = current.take() {
                result.ranges.push(ranges_between(start, offsets));
            }
            if changed && current.is_none() {
                current = Some(offsets);
            }
            let mut cells = [0, 1].map(|i| {
                pair[i].map(|n| {
                    let s = original[i][n];
                    result.offsets[i].push(offsets[i]);
                    result.alignment[i].push(result.rows.len());
                    offsets[i] += s.len();
                    Cell { number: n as u64 + 1, text: display(s, changed), marks: vec![] }
                })
            });
            if changed && let [Some(a), Some(b)] = &mut cells {
                [a.marks, b.marks] = marks(&a.text, &b.text, filters.words);
            }
            result.push(Row { cells, changed });
        }
    }
    if let Some(start) = current {
        result.ranges.push(ranges_between(start, offsets));
    }
    for (row, pair) in result.rows.iter().enumerate() {
        if pair.changed {
            let first = result.compact.last().map_or(0, |n| n + 1).max(row.saturating_sub(3));
            result.compact.extend(first..(row + 4).min(result.rows.len()));
        }
    }
    let mut start = 0;
    while start < result.rows.len() {
        let changed = result.rows[start].changed;
        let end = start + result.rows[start..].iter().take_while(|row| row.changed == changed).count();
        for side in 0..=usize::from(changed) {
            result.unified.extend((start..end).filter(|&row| result.rows[row].cells[side].is_some()).map(|row| (row, side)));
        }
        start = end;
    }
    // The unified presentation groups deletions before insertions, so
    // its source row numbers can move backwards within a change.
    result.unified_at.resize(result.rows.len(), 0);
    for (index, &(row, _)) in result.unified.iter().enumerate().rev() {
        result.unified_at[row] = index;
    }
    if !filters.plain {
        for side in 0..2 {
            check(stop)?;
            if let Some(lang) = olo_syntax::detect(&paths[side], input[side].lines().next().unwrap_or("")) {
                result.colors[side] = olo_syntax::colour(lang, &input[side], TEXT_LINES, stop).unwrap_or_default();
            }
        }
    }
    check(stop)?;
    Ok(result)
}

fn ranges_between(start: [usize; 2], end: [usize; 2]) -> [Range<usize>; 2] {
    [start[0]..end[0], start[1]..end[1]]
}

fn marks(a: &str, b: &str, words: bool) -> [Vec<Range<usize>>; 2] {
    let mut result = [vec![], vec![]];
    let chunks = |s: &str| -> Vec<usize> {
        let mut indices = if words { s.split_word_bound_indices().map(|(i, _)| i).collect() } else { s.grapheme_indices(true).map(|(i, _)| i).collect::<Vec<usize>>() };
        indices.push(s.len());
        indices
    };
    let ia = chunks(a);
    let ib = chunks(b);
    let old = ia.windows(2).map(|s| &a[s[0]..s[1]]).collect::<Vec<_>>();
    let new = ib.windows(2).map(|s| &b[s[0]..s[1]]).collect::<Vec<_>>();
    let deadline = Some(Instant::now() + Duration::from_millis(4));
    for op in capture_diff_slices_deadline(Algorithm::Myers, &old, &new, deadline) {
        if op.tag() == DiffTag::Equal {
            continue;
        }
        for (side, (indices, range)) in [(&ia, op.old_range()), (&ib, op.new_range())].into_iter().enumerate() {
            if !range.is_empty() {
                result[side].push(indices[range.start]..indices[range.end]);
            }
        }
    }
    for ranges in &mut result {
        if ranges.len() > 64 {
            *ranges = std::iter::once(ranges[0].start..ranges.last().unwrap().end).collect();
        }
    }
    result
}

fn display(s: &str, changed: bool) -> String {
    let (body, ending) = if let Some(body) = s.strip_suffix("\r\n") {
        (body, "  ⟨CRLF⟩")
    } else if let Some(body) = s.strip_suffix('\n') {
        (body, "")
    } else {
        (s, "  ⟨EOF⟩")
    };
    let mut out = body.replace(['\t', '\r'], " ");
    if changed {
        let tail = body.trim_end_matches([' ', '\t']).len();
        out.truncate(tail);
        out.extend(body[tail..].chars().map(|c| if c == '\t' { '→' } else { '·' }));
        out.push_str(ending);
    }
    out
}

pub(crate) fn page(paths: &[PathBuf; 2], offset: u64, job: &mut Job<'_>) -> Result<Lines, String> {
    let files = [open(&paths[0])?, open(&paths[1])?];
    let versions = [Version::file(&files[0])?, Version::file(&files[1])?];
    binary(files, versions, Some(offset), job)
}

fn binary(mut files: [File; 2], versions: [Version; 2], page: Option<u64>, job: &mut Job<'_>) -> Result<Lines, String> {
    let sizes = versions.map(|v| v.size);
    let end = sizes[0].max(sizes[1]);
    let mut result = Lines { sizes, binary: true, versions: versions.map(Some), ..Default::default() };
    let mut pos = page.unwrap_or_default().min(end.saturating_sub(1)) / PAGE * PAGE;
    let mut buffers = [vec![0; BLOCK], vec![0; BLOCK]];
    let seek = |files: &mut [File; 2], pos| -> Result<(), String> {
        for f in files {
            f.seek(SeekFrom::Start(pos)).map_err(|e| e.to_string())?;
        }
        Ok(())
    };
    seek(&mut files, pos)?;
    if page.is_none() {
        while pos < end {
            job.progress(|| tr!("Comparing bytes · {} MiB", pos >> 20))?;
            let count = sizes.map(|length| (length.saturating_sub(pos).min(BLOCK as u64)) as usize);
            for i in 0..2 {
                files[i].read_exact(&mut buffers[i][..count[i]]).map_err(|e| e.to_string())?;
            }
            let (a, b) = (&buffers[0][..count[0]], &buffers[1][..count[1]]);
            if a != b {
                let at = a.iter().zip(b).position(|(x, y)| x != y).unwrap_or(count[0].min(count[1]));
                result.first_byte = Some(pos + at as u64);
                break;
            }
            pos += BLOCK as u64;
        }
        pos = result.first_byte.unwrap_or_default() / PAGE * PAGE;
        seek(&mut files, pos)?;
    }
    result.page = pos;
    for i in 0..2 {
        buffers[i].truncate(sizes[i].saturating_sub(pos).min(PAGE) as usize);
        files[i].read_exact(&mut buffers[i]).map_err(|e| e.to_string())?;
        if Version::file(&files[i])? != versions[i] {
            return Err(tr!("The file changed during comparison.").into());
        }
    }
    for offset in (0..buffers[0].len().max(buffers[1].len())).step_by(16) {
        let [a, b] = buffers.each_ref().map(|s| s.get(offset..(offset + 16).min(s.len())).unwrap_or_default());
        let cells = [(a, b), (b, a)].map(|(bytes, other)| {
            if bytes.is_empty() {
                return None;
            }
            let mut text = String::new();
            let mut marks = vec![];
            for (i, byte) in bytes.iter().enumerate() {
                let _ = write!(text, "{byte:02X} ");
                if other.get(i) != Some(byte) {
                    marks.push(i * 3..i * 3 + 2);
                }
            }
            let _ = write!(text, "{:padding$}│ ", "", padding = (16 - bytes.len()) * 3);
            for (i, byte) in bytes.iter().enumerate() {
                if other.get(i) != Some(byte) {
                    marks.push(text.len()..text.len() + 1);
                }
                text.push(if byte.is_ascii_graphic() || *byte == b' ' { *byte as char } else { '.' });
            }
            Some(Cell { number: pos + offset as u64, text, marks })
        });
        result.push(Row { cells, changed: a != b });
    }
    Ok(result)
}

//! Unified patches target the selected document. Header paths are labels,
//! never instructions to open or write files.

use olo_kit::tr;
use std::{path::Path, sync::atomic::AtomicBool, time::Duration};

use crate::files::{TEXT_BYTES, check, checked_lines};

pub(crate) fn export(left: &str, right: &str, path: &Path, stop: &AtomicBool) -> Result<String, String> {
    check(stop)?;
    let name = path.file_name().and_then(|s| s.to_str()).filter(|s| !s.chars().any(char::is_control)).unwrap_or("file");
    let diff = similar::TextDiff::configure().timeout(Duration::from_millis(400)).diff_lines(left, right);
    let mut unified = diff.unified_diff();
    let mut out = String::new();
    unified.header(&format!("a/{name}"), &format!("b/{name}"));
    for hunk in unified.iter_hunks() {
        check(stop)?;
        if out.is_empty() {
            out.push_str(&format!("--- a/{name}\n+++ b/{name}\n"));
        }
        out.push_str(&hunk.to_string());
        if out.len() > 20 << 20 {
            return Err(tr!("The patch exceeds 20 MiB.").into());
        }
    }
    Ok(out)
}

fn invalid() -> String {
    tr!("Choose a unified patch for one file.").into()
}

fn position(text: &str, prefix: char) -> Result<(usize, usize), String> {
    let spec = text.strip_prefix(prefix).ok_or_else(invalid)?;
    let (at, len) = spec.split_once(',').unwrap_or((spec, "1"));
    let count = len.parse::<usize>().map_err(|_| invalid())?;
    let start = at.parse::<usize>().map_err(|_| invalid())?.checked_sub(usize::from(count != 0)).ok_or_else(invalid)?;
    Ok((start, count))
}

pub(crate) fn apply(text: &str, patch: &str, stop: &AtomicBool) -> Result<String, String> {
    let input = checked_lines(text)?;
    if patch.len() > 20 << 20 || patch.contains('\0') {
        return Err(invalid());
    }
    let mut lines = patch.split_inclusive('\n').peekable();
    while lines.peek().is_some_and(|s| s.starts_with("diff --git ") || s.starts_with("index ") || s.starts_with("new file mode ") || s.starts_with("deleted file mode ")) {
        lines.next();
    }
    if !lines.next().is_some_and(|s| s.starts_with("--- ")) || !lines.next().is_some_and(|s| s.starts_with("+++ ")) {
        return Err(invalid());
    }
    let mut out = String::new();
    let mut source = 0;
    let mut target = 0;
    let mut count = 0;
    while let Some(header) = lines.next() {
        check(stop)?;
        let mut fields = header.split_ascii_whitespace();
        if fields.next() != Some("@@") {
            return Err(invalid());
        }
        let (start, old) = position(fields.next().ok_or_else(invalid)?, '-')?;
        let (next, new) = position(fields.next().ok_or_else(invalid)?, '+')?;
        if fields.next() != Some("@@") || start < source || start > input.len() || old > input.len() - start || new > 100_000 || target + start - source != next {
            return Err(invalid());
        }
        out.extend(input[source..start].iter().copied());
        source = start;
        target = next;
        while source < start + old || target < next + new {
            check(stop)?;
            let line = lines.next().ok_or_else(invalid)?;
            let mark = *line.as_bytes().first().ok_or_else(invalid)?;
            if !matches!(mark, b'+' | b'-' | b' ') {
                return Err(invalid());
            }
            let mut part = &line[1..];
            if lines.peek().is_some_and(|s| s.trim_end() == "\\ No newline at end of file") {
                lines.next();
                part = part.strip_suffix('\n').ok_or_else(invalid)?;
            }
            if mark != b'+' {
                if source >= start + old || input.get(source) != Some(&part) {
                    return Err(tr!("Patch context differs at line {}.", source + 1));
                }
                source += 1;
            }
            if mark != b'-' {
                if target >= next + new {
                    return Err(invalid());
                }
                target += 1;
                out.push_str(part);
            }
            if out.len() > TEXT_BYTES as usize {
                return Err(tr!("The patched file exceeds 8 MiB.").into());
            }
        }
        count += 1;
    }
    if count == 0 {
        return Err(invalid());
    }
    out.extend(input[source..].iter().copied());
    checked_lines(&out)?;
    Ok(out)
}

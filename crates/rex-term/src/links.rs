//! The links of a terminal's text: an address a program named for its
//! text (OSC 8), addresses and paths found in it, each found whole
//! over the rows it lies on ([`hover`]); and where an address of this
//! computer's own on a far host leads ([`parse_localhost_url`]).

use std::sync::OnceLock;

use olo_kit::{Bounds, Pixels, Point, point, px, size};
use olo_rex_vt::GhosttyTerminal;
use regex::Regex;

use crate::terminal_pane::{Metrics, PaneVisualState};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkTarget {
    Url(String),
    FilePath { path: String, line: Option<u32>, col: Option<u32> },
}

/// A link under the pointer: its cells (viewport row, column), which
/// are underlined while the key that opens it is held, and where it
/// goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hover {
    pub cells: Vec<(u32, u16)>,
    pub target: LinkTarget,
    /// A program named the address for this text (OSC 8): the text
    /// doesn't say where it goes, so a tip does.
    pub named: bool,
}

/// An address with a scheme of its own (`vscode://…`, `olo://…`, `file:/…`):
/// the kit's finder takes the web's and mail's.
fn url_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"(?i)\b(?:[a-z][a-z0-9+.-]{1,15}://|file:/)[^\s\p{Cc}<>"`{}|^“”‘’«»]+"#).unwrap())
}

fn file_path_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"(?:^|[\s(\['"：，、。（）［］｛｝【】「」『』〈〉《》])((?:/|~\/|\.\.?\/)[\w./@+-]+(?::(\d+)(?::(\d+))?)?)"#).unwrap())
}

/// A path read against a folder (`src/main.rs:12:5`, as a compiler names it; `.config/x`):
/// a word of two parts or more with a slash between them, its last not ending in a full
/// stop (the sentence's).
fn relative_path_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"(?:^|[\s(\['"：，、。（）［］｛｝【】「」『』〈〉《》])((?:\.?[\w@+-][\w.@+-]*/)+(?:[\w.@+-]*[\w@+-])?(?::(\d+)(?::(\d+))?)?)"#).unwrap())
}

/// Which paths a terminal's text has links for, besides its addresses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Paths {
    /// Full ones and those from a folder named in them (`/…`, `~/…`, `./…`, `../…`).
    Named,
    /// Those and every word with a slash in it (`src/main.rs`): a path read against the
    /// terminal's folder, which only its host can say is one.
    Relative,
}

/// The link at character `at` of `text`: an address (the kit's finder:
/// a full stop or a bracket after it isn't part of it), one with a
/// scheme of its own, or a path on the host (`/…`, `~/…`, `./…`, with
/// `:line[:column]`; with [`Paths::Relative`], `src/x.rs` too). Its
/// characters' range, and where it goes.
fn found(text: &str, at: usize, paths: Paths) -> Option<(std::ops::Range<usize>, LinkTarget)> {
    let chars = |bytes: std::ops::Range<usize>| text[..bytes.start].chars().count()..text[..bytes.end].chars().count();
    for link in olo_kit::links::find(text) {
        let range = chars(link.range.clone());
        if range.contains(&at) && link.kind != olo_kit::links::Kind::Phone {
            return Some((range, LinkTarget::Url(link.target)));
        }
    }
    for m in url_regex().find_iter(text) {
        let trimmed = olo_kit::links::trim_address_end(m.as_str());
        let range = chars(m.start()..m.start() + trimmed.len());
        if range.contains(&at) {
            return Some((range, LinkTarget::Url(trimmed.to_owned())));
        }
    }
    let relative = (paths == Paths::Relative).then(relative_path_regex);
    for re in std::iter::once(file_path_regex()).chain(relative) {
        for cap in re.captures_iter(text) {
            let Some(m) = cap.get(1) else { continue };
            let range = chars(m.range());
            if range.contains(&at) {
                let line = cap.get(2).and_then(|v| v.as_str().parse::<u32>().ok());
                let col = cap.get(3).and_then(|v| v.as_str().parse::<u32>().ok());
                let path = m.as_str().split(':').next().unwrap_or(m.as_str()).to_owned();
                return Some((range, LinkTarget::FilePath { path, line, col }));
            }
        }
    }
    None
}

// Path matching counts a wide character once. Pointer hits and the
// underline span both of its columns.
fn character_start(row: &[char], col: usize) -> Option<usize> {
    if *row.get(col)? == '\0' { col.checked_sub(1) } else { Some(col) }
}

fn printed_hover(rows: &[(Vec<char>, bool)], target: LinkTarget, chars: impl ExactSizeIterator<Item = (u32, u16)>) -> Option<Hover> {
    if matches!(&target, LinkTarget::Url(url) if url.contains('\\')) {
        return None;
    }
    let mut cells = Vec::with_capacity(chars.len());
    for (row, col) in chars {
        cells.push((row, col));
        if let Some(next) = col.checked_add(1)
            && rows[row as usize].0.get(usize::from(next)) == Some(&'\0')
        {
            cells.push((row, next));
        }
    }
    Some(Hover { cells, target, named: false })
}

/// The link under the pointer at (`row`, `col`) of a terminal's view.
/// `rows`: its rows from the top, each a character for every column
/// (`'\0'` for the second half of a wide one) and whether the row is
/// wrapped onto the next; `osc8`: the address a program gave a cell
/// (OSC 8), if it gave one.
///
/// Found as Terminal finds them: an address a program named for its
/// text, over every cell of that address around the pointer; else in
/// the text, on the whole line (one line of the program's may lie over
/// several rows), and a word a program broke over rows itself put
/// together again (`olo_kit::links::broken`: Claude Code's long
/// addresses, the rest indented on the next rows). A click on the last
/// row's half of an address opens the address, not that half.
pub fn hover(rows: &[(Vec<char>, bool)], row: usize, col: usize, osc8: &dyn Fn(usize, usize) -> Option<String>) -> Option<Hover> {
    hover_finding(rows, row, col, osc8, Paths::Named)
}

/// [`hover`], with the paths `paths` says.
pub fn hover_finding(rows: &[(Vec<char>, bool)], row: usize, col: usize, osc8: &dyn Fn(usize, usize) -> Option<String>, paths: Paths) -> Option<Hover> {
    let line = rows.get(row)?;
    let col = character_start(&line.0, col)?;
    // The program's line the row is of: the rows wrapped into it.
    let first = (0..row).rev().take_while(|&r| rows[r].1).last().unwrap_or(row);
    let last = (row..rows.len()).find(|&r| !rows[r].1).unwrap_or(rows.len() - 1);
    if let Some(uri) = osc8(row, col) {
        // Every cell of that address on the line, joined to the one
        // under the pointer.
        let cells: Vec<(usize, usize)> = (first..=last).flat_map(|r| (0..rows[r].0.len()).map(move |c| (r, c))).collect();
        let here = cells.iter().position(|&at| at == (row, col))?;
        let same = |&(r, c): &(usize, usize)| character_start(&rows[r].0, c).and_then(|lead| osc8(r, lead)).as_deref() == Some(uri.as_str());
        let from = (0..here).rev().take_while(|&i| same(&cells[i])).last().unwrap_or(here);
        let to = (here..cells.len()).take_while(|&i| same(&cells[i])).last().unwrap_or(here);
        return Some(Hover { cells: cells[from..=to].iter().map(|&(r, c)| (r as u32, c as u16)).collect(), target: LinkTarget::Url(uri), named: true });
    }
    if line.0.get(col).is_none_or(|c| *c == ' ' || *c == '\0') {
        return None;
    }
    // A word a program broke over rows: only clone rows if the word touches the row's
    // start indent or right edge (where `olo_kit::links::broken` can join it).
    let cols = line.0.len();
    if rows.len() > 1 && word_can_break(&line.0, col, cols) {
        let chars: Vec<Vec<char>> = rows.iter().map(|r| r.0.clone()).collect();
        if let Some((joined, at, cells)) = olo_kit::links::broken(&chars, row, col, cols)
            && let Some((range, target)) = found(&joined, at, paths)
            && cells[range.start].0 != cells[range.end - 1].0
        {
            // A refused joined address can't fall back to a fragment on one row.
            return printed_hover(rows, target, cells[range].iter().map(|&(r, c)| (r as u32, c as u16)));
        }
    }
    // The line, over its rows (the second halves of wide characters
    // aren't text).
    let (mut text, mut cells, mut at) = (String::new(), Vec::new(), None);
    for (r, row_cells) in rows.iter().enumerate().take(last + 1).skip(first) {
        for (c, ch) in row_cells.0.iter().enumerate().filter(|(_, ch)| **ch != '\0') {
            if (r, c) == (row, col) {
                at = Some(cells.len());
            }
            text.push(*ch);
            cells.push((r as u32, c as u16));
        }
    }
    let (range, target) = found(&text, at?, paths)?;
    printed_hover(rows, target, cells[range].iter().copied())
}

/// Whether the word containing `col` on `line` can participate in `olo_kit::links::broken`
/// (starts at the line's first non-blank within indent 8, or ends at the line's last
/// non-blank within 4 columns of the right edge).
fn word_can_break(line: &[char], col: usize, cols: usize) -> bool {
    if col >= line.len() {
        return false;
    }
    let blank = |c: char| c == ' ' || c == '\0';
    let s = (0..=col).rev().take_while(|&i| !blank(line[i])).last().unwrap_or(col);
    let e = (col..line.len()).take_while(|&i| !blank(line[i])).last().map_or(col, |i| i + 1);
    let first = line.iter().position(|c| !blank(*c));
    let end = line.iter().rposition(|c| !blank(*c)).map(|i| i + 1);
    (first == Some(s) && s <= 8) || (end == Some(e) && e + 4 >= cols)
}

/// How many rows above and below the pointer a link may reach.
const AROUND: u32 = 24;

/// The link at the cell (`col`, `row`) of `term`'s view: read from the rows around it
/// alone ([`hover`]).
pub fn link_at(term: &GhosttyTerminal, col: u16, row: u16) -> Option<Hover> {
    link_finding(term, col, row, Paths::Named)
}

/// [`link_at`], with the paths `paths` says.
pub fn link_finding(term: &GhosttyTerminal, col: u16, row: u16, paths: Paths) -> Option<Hover> {
    let (_, count) = term.size();
    let row = u32::from(row);
    let top = row.saturating_sub(AROUND);
    let bottom = (row + AROUND).min(u32::from(count).saturating_sub(1));
    if row > bottom {
        return None;
    }
    // Check the hovered row alone first so blank cells skip reading 48 neighbor rows.
    let center = term.viewport_row_cells(row);
    let col_i = character_start(&center.0, usize::from(col))?;
    let center_blank = center.0.get(col_i).is_none_or(|c| *c == ' ' || *c == '\0');
    let center_osc8 = term.hyperlink_at_viewport(col_i as u16, row);
    if center_blank && center_osc8.is_none() {
        return None;
    }
    if center_osc8.is_none() && !center.1 && !word_can_break(&center.0, col_i, center.0.len()) {
        let prev_wraps = row > 0 && term.viewport_row_cells(row - 1).1;
        if !prev_wraps {
            let rows = [center];
            let osc8 = |_: usize, _: usize| None;
            return hover_finding(&rows, 0, col_i, &osc8, paths).map(|mut hover| {
                hover.cells.iter_mut().for_each(|cell| cell.0 += row);
                hover
            });
        }
    }
    let mut rows: Vec<(Vec<char>, bool)> = Vec::with_capacity((bottom - top + 1) as usize);
    let mut center_opt = Some(center);
    for r in top..=bottom {
        if r == row {
            rows.push(center_opt.take().unwrap());
        } else {
            rows.push(term.viewport_row_cells(r));
        }
    }
    let osc8 = |r: usize, c: usize| {
        if r == (row - top) as usize && c == col_i { center_osc8.clone() } else { term.hyperlink_at_viewport(c as u16, top + r as u32) }
    };
    hover_finding(&rows, (row - top) as usize, col_i, &osc8, paths).map(|mut hover| {
        hover.cells.iter_mut().for_each(|cell| cell.0 += top);
        hover
    })
}

/// [`link_finding`] backed by an already-extracted [`crate::frame::Frame`]: reads
/// viewport characters from in-memory rows and calls Ghostty FFI only when a cell has
/// an OSC 8 hyperlink flag set.
pub fn link_finding_in_frame(frame: &crate::frame::Frame, term: &GhosttyTerminal, col: u16, row: u16, paths: Paths) -> Option<Hover> {
    let row_i32 = i32::from(row);
    let frame_row = |y: i32| -> Option<&olo_rex_vt::RenderRow> {
        if let Ok(idx) = usize::try_from(y)
            && let Some(id) = frame.order.get(idx)
            && let Some(fr) = frame.rows.get(id)
            && fr.row.viewport_y == y
        {
            return Some(&fr.row);
        }
        frame.order.iter().filter_map(|id| frame.rows.get(id)).map(|fr| &fr.row).find(|r| r.viewport_y == y)
    };
    let center_row = frame_row(row_i32)?;
    let mut col_i = usize::from(col);
    if center_row.cells.get(col_i)?.wide == olo_rex_vt::CellWide::SpacerTail {
        col_i = col_i.checked_sub(1)?;
    }
    let cell = center_row.cells.get(col_i)?;
    if !cell.hyperlink && (cell.codepoint == 0 || cell.codepoint == u32::from(' ')) {
        return None;
    }
    let to_chars = |r: &olo_rex_vt::RenderRow| -> (Vec<char>, bool) {
        let chars = r.cells.iter().map(|c| if c.wide == olo_rex_vt::CellWide::SpacerTail { '\0' } else { char::from_u32(c.codepoint).filter(|ch| *ch != '\0').unwrap_or(' ') }).collect();
        (chars, r.wrap)
    };
    let row_u32 = u32::from(row);
    let center = to_chars(center_row);
    if !cell.hyperlink && !center.1 && !word_can_break(&center.0, col_i, center.0.len()) {
        let prev_wraps = row_i32 > 0 && frame_row(row_i32 - 1).is_some_and(|r| r.wrap);
        if !prev_wraps {
            let rows = [center];
            let osc8 = |_: usize, _: usize| None;
            return hover_finding(&rows, 0, col_i, &osc8, paths).map(|mut hover| {
                hover.cells.iter_mut().for_each(|cell| cell.0 += row_u32);
                hover
            });
        }
    }
    let count = frame.order.iter().filter_map(|id| frame.rows.get(id)).map(|fr| fr.row.viewport_y).max().unwrap_or(0).max(0) as u32 + 1;
    let top = row_u32.saturating_sub(AROUND);
    let bottom = (row_u32 + AROUND).min(count.saturating_sub(1));
    if row_u32 > bottom {
        return None;
    }
    let mut rows: Vec<(Vec<char>, bool)> = Vec::with_capacity((bottom - top + 1) as usize);
    let mut center_opt = Some(center);
    for r in top..=bottom {
        if r == row_u32 {
            rows.push(center_opt.take().unwrap());
        } else if let Some(fr) = frame_row(r as i32) {
            rows.push(to_chars(fr));
        } else {
            rows.push((Vec::new(), false));
        }
    }
    let osc8 = |r: usize, c: usize| {
        let vy = (top + r as u32) as i32;
        if frame_row(vy).and_then(|fr| fr.cells.get(c)).is_some_and(|cell| cell.hyperlink) { term.hyperlink_at_viewport(c as u16, top + r as u32) } else { None }
    };
    hover_finding(&rows, (row_u32 - top) as usize, col_i, &osc8, paths).map(|mut hover| {
        hover.cells.iter_mut().for_each(|cell| cell.0 += top);
        hover
    })
}

/// The link under `at` in a pane (the pointer, where the key that opens a link is held;
/// `None`: no link is looked for), kept for the pane to underline
/// ([`PaneVisualState::hover`]). Whether it changed. `find` reads the link at a cell
/// (its column and row, [`link_at`]). In the same frame, a pointer moving along
/// a link or inside the same non-link cell reads nothing.
pub fn hover_at(vis: &PaneVisualState, metrics: &Metrics, pad: (f32, f32), at: Option<Point<Pixels>>, find: impl FnOnce(u16, u16) -> Option<Hover>) -> bool {
    hover_at_stamped(vis, metrics, pad, at, vis.frame_stamp.get(), find)
}

/// [`hover_at`] with an explicit `(frame.owner, frame.revision)` for the text being read.
pub fn hover_at_stamped(vis: &PaneVisualState, metrics: &Metrics, pad: (f32, f32), at: Option<Point<Pixels>>, stamp: (u64, u64), find: impl FnOnce(u16, u16) -> Option<Hover>) -> bool {
    let found = match at {
        None => {
            vis.clear_hover_cache();
            None
        }
        Some(at) => {
            let (col, row) = metrics.cell_at(vis.bounds.get(), pad, at, vis.shift.get());
            // (Still on the link it was on: nothing to look for.)
            if vis.hover_hit.get() == Some(stamp)
                && let Some(hover) = vis.hover.borrow().as_ref()
                && hover.cells.contains(&(u32::from(row), col))
            {
                return false;
            }
            // (Still on the same non-link cell in the same frame: nothing to look for.)
            if vis.hover.borrow().is_none() && vis.hover_miss.get() == Some((col, row, stamp.0, stamp.1)) {
                return false;
            }
            let hit = find(col, row);
            vis.hover_hit.set(hit.is_some().then_some(stamp));
            if hit.is_none() {
                vis.hover_miss.set(Some((col, row, stamp.0, stamp.1)));
            } else {
                vis.hover_miss.set(None);
            }
            hit
        }
    };
    let mut kept = vis.hover.borrow_mut();
    let changed = *kept != found;
    *kept = found;
    changed
}

/// Where a link's tip is put: under its first row's cells.
pub fn tip_anchor(hover: &Hover, vis: &PaneVisualState, metrics: &Metrics, pad: (f32, f32)) -> Bounds<Pixels> {
    let (row, from) = hover.cells[0];
    let to = hover.cells.iter().take_while(|cell| cell.0 == row).last().map_or(from, |cell| cell.1);
    let rect = vis.bounds.get();
    let (x, y) = (f32::from(rect.left()) + pad.0 + f32::from(from) * metrics.cell.0, f32::from(rect.top()) + pad.1 + vis.shift.get() + row as f32 * metrics.cell.1);
    Bounds::new(point(px(x), px(y)), size(px(f32::from(to - from + 1) * metrics.cell.0), px(metrics.cell.1)))
}

/// The most of an address a link's tip shows ([`tip_address`]), in characters: well
/// inside the 600 a tip says before it cuts its text (`olo_kit::tip`), counted here.
const TIP_MOST: usize = 300;

/// The most of a scheme a tip shows, and of a host: a program chooses both, of any length
/// (`url` takes a scheme of thousands of letters). With a port (6 at most) and `://`, a
/// head of at most 249, which leaves the rest of [`TIP_MOST`] for the path.
const SCHEME_MOST: usize = 40;
const HOST_MOST: usize = 200;

/// An address as a link's tip says it, on one line of at most [`TIP_MOST`] characters
/// whatever its length and its parts', the host it goes to always in it:
/// - A web address (anything with a host) as a browser reads it (the `url` crate), its
///   scheme and host first, then as much of its path and query as there is room for, and
///   "…". Its user part is left out, as a browser's address bar does: what goes before an
///   `@` there is the server's to read, and words put there are how a link hides where it
///   goes (`https://accounts.example.com…@evil.example/` goes to `evil.example`). A name
///   in another script is said as it is looked up (`xn--…`). A host too long to show is
///   one no name server holds (253 characters at most): its end is shown, the part that
///   says whose it is. A scheme too long to show is cut at its own end, "…" before `://`.
/// - Any other (`mailto:`, a program's own scheme) as written, without controls: first
///   whom or what it goes to (before a `?` or `#`: a mail's recipients), its end where that
///   alone is too long (a mail address's domain), then as much of the rest (a mail's
///   subject and body) as fits.
pub fn tip_address(address: &str) -> String {
    let address: String = address.chars().filter(|c| !c.is_control()).collect();
    let Some(url) = url::Url::parse(&address).ok().filter(|u| u.host_str().is_some_and(|h| !h.is_empty())) else {
        return hostless(&address);
    };
    let port = url.port().map(|p| format!(":{p}")).unwrap_or_default();
    let head = format!("{}://{}{port}", starting(url.scheme(), SCHEME_MOST), ending(url.host_str().unwrap_or_default(), HOST_MOST));
    let room = TIP_MOST.saturating_sub(head.chars().count());
    format!("{head}{}", starting(&url[url::Position::BeforePath..], room))
}

/// An address with no host, as [`tip_address`] says it: what it goes to (before `?` or
/// `#`) first, its scheme and its end where it is too long, then what fits of the rest.
fn hostless(address: &str) -> String {
    let (to, rest) = address.split_at(address.find(['?', '#']).unwrap_or(address.len()));
    let most = if rest.is_empty() { TIP_MOST } else { TIP_MOST - 1 };
    let to = match to.split_once(':').filter(|(scheme, _)| (1..=SCHEME_MOST).contains(&scheme.len()) && scheme.chars().all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c))) {
        Some((scheme, after)) if to.chars().count() > most => format!("{scheme}:{}", ending(after, most - scheme.len() - 1)),
        _ => ending(to, most),
    };
    let room = TIP_MOST.saturating_sub(to.chars().count());
    format!("{to}{}", starting(rest, room))
}

/// `text` whole where it is at most `most` characters, else "…" and its end, `most` in
/// all.
fn ending(text: &str, most: usize) -> String {
    let n = text.chars().count();
    match (n <= most, most) {
        (true, _) => text.to_owned(),
        (false, 0) => String::new(),
        (false, _) => format!("…{}", text.chars().skip(n - (most - 1)).collect::<String>()),
    }
}

/// `text` whole where it is at most `most` characters, else its start and "…", `most` in
/// all.
fn starting(text: &str, most: usize) -> String {
    match (text.chars().count() <= most, most) {
        (true, _) => text.to_owned(),
        (false, 0) => String::new(),
        (false, _) => format!("{}…", text.chars().take(most - 1).collect::<String>()),
    }
}

/// The remote host and port to forward, and the browser URL with `{PORT}`
/// in place of the forwarded port.
pub fn parse_localhost_url(url: &str) -> Option<(String, u16, String)> {
    let (scheme, rest) = url.split_once("://")?;
    let scheme = if scheme.eq_ignore_ascii_case("http") {
        "http"
    } else if scheme.eq_ignore_ascii_case("https") {
        "https"
    } else {
        return None;
    };
    let (authority, suffix) = rest.split_at(rest.find(['/', '?', '#']).unwrap_or(rest.len()));
    let (host, port_s) = authority.rsplit_once(':')?;
    let host_clean = host.trim_matches(['[', ']']);
    let target_host = match host_clean {
        host if host.eq_ignore_ascii_case("localhost") => "localhost",
        "127.0.0.1" | "::1" => host_clean,
        "0.0.0.0" => "127.0.0.1",
        _ => return None,
    };
    let port: u16 = port_s.parse().ok()?;
    // (Here, the page is at the name it was given: `localhost` stays
    // `localhost`, as its cookies and the address a sign-in sends the
    // browser back to name it; the forward listens on 127.0.0.1, which
    // a browser reaches by either. ::1 and 0.0.0.0, not listened on
    // here, become `localhost`.)
    let here = if host_clean == "127.0.0.1" { "127.0.0.1" } else { "localhost" };
    Some((target_host.to_owned(), port, format!("{scheme}://{here}:{{PORT}}{suffix}")))
}

/// True when `raw` starts with the `file:` scheme (case-insensitive).
pub fn is_file_url(raw: &str) -> bool {
    raw.get(..5).is_some_and(|p| p.eq_ignore_ascii_case("file:"))
}

/// Validate a non-empty RFC 8089 / RFC 3986 file URI host authority: accepts
/// bracketed IPv6 literals or strict reg-name syntax (ASCII unreserved,
/// sub-delims, and exact two-hex-digit `%XX` escapes), rejecting dot-only
/// names (`.`, `..`), userinfo (`@`), ports (`:` outside `[…]`), illegal
/// characters (`|`, whitespace, controls), and malformed `%` escapes.
fn is_valid_file_authority(auth: &str) -> bool {
    if auth.is_empty() {
        return true;
    }
    if let Some(inner) = auth.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return inner.parse::<std::net::Ipv6Addr>().is_ok();
    }
    let b = auth.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let ch = b[i];
        if ch == b'%' {
            if i + 2 >= b.len() || !b[i + 1].is_ascii_hexdigit() || !b[i + 2].is_ascii_hexdigit() {
                return false;
            }
            i += 3;
            continue;
        }
        let ok = ch.is_ascii_alphanumeric() || matches!(ch, b'-' | b'.' | b'_' | b'~' | b'!' | b'$' | b'&' | b'\'' | b'(' | b')' | b'*' | b'+' | b',' | b';' | b'=');
        if !ok {
            return false;
        }
        i += 1;
    }
    let norm = auth.strip_suffix('.').unwrap_or(auth);
    !norm.is_empty() && !norm.bytes().all(|c| c == b'.')
}

/// Parse an RFC 8089 `file:` URI (`file:///path`, `file://host/path`, or
/// minimal single-slash `file:/path`), stripping `?query`/`#fragment` before
/// strict percent-decoding and rejecting malformed authorities, invalid `%`
/// escapes, NUL bytes, non-UTF-8 sequences, or non-absolute paths. Returns
/// `(authority, decoded_abs_path)`.
pub fn parse_file_url(raw: &str) -> Option<(&str, String)> {
    if !is_file_url(raw) {
        return None;
    }
    let rest = &raw[5..];
    let (authority, path_and_tail) = if let Some(after) = rest.strip_prefix("//") {
        if after.starts_with('/') {
            ("", after)
        } else {
            let slash = after.find('/')?;
            let auth = &after[..slash];
            if !is_valid_file_authority(auth) {
                return None;
            }
            (auth, &after[slash..])
        }
    } else if rest.starts_with('/') {
        ("", rest)
    } else {
        return None;
    };
    let path_encoded = match path_and_tail.find(['?', '#']) {
        Some(i) => &path_and_tail[..i],
        None => path_and_tail,
    };
    let bytes = percent_decode_bytes_strict(path_encoded)?;
    if bytes.is_empty() || bytes[0] != b'/' || bytes.contains(&0) {
        return None;
    }
    let path = String::from_utf8(bytes).ok()?;
    Some((authority, path))
}

/// Whether a `file:` URI authority refers to this local desktop (empty,
/// `localhost`, or this machine's hostname, with at most one optional trailing
/// DNS root dot).
pub fn is_local_hostname(authority: &str) -> bool {
    if authority.is_empty() {
        return true;
    }
    if !is_valid_file_authority(authority) {
        return false;
    }
    let a = authority.strip_suffix('.').unwrap_or(authority);
    if a.is_empty() {
        return false;
    }
    if a.eq_ignore_ascii_case("localhost") {
        return true;
    }
    local_hostname().is_some_and(|h| a.eq_ignore_ascii_case(h.strip_suffix('.').unwrap_or(&h)))
}

/// Whether a `file:` URI authority refers to a remote Rex host identified by
/// `known_names` (its SSH hostname, short hostname, label, or key). Empty
/// authority and `localhost` always refer to the pane's own host.
pub fn authority_matches_host(authority: &str, known_names: &[&str]) -> bool {
    if authority.is_empty() {
        return true;
    }
    if !is_valid_file_authority(authority) {
        return false;
    }
    let a = authority.strip_suffix('.').unwrap_or(authority);
    if a.is_empty() {
        return false;
    }
    if a.eq_ignore_ascii_case("localhost") {
        return true;
    }
    if let Some(ip6) = a.strip_prefix('[').and_then(|s| s.strip_suffix(']')).and_then(|s| s.parse::<std::net::Ipv6Addr>().ok()) {
        return known_names.iter().any(|name| {
            let n = name.trim();
            let n = n.strip_prefix('[').and_then(|s| s.strip_suffix(']')).unwrap_or(n);
            n.parse::<std::net::Ipv6Addr>().is_ok_and(|k| k == ip6)
        });
    }
    if let Ok(ip4) = a.parse::<std::net::Ipv4Addr>() {
        return known_names.iter().any(|name| name.trim().parse::<std::net::Ipv4Addr>().is_ok_and(|k| k == ip4));
    }
    known_names.iter().any(|name| {
        let n = name.trim();
        let n = n.strip_suffix('.').unwrap_or(n);
        !n.is_empty() && a.eq_ignore_ascii_case(n)
    })
}

/// Normalize an explicit remote absolute filesystem path for `RexPath::new`,
/// rejecting any path that starts with raw `/~` / `/~/` or normalizes to `/~`
/// / `/~/…` (which `rex://HOST/~/…` reserves for `$HOME` rather than a literal
/// root-level `~` directory). Preserves exact trailing spaces and newlines.
pub fn canonical_remote_abs_for_rex(path: &str) -> Option<String> {
    if !path.starts_with('/') || path == "/~" || path.starts_with("/~/") {
        return None;
    }
    // Keep the reserved-root check for older Trackers, but send each
    // parent step to the host. A preceding directory could be a link.
    let mut parts: Vec<&str> = Vec::new();
    let mut normalized = String::with_capacity(path.len());
    for seg in path.split('/') {
        match seg {
            "" | "." => continue,
            ".." if normalized.is_empty() => continue,
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
        normalized.push('/');
        normalized.push_str(seg);
    }
    if parts.first().copied() == Some("~") || normalized == "/~" || normalized.starts_with("/~/") {
        return None;
    }
    if normalized.is_empty() {
        normalized.push('/');
    }
    Some(normalized)
}

fn local_hostname() -> Option<String> {
    let mut buf = [0u8; 256];
    // SAFETY: `buf` is valid writable memory of length `buf.len()`.
    if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } != 0 {
        return None;
    }
    let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    let s = std::str::from_utf8(&buf[..len]).ok()?.trim();
    (!s.is_empty()).then(|| s.to_owned())
}

/// What the Cmd+hover tooltip displays for an OSC 8 link in a pane: remote
/// `file:` URIs that target this pane's host are shown as canonical
/// `rex://HOST/PATH` so the user sees the remote host they open on. Foreign
/// host authorities or unrepresentable paths keep the raw URL untouched.
pub fn pane_link_tip(is_local: bool, host_authority: Option<&str>, known_names: &[&str], url: &str) -> String {
    if !is_local
        && let Some(auth) = host_authority.filter(|a| !a.is_empty())
        && let Some((file_auth, path)) = parse_file_url(url)
        && authority_matches_host(file_auth, known_names)
        && let Some(canon) = canonical_remote_abs_for_rex(&path)
    {
        return olo_kit_base::tracker::RexPath::new(auth, &canon).to_uri();
    }
    url.to_owned()
}

/// Decode URI bytes, rejecting incomplete or non-hexadecimal escapes.
pub fn percent_decode_bytes_strict(s: &str) -> Option<Vec<u8>> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            if i + 2 >= b.len() || !b[i + 1].is_ascii_hexdigit() || !b[i + 2].is_ascii_hexdigit() {
                return None;
            }
            let hi = (b[i + 1] as char).to_digit(16)? as u8;
            let lo = (b[i + 2] as char).to_digit(16)? as u8;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests;

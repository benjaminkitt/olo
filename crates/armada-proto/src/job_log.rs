//! A job's log, read or followed as it is written: `oa job log JOB_ID [--tail N] [--follow]`.
//!
//! On the wire: the client sends [`JOB_LOG_HEADER`] and a [`JobLogAsk`] on one line, on the
//! daemon's socket (its own, or an agent's). The daemon answers one [`JobLogSaid`] line, then
//! the log's bytes as they are, and closes: at once, or, following, once the job has ended
//! and its last bytes are sent. Nothing is read or sent between writes to the log.
//!
//! Who may read a job's log: a person; the agent that asked for the job, one above that
//! agent, or its tree's lead (as an agent's screen is).

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};

use crate::JobRecord;

/// What turns a connection into a job's log.
pub const JOB_LOG_HEADER: &str = "OLO-JOBLOG";

/// The longest ask a bridge reads (a job's id is a few dozen bytes).
pub const MAX_ASK: usize = 4096;

/// The most of a log sent where its last lines are asked for: from no further back.
pub const TAIL_MAX_BYTES: u64 = 4 << 20;

/// A raw byte offset in the file the daemon opened for this job. The
/// device and inode only identify a replacement. They never select a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobLogPosition {
    pub device: u64,
    pub inode: u64,
    pub offset: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobLogAsk {
    pub job_id: String,
    /// Only its last lines (where the log has them within [`TAIL_MAX_BYTES`]).
    #[serde(default)]
    pub tail_lines: Option<u32>,
    /// Go on sending as it is written, until the job has ended.
    #[serde(default)]
    pub follow: bool,
    /// Resume here instead of taking the tail again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume: Option<JobLogPosition>,
}

/// The daemon's first line: the job as it stands, or why its log isn't sent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobLogSaid {
    #[serde(default)]
    pub job: Option<JobRecord>,
    #[serde(default)]
    pub refused: Option<String>,
    /// Where in the log the bytes sent begin (its last lines asked for): 0, all of it. An
    /// older daemon says nothing, 0.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub from: u64,
    /// The file and its length at the start of a follow. A queued job
    /// may have no file yet. Older daemons omit this too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end: Option<JobLogPosition>,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// A terminal's output as words, for `oa job log`, the app's Save Log As… and what an agent
/// is told of a job alike: its escapes taken out (CSI, OSC, the strings DCS, APC, PM and SOS
/// to their `ESC \`, those with intermediates (`ESC ( B`) and the two-byte ones), and each
/// line as it last stood. What a program redrew over a line (after a carriage return,
/// `ESC [K`, the cursor moved along it, a backspace: a progress bar's) is the line as last
/// drawn, not each state of it. Lines it goes back up to (`ESC [ N A`: a progress of several
/// lines) likewise, once it has gone up that far: from then on as many lines are held back
/// (the state it drew before it first went up stays, as it was). Bytes
/// are taken as they come (a sequence may be cut between two reads): [`Self::feed`] gives
/// the lines done with, [`Self::finish`] the rest. A screen drawn at places (`ESC [ R ; C H`:
/// a full-screen program) is not read as a screen: its words come as they were written.
#[derive(Default)]
pub struct Stripper {
    state: Strip,
    /// A CSI's parameters so far.
    params: Vec<u8>,
    /// The lines that may still be drawn over, the cursor's among them; at least one.
    lines: VecDeque<Vec<u8>>,
    /// The cursor's line, in `lines`.
    row: usize,
    /// The cursor's place in its line, in bytes, and how many columns past its end.
    at: usize,
    beyond: usize,
    /// How many lines up the program has moved at most: as many are held back.
    reach: usize,
    /// Lines given so far (a saved cursor's line is counted from the first).
    given: usize,
    /// A character's bytes, till it is whole.
    utf8: Vec<u8>,
    /// A cursor saved (`ESC 7`, `ESC [ s`): its line, counted from the first, and column.
    saved: Option<(usize, usize)>,
}

/// The most lines held back for a program that moves up over them.
const REACH_MOST: usize = 200;

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum Strip {
    #[default]
    Text,
    Escape,
    /// After `ESC` and an intermediate (0x20 to 0x2f): till its final byte.
    EscInter,
    Csi,
    Osc,
    OscEscape,
    /// A string's (`ESC P`, `ESC _`, `ESC ^`, `ESC X`): till `ESC \`.
    Str,
    StrEscape,
}

impl Stripper {
    /// `bytes`, as they came: the lines done with, each with its newline.
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<u8> {
        if self.lines.is_empty() {
            self.lines.push_back(Vec::new());
        }
        let mut out = Vec::new();
        for &b in bytes {
            self.state = match (self.state, b) {
                (Strip::Text, 0x1b) => {
                    self.put_pending();
                    Strip::Escape
                }
                (Strip::Text, b'\r') => {
                    self.put_pending();
                    (self.at, self.beyond) = (0, 0);
                    Strip::Text
                }
                (Strip::Text, b'\n') => {
                    self.put_pending();
                    self.down(1, &mut out);
                    (self.at, self.beyond) = (0, 0);
                    Strip::Text
                }
                (Strip::Text, 0x08) => {
                    self.put_pending();
                    self.back(1);
                    Strip::Text
                }
                (Strip::Text, b'\t' | 0x20..=0x7e) => {
                    self.put_pending();
                    self.put(&[b]);
                    Strip::Text
                }
                (Strip::Text, 0x80..=0xff) => {
                    // (A character's first byte puts what came before it; its last puts it.)
                    if b >= 0xc0 {
                        self.put_pending();
                    }
                    self.utf8.push(b);
                    let whole = match self.utf8[0] {
                        0xc0..=0xdf => 2,
                        0xe0..=0xef => 3,
                        0xf0..=0xf7 => 4,
                        _ => 1,
                    };
                    if self.utf8.len() >= whole {
                        self.put_pending();
                    }
                    Strip::Text
                }
                (Strip::Text, _) => {
                    self.put_pending();
                    Strip::Text
                }
                (Strip::Escape, b'[') => {
                    self.params.clear();
                    Strip::Csi
                }
                (Strip::Escape, b']') => Strip::Osc,
                (Strip::Escape, b'P' | b'_' | b'^' | b'X') => Strip::Str,
                (Strip::Escape, b'7') => {
                    self.save();
                    Strip::Text
                }
                (Strip::Escape, b'8') => {
                    self.restore(&mut out);
                    Strip::Text
                }
                (Strip::Escape | Strip::EscInter, 0x20..=0x2f) => Strip::EscInter,
                (Strip::Escape | Strip::EscInter, _) => Strip::Text,
                (Strip::Csi, 0x40..=0x7e) => {
                    self.csi(b, &mut out);
                    Strip::Text
                }
                (Strip::Csi, _) => {
                    if self.params.len() < 64 {
                        self.params.push(b);
                    }
                    Strip::Csi
                }
                (Strip::Osc, 0x07) => Strip::Text,
                (Strip::Osc, 0x1b) => Strip::OscEscape,
                (Strip::Osc, _) => Strip::Osc,
                (Strip::OscEscape, b'\\') => Strip::Text,
                (Strip::OscEscape, _) => Strip::Osc,
                (Strip::Str, 0x1b) => Strip::StrEscape,
                (Strip::Str, _) => Strip::Str,
                (Strip::StrEscape, b'\\') => Strip::Text,
                (Strip::StrEscape, _) => Strip::Str,
            };
        }
        out
    }

    /// The lines not yet given, at the end of the bytes: each with its newline, but the
    /// cursor's last line, given as it is (none where it is empty).
    pub fn finish(&mut self) -> Vec<u8> {
        self.put_pending();
        let mut out = Vec::new();
        while let Some(line) = self.lines.pop_front() {
            out.extend_from_slice(&line);
            if !self.lines.is_empty() {
                out.push(b'\n');
            }
        }
        self.lines.push_back(Vec::new());
        (self.row, self.at, self.beyond) = (0, 0, 0);
        out
    }

    fn line(&mut self) -> &mut Vec<u8> {
        &mut self.lines[self.row]
    }

    /// A character's bytes put where the cursor is, over what is there.
    fn put(&mut self, ch: &[u8]) {
        let (at, beyond) = (self.at, self.beyond);
        let line = self.line();
        if beyond > 0 {
            line.extend(std::iter::repeat_n(b' ', beyond));
        }
        let at = if beyond > 0 { line.len() } else { at };
        let over = char_len(line, at);
        line.splice(at..at + over, ch.iter().copied());
        (self.at, self.beyond) = (at + ch.len(), 0);
    }

    /// A character begun and not finished, put as it is.
    fn put_pending(&mut self) {
        if !self.utf8.is_empty() {
            let ch = std::mem::take(&mut self.utf8);
            self.put(&ch);
        }
    }

    /// The cursor `n` columns back along its line.
    fn back(&mut self, mut n: usize) {
        let gone = n.min(self.beyond);
        self.beyond -= gone;
        n -= gone;
        let line = &self.lines[self.row];
        while n > 0 && self.at > 0 {
            self.at -= 1;
            while self.at > 0 && (0x80..0xc0).contains(&line[self.at]) {
                self.at -= 1;
            }
            n -= 1;
        }
    }

    /// The cursor `n` columns on along its line, past its end too.
    fn on(&mut self, mut n: usize) {
        let line = &self.lines[self.row];
        while n > 0 && self.beyond == 0 && self.at < line.len() {
            self.at += char_len(line, self.at);
            n -= 1;
        }
        self.beyond += n;
    }

    /// The cursor's column.
    fn column(&self) -> usize {
        let line = &self.lines[self.row];
        line[..self.at].iter().filter(|b| !(0x80..0xc0).contains(*b)).count() + self.beyond
    }

    /// The cursor at column `col` of its line.
    fn move_to_column(&mut self, col: usize) {
        (self.at, self.beyond) = (0, 0);
        self.on(col);
    }

    /// The cursor `n` lines down (a new line under the last), its column kept; what can no
    /// longer be reached given.
    fn down(&mut self, n: usize, out: &mut Vec<u8>) {
        let col = self.column();
        for _ in 0..n {
            if self.row + 1 == self.lines.len() {
                self.lines.push_back(Vec::new());
            }
            self.row += 1;
        }
        while self.row > self.reach {
            let line = self.lines.pop_front().unwrap_or_default();
            out.extend_from_slice(&line);
            out.push(b'\n');
            self.row -= 1;
            self.given += 1;
        }
        self.move_to_column(col);
    }

    /// The cursor `n` lines up, as far as lines are held; its column kept.
    fn up(&mut self, n: usize) {
        let col = self.column();
        self.reach = self.reach.max(n.min(REACH_MOST));
        self.row = self.row.saturating_sub(n);
        self.move_to_column(col);
    }

    fn save(&mut self) {
        self.saved = Some((self.given + self.row, self.column()));
    }

    fn restore(&mut self, out: &mut Vec<u8>) {
        let Some((row, col)) = self.saved else { return };
        let here = self.given + self.row;
        if row < here {
            self.up(here - row);
        } else if row > here {
            self.down(row - here, out);
        }
        self.move_to_column(col);
    }

    /// A CSI ended by `last`: what moves the cursor or erases, done; the rest (colours,
    /// modes, places on a screen) dropped.
    fn csi(&mut self, last: u8, out: &mut Vec<u8>) {
        if self.params.first().is_some_and(|b| matches!(b, b'?' | b'>' | b'<' | b'=')) {
            return;
        }
        let first = std::str::from_utf8(&self.params).ok().and_then(|p| p.split(';').next()).and_then(|n| n.parse::<usize>().ok());
        let n = first.unwrap_or(1).max(1);
        match last {
            b'A' => self.up(n),
            b'B' => self.down(n, out),
            b'C' => self.on(n),
            b'D' => self.back(n),
            b'E' => {
                self.down(n, out);
                self.move_to_column(0);
            }
            b'F' => {
                self.up(n);
                self.move_to_column(0);
            }
            b'G' => self.move_to_column(n - 1),
            b'K' => match first.unwrap_or(0) {
                0 => {
                    let at = self.at;
                    self.line().truncate(at);
                }
                1 => {
                    let col = self.column();
                    let rest = self.lines[self.row].split_off(self.at);
                    let line = self.line();
                    line.clear();
                    line.extend(std::iter::repeat_n(b' ', col));
                    line.extend(rest);
                    self.move_to_column(col);
                }
                _ => {
                    let col = self.column();
                    self.line().clear();
                    (self.at, self.beyond) = (0, col);
                }
            },
            b'J' if first.unwrap_or(0) == 0 => {
                let at = self.at;
                self.line().truncate(at);
                self.lines.truncate(self.row + 1);
            }
            b's' => self.save(),
            b'u' => self.restore(out),
            _ => {}
        }
    }
}

/// The length in bytes of the character at `at` in `line` (0 at its end).
fn char_len(line: &[u8], at: usize) -> usize {
    let Some(&first) = line.get(at) else { return 0 };
    let n = match first {
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf7 => 4,
        _ => 1,
    };
    let mut len = 1;
    while len < n && line.get(at + len).is_some_and(|b| (0x80..0xc0).contains(b)) {
        len += 1;
    }
    len
}

/// `bytes`, a whole log or its end, as words ([`Stripper`]).
pub fn plain_text(bytes: &[u8]) -> String {
    let mut strip = Stripper::default();
    let mut out = strip.feed(bytes);
    out.extend(strip.finish());
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a program on a terminal writes is read as the lines it left: colour gone, a
    /// progress line redrawn by carriage returns and `ESC [K` as it last stood (one line,
    /// not one a state), a bar of two lines redrawn by moving up as it last stood after its
    /// first state, and a sequence or a character cut between two reads read whole.
    /// (Before B-2 a carriage return was a line end: an agent was told each of a build's
    /// hundred progress states.)
    #[test]
    fn a_terminals_output_reads_as_the_lines_it_left() {
        let said = b"\x1b[32mok\x1b[0m\r\nfetch 1/3\rfetch 2/3\r\x1b[Kfetch 3/3\r\ndone\r\nA 10%\r\nB 10%\r\n\x1b[2AA 50%\r\nB 50%\r\n\x1b[2AA 90%\r\nB 99%\r\nend caf\xc3\xa9 \x1b]0;title\x07x";
        // (Every way of cutting it in two.)
        for cut in 0..said.len() {
            let mut strip = Stripper::default();
            let mut out = strip.feed(&said[..cut]);
            out.extend(strip.feed(&said[cut..]));
            out.extend(strip.finish());
            assert_eq!(String::from_utf8_lossy(&out), "ok\nfetch 3/3\ndone\nA 10%\nB 10%\nA 90%\nB 99%\nend café x", "cut at {cut}");
        }
    }
}

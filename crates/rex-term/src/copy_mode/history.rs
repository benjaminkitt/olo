//! The same scans run over visible rows or on a worker over scrollback.
//! Neither moves the viewport while looking for a destination.

use super::*;
use olo_rex_vt::ScreenKind;

type Position = (u32, u16);

#[derive(Clone, Default, PartialEq, Eq)]
pub struct Line {
    text: String,
    columns: Vec<(usize, u32, u16)>,
    wrapped: bool,
}

impl Line {
    pub fn read(&mut self, term: &GhosttyTerminal, row: u32) -> bool {
        self.text.clear();
        self.columns.clear();
        let Some(wrapped) = term.append_screen_row(row, &mut self.text, &mut self.columns) else { return false };
        self.wrapped = wrapped;
        true
    }

    fn cells(&self) -> impl DoubleEndedIterator<Item = (u16, char)> + '_ {
        self.columns.iter().map(|&(i, _, col)| (col, self.text[i..].chars().next().unwrap_or(' ')))
    }
}

enum Goal {
    Search { forward: bool, needle: Vec<u8> },
    Bracket,
    Paragraph { forward: bool, count: usize },
    Word { forward: bool, end: bool, big: bool, count: usize },
}

impl Goal {
    fn search(forward: bool, query: &str) -> Self {
        Self::Search { forward, needle: query.to_ascii_lowercase().into_bytes() }
    }

    fn movement(to: CopyMotion, count: usize) -> Option<Self> {
        use CopyMotion::*;
        Some(match to {
            MatchingBracket => Self::Bracket,
            ParagraphBackward | ParagraphForward => Self::Paragraph { forward: to == ParagraphForward, count },
            WordForward | WordBackward | WordEnd | BigWordForward | BigWordBackward | BigWordEnd => {
                Self::Word { forward: !matches!(to, WordBackward | BigWordBackward), end: matches!(to, WordEnd | BigWordEnd), big: matches!(to, BigWordForward | BigWordBackward | BigWordEnd), count }
            }
            _ => return None,
        })
    }
}

#[derive(Clone, Copy)]
struct Rows {
    start: Position,
    total: u32,
}

#[derive(Clone)]
struct Cursor {
    before: CopyMode,
    next: CopyMode,
    rows: Rows,
    size: (u16, u16),
    screen: ScreenKind,
}

pub struct Plan {
    cursor: Cursor,
    goal: Goal,
}

#[derive(Clone)]
pub struct Destination {
    cursor: Cursor,
    target: Option<(Position, Line)>,
}

impl CopyMode {
    pub(super) fn jump_search(&mut self, term: &GhosttyTerminal, forward: bool, query: &str) {
        if !query.is_empty() {
            self.scan_visible(term, Goal::search(forward, query));
        }
    }

    pub(super) fn move_visible(&mut self, term: &GhosttyTerminal, to: CopyMotion, count: usize) {
        if let Some(goal) = Goal::movement(to, count) {
            self.scan_visible(term, goal);
        }
    }

    fn scan_visible(&mut self, term: &GhosttyTerminal, goal: Goal) {
        let rows = Rows { start: (self.row, self.col), total: u32::from(term.size().1) };
        let target = rows.scan(goal, &mut |row, line| {
            line.text.clear();
            line.columns.clear();
            line.wrapped = term.append_viewport_row(row, &mut line.text, &mut line.columns);
            true
        });
        if let Some(Some((row, col))) = target {
            self.row = row;
            self.col = col;
        }
    }

    pub fn history_key(&self, term: &GhosttyTerminal, key: &str, text: Option<&str>, mods: Modifiers) -> Option<Plan> {
        if let Some((forward, query)) = &self.search_prompt {
            if key != "enter" || query.is_empty() {
                return None;
            }
            let mut plan = self.plan(term, Goal::search(*forward, query))?;
            plan.cursor.next.last_search = plan.cursor.next.search_prompt.take();
            return Some(plan);
        }
        if self.pending.is_some() {
            return None;
        }
        self.history_command(term, key_command(key, text, mods)?)
    }

    pub fn history_command(&self, term: &GhosttyTerminal, command: CopyCommand) -> Option<Plan> {
        if let CopyCommand::SearchAgain { opposite } = command {
            let (forward, query) = self.last_search.as_ref()?;
            if query.is_empty() {
                return None;
            }
            return self.plan(term, Goal::search(*forward != opposite, query));
        }
        let CopyCommand::Move { to, count, select } = command else { return None };
        let count = count.map_or_else(|| self.count_buf.parse::<usize>().unwrap_or(1), |n| n as usize).max(1);
        let mut plan = self.plan(term, Goal::movement(to, count)?)?;
        let next = &mut plan.cursor.next;
        next.count_buf.clear();
        if select && next.visual.is_none() {
            next.toggle_visual(term, VisualKind::Char);
        }
        Some(plan)
    }

    fn plan(&self, term: &GhosttyTerminal, goal: Goal) -> Option<Plan> {
        let view = term.scrollbar();
        if view.history_rows() == 0 {
            return None;
        }
        let start = (u32::try_from(view.offset.checked_add(u64::from(self.row))?).ok()?, self.col);
        let total = u32::try_from(view.total).ok()?;
        let cursor = Cursor { before: self.clone(), next: self.clone(), rows: Rows { start, total }, size: term.size(), screen: term.active_screen() };
        (start.0 < total).then_some(Plan { cursor, goal })
    }
}

type Reader<'a> = dyn FnMut(u32, &mut Line) -> bool + 'a;

impl Plan {
    /// Return None if the caller cancelled or the original rows disappeared.
    pub fn scan(self, mut read: impl FnMut(u32, &mut Line) -> bool) -> Option<Destination> {
        let cursor = self.cursor;
        let pos = cursor.rows.scan(self.goal, &mut read)?;
        let target = if let Some(pos) = pos {
            let mut line = Line::default();
            read(pos.0, &mut line).then_some(())?;
            Some((pos, line))
        } else {
            None
        };
        Some(Destination { cursor, target })
    }
}

impl Destination {
    pub fn apply(self, current: &mut CopyMode, term: &mut GhosttyTerminal) -> bool {
        let Cursor { before, mut next, size, screen, rows: Rows { total, start } } = self.cursor;
        if *current != before || term.size() != size || term.active_screen() != screen {
            return false;
        }
        let view = term.scrollbar();
        let old_offset = u64::from(start.0 - before.row);
        let followed_live_output = old_offset + view.len == u64::from(total) && view.display_offset_from_bottom() == 0;
        if view.total < u64::from(total) || (view.offset != old_offset && !followed_live_output) {
            return false;
        }
        if let Some(((row, col), line)) = self.target {
            let mut check = Line::default();
            if !check.read(term, row) || check != line {
                return false;
            }
            next.go_to_row(term, u64::from(row));
            next.col = col;
        }
        next.sync_selection(term);
        *current = next;
        true
    }
}

impl Rows {
    fn scan(&self, goal: Goal, read: &mut Reader<'_>) -> Option<Option<Position>> {
        match goal {
            Goal::Search { forward, needle } => self.search(read, forward, &needle),
            Goal::Bracket => self.bracket(read),
            Goal::Paragraph { forward, count } => self.paragraph(read, forward, count).map(Some),
            Goal::Word { forward, big, end, count } => self.word(read, forward, big, end, count).map(Some),
        }
    }

    fn search(&self, read: &mut Reader<'_>, forward: bool, needle: &[u8]) -> Option<Option<Position>> {
        // Keep the prefix lengths and the last needle's worth of cell
        // locations. A query can span arbitrarily many soft wraps.
        let mut prefix = vec![0; needle.len()];
        let mut recent = vec![(0, 0); needle.len()];
        let mut matched = 0;
        for i in 1..needle.len() {
            while matched > 0 && needle[matched] != needle[i] {
                matched = prefix[matched - 1];
            }
            matched += usize::from(needle[matched] == needle[i]);
            prefix[i] = matched;
        }
        matched = 0;
        let (mut best, mut wrapped) = (None, None);
        let mut index = 0;
        let mut line = Line::default();
        for row in 0..self.total {
            read(row, &mut line).then_some(())?;
            let mut columns = line.columns.iter().peekable();
            let mut column = 0;
            for (i, byte) in line.text.bytes().enumerate() {
                if let Some(&&(_, _, col)) = columns.peek().filter(|entry| entry.0 == i) {
                    column = col;
                    columns.next();
                }
                recent[index] = (row, column);
                index = (index + 1) % needle.len();
                let byte = byte.to_ascii_lowercase();
                while matched > 0 && needle[matched] != byte {
                    matched = prefix[matched - 1];
                }
                matched += usize::from(needle[matched] == byte);
                if matched == needle.len() {
                    let pos = recent[index];
                    if forward {
                        if pos > self.start {
                            return Some(Some(pos));
                        }
                        wrapped.get_or_insert(pos);
                    } else if pos < self.start {
                        best = Some(pos);
                    } else {
                        wrapped = Some(pos);
                    }
                    matched = prefix[matched - 1];
                }
            }
            if !line.wrapped {
                matched = 0;
            }
        }
        Some(best.or(wrapped))
    }

    fn bracket(&self, read: &mut Reader<'_>) -> Option<Option<Position>> {
        let mut line = Line::default();
        let (mut row, mut col) = self.start;
        let (start, open) = loop {
            read(row, &mut line).then_some(())?;
            if let Some(pair) = line.cells().find(|&(x, c)| x >= col && "()[]{}".contains(c)) {
                break pair;
            }
            if !line.wrapped || row + 1 >= self.total {
                return Some(None);
            }
            row += 1;
            col = 0;
        };
        let (close, forward) = match open {
            '(' => (')', true),
            '[' => (']', true),
            '{' => ('}', true),
            ')' => ('(', false),
            ']' => ('[', false),
            _ => ('{', false),
        };
        let mut depth = 0usize;
        let mut first = true;
        loop {
            for i in 0..line.columns.len() {
                let (byte, _, x) = line.columns[if forward { i } else { line.columns.len() - 1 - i }];
                if first && (if forward { x < start } else { x > start }) {
                    continue;
                }
                let ch = line.text[byte..].chars().next()?;
                if ch == open {
                    depth += 1;
                } else if ch == close {
                    depth -= 1;
                    if depth == 0 {
                        return Some(Some((row, x)));
                    }
                }
            }
            first = false;
            let Some(next) = self.adjacent(row, forward) else { return Some(None) };
            row = next;
            read(row, &mut line).then_some(())?;
        }
    }

    fn adjacent(&self, row: u32, forward: bool) -> Option<u32> {
        if forward { row.checked_add(1).filter(|&next| next < self.total) } else { row.checked_sub(1) }
    }

    fn paragraph(&self, read: &mut Reader<'_>, forward: bool, mut count: usize) -> Option<Position> {
        let mut line = Line::default();
        let mut row = self.start.0;
        read(row, &mut line).then_some(())?;
        let mut blank = !line.cells().any(|(_, ch)| visible(ch));
        while let Some(next) = self.adjacent(row, forward) {
            row = next;
            read(row, &mut line).then_some(())?;
            let empty = !line.cells().any(|(_, ch)| visible(ch));
            if empty && !blank {
                count -= 1;
                if count == 0 {
                    break;
                }
            }
            blank = empty;
        }
        Some((row, 0))
    }

    fn word(&self, read: &mut Reader<'_>, forward: bool, big: bool, end: bool, mut count: usize) -> Option<Position> {
        let mut line = Line::default();
        let mut row = self.start.0;
        let (mut previous, mut last, mut fallback) = (0, self.start, self.start);
        loop {
            read(row, &mut line).then_some(())?;
            if !forward && !line.wrapped && previous != 0 {
                count -= 1;
                if count == 0 {
                    return Some(last);
                }
                previous = 0;
            }
            for i in 0..line.columns.len() {
                let (byte, _, x) = line.columns[if forward { i } else { line.columns.len() - 1 - i }];
                let pos = (row, x);
                if (forward && pos < self.start) || (!forward && pos >= self.start) {
                    continue;
                }
                let ch = line.text[byte..].chars().next()?;
                let class = if ch.is_whitespace() {
                    0
                } else if big || ch.is_alphanumeric() || ch == '_' {
                    1
                } else {
                    2
                };
                if previous != class {
                    let candidate = if forward && !end { (class != 0 && pos > self.start).then_some(pos) } else { (previous != 0 && last != self.start).then_some(last) };
                    if let Some(target) = candidate {
                        count -= 1;
                        if count == 0 {
                            return Some(target);
                        }
                    }
                }
                previous = class;
                last = pos;
                if class != 0 {
                    fallback = pos;
                }
            }
            if forward && !line.wrapped {
                if end && previous != 0 && last != self.start {
                    count -= 1;
                    if count == 0 {
                        return Some(last);
                    }
                }
                previous = 0;
            }
            let Some(next) = self.adjacent(row, forward) else { break };
            row = next;
        }
        Some(if forward { fallback } else { (0, 0) })
    }
}

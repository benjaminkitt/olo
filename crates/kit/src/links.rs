//! Links found in plain text, as people write them: web addresses
//! (`https://…`, `http://…`, `www.…`), mail addresses
//! (`name@example.org`, `mailto:…`) and telephone numbers
//! (`+1 650-555-0100`, `(650) 555-0100`, `650-555-0100`, `tel:…`):
//! where each is, and where it goes. A text view shows them as links
//! ([`TextView::links`](crate::widgets::TextView::links)), and a click
//! opens one ([`open`]): a page in the browser, an address in the mail
//! app, a number in Phone, to call it.
//!
//! What's found is what a reader takes for a link, no more. A sentence's
//! full stop or a closing bracket after an address isn't part of it (one
//! opened inside it is: Wikipedia's `…_(disambiguation)`). A number is
//! one only as numbers to dial are written: with its country code (`+…`,
//! as invitations give their dial-ins), or as a North American one is.
//! A meeting's ID or PIN (`845 1234 5678`), a date, a time or a version
//! isn't one.

use std::ops::Range;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Web,
    Mail,
    Phone,
}

/// Which targets text may offer as links and open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Policy {
    /// Notes may also offer calendar subscriptions and phone numbers.
    Prose,
    /// An explicit HTTP or HTTPS address.
    WebOnly,
    /// Web and mail links, as used in a message.
    WebAndMail,
}

impl Policy {
    /// Check a target before it can be shown as a link or sent to an opener.
    pub fn allows(self, target: &str) -> bool {
        if target.contains('\\') || target.chars().any(|c| c.is_whitespace() || hidden_in_link(c)) {
            return false;
        }
        let Some((scheme, rest)) = target.split_once(':') else { return false };
        let web = scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https");
        if web || self == Self::Prose && scheme.eq_ignore_ascii_case("webcal") {
            let Some(authority_and_path) = rest.strip_prefix("//") else { return false };
            let authority = authority_and_path.split(['/', '?', '#']).next().unwrap_or_default();
            // A parser can drop empty userinfo.
            return !authority.is_empty() && !authority.contains('@') && url::Url::parse(target).is_ok_and(|url| url.has_host() && url.username().is_empty() && url.password().is_none());
        }
        if self != Self::WebOnly && scheme.eq_ignore_ascii_case("mailto") {
            return !rest.starts_with("//") && rest.contains('@');
        }
        self == Self::Prose && scheme.eq_ignore_ascii_case("tel") && !rest.is_empty()
    }
}

/// Characters that can hide or reorder part of the address as it is shown.
pub fn hidden_in_link(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{00ad}'
                | '\u{034f}'
                | '\u{0600}'..='\u{0605}'
                | '\u{061c}'
                | '\u{06dd}'
                | '\u{070f}'
                | '\u{0890}'..='\u{0891}'
                | '\u{08e2}'
                | '\u{115f}'..='\u{1160}'
                | '\u{17b4}'..='\u{17b5}'
                | '\u{180b}'..='\u{180f}'
                | '\u{200b}'..='\u{200f}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2060}'..='\u{206f}'
                | '\u{3164}'
                | '\u{fe00}'..='\u{fe0f}'
                | '\u{feff}'
                | '\u{ffa0}'
                | '\u{fff0}'..='\u{fffb}'
                | '\u{110bd}'
                | '\u{110cd}'
                | '\u{13430}'..='\u{1343f}'
                | '\u{1bca0}'..='\u{1bca3}'
                | '\u{1d173}'..='\u{1d17a}'
                | '\u{e0000}'..='\u{e0fff}'
        )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    /// Its bytes in the text.
    pub range: Range<usize>,
    pub kind: Kind,
    /// Where it goes: a web address (`https://` before a bare `www.`),
    /// `mailto:…`, `tel:` and the number's groups of digits as it groups
    /// them, a `-` apart (RFC 3966's visual separator: `tel:+1-650-555-0100`,
    /// shown so where it's opened), a trunk's `(0)` left out.
    pub target: String,
}

impl Link {
    /// What Copy Link copies: the web address, the mail address (not
    /// `mailto:`), the number as it's written.
    pub fn copied(&self, text: &str) -> String {
        match self.kind {
            Kind::Web => self.target.clone(),
            Kind::Mail => {
                if let Some(written) = text.get(self.range.clone())
                    && strip_prefix_ci(written, "mailto:").is_none()
                {
                    return written.to_owned();
                }
                let address = self.target.trim_start_matches("mailto:");
                address.split('?').next().unwrap_or(address).to_owned()
            }
            Kind::Phone => {
                let written = text.get(self.range.clone()).unwrap_or("");
                strip_prefix_ci(written, "tel:").unwrap_or(written).to_owned()
            }
        }
    }
}

/// The prose links in `text`, in order, with non-overlapping ranges.
pub fn find(text: &str) -> Vec<Link> {
    find_with_policy(text, Policy::Prose)
}

/// Links in `text` under the policy of the surface that shows it.
pub fn find_with_policy(text: &str, policy: Policy) -> Vec<Link> {
    // Addresses, word by word (none holds a space)…
    let mut addresses = Vec::new();
    let mut start = None;
    for (i, c) in text.char_indices().chain(std::iter::once((text.len(), ' '))) {
        match (c.is_whitespace(), start) {
            (false, None) => start = Some(i),
            (true, Some(s)) => {
                if let Some(link) = address_in(text, s..i, policy)
                    && !text[s..i].chars().any(hidden_in_link)
                    && policy.allows(&link.target)
                {
                    addresses.push(link);
                }
                start = None;
            }
            _ => {}
        }
    }
    // …then numbers, in what's between them (a number may hold spaces).
    if policy != Policy::Prose {
        return addresses;
    }
    let mut found = Vec::with_capacity(addresses.len());
    let mut at = 0;
    for link in addresses {
        numbers_in(text, at..link.range.start, &mut found);
        at = link.range.end;
        found.push(link);
    }
    numbers_in(text, at..text.len(), &mut found);
    found
}

/// Opens `link` with what opens its kind (`olo_xdg::open`): on a thread
/// of its own, as finding the app reads files.
pub fn open(link: &Link) {
    open_with_policy(&link.target, Policy::Prose);
}

/// Open a target from text using the policy of the surface that offered it.
pub fn open_with_policy(target: &str, policy: Policy) {
    dispatch(target, policy, |target| {
        std::thread::spawn(move || {
            if let Err(e) = olo_xdg::open::open(&target) {
                tracing::warn!("open a link: {e}");
            }
        });
    });
}

/// Opens `target` as [`open_with_policy`] does, here and now (on a worker of the caller's:
/// it reads files to find the app), and says whether it could: an address `policy` refuses
/// is not opened, and fails.
pub fn try_open(target: &str, policy: Policy) -> std::io::Result<()> {
    if !policy.allows(target) {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "not an address this surface opens"));
    }
    olo_xdg::open::open(&olo_xdg::open::Target::Url(target.to_owned()))
}

/// `address` cut in its middle with "…" until `fits` takes it: its scheme and host whole at
/// its start, its last `tail` characters at its end, and as much of what is between as
/// fits; whole where it fits whole (a link's tip, an alert's lines, a pin's two lines).
pub fn cut_address(address: &str, tail: usize, fits: impl Fn(&str) -> bool) -> String {
    if fits(address) {
        return address.to_owned();
    }
    // (Its host's end: past `://`, at the first `/`, `?` or `#`.)
    let after = address.find("://").map_or(0, |at| at + 3);
    let head = address[after..].find(['/', '?', '#']).map_or(address.len(), |at| after + at);
    let starts: Vec<usize> = address.char_indices().map(|(i, _)| i).collect();
    let tail_at = starts.get(starts.len().saturating_sub(tail)).copied().unwrap_or(address.len()).max(head);
    // (Each place the kept part of its middle may end, from none of it to all.)
    let ends: Vec<usize> = starts.iter().copied().filter(|i| (head..tail_at).contains(i)).chain([tail_at]).collect();
    let made = |k: usize| format!("{}…{}", &address[..ends[k]], &address[tail_at..]);
    let (mut lo, mut hi) = (0usize, ends.len() - 1);
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        if fits(&made(mid)) { lo = mid } else { hi = mid - 1 }
    }
    made(lo)
}

fn dispatch(target: &str, policy: Policy, launch: impl FnOnce(olo_xdg::open::Target)) {
    if policy.allows(target) {
        launch(olo_xdg::open::Target::Url(target.to_owned()));
    }
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    (s.len() >= prefix.len() && s.is_char_boundary(prefix.len()) && s[..prefix.len()].eq_ignore_ascii_case(prefix)).then(|| &s[prefix.len()..])
}

/// What can't be in an address written in text: it's quoting or
/// bracketing it.
fn ends_address(c: char) -> bool {
    c.is_control() || matches!(c, '<' | '>' | '"' | '`' | '{' | '}' | '|' | '^' | '“' | '”' | '‘' | '’' | '«' | '»')
}

/// `s` without what ends a sentence or closes a bracket after it: a
/// closing bracket stays if it closes one opened inside.
pub fn trim_address_end(s: &str) -> &str {
    let mut s = s;
    while let Some(last) = s.chars().last() {
        let drop = match last {
            '.' | ',' | ';' | ':' | '!' | '?' | '\'' | '*' | '…' => true,
            ')' => s.matches('(').count() < s.matches(')').count(),
            ']' => s.matches('[').count() < s.matches(']').count(),
            _ => false,
        };
        if !drop {
            break;
        }
        s = &s[..s.len() - last.len_utf8()];
    }
    s
}

/// The address in the word at `word` of `text`, if it holds one.
fn address_in(text: &str, word: Range<usize>, policy: Policy) -> Option<Link> {
    let w = &text[word.clone()];
    // From the first character that can start one (past an opening
    // bracket or quote), to the first that can't be in one; each kind
    // then from where it starts, less what ends a sentence after it.
    let lead = w.find(|c: char| c.is_alphanumeric() || c == '+').unwrap_or(w.len());
    let end = w[lead..].find(ends_address).map_or(w.len(), |e| lead + e);
    let core = &w[lead..end];
    if core.contains('\\') {
        return None;
    }
    let at = word.start + lead;
    let link = |offset: usize, len: usize, kind, target| Link { range: at + offset..at + offset + len, kind, target };

    if let Some(sep) = core.find("://") {
        // The scheme sits immediately before ://, as in `Join:https://…`.
        let after_prefix = core[..sep].char_indices().rfind(|&(_, c)| !(c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))).map_or(0, |(i, c)| i + c.len_utf8());
        let scheme = core[after_prefix..sep].trim_start_matches(['+', '-', '.']);
        let start = sep - scheme.len();
        let url = trim_address_end(&core[start..]);
        return Some(link(start, url.len(), Kind::Web, url.to_owned()));
    }
    let core = trim_address_end(core);
    if let Some(rest) = strip_prefix_ci(core, "mailto:") {
        return mail_address(rest).map(|_| link(0, core.len(), Kind::Mail, format!("mailto:{rest}")));
    }
    if let Some(rest) = strip_prefix_ci(core, "tel:") {
        let (digits, len) = international(rest).or_else(|| north_american(rest))?;
        return Some(link(0, 4 + len, Kind::Phone, format!("tel:{digits}")));
    }
    // “www.” can start a mailbox too. An @ in the path or query
    // still belongs to the web link.
    if policy != Policy::WebOnly && strip_prefix_ci(core, "www.").is_some_and(|rest| rest.contains('.') && !rest.starts_with('.')) && !w[..end].split(['/', '?', '#']).next()?.contains('@') {
        return Some(link(0, core.len(), Kind::Web, format!("https://{core}")));
    }
    // A mail address: its name's characters before the `@` (from where
    // they start), a domain after.
    // The whole name can precede the first letter, as in _@example.org.
    let at_sign = w[..end].find('@')?;
    let name_start = w[..at_sign].char_indices().rfind(|&(_, c)| !mailbox_char(c)).map_or(0, |(i, c)| i + c.len_utf8());
    let prefix = w[..name_start].trim_end_matches(['\'', '`', '*', '{', '|']);
    if prefix.chars().next_back().is_some_and(joins_mailbox) {
        return None;
    }
    let address = trim_address_end(&w[name_start..end]);
    let len = mail_address(address)?;
    if address[len..].trim_start_matches('.').chars().next().is_some_and(|c| c.is_alphanumeric() || unicode_normalization::char::is_combining_mark(c) || matches!(c, '_' | '-' | '@')) {
        return None;
    }
    // The address scan can stop at a closing delimiter. Check the whole word.
    let mut closing = &w[name_start + len..];
    for marker in w[prefix.len()..name_start].chars().rev() {
        closing = closing.strip_prefix(if marker == '{' { '}' } else { marker })?;
    }
    let start = word.start + name_start;
    let target = format!("mailto:{}", address[..len].replace('%', "%25"));
    Some(Link { range: start..start + len, kind: Kind::Mail, target })
}

fn mailbox_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '%' | '+' | '-')
}

fn joins_mailbox(c: char) -> bool {
    mailbox_char(c) || c.is_alphanumeric() || unicode_normalization::char::is_combining_mark(c) || matches!(c, '!' | '#' | '$' | '&' | '/' | '=' | '?' | '^' | '}' | '~' | '\\' | '@')
}

/// How long the mail address `s` starts with is (a name, `@`, a domain
/// of two labels or more, the last of letters), if it starts with one.
fn mail_address(s: &str) -> Option<usize> {
    let (name, rest) = s.split_once('@')?;
    if name.is_empty() || name.starts_with('.') || name.ends_with('.') || !name.chars().all(mailbox_char) {
        return None;
    }
    let domain_len = rest.find(|c: char| !(c.is_ascii_alphanumeric() || c == '.' || c == '-')).unwrap_or(rest.len());
    let domain = rest[..domain_len].trim_end_matches(['.', '-']);
    let labels: Vec<&str> = domain.split('.').collect();
    let tld = labels.last()?;
    if labels.len() < 2 || labels.iter().any(|l| l.is_empty() || l.starts_with('-')) || tld.len() < 2 || !tld.chars().all(|c| c.is_ascii_alphabetic()) {
        return None;
    }
    Some(name.len() + 1 + domain.len())
}

/// Whether `c` joins what's before or after it into one word with it (a
/// number can't start or end against one).
fn joins(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// The numbers to dial in `range` of `text`, added to `out`.
fn numbers_in(text: &str, range: Range<usize>, out: &mut Vec<Link>) {
    let s = &text[range.clone()];
    let mut i = 0;
    while i < s.len() {
        let rest = &s[i..];
        let c = rest.chars().next().unwrap_or(' ');
        let before = text[..range.start + i].chars().next_back();
        let starts = before.is_none_or(|b| !joins(b) && !matches!(b, '+' | '-' | '.' | '/' | '#' | '$' | '€' | '£'));
        if starts && (c == '+' || c == '(' || c.is_ascii_digit()) {
            let found = if c == '+' { international(rest) } else { north_american(rest) };
            // (Against the next word, or more digits: not a number.)
            if let Some((digits, len)) = found.filter(|(_, len)| s[i + len..].chars().next().is_none_or(|n| !joins(n) && n != '@'))
                && range.start + i + len <= range.end
            {
                out.push(Link { range: range.start + i..range.start + i + len, kind: Kind::Phone, target: format!("tel:{digits}") });
                i += len;
                continue;
            }
        }
        i += c.len_utf8();
    }
}

/// A number with its country code at the start of `s` (`+`, then groups
/// of digits a space, `-` or `.` apart, one in brackets as `+1 (650)` or
/// a trunk's `(0)`, which isn't dialled): its groups after a `+`, a `-`
/// apart, and its length in `s`. Seven digits to fifteen (E.164's most); a North
/// American one (`+1`) ends at its eleventh.
fn international(s: &str) -> Option<(String, usize)> {
    let b = s.as_bytes();
    if b.first() != Some(&b'+') || !b.get(1).is_some_and(u8::is_ascii_digit) {
        return None;
    }
    let mut digits = String::from("+");
    let mut grouped = String::from("+");
    let (mut i, mut end) = (1, 1);
    loop {
        // A group: digits, or digits in brackets.
        let bracketed = b.get(i) == Some(&b'(');
        let from = i + bracketed as usize;
        let mut j = from;
        while b.get(j).is_some_and(u8::is_ascii_digit) {
            j += 1;
        }
        if j == from || bracketed && b.get(j) != Some(&b')') {
            break;
        }
        let group = &s[from..j];
        let trunk = bracketed && group == "0" && digits.len() > 1;
        if !trunk {
            if digits.len() - 1 + group.len() > 15 {
                break;
            }
            digits.push_str(group);
            if grouped.len() > 1 {
                grouped.push('-');
            }
            grouped.push_str(group);
        }
        i = j + bracketed as usize;
        end = i;
        if digits.starts_with("+1") && digits.len() - 1 >= 11 {
            break;
        }
        // One separator, then the next group (none after a bracket's
        // close is needed: `+1 (650)555-0100`).
        match b.get(i) {
            Some(b' ' | b'-' | b'.') => i += 1,
            Some(b'(') if bracketed => {}
            _ if bracketed && b.get(i).is_some_and(u8::is_ascii_digit) => {}
            _ => break,
        }
        if !(b.get(i).is_some_and(u8::is_ascii_digit) || b.get(i) == Some(&b'(')) {
            break;
        }
    }
    (digits.len() - 1 >= 7).then_some((grouped, end))
}

/// A North American number at the start of `s`: `(650) 555-0100`,
/// `650-555-0100` or `650.555.0100` (the same separator twice), after a
/// `1-` or `1 ` or not: its groups a `-` apart, and its length in `s`.
fn north_american(s: &str) -> Option<(String, usize)> {
    let b = s.as_bytes();
    let digits_at = |at: usize, n: usize| (at + n <= b.len() && b[at..at + n].iter().all(u8::is_ascii_digit)).then(|| &s[at..at + n]);
    let (country, mut i) = match (b.first(), b.get(1)) {
        (Some(b'1'), Some(b'-' | b' ' | b'.')) if b.get(2).is_some_and(|c| c.is_ascii_digit() || *c == b'(') => ("1", 2),
        _ => ("", 0),
    };
    let mut digits = if country.is_empty() { String::new() } else { format!("{country}-") };
    if b.get(i) == Some(&b'(') {
        // `(650) 555-0100`, `(650)555-0100`, `(650) 555 0100`.
        digits.push_str(digits_at(i + 1, 3)?);
        digits.push('-');
        if b.get(i + 4) != Some(&b')') {
            return None;
        }
        i += 5;
        if matches!(b.get(i), Some(b' ' | b'-')) {
            i += 1;
        }
        digits.push_str(digits_at(i, 3)?);
        digits.push('-');
        i += 3;
        b.get(i).filter(|c| matches!(c, b'-' | b'.' | b' '))?;
    } else {
        // `650-555-0100`, `650.555.0100`: the same separator twice.
        digits.push_str(digits_at(i, 3)?);
        i += 3;
        let sep = *b.get(i).filter(|c| matches!(c, b'-' | b'.'))?;
        digits.push('-');
        digits.push_str(digits_at(i + 1, 3)?);
        digits.push('-');
        i += 4;
        if b.get(i) != Some(&sep) {
            return None;
        }
    }
    digits.push_str(digits_at(i + 1, 4)?);
    Some((digits, i + 5))
}

/// How near the right edge a piece of a broken word ends: a program
/// wrapping its own text (Claude Code) may keep a column or two free.
const EDGE: usize = 4;
/// How far in the rest of a broken word may start (its text's indent).
const INDENT: usize = 8;
/// How many rows a broken word may cover.
const PIECES: usize = 24;

/// A word a program broke over rows itself, put together again (for a
/// terminal's links: a long address at the edge of a program's text,
/// the rest of it on the next rows, as Claude Code writes them).
///
/// The word at column `col` of row `row`, with the rest of it a program
/// broke over the rows around (`rows`, each a terminal row's characters,
/// `cols` wide): a piece ends at its row's last character, within
/// [`EDGE`] of the right, and the next is the first word of the next row,
/// indented at most [`INDENT`]. The pieces joined, where the click is in
/// that, and each character's (row, column). None unless there are two or
/// more pieces.
pub fn broken(rows: &[Vec<char>], row: usize, col: usize, cols: usize) -> Option<(String, usize, Vec<(usize, usize)>)> {
    let blank = |c: char| c == ' ' || c == '\0';
    let line = rows.get(row)?;
    if line.get(col).is_none_or(|c| blank(*c)) {
        return None;
    }
    let first = |r: &Vec<char>| r.iter().position(|c| !blank(*c));
    let end = |r: &Vec<char>| r.iter().rposition(|c| !blank(*c)).map(|i| i + 1);
    let word = |r: &Vec<char>, at: usize| {
        let s = (0..=at).rev().take_while(|&i| !blank(r[i])).last().unwrap_or(at);
        let e = (at..r.len()).take_while(|&i| !blank(r[i])).last().map_or(at, |i| i + 1);
        (s, e)
    };
    // Box drawing (a TUI's frames, Claude Code's ⎿) is never part of one.
    let plain = |r: &Vec<char>, (s, e): (usize, usize)| r[s..e].iter().all(|c| !('\u{2500}'..='\u{257f}').contains(c) && *c != '⎿' && *c != '⏺');
    let reaches = |r: &Vec<char>, e: usize| end(r) == Some(e) && e + EDGE >= cols;
    let mut pieces = vec![(row, word(line, col))];
    // Back: the clicked word starts its row, and the row before ends on a word.
    while pieces.len() < PIECES {
        let (r, (s, _)) = pieces[0];
        if r == 0 || first(&rows[r]) != Some(s) || s > INDENT {
            break;
        }
        let prev = &rows[r - 1];
        let Some(e) = end(prev).filter(|&e| reaches(prev, e)) else { break };
        let w = word(prev, e - 1);
        if !plain(prev, w) {
            break;
        }
        pieces.insert(0, (r - 1, w));
    }
    // On: this piece ends its row at the edge, and the next row starts with a word.
    while pieces.len() < PIECES {
        let &(r, (_, e)) = pieces.last().unwrap();
        let Some(next) = rows.get(r + 1) else { break };
        let Some(s) = first(next).filter(|&s| s <= INDENT) else { break };
        if !reaches(&rows[r], e) {
            break;
        }
        let w = word(next, s);
        if !plain(next, w) {
            break;
        }
        pieces.push((r + 1, w));
    }
    if pieces.len() < 2 || !pieces.iter().all(|&(r, w)| plain(&rows[r], w)) {
        return None;
    }
    let mut text = String::new();
    let mut cells = Vec::new();
    let mut at = 0;
    for &(r, (s, e)) in &pieces {
        if r == row {
            at = cells.len() + (col - s);
        }
        for c in s..e {
            text.push(rows[r][c]);
            cells.push((r, c));
        }
    }
    Some((text, at, cells))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What's found in `text`: each link's words and where it goes.
    fn found(text: &str) -> Vec<(&str, String)> {
        find(text).into_iter().map(|l| (&text[l.range.clone()], l.target)).collect()
    }

    #[test]
    fn web_addresses() {
        assert_eq!(found("See https://example.com/a?b=c#d."), [("https://example.com/a?b=c#d", "https://example.com/a?b=c#d".into())]);
        assert_eq!(found("(https://example.com/x)"), [("https://example.com/x", "https://example.com/x".into())]);
        assert_eq!(found("https://en.wikipedia.org/wiki/Mercury_(planet), then"), [("https://en.wikipedia.org/wiki/Mercury_(planet)", "https://en.wikipedia.org/wiki/Mercury_(planet)".into())]);
        assert_eq!(found("<https://a.org/b>"), [("https://a.org/b", "https://a.org/b".into())]);
        assert_eq!(found("“https://a.org/b”"), [("https://a.org/b", "https://a.org/b".into())]);
        assert_eq!(found("go to www.rust-lang.org."), [("www.rust-lang.org", "https://www.rust-lang.org".into())]);
        assert_eq!(found("[the notes](https://a.org/n)"), [("https://a.org/n", "https://a.org/n".into())]);
        assert_eq!(found("Join:https://meet.google.com/abc-defg-hij"), [("https://meet.google.com/abc-defg-hij", "https://meet.google.com/abc-defg-hij".into())]);
        assert_eq!(found("参照：https://notes.example/agenda"), [("https://notes.example/agenda", "https://notes.example/agenda".into())]);
        assert_eq!(found("webcal://example.com/cal.ics"), [("webcal://example.com/cal.ics", "webcal://example.com/cal.ics".into())]);
        // Not addresses, nor another app's scheme.
        assert!(found("a www. b, :// alone, https:// and nothing, www.example, https:///x").is_empty());
        assert!(found("zoommtg://zoom.us/join?confno=1 x-app://do-it javascript://%0aalert(1)").is_empty());
    }

    #[test]
    fn web_only_addresses_follow_unicode_separators() {
        let url = "https://notes.example/agenda";
        assert!(find_with_policy("x-https://notes.example/agenda", Policy::WebOnly).is_empty());
        for text in ["資料-https://notes.example/agenda", "参照：https://notes.example/agenda"] {
            let links = find_with_policy(text, Policy::WebOnly);
            assert_eq!(links.len(), 1, "{text}");
            assert_eq!((&text[links[0].range.clone()], links[0].target.as_str()), (url, url));
        }
    }

    #[test]
    fn prose_links_offer_only_web_calendar_mail_and_phone_targets() {
        let notes = concat!(
            "HTTPS://notes.example/agenda www.example.test/handout webcal://example.test/cal.ics mailto:desk@example.test ",
            r"tel:+15550100123 file:///fixture/report.txt ftp://example.test/notes www.example.test/handout\bad",
        );
        let targets: Vec<_> = find(notes).into_iter().map(|link| link.target).collect();
        assert_eq!(targets, ["HTTPS://notes.example/agenda", "https://www.example.test/handout", "webcal://example.test/cal.ics", "mailto:desk@example.test", "tel:+15550100123"]);
    }

    #[test]
    fn a_directly_supplied_link_still_passes_the_prose_policy_before_launch() {
        let mut requested = Vec::new();
        for target in ["file:///fixture/report.txt", "sample://example.test/report", r"mailto:desk@example.org?subject=one\two", r"tel:+15550100123\4", "https://notes.example/agenda"] {
            dispatch(target, Policy::Prose, |target| match target {
                olo_xdg::open::Target::Url(url) => requested.push(url),
                olo_xdg::open::Target::Path(_) => panic!("a prose link requested a filesystem open"),
            });
        }
        assert_eq!(requested, ["https://notes.example/agenda"]);
    }

    #[test]
    fn mail_addresses() {
        assert_eq!(found("Write to sam.lee+notes@example.co.uk."), [("sam.lee+notes@example.co.uk", "mailto:sam.lee+notes@example.co.uk".into())]);
        assert_eq!(found("(mailto:help@example.org?subject=Hi)"), [("mailto:help@example.org?subject=Hi", "mailto:help@example.org?subject=Hi".into())]);
        for policy in [Policy::Prose, Policy::WebAndMail] {
            for (text, address) in [("連絡：desk@example.org", "desk@example.org"), ("email:ops@example.org", "ops@example.org")] {
                let links = find_with_policy(text, policy);
                assert_eq!(links.len(), 1);
                assert_eq!(&text[links[0].range.clone()], address);
                assert_eq!(links[0].target, format!("mailto:{address}"));
            }
            for text in ["renée@example.org", "rene\u{0301}e@example.org", "\u{0301}e@example.org"] {
                let links = find_with_policy(text, policy);
                assert!(links.is_empty(), "{policy:?} offered a link in {text:?}");
            }
            assert!(find_with_policy("mailto:?to=desk@example.org", policy).is_empty());
        }
        assert!(found("@example.org a@b @here x@y.1 user@localhost").is_empty());
        let l = &find("mailto:help@example.org?subject=Hi")[0];
        assert_eq!(l.copied("mailto:help@example.org?subject=Hi"), "help@example.org");
    }

    #[test]
    fn bare_mail_links_preserve_recipient_boundaries() {
        let mut wrong = Vec::new();
        for policy in [Policy::Prose, Policy::WebAndMail] {
            for (text, expected) in [
                ("_@example.org", Some("_@example.org")),
                ("(_@example.org).", Some("_@example.org")),
                ("_@www.example.org", Some("_@www.example.org")),
                ("www.desk@example.org", Some("www.desk@example.org")),
                ("<WWW.desk@example.org>", Some("WWW.desk@example.org")),
                ("_desk@example.org", Some("_desk@example.org")),
                ("o'hara@example.org", None),
                ("a*b@example.org", None),
                ("a`b@example.org", None),
                ("a{b@example.org", None),
                ("#ops@example.org", None),
                ("a/b@example.org", None),
                ("ops@example.coût.org", None),
                ("desk@example.coé.test", None),
                ("desk@example.co\u{301}.test", None),
                ("desk@example.org_suffix", None),
                ("'desk@example.org'", Some("desk@example.org")),
                ("('desk@example.org').", Some("desk@example.org")),
                ("`desk@example.org`", Some("desk@example.org")),
                ("*desk@example.org*", Some("desk@example.org")),
                ("**desk@example.org**", Some("desk@example.org")),
                ("**desk@example.org**.", Some("desk@example.org")),
                ("{desk@example.org}", Some("desk@example.org")),
                ("|desk@example.org|", Some("desk@example.org")),
                ("*desk@example.org", None),
                ("'desk@example.org", None),
                ("`desk@example.org", None),
                ("{desk@example.org", None),
                ("|desk@example.org", None),
                ("**desk@example.org*", None),
                ("*desk@example.org'", None),
                ("o'hara@example.org'", None),
                ("(desk@example.org).", Some("desk@example.org")),
                ("\"desk@example.org\",", Some("desk@example.org")),
                ("<desk@example.org>", Some("desk@example.org")),
                ("連絡：desk@example.org。", Some("desk@example.org")),
            ] {
                let links: Vec<_> = find_with_policy(text, policy).into_iter().map(|l| (&text[l.range], l.target)).collect();
                let expected: Vec<_> = expected.into_iter().map(|address| (address, format!("mailto:{address}"))).collect();
                if links != expected {
                    wrong.push((policy, text, links, expected));
                }
            }
        }
        assert!(wrong.is_empty(), "the bare mail scanner changed an address boundary: {wrong:?}");
        for page in ["www.example.org/@desk", "www.example.org/?to=desk@example.org"] {
            assert_eq!(found(page), [(page, format!("https://{page}"))]);
        }
        assert!(found("https://www.desk@example.org").is_empty());
    }

    #[test]
    fn bare_mail_links_keep_literal_percent_in_the_recipient() {
        let text = "%61desk@example.org";
        for policy in [Policy::Prose, Policy::WebAndMail] {
            let links = find_with_policy(text, policy);
            assert_eq!(links.len(), 1);
            let link = &links[0];
            assert_eq!(&text[link.range.clone()], text);
            assert_eq!(link.target, "mailto:%2561desk@example.org", "a literal percent became a URI escape");
            assert_eq!(link.copied(text), text);
        }
    }

    #[test]
    fn numbers_to_dial() {
        // As invitations give their dial-ins.
        assert_eq!(found("Join by phone (US) +1 650-555-0100 PIN: 123 456 789#"), [("+1 650-555-0100", "tel:+1-650-555-0100".into())]);
        assert_eq!(found("+16465550100,,84512345678# US (New York)"), [("+16465550100", "tel:+16465550100".into())]);
        assert_eq!(found("+1 646 555 0100 US (New York)"), [("+1 646 555 0100", "tel:+1-646-555-0100".into())]);
        assert_eq!(found("+44 (0)20 7946 0018"), [("+44 (0)20 7946 0018", "tel:+44-20-7946-0018".into())]);
        assert_eq!(found("+1 (650) 555-0100."), [("+1 (650) 555-0100", "tel:+1-650-555-0100".into())]);
        assert_eq!(found("(+1 650-555-0100)"), [("+1 650-555-0100", "tel:+1-650-555-0100".into())]);
        assert_eq!(found("+49 30 901820"), [("+49 30 901820", "tel:+49-30-901820".into())]);
        assert_eq!(found("tel:+15550100123"), [("tel:+15550100123", "tel:+15550100123".into())]);
        // North American, as they're written there.
        assert_eq!(
            found("Call (650) 555-0100 or 650.555.0101, or 1-650-555-0102"),
            [("(650) 555-0100", "tel:650-555-0100".into()), ("650.555.0101", "tel:650-555-0101".into()), ("1-650-555-0102", "tel:1-650-555-0102".into()),]
        );
        let l = &find("tel:+15550100123")[0];
        assert_eq!(l.copied("tel:+15550100123"), "+15550100123");
    }

    #[test]
    fn what_numbers_arent() {
        for text in [
            "Meeting ID: 845 1234 5678",
            "Passcode: 123456",
            "on 2026-11-19 at 14:30",
            "version 1.2.3, build 650-555",
            "+5 points, +100%, C++11",
            "ID 6505550100",
            "650-555.0100",
            "x650-555-0100",
            "$650-555-0100",
            "+1 650-555-0100abc",
            "pid 1659725 took 0.31 µs",
        ] {
            assert!(found(text).is_empty(), "{text}: {:?}", found(text));
        }
    }

    #[test]
    fn an_invitations_notes() {
        let notes = "Join Zoom Meeting\nhttps://us02web.zoom.us/j/84512345678?pwd=abc\n\nMeeting ID: 845 1234 5678\nPasscode: 123456\n\nOne tap mobile\n+16465550100,,84512345678#,,,,*123456# US (New York)\n\nDial by your location\n• +1 646 555 0100 US (New York)\n\nFind your local number: https://us02web.zoom.us/u/kd8xyz\nQuestions? help@example.com or www.example.com/help";
        assert_eq!(
            found(notes),
            [
                ("https://us02web.zoom.us/j/84512345678?pwd=abc", "https://us02web.zoom.us/j/84512345678?pwd=abc".into()),
                ("+16465550100", "tel:+16465550100".into()),
                ("+1 646 555 0100", "tel:+1-646-555-0100".into()),
                ("https://us02web.zoom.us/u/kd8xyz", "https://us02web.zoom.us/u/kd8xyz".into()),
                ("help@example.com", "mailto:help@example.com".into()),
                ("www.example.com/help", "https://www.example.com/help".into()),
            ]
        );
    }

    /// Finding them in a page of notes (an invitation's, ten times over:
    /// 5 KB): what a text view does once for a text.
    #[test]
    #[ignore = "a measurement: cargo test --release -p olo-kit finding_cost -- --ignored --nocapture"]
    fn finding_cost() {
        let page = "Join Zoom Meeting\nhttps://us02web.zoom.us/j/84512345678?pwd=abc\n\nMeeting ID: 845 1234 5678\nPasscode: 123456\n\nOne tap mobile\n+16465550100,,84512345678#,,,,*123456# US (New York)\n\nDial by your location\n• +1 646 555 0100 US (New York)\n\nFind your local number: https://us02web.zoom.us/u/kd8xyz\nQuestions? help@example.com or www.example.com/help\n".repeat(10);
        let n = 2000;
        let t = std::time::Instant::now();
        let mut links = 0;
        for _ in 0..n {
            links += std::hint::black_box(find(std::hint::black_box(&page))).len();
        }
        let each = t.elapsed() / n;
        println!("{} bytes, {} links: {each:?} each", page.len(), links / n as usize);
    }

    /// Rows of `cols` columns, as a terminal shows them.
    fn screen(lines: &[&str], cols: usize) -> Vec<Vec<char>> {
        lines.iter().map(|l| l.chars().chain(std::iter::repeat(' ')).take(cols).collect()).collect()
    }

    #[test]
    fn a_word_a_program_broke_over_rows_is_put_together() {
        // Claude Code's way: a long URL at its text's edge, the rest
        // indented on the next rows.
        let rows = screen(&["⏺ See https://github.com/anthropics/claude-", "  code/issues/1234?q=a and more.", "  next"], 44);
        let (text, at, cells) = broken(&rows, 0, 10, 44).unwrap();
        assert_eq!(text, "https://github.com/anthropics/claude-code/issues/1234?q=a");
        assert_eq!(at, 4);
        assert_eq!(cells[0], (0, 6));
        assert_eq!(*cells.last().unwrap(), (1, 21));
        // From the second piece too.
        let (text, at, _) = broken(&rows, 1, 4, 44).unwrap();
        assert_eq!(text, "https://github.com/anthropics/claude-code/issues/1234?q=a");
        assert_eq!(at, 39);
        // (And it is a link, whole.)
        let found = find(&text);
        assert_eq!((found.len(), found[0].range.clone(), found[0].target.as_str()), (1, 0..text.len(), text.as_str()));
        // A row that ends short of the edge isn't broken.
        let rows = screen(&["see https://x.org/a", "  next row"], 44);
        assert!(broken(&rows, 0, 6, 44).is_none());
        // Nor across a frame.
        let rows = screen(&["│ https://example.com/aaaaaaaaaaaaaaaaaa │", "│ bbb                                   │"], 42);
        assert!(broken(&rows, 0, 4, 42).is_none());
    }
}

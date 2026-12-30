//! A message's words as blocks to read (Mail's reading pane): its HTML
//! made safe, never run nor shown as a page of its own: paragraphs,
//! headings, list items, quotes (a reply's quoted part, by depth),
//! preformatted text and rules, each a line of runs (bold, italic, a
//! link). Nothing is fetched: a picture is its words where it's all a
//! link says, else nothing; what's hidden (a preheader, `display:none`)
//! stays hidden, scripts and styles aren't words, and a link goes only
//! to the web or to a mail address. Plain text the same way: its
//! paragraphs, and what it quotes ("> ") by depth.

use crate::mime::{UNSEEN, attribute, entities, find_ignoring_case, tag_end, tag_inside, visible};

/// Words in one style.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Run {
    pub text: String,
    pub bold: bool,
    pub italic: bool,
    /// Where it goes, if it's a link (`https:`, `http:`, `mailto:`).
    pub link: Option<String>,
}

/// What a block is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Kind {
    #[default]
    Para,
    Heading,
    /// A list's item: its mark (`Block::mark`) before it.
    Item,
    /// Text as it was laid out, spaces and lines kept.
    Pre,
    /// A line across.
    Rule,
}

/// A paragraph, a heading, an item: its runs, and how deep in quotes
/// it is (0: the message's own words).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Block {
    pub kind: Kind,
    pub quote: u8,
    /// Layout split one paragraph here. Copying its text must not add
    /// a line break at this point.
    pub continuation: bool,
    /// A list item's mark ("•", "3.").
    pub mark: String,
    pub runs: Vec<Run>,
}

impl Block {
    /// Its words, run after run.
    pub fn text(&self) -> String {
        self.runs.iter().map(|r| r.text.as_str()).collect()
    }
}

/// The most blocks kept of a message, the most characters (what's
/// laid out on the window's thread, as it's shown: more, and one long
/// message stalled it: Astra's review), the most in one paragraph (each
/// laid out at once), and how deep elements nest (each word's style is
/// its elements' together).
const MOST_BLOCKS: usize = 4000;
const MOST_CHARS: usize = 100_000;
const MOST_PARAGRAPH: usize = 4000;
const MOST_DEPTH: usize = 128;

/// `text` cut to at most `room` bytes, on a character's edge.
fn at_most(text: &mut String, room: usize) {
    if text.len() > room {
        let mut end = room;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
}

/// Tags that start and end a block of their own.
const BLOCKS: &[&str] = &[
    "p",
    "div",
    "tr",
    "td",
    "th",
    "li",
    "ul",
    "ol",
    "table",
    "tbody",
    "thead",
    "tfoot",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "blockquote",
    "pre",
    "section",
    "article",
    "header",
    "footer",
    "center",
    "dt",
    "dd",
    "dl",
    "address",
    "form",
    "fieldset",
    "nav",
    "main",
    "aside",
    "figure",
    "figcaption",
];

/// Tags with no end.
const VOID: &[&str] = &["br", "hr", "img", "meta", "link", "input", "col", "area", "base", "wbr", "source", "track", "param", "embed"];

/// Where a link of a message may go: a web address or a mail address,
/// nothing else (no script, no data, no other app's scheme).
pub fn safe_link(href: &str) -> Option<String> {
    let url = entities(href.trim());
    let lower = url.to_ascii_lowercase();
    let ok = (lower.starts_with("https://") || lower.starts_with("http://")) && url.len() > 8 || lower.starts_with("mailto:") && url.contains('@');
    (ok && !url.contains(char::is_whitespace)).then_some(url)
}

/// An element open, and what it gives the words in it.
struct Open {
    name: String,
    bold: bool,
    italic: bool,
    link: Option<String>,
    hidden: bool,
    quote: bool,
    pre: bool,
    /// A list (ordered: the next item's number).
    list: Option<Option<u32>>,
}

#[derive(Default)]
struct Builder {
    blocks: Vec<Block>,
    runs: Vec<Run>,
    kind: Kind,
    mark: String,
    /// The block has words, and the last of them is a space (or it
    /// has none yet): a space now is left out.
    spaced: bool,
    chars: usize,
}

/// The words' style where they are.
struct Here {
    bold: bool,
    italic: bool,
    link: Option<String>,
    hidden: bool,
    pre: bool,
    quote: u8,
}

fn here(stack: &[Open]) -> Here {
    Here {
        bold: stack.iter().any(|o| o.bold),
        italic: stack.iter().any(|o| o.italic),
        link: stack.iter().rev().find_map(|o| o.link.clone()),
        hidden: stack.iter().any(|o| o.hidden),
        pre: stack.iter().any(|o| o.pre),
        quote: stack.iter().filter(|o| o.quote).count().min(8) as u8,
    }
}

impl Builder {
    fn full(&self) -> bool {
        self.blocks.len() >= MOST_BLOCKS || self.chars >= MOST_CHARS
    }

    /// Words to the block being made, in the style `h` says.
    fn words(&mut self, raw: &str, h: &Here) {
        if h.hidden || raw.is_empty() || self.full() {
            return;
        }
        let text = visible(&entities(raw));
        let mut out = String::with_capacity(text.len());
        if h.pre {
            out.push_str(&text.replace("\r\n", "\n"));
            self.spaced = out.ends_with([' ', '\n']);
        } else {
            for c in text.chars() {
                if c.is_whitespace() {
                    if !self.spaced && (!self.runs.is_empty() || !out.is_empty()) {
                        out.push(' ');
                        self.spaced = true;
                    }
                } else {
                    out.push(c);
                    self.spaced = false;
                }
            }
        }
        // (Only as much as the message has room left for: a run whole,
        // checked only before it, let one paragraph of megabytes through.)
        at_most(&mut out, MOST_CHARS.saturating_sub(self.chars));
        if out.is_empty() {
            return;
        }
        self.chars += out.len();
        match self.runs.last_mut() {
            Some(last) if last.bold == h.bold && last.italic == h.italic && last.link == h.link => last.text.push_str(&out),
            _ => self.runs.push(Run { text: out, bold: h.bold, italic: h.italic, link: h.link.clone() }),
        }
    }

    /// A line break within the block.
    fn line(&mut self, h: &Here) {
        if h.hidden || self.full() {
            return;
        }
        if let Some(last) = self.runs.last_mut() {
            while last.text.ends_with(' ') {
                last.text.pop();
                self.chars -= 1;
            }
            last.text.push('\n');
            self.chars += 1;
        }
        self.spaced = true;
    }

    /// The block being made, ended (kept if it has words), at `quote`.
    fn end(&mut self, quote: u8) {
        let mut runs = std::mem::take(&mut self.runs);
        // (Its spaces and line breaks at either end aren't its.)
        if let Some(first) = runs.first_mut() {
            let trimmed = first.text.trim_start().to_owned();
            first.text = trimmed;
        }
        if let Some(last) = runs.last_mut() {
            let trimmed = last.text.trim_end().to_owned();
            last.text = trimmed;
        }
        runs.retain(|r| !r.text.is_empty());
        self.spaced = false;
        // (One with no words keeps its kind and mark for the words to
        // come: a list item's paragraph, `<li><p>…`.)
        if !runs.iter().any(|r| r.text.chars().any(|c| !c.is_whitespace())) || self.blocks.len() >= MOST_BLOCKS {
            return;
        }
        if runs.iter().map(|r| r.text.len()).sum::<usize>() <= MOST_PARAGRAPH {
            self.blocks.push(Block { kind: self.kind, quote, mark: std::mem::take(&mut self.mark), runs, continuation: false });
            return;
        }
        // A long HTML paragraph has the same layout limit as plain
        // text. Keep the link and style across each break, but put a
        // list marker on the first piece only.
        let mut piece = Block { kind: self.kind, quote, mark: std::mem::take(&mut self.mark), ..Block::default() };
        let mut room = MOST_PARAGRAPH;
        for run in runs {
            let mut rest = run.text.as_str();
            while !rest.is_empty() {
                let mut end = rest.floor_char_boundary(room);
                if end < rest.len()
                    && let Some(space) = rest[..end].rfind(char::is_whitespace).filter(|&at| at > room / 2)
                {
                    end = space;
                }
                if end > 0 {
                    piece.runs.push(Run { text: rest[..end].into(), bold: run.bold, italic: run.italic, link: run.link.clone() });
                    room -= end;
                    rest = &rest[end..];
                }
                if !rest.is_empty() {
                    self.blocks.push(piece);
                    if self.blocks.len() >= MOST_BLOCKS {
                        return;
                    }
                    piece = Block { kind: self.kind, quote, continuation: true, ..Block::default() };
                    room = MOST_PARAGRAPH;
                }
            }
        }
        self.blocks.push(piece);
    }

    fn rule(&mut self, quote: u8) {
        // (Two in a row, or one first, say nothing.)
        if self.blocks.len() < MOST_BLOCKS && self.blocks.last().is_some_and(|b| b.kind != Kind::Rule) {
            self.blocks.push(Block { kind: Kind::Rule, quote, ..Block::default() });
        }
    }
}

/// Whether a tag's element is hidden (a preheader: `display:none`, no
/// height and no overflow, `hidden`, Outlook's `mso-hide:all`).
fn hidden(tag: &str) -> bool {
    let style = attribute(tag, "style").unwrap_or_default().to_ascii_lowercase().replace([' ', '\t', '\n', '\r'], "");
    let lower = tag.to_ascii_lowercase();
    style.contains("display:none")
        || style.contains("visibility:hidden")
        || style.contains("mso-hide:all")
        || (style.contains("max-height:0") && style.contains("overflow:hidden"))
        || (style.contains("font-size:0") && (style.contains("line-height:0") || style.contains("max-height:0")))
        || lower.split_whitespace().any(|w| w == "hidden" || w.starts_with("hidden=") || w == "hidden/")
}

/// A tag's style says bold or italic.
fn styled(tag: &str) -> (bool, bool) {
    let style = attribute(tag, "style").unwrap_or_default().to_ascii_lowercase().replace([' ', '\t'], "");
    (style.contains("font-weight:bold") || style.contains("font-weight:700") || style.contains("font-weight:800"), style.contains("font-style:italic"))
}

/// An HTML part's blocks.
pub fn from_html(html: &str) -> Vec<Block> {
    let b = html.as_bytes();
    let mut stack: Vec<Open> = Vec::new();
    let mut out = Builder::default();
    let (mut i, mut text_from) = (0, 0);
    while i < b.len() && !out.full() {
        if b[i] != b'<' {
            i += 1;
            continue;
        }
        let rest = &html[i..];
        // ("<" not opening a tag: words.)
        let opens = rest.as_bytes().get(1).is_some_and(|c| c.is_ascii_alphabetic() || matches!(c, b'/' | b'!' | b'?'));
        if !opens {
            i += 1;
            continue;
        }
        out.words(&html[text_from..i], &here(&stack));
        if rest.starts_with("<!--") {
            i = html[i + 4..].find("-->").map_or(b.len(), |e| i + 4 + e + 3);
            text_from = i;
            continue;
        }
        let close = tag_end(b, i);
        let tag = tag_inside(html, i, close);
        i = close;
        text_from = i;
        if tag.starts_with('!') || tag.starts_with('?') {
            continue;
        }
        let closing = tag.starts_with('/');
        let name: String = tag.trim_start_matches('/').chars().take_while(|c| c.is_ascii_alphanumeric()).collect::<String>().to_ascii_lowercase();
        if name.is_empty() {
            continue;
        }
        let depth = here(&stack).quote;
        if closing {
            if let Some(at) = stack.iter().rposition(|o| o.name == name) {
                stack.truncate(at);
            }
            if BLOCKS.contains(&name.as_str()) {
                out.end(depth);
                out.kind = Kind::Para;
                out.mark.clear();
            }
            continue;
        }
        if UNSEEN.contains(&name.as_str()) && !tag.ends_with('/') {
            // Its content, up to its end tag, isn't words.
            i = match find_ignoring_case(&html[i..], &format!("</{name}")) {
                Some(at) => tag_end(b, i + at),
                None => b.len(),
            };
            text_from = i;
            continue;
        }
        match name.as_str() {
            "br" => out.line(&here(&stack)),
            "hr" => {
                out.end(depth);
                if !here(&stack).hidden {
                    out.rule(depth);
                }
            }
            "img" => {
                // (A picture that is all a link says: its words.)
                let h = here(&stack);
                if h.link.is_some()
                    && let Some(alt) = attribute(tag, "alt").filter(|a| !a.trim().is_empty())
                {
                    out.words(&alt, &h);
                }
            }
            n if VOID.contains(&n) => {}
            _ => {
                let block = BLOCKS.contains(&name.as_str());
                if block {
                    out.end(depth);
                }
                let (bold_style, italic_style) = styled(tag);
                let list = match name.as_str() {
                    "ul" => Some(None),
                    "ol" => Some(Some(attribute(tag, "start").and_then(|s| s.trim().parse().ok()).unwrap_or(1))),
                    _ => None,
                };
                match name.as_str() {
                    "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => out.kind = Kind::Heading,
                    "pre" => out.kind = Kind::Pre,
                    "li" => {
                        out.kind = Kind::Item;
                        // Its mark: the nearest list's.
                        out.mark = match stack.iter_mut().rev().find_map(|o| o.list.as_mut()) {
                            Some(Some(n)) => {
                                let mark = format!("{n}.");
                                *n += 1;
                                mark
                            }
                            _ => "•".to_owned(),
                        };
                    }
                    _ => {}
                }
                let open = Open {
                    bold: matches!(name.as_str(), "b" | "strong" | "th" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6") || bold_style,
                    italic: matches!(name.as_str(), "i" | "em" | "cite") || italic_style,
                    link: if name == "a" { attribute(tag, "href").and_then(|h| safe_link(&h)) } else { None },
                    hidden: hidden(tag),
                    quote: name == "blockquote",
                    pre: name == "pre",
                    list,
                    name,
                };
                // (So deep at most: deeper, its elements' style is the
                // deepest kept's.)
                if !tag.ends_with('/') && stack.len() < MOST_DEPTH {
                    stack.push(open);
                }
            }
        }
    }
    if text_from < b.len() && !out.full() {
        out.words(&html[text_from..], &here(&stack));
    }
    let depth = here(&stack).quote;
    out.end(depth);
    // (A rule last says nothing.)
    while out.blocks.last().is_some_and(|b| b.kind == Kind::Rule) {
        out.blocks.pop();
    }
    out.blocks
}

/// A plain text part's blocks: paragraphs between empty lines (its line
/// breaks kept), and what it quotes by depth ("> > " twice).
pub fn from_text(text: &str) -> Vec<Block> {
    let mut blocks = Vec::new();
    let mut lines = String::new();
    let mut depth = 0u8;
    let mut room = MOST_CHARS;
    let flush = |lines: &mut String, depth: u8, blocks: &mut Vec<Block>, room: &mut usize| {
        if lines.is_empty() {
            return;
        }
        let text = std::mem::take(lines);
        *room -= text.len();
        // (A long paragraph in pieces, each laid out on its own; the
        // message as a whole no more than [`MOST_CHARS`].)
        let mut rest = text.trim_end();
        let mut continuation = false;
        while !rest.trim().is_empty() && blocks.len() < MOST_BLOCKS {
            let mut end = rest.len().min(MOST_PARAGRAPH);
            while !rest.is_char_boundary(end) {
                end -= 1;
            }
            // (At a space where there's one near the end: words whole.)
            if end < rest.len()
                && let Some(space) = rest[..end].rfind(char::is_whitespace).filter(|&s| s > end / 2)
            {
                end = space;
            }
            blocks.push(Block { quote: depth, continuation, runs: vec![Run { text: rest[..end].to_owned(), ..Run::default() }], ..Block::default() });
            rest = &rest[end..];
            continuation = true;
        }
    };
    for line in text.lines() {
        let line = line.strip_suffix('\r').unwrap_or(line);
        let (d, content) = quote_depth(line);
        if content.trim().is_empty() {
            flush(&mut lines, depth, &mut blocks, &mut room);
            continue;
        }
        if d != depth {
            flush(&mut lines, depth, &mut blocks, &mut room);
            depth = d;
        }
        if lines.len() >= room || blocks.len() >= MOST_BLOCKS {
            break;
        }
        if !lines.is_empty() {
            lines.push('\n');
        }
        let text = visible(content.trim_end());
        let take = text.floor_char_boundary(room - lines.len());
        lines.push_str(&text[..take]);
        if take < text.len() || lines.len() >= room {
            break;
        }
    }
    flush(&mut lines, depth, &mut blocks, &mut room);
    blocks
}

/// How deep in quotes a line is ("> > x": 2), and what it says.
fn quote_depth(line: &str) -> (u8, &str) {
    let mut depth = 0u8;
    let mut rest = line;
    loop {
        let t = rest.trim_start_matches(' ');
        match t.strip_prefix('>') {
            Some(after) if depth < 8 => {
                depth += 1;
                rest = after;
            }
            _ => break,
        }
    }
    (depth, if depth > 0 { rest.strip_prefix(' ').unwrap_or(rest) } else { rest })
}

/// A message's blocks: its HTML's where it has HTML with words, else
/// its plain text's.
pub fn blocks(mail: &crate::mime::Mail) -> Vec<Block> {
    if let Some(html) = &mail.html {
        let b = from_html(html);
        if !b.is_empty() {
            return b;
        }
    }
    from_text(&mail.text)
}

/// Where what a reply quotes begins, at the end of its blocks: the
/// quoted blocks after the last of its own words, and the line before
/// them that says who wrote them ("On Tuesday, Ada wrote:"). None:
/// nothing quoted at its end (or it's all quotes).
pub fn quoted_tail(blocks: &[Block]) -> Option<usize> {
    let mut at = blocks.len();
    while at > 0 && blocks[at - 1].quote > 0 {
        at -= 1;
    }
    if at == blocks.len() {
        return None;
    }
    // (Who wrote it, said just before.)
    if at > 0 {
        let said = blocks[at - 1].text();
        let said = said.trim();
        if said.ends_with(':') && (said.contains("wrote") || said.contains("schrieb") || said.contains("écrit") || said.contains("escribió") || said.starts_with("On ")) && said.len() < 300 {
            at -= 1;
        }
    }
    (at > 0).then_some(at)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn said(blocks: &[Block]) -> Vec<(Kind, u8, String)> {
        blocks.iter().map(|b| (b.kind, b.quote, format!("{}{}", if b.mark.is_empty() { String::new() } else { format!("{} ", b.mark) }, b.text()))).collect()
    }

    /// A newsletter's HTML: its hidden preheader, style and script left
    /// out; headings, paragraphs, a list, a rule; a link's words (a
    /// picture's alt where that's all it says), a script's link refused.
    #[test]
    fn html_made_blocks() {
        let html = concat!(
            "<html><head><style>p{color:red}</style><title>X</title></head><body>",
            "<div style=\"display: none; max-height:0\">Preheader &zwnj;&nbsp;</div>",
            "<h1>November   news</h1><p>Hello <b>Ada</b>, this is <i>new</i>.<br>Second line.</p>",
            "<ul><li>One</li><li>Two <a href=\"https://acme.example/two\">read</a></li></ul>",
            "<ol start=\"3\"><li>Three</li><li>Four</li></ol><hr>",
            "<p><a href=\"javascript:alert(1)\">bad</a> <a href=\"https://acme.example/\"><img src=\"x.png\" alt=\"Acme\"></a><img src=\"https://t.example/pixel.gif\"></p>",
            "<script>var x = 1;</script><table><tr><td>Cell&nbsp;1</td><td>Cell 2</td></tr></table></body></html>",
        );
        let b = from_html(html);
        assert_eq!(
            said(&b),
            [
                (Kind::Heading, 0, "November news".to_owned()),
                (Kind::Para, 0, "Hello Ada, this is new.\nSecond line.".to_owned()),
                (Kind::Item, 0, "• One".to_owned()),
                (Kind::Item, 0, "• Two read".to_owned()),
                (Kind::Item, 0, "3. Three".to_owned()),
                (Kind::Item, 0, "4. Four".to_owned()),
                (Kind::Rule, 0, String::new()),
                (Kind::Para, 0, "bad Acme".to_owned()),
                (Kind::Para, 0, "Cell 1".to_owned()),
                (Kind::Para, 0, "Cell 2".to_owned()),
            ]
        );
        assert!(b[0].runs[0].bold, "a heading is bold");
        assert_eq!(
            b[1].runs.iter().map(|r| (r.text.as_str(), r.bold, r.italic)).collect::<Vec<_>>(),
            [("Hello ", false, false), ("Ada", true, false), (", this is ", false, false), ("new", false, true), (".\nSecond line.", false, false)]
        );
        assert_eq!(b[3].runs[1].link.as_deref(), Some("https://acme.example/two"));
        assert_eq!(b[7].runs.iter().map(|r| r.link.as_deref()).collect::<Vec<_>>(), [None, Some("https://acme.example/")], "a script's link is no link");
    }

    /// A reply's HTML (Gmail's): its own words, who wrote what it quotes,
    /// and the quote, by depth; the tail found to fold.
    #[test]
    fn a_reply_and_what_it_quotes() {
        let html = "<div dir=\"ltr\">Sounds good, see you then.</div><br><div class=\"gmail_quote\"><div class=\"gmail_attr\">On Tue, Nov 17, 2026 at 9:02 AM Ada &lt;ada@example.com&gt; wrote:<br></div><blockquote class=\"gmail_quote\"><div>Lunch on Thursday?</div><blockquote><div>Older.</div></blockquote></blockquote></div>";
        let b = from_html(html);
        assert_eq!(
            said(&b),
            [
                (Kind::Para, 0, "Sounds good, see you then.".to_owned()),
                (Kind::Para, 0, "On Tue, Nov 17, 2026 at 9:02 AM Ada <ada@example.com> wrote:".to_owned()),
                (Kind::Para, 1, "Lunch on Thursday?".to_owned()),
                (Kind::Para, 2, "Older.".to_owned()),
            ]
        );
        assert_eq!(quoted_tail(&b), Some(1));
        // Plain text, the same.
        let t = from_text("Sounds good.\n\nOn Tuesday, Ada wrote:\n> Lunch on\n> Thursday?\n> > Older.\n");
        assert_eq!(
            said(&t),
            [(Kind::Para, 0, "Sounds good.".to_owned()), (Kind::Para, 0, "On Tuesday, Ada wrote:".to_owned()), (Kind::Para, 1, "Lunch on\nThursday?".to_owned()), (Kind::Para, 2, "Older.".to_owned())]
        );
        assert_eq!(quoted_tail(&t), Some(1));
        assert_eq!(quoted_tail(&from_text("No quote.")), None);
        assert_eq!(quoted_tail(&from_text("> All quote.")), None);
    }

    #[test]
    fn long_html_keeps_each_styled_run_and_breaks_up_the_layout() {
        let words = "東京".repeat(3000);
        let html = format!(r#"<ol><li>Read <a href="https://example.org"><b>{words}</b></a> today.</li></ol>"#);
        let blocks = from_html(&html);
        assert_eq!(blocks.iter().map(Block::text).collect::<String>(), format!("Read {words} today."));
        assert_eq!(blocks.iter().filter(|b| !b.mark.is_empty()).count(), 1);
        assert!(blocks.iter().all(|b| b.text().len() <= MOST_PARAGRAPH));
        let linked = blocks.iter().flat_map(|b| &b.runs).filter(|r| r.bold && r.link.as_deref() == Some("https://example.org")).map(|r| r.text.as_str()).collect::<String>();
        assert_eq!(linked, words);
        let breaks = format!("<p>Start{}End</p>", "<br>".repeat(MOST_CHARS));
        assert!(from_html(&breaks).iter().map(|b| b.text().len()).sum::<usize>() <= MOST_CHARS);
    }

    #[test]
    fn links_only_where_they_may_go() {
        assert_eq!(safe_link(" https://a.example/x?y=1&amp;z=2 ").as_deref(), Some("https://a.example/x?y=1&z=2"));
        assert_eq!(safe_link("mailto:ada@example.com").as_deref(), Some("mailto:ada@example.com"));
        for bad in ["javascript:alert(1)", "data:text/html,x", "file:///etc/passwd", "https://", "mailto:nobody", "tel:+15555550100"] {
            assert_eq!(safe_link(bad), None, "{bad}");
        }
    }
}

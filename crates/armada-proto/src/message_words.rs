//! A message's words in pieces: the paragraphs, lists and code blocks people and agents type.
//! The app draws them, and both it and the daemon say a message on one line, so what parts one
//! piece from the next is read here for both.

/// How deep lists are in each other.
pub const DEEPEST: usize = 4;

/// A piece of a message: a paragraph with its line breaks as typed, a list's item, or a code
/// block.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Piece {
    /// Less an item's mark, or a code block's fences and the indent they have.
    pub words: String,
    /// How many lists it is in, and the number it has in the last one, as typed.
    pub depth: usize,
    pub item: Option<Option<String>>,
    pub code: bool,
}

/// A list's mark at the start of `line` (its indent taken off): the number, if it is one, and
/// what follows.
fn item_at(line: &str) -> Option<(Option<String>, &str)> {
    let mut chars = line.chars();
    if let Some('-' | '*' | '+' | '•') = chars.next()
        && let Some(rest) = chars.as_str().strip_prefix([' ', '\t'])
    {
        return Some((None, rest.trim_start()));
    }
    let digits = line.bytes().take_while(u8::is_ascii_digit).count();
    let rest = line[digits..].strip_prefix(['.', ')'])?;
    let words = rest.strip_prefix([' ', '\t'])?;
    (1..=3).contains(&digits).then(|| (Some(line[..=digits].to_owned()), words.trim_start()))
}

/// The run of `mark` that `line` opens or closes a code block with, if it does.
fn fence_at(line: &str) -> Option<&str> {
    let line = line.trim_start();
    let mark = line.chars().next().filter(|c| matches!(c, '`' | '~'))?;
    let run = line.len() - line.trim_start_matches(mark).len();
    // (An opening line may name the language. ```` ```words``` ```` on one line is a span.)
    (run >= 3 && !line[run..].contains(mark)).then(|| &line[..run])
}

fn columns(space: char) -> usize {
    if space == '\t' { 4 } else { 1 }
}

fn indent_of(line: &str) -> usize {
    line.chars().take_while(|c| c.is_whitespace()).map(columns).sum()
}

/// `line` with at most `indent` columns of the space it begins with taken off.
fn less_indent(line: &str, indent: usize) -> &str {
    let mut left = indent;
    line.trim_start_matches(|c: char| {
        let goes = c.is_whitespace() && columns(c) <= left;
        if goes {
            left -= columns(c);
        }
        goes
    })
}

/// What comes at `indent` is no part of the lists whose marks are as far in or further: `lists`
/// is those it is in.
fn back_to(lists: &mut Vec<usize>, indent: usize) {
    while lists.last().is_some_and(|last| *last >= indent) {
        lists.pop();
    }
}

/// `raw` in pieces.
pub fn pieces(raw: &str) -> Vec<Piece> {
    let mut out: Vec<Piece> = Vec::new();
    // (What is being gathered: its words as typed, its depth, and its mark where it is an item.)
    let mut open: Option<(String, usize, Option<Option<String>>)> = None;
    // (The indents of the lists the last item is in.)
    let mut lists: Vec<usize> = Vec::new();
    let close = |open: &mut Option<(String, usize, Option<Option<String>>)>, out: &mut Vec<Piece>| {
        if let Some((words, depth, item)) = open.take() {
            out.push(Piece { words: words.trim_end().to_owned(), depth, item, code: false });
        }
    };
    let mut lines = raw.lines();
    while let Some(line) = lines.next() {
        let (text, indent) = (line.trim(), indent_of(line));
        if text.is_empty() {
            close(&mut open, &mut out);
            continue;
        }
        if let Some(fence) = fence_at(line) {
            close(&mut open, &mut out);
            // (Of the item it is further in than the mark of, as words are.)
            back_to(&mut lists, indent);
            let mut code = String::new();
            for line in lines.by_ref() {
                if fence_at(line).is_some_and(|f| f.starts_with(fence)) && line.trim().trim_matches(['`', '~']).is_empty() {
                    break;
                }
                // (Less the indent its fence has, as in a list.)
                code.push_str(&less_indent(line, indent).replace('\t', "    "));
                code.push('\n');
            }
            out.push(Piece { words: code.trim_end().to_owned(), depth: lists.len(), item: None, code: true });
            continue;
        }
        if let Some((number, words)) = item_at(text) {
            close(&mut open, &mut out);
            while lists.last().is_some_and(|last| *last > indent) {
                lists.pop();
            }
            if lists.last().is_none_or(|last| *last < indent) && lists.len() < DEEPEST {
                lists.push(indent);
            }
            open = Some((words.to_owned(), lists.len().max(1), Some(number)));
            continue;
        }
        match &mut open {
            // (An item's words go on where the next line is further in than its mark.)
            Some((words, _, Some(_))) if lists.last().is_some_and(|last| indent > *last) => {
                words.push(' ');
                words.push_str(text);
            }
            Some((words, _, None)) => {
                words.push('\n');
                words.push_str(line.trim_end());
            }
            _ => {
                close(&mut open, &mut out);
                back_to(&mut lists, indent);
                open = Some((if lists.is_empty() { line.trim_end().to_owned() } else { text.to_owned() }, lists.len(), None));
            }
        }
    }
    close(&mut open, &mut out);
    out
}

/// `pieces` on one line: " · " between two, unless the first ends in punctuation of its own.
/// A line that wraps inside a piece goes on.
pub fn on_one_line<T: AsRef<str>>(pieces: impl IntoIterator<Item = T>) -> String {
    let mut out = String::new();
    for piece in pieces {
        let words = piece.as_ref().split_whitespace().collect::<Vec<_>>().join(" ");
        if !out.is_empty() && !words.is_empty() {
            out.push_str(if ends_in_punctuation(&out) { " " } else { " · " });
        }
        out.push_str(&words);
    }
    out
}

/// Whether `words` end in punctuation, looking past a closing quote, bracket or mark of markup.
fn ends_in_punctuation(words: &str) -> bool {
    let closing = ['"', '\'', '”', '’', '»', '›', '」', '』', ')', ']', '}', '）', '】', '`', '*', '_'];
    words.trim_end_matches(closing).ends_with(['.', '!', '?', ':', ';', ',', '…', '。', '！', '？', '：', '；', '，', '、', '।'])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code_of(raw: &str) -> String {
        pieces(raw).into_iter().find(|p| p.code).unwrap().words
    }

    fn line_of(raw: &str) -> String {
        on_one_line(pieces(raw).iter().map(|p| &p.words))
    }

    /// Code in a list is drawn without the indent its fence has, whatever spaces that is made
    /// of. (Fault: the app ended at a message whose code began with a space of more than one
    /// byte, as words copied from a web page do.)
    #[test]
    fn code_in_a_list_may_begin_with_any_space() {
        let raw = "- Run:\n  ```\n\u{a0}\u{a0}one\n\u{2003}two\n \u{a0} three\n\tfour\n  ```";
        assert_eq!(code_of(raw), "one\ntwo\n three\n    four");
        assert_eq!(line_of(raw), "Run: one two three four");
    }

    /// Code belongs to the item it is under, and so do words after a list in a list. (Fault:
    /// the command for a step drawn under the last of the points before it, or a whole list's
    /// end indented as if one of its items; a step's last words drawn as no part of it.)
    #[test]
    fn what_follows_a_list_in_a_list_is_the_outer_items() {
        let last_of = |raw: &str| pieces(raw).pop().map(|p| (p.words, p.depth, p.item.is_some())).unwrap();
        let steps = "- Release it:\n  - from main\n  - at six";
        for (indent, depth) in [("    ", 2), ("  ", 1), ("", 0)] {
            assert_eq!(last_of(&format!("{steps}\n{indent}```\n{indent}ship\n{indent}```")), ("ship".into(), depth, false));
            assert_eq!(last_of(&format!("{steps}\n\n{indent}Then rest.")), ("Then rest.".into(), depth, false));
        }
    }

    /// Code under a fence set in by a tab keeps the tabs of its own. (Fault: Python with every
    /// line at the left.)
    #[test]
    fn code_under_a_tab_keeps_its_own_tabs() {
        assert_eq!(code_of("-\tRun:\n\t```\n\tif ready:\n\t\tship()\n\t```"), "if ready:\n    ship()");
    }

    /// On one line, a list's items stay apart, and nothing parts the words of one piece.
    /// (Fault: "the refund dialog the receipt email the help page", a broken sentence.)
    #[test]
    fn a_list_on_one_line_keeps_its_items_apart() {
        let list = "Three places say\notherwise:\n\n- the refund dialog\n- the receipt\n  email\n- the help page\n\nI’ve changed the first two.";
        assert_eq!(line_of(list), "Three places say otherwise: the refund dialog · the receipt email · the help page · I’ve changed the first two.");
        assert_eq!(line_of("1. Say “It is done.”\n2. Stop (for now!)\n3. **Wait**\n\n```\nmake\nmake test\n```"), "Say “It is done.” Stop (for now!) **Wait** · make make test");
    }
}

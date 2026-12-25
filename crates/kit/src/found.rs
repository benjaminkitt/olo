//! What Find looks for, marked behind the words themselves wherever a view draws them.
//!
//! A view with a find bar over it ([`find_bar`](crate::widgets::find_bar)) builds what holds
//! a match inside [`marking`]. The kit's words built there keep what is looked for and mark
//! it as they are drawn, in the kit's find highlight and its ink ([`style::find_mark`]): a
//! [`StringView`](crate::widgets::StringView), a [`LinkText`](crate::widgets::LinkText), the
//! label of a [`PaneSwitch`](crate::widgets::PaneSwitch), a [`BBox`](crate::widgets::BBox) or a
//! wrapped [`CheckBox`](crate::widgets::CheckBox). A list's cell painter wraps its drawing in
//! [`marking`] itself. Nothing is laid out again: a mark is drawn under words that stay where
//! they are. Agent Armada's Find in Pins draws its marks this way.

use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;

use olo_interface::TextRun;

use crate::style;

/// Words looked for, and whether what is drawn holds the match Find is on (marked more
/// strongly than the others).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Found {
    words: Rc<[String]>,
    pub current: bool,
}

thread_local! {
    static NOW: RefCell<Option<Found>> = const { RefCell::new(None) };
}

/// Does `draw` with `found` marked in the words it builds or paints (None: nothing marked),
/// and what was marked before it marked again after. Calls nest: a part with no match in one
/// that has one is drawn with None.
pub fn marking<R>(found: Option<Found>, draw: impl FnOnce() -> R) -> R {
    /// (Put back however `draw` ends.)
    struct Back(Option<Found>);
    impl Drop for Back {
        fn drop(&mut self) {
            NOW.set(self.0.take());
        }
    }
    let _back = Back(NOW.replace(found));
    draw()
}

/// What is marked in the words being built or painted now.
pub fn now() -> Option<Found> {
    NOW.with_borrow(Clone::clone)
}

impl Found {
    /// `words`, each marked wherever it is, in capitals or not.
    pub fn new<'a>(words: impl IntoIterator<Item = &'a str>, current: bool) -> Found {
        Found { words: words.into_iter().map(str::to_lowercase).filter(|w| !w.is_empty()).collect(), current }
    }

    /// Where the words are in `text`: bytes, in order, none over another.
    pub fn ranges(&self, text: &str) -> Vec<Range<usize>> {
        // (Lowercase may take another number of bytes than the capital: each lowercase byte
        // keeps the bytes of the character it came from.)
        let lower = text.to_lowercase();
        let mut from: Vec<Range<usize>> = Vec::with_capacity(lower.len());
        for (at, c) in text.char_indices() {
            let len: usize = c.to_lowercase().map(char::len_utf8).sum();
            from.resize(from.len() + len, at..at + c.len_utf8());
        }
        let mut found: Vec<Range<usize>> = self.words.iter().flat_map(|w| lower.match_indices(w.as_str()).map(|(at, _)| from[at].start..from[at + w.len() - 1].end).collect::<Vec<_>>()).collect();
        found.sort_by_key(|r| (r.start, r.end));
        let mut apart: Vec<Range<usize>> = Vec::with_capacity(found.len());
        for r in found {
            match apart.last_mut() {
                Some(last) if r.start <= last.end => last.end = last.end.max(r.end),
                _ => apart.push(r),
            }
        }
        apart
    }

    /// `runs`, a paragraph's `text`, with the find highlight behind each match and its words
    /// in the ink that reads on it.
    pub(crate) fn behind(&self, text: &str, runs: Vec<TextRun>) -> Vec<TextRun> {
        self.behind_at(&self.ranges(text), runs)
    }

    /// `runs` with `ranges` of their words marked so.
    pub(crate) fn behind_at(&self, ranges: &[Range<usize>], runs: Vec<TextRun>) -> Vec<TextRun> {
        let p = crate::theme::palette();
        let (fill, ink) = style::find_mark(&p, self.current);
        let (fill, ink) = (style::c(fill), style::c(ink));
        crate::widgets::text_view::marked(runs, ranges, |r| {
            r.background_color = Some(fill);
            r.color = ink;
        })
    }

    /// Whether a word looked for is in `address` and nowhere in `text`, the words it is a
    /// link in: the link is what holds the match, and its words are marked for it.
    pub(crate) fn only_in(&self, address: &str, text: &str) -> bool {
        let (address, text) = (address.to_lowercase(), text.to_lowercase());
        self.words.iter().any(|w| address.contains(w.as_str()) && !text.contains(w.as_str()))
    }
}

#[cfg(test)]
mod tests {
    use super::Found;

    /// The words marked are those typed, whatever their capitals, and never a slice through
    /// a character. "İ" is two bytes and its lowercase three: counted by the lowercase, every
    /// mark after it stood a byte late, and one that ended in a letter's middle stopped the
    /// window. Overlapping words ("tax", "ax s") are one mark.
    #[test]
    fn marks_fall_on_the_words_as_written() {
        let marks = |words: &[&str], text: &str| -> Vec<String> { Found::new(words.iter().copied(), false).ranges(text).into_iter().map(|r| text[r].to_owned()).collect() };
        assert_eq!(marks(&["tax"], "Tax service: the TAX limit"), ["Tax", "TAX"]);
        assert_eq!(marks(&["ödeme"], "İstanbul ÖDEME servisi"), ["ÖDEME"]);
        assert_eq!(marks(&["i"], "İ"), ["İ"]);
        assert_eq!(marks(&["ΟΔΟΣ"], "Η ΟΔΟΣ"), ["ΟΔΟΣ"], "a capital sigma at a word's end");
        assert_eq!(marks(&["tax", "ax s"], "tax service"), ["tax s"]);
        assert!(marks(&["gift"], "tax service").is_empty());
    }

    /// A marked word reads (4.5 to 1) on its mark, on every ground words stand on, in every
    /// look, light and dark, whether Find is on it or not. (Fault: the words kept their own
    /// ink, and in the dark a quiet word or a link was lost on the orange of the match Find
    /// was on.)
    #[test]
    fn a_marked_word_reads_in_every_look() {
        use olo_theme::{ThemeMode, contrast, mix};
        let mut faults = Vec::new();
        for theme in olo_theme::looks::THEMES {
            for mode in [ThemeMode::Light, ThemeMode::Dark] {
                let p = olo_theme::looks::palette(theme.id, mode);
                for (on, ground) in [("a panel", p.panel_background), ("a document", p.document_background), ("a list", p.list_background)] {
                    for current in [true, false] {
                        let ([r, g, b, a], ink) = crate::style::find_mark(&p, current);
                        let reads = contrast(ink, mix(ground, [r, g, b, 255], f32::from(a) / 255.0));
                        if reads < 4.5 {
                            faults.push(format!("{} {mode:?}, {on}, {}: {reads:.2}", theme.id, if current { "the match Find is on" } else { "another match" }));
                        }
                    }
                }
            }
        }
        assert!(faults.is_empty(), "{}", faults.join("\n"));
    }
}

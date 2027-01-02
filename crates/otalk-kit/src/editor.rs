//! Olo's paragraph editor keeps layout, selection and scrolling here.
//! The app sees one text change per edit, including undo and redo.

use std::ops::Range;

use olo_kit::{
    Cx, Element, FontWeight, ParentElement as _, SharedString, Styled as _, View, canvas,
    code::Class,
    editor::{self, Document, Edit, Editor, EditorHost, Options, Span},
    px, style, theme,
    undo::{History, Purpose},
    widgets::SCROLL_BAR,
};

pub(crate) struct Edited;

struct Replace {
    range: Range<usize>,
    text: String,
    select: Range<usize>,
}

struct Buffer {
    text: String,
    history: History<Replace>,
    changes: Vec<Replace>,
    size: f32,
    source: bool,
    syntax: bool,
}

impl Buffer {
    fn splice(&mut self, range: Range<usize>, text: &str, select: Range<usize>) -> Replace {
        let before = self.text[range.clone()].to_owned();
        self.text.replace_range(range.clone(), text);
        Replace { range: range.start..range.start + text.len(), text: before, select }
    }
}

impl Document for Buffer {
    fn text(&self) -> &str {
        &self.text
    }

    fn spans(&mut self, range: Range<usize>, out: &mut Vec<Span>) {
        let font = if self.source { style::mono_font } else { style::ui_font };
        let line = &self.text[range];
        let plain = |len| Span::new(len, font(FontWeight::NORMAL), self.size);
        // Tokenize the paragraph being laid out. A partial line or an
        // unusually long one stays readable while the author edits it.
        if self.syntax
            && line.len() <= 4096
            && let Ok(tokens) = otalk_lang::lex::lex(line)
        {
            use otalk_lang::lex::Tok;
            let palette = theme::palette();
            let mut at = 0;
            for token in tokens {
                let class = match token.tok {
                    Tok::Name(word)
                        if matches!(
                            word.as_ref(),
                            "app"
                                | "state"
                                | "fn"
                                | "action"
                                | "view"
                                | "on"
                                | "let"
                                | "var"
                                | "if"
                                | "else"
                                | "for"
                                | "line"
                                | "lines"
                                | "return"
                                | "match"
                                | "setting"
                                | "keep"
                                | "needs"
                                | "check"
                                | "kind"
                                | "record"
                                | "offer"
                                | "lens"
                                | "because"
                                | "in"
                        ) =>
                    {
                        Class::Keyword
                    }
                    Tok::Name(word) if word.starts_with(char::is_uppercase) => Class::Type,
                    Tok::Text(_) => Class::String,
                    Tok::Int(_) | Tok::Num(_) | Tok::Color(_) | Tok::Time(_) => Class::Number,
                    Tok::Doc(_) => Class::Comment,
                    _ => continue,
                };
                let start = token.at.start as usize;
                if start > at {
                    out.push(plain(start - at));
                }
                at = token.at.end as usize;
                out.push(Span { color: Some(style::c(palette.syntax(class))), ..plain(at - start) });
            }
            if at < line.len() || line.is_empty() {
                let mut tail = plain(line.len() - at);
                if line[at..].trim_start().starts_with("//") {
                    tail.color = Some(style::c(palette.syntax(Class::Comment)));
                }
                out.push(tail);
            }
        } else {
            out.push(plain(line.len()));
        }
    }

    fn replace(&mut self, range: Range<usize>, text: &str, selection: Range<usize>) {
        let change = self.splice(range, text, selection);
        self.changes.push(change);
    }
}

impl Buffer {
    fn remember(&mut self, change: Replace) {
        let typing = change.text.is_empty() && !change.range.is_empty() && self.text.get(change.range.clone()).is_some_and(|t| !t.contains(char::is_whitespace));
        if typing && self.history.next_undo().is_none_or(|last| last.change.range.end == change.range.start && last.change.text.is_empty()) {
            self.history.done_merging("type", "", change, |last, next| last.range.end = next.range.end);
        } else {
            self.history.done("", change);
        }
    }
}

pub(crate) struct Page {
    editor: Editor,
    buffer: Buffer,
    pub(crate) editable: bool,
    preedit: Option<Replace>,
    name: String,
    hint: String,
}

impl Page {
    pub(crate) fn new(text: String, size: f32, source: bool, editable: bool) -> Self {
        let mut editor = Editor::new();
        editor.reset(&text);
        Self { editor, buffer: Buffer { text, size, history: History::default(), source, syntax: source, changes: vec![] }, editable, preedit: None, name: String::new(), hint: String::new() }
    }

    pub(crate) fn named(mut self, name: &str) -> Self {
        self.name = name.to_owned();
        self.editor.set_name(self.name.clone());
        self
    }

    pub(crate) fn labels(&mut self, name: &str, hint: &str, cx: &mut Cx<Self>) {
        if self.hint != hint {
            hint.clone_into(&mut self.hint);
            cx.invalidate();
        }
        if self.name != name {
            name.clone_into(&mut self.name);
            self.editor.set_name(self.name.clone());
            cx.invalidate();
        }
    }

    pub(crate) fn text(&self) -> &str {
        &self.buffer.text
    }

    pub(crate) fn syntax(&mut self, on: bool, cx: &mut Cx<Self>) {
        if self.buffer.syntax != on {
            self.buffer.syntax = on;
            self.editor.relayout();
            cx.invalidate();
        }
    }

    pub(crate) fn set(&mut self, text: &str, size: f32, editable: bool, cx: &mut Cx<Self>) {
        if self.text() != text {
            self.editor.changed(&self.buffer.text, text);
            text.clone_into(&mut self.buffer.text);
            self.buffer.history.clear();
            self.preedit = None;
            cx.invalidate();
        }
        self.configure(size, editable, cx);
    }

    pub(crate) fn configure(&mut self, size: f32, editable: bool, cx: &mut Cx<Self>) {
        let resized = size != self.buffer.size;
        if resized {
            self.buffer.size = size;
            self.editor.relayout();
        }
        if resized || self.editable != editable {
            self.editable = editable;
            cx.invalidate();
        }
    }

    pub(crate) fn select(&mut self, range: Range<usize>, view: Option<(usize, f32)>, cx: &mut Cx<Self>) {
        self.editor.select(&self.buffer.text, range);
        if let Some(at) = view {
            self.editor.set_view(&self.buffer.text, at);
        }
        cx.invalidate();
    }

    pub(crate) fn selection(&self) -> Range<usize> {
        self.editor.selection()
    }

    pub(crate) fn is_dragging(&self) -> bool {
        self.editor.is_dragging()
    }

    pub(crate) fn cancel_drag(&mut self, cx: &mut Cx<Self>) {
        self.editor.cancel_drag();
        cx.invalidate();
    }

    pub(crate) fn position(&self) -> (usize, f32) {
        self.editor.view()
    }

    pub(crate) fn composing(&self) -> bool {
        self.editor.is_composing()
    }

    // Once this page becomes read-only, the input method cannot
    // deliver DeleteMarked. Restore the original selection here.
    pub(crate) fn cancel_composition(&mut self, cx: &mut Cx<Self>) {
        if let Some(Replace { range, text, select }) = self.preedit.take() {
            self.buffer.splice(range.clone(), &text, select.clone());
            self.editor.replaced(&self.buffer.text, range, text.len());
            self.select(select, None, cx);
        }
    }

    pub(crate) fn can_undo(&self) -> bool {
        self.editable && self.buffer.history.can_undo()
    }

    pub(crate) fn can_redo(&self) -> bool {
        self.editable && self.buffer.history.can_redo()
    }

    fn reverse(&mut self, redo: bool, cx: &mut Cx<Self>) {
        let h = &mut self.buffer.history;
        let (step, purpose) = if redo { (h.take_redo(), Purpose::Redo) } else { (h.take_undo(), Purpose::Undo) };
        let Some(step) = step else { return };
        let Replace { range, text, select } = step.change;
        let inverse = self.buffer.splice(range.clone(), &text, self.editor.selection());
        self.editor.replaced(&self.buffer.text, range, text.len());
        self.buffer.history.record(purpose, "", inverse);
        self.select(select, None, cx);
        self.edited(0, cx);
    }
}

impl View for Page {
    type Message = ();

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let options = Options { editable: self.editable, background: Some(theme::palette().document_background), line_numbers: self.buffer.source.then_some(style::SMALL_SIZE), ..Options::default() };
        let (x, y) = options.margin;
        let editor = editor::view(self, 0, options, cx);
        // The field usually has the keyboard already when its window opens.
        // The hint stays until there are words, or nobody would see it.
        if !self.text().is_empty() || self.hint.is_empty() || self.composing() {
            return editor;
        }
        let palette = theme::palette();
        let ink = style::secondary_on(&palette, palette.document_background);
        let (text, size) = (SharedString::from(self.hint.clone()), self.buffer.size);
        let key = style::key((&text, size.to_bits(), style::ink_key(Some(ink))));
        let hint = canvas(move |g, b| {
            let baseline = style::snap_coord(g, b.top() + px(size * style::ASCENT));
            style::label_on_baseline_fit(g, b.left(), baseline, style::Align::Left, text.clone(), size, style::ui_font(FontWeight::NORMAL), ink, b.size.width);
        })
        .paint_key(key);
        // It stands where the words will, so it starts inside the scroll
        // view's frame and ends before the bar.
        let frame = style::line_pixels(cx.scale_factor()) * 2. / cx.scale_factor();
        editor.relative().child(hint.absolute().left(px(x + frame)).top(px(y + frame)).right(px(x + frame + SCROLL_BAR)).h(px(style::line_row(size))))
    }

    fn command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        match command {
            "undo" | "redo" if self.editable && !self.composing() => self.reverse(command == "redo", cx),
            "cut" if self.editable => editor::edit(self, 0, Edit::Cut, cx),
            "copy" => editor::edit(self, 0, Edit::Copy, cx),
            "paste" if self.editable => editor::edit(self, 0, Edit::Paste, cx),
            "select-all" => editor::edit(self, 0, Edit::SelectAll, cx),
            _ => return false,
        }
        true
    }
}

impl EditorHost for Page {
    fn editor(&mut self, _: usize, cx: &mut Cx<Self>, f: &mut dyn FnMut(&mut Editor, &mut dyn Document, &mut Cx<Self>)) {
        let marked = self.composing();
        f(&mut self.editor, &mut self.buffer, cx);
        if !marked && self.buffer.changes.is_empty() {
            return;
        }
        if self.composing() {
            if let Some(last) = self.buffer.changes.pop() {
                if let Some(change) = &mut self.preedit {
                    change.range = last.range;
                } else {
                    self.preedit = Some(last);
                }
            }
        } else if let Some(mut change) = self.preedit.take() {
            // The entire composition belongs to one undo step. A cancelled
            // composition puts back the original selection with no callback.
            if let Some(last) = self.buffer.changes.pop() {
                change.range = last.range;
                if change.range.is_empty() {
                    let old = change.range;
                    self.buffer.splice(old.clone(), &change.text, change.select.clone());
                    self.editor.replaced(&self.buffer.text, old, change.text.len());
                    self.select(change.select, None, cx);
                    cx.emit(olo_kit::widgets::text_field::CompositionCancelled);
                } else {
                    self.buffer.history.done("", change);
                }
            } else {
                self.buffer.history.done("", change);
                self.edited(0, cx);
            }
        }
        for change in std::mem::take(&mut self.buffer.changes) {
            self.buffer.remember(change);
        }
    }

    fn editor_shown(&self, _: usize) -> Option<(&Editor, &str)> {
        Some((&self.editor, &self.buffer.text))
    }

    fn edited(&mut self, _: usize, cx: &mut Cx<Self>) {
        cx.emit(Edited);
        cx.invalidate();
    }
}

//! The pages of Ask for a Change. `changes.rs` decides which one shows and
//! does what its buttons say. They share one frame: the steps of the job on
//! a line, one place that says how it stands and what comes next, the main
//! part, and the buttons.

use olo_kit::{
    ClickEvent, Cx, Element, InteractiveElement as _, IntoElement as _, KeyDownEvent, Menu, ParentElement as _, SharedString, Styled as _, View as _, div, en, metrics as m, point, px, style, tr,
    widgets::{Button, StepState, Steps, StringView, inline_error, inline_warning},
};

use super::{
    Author, Msg,
    changes::{Busy, Mode, Trouble},
};
use crate::{
    agent::{self, Progress},
    comparison,
    working::{self, Act, Asked, flat, titled, well},
};

/// What a window of some size has room for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Fit {
    /// A source editor can be lower than these pages need. They do without
    /// the line of steps, and a draft has only its details. A draft whose
    /// cautions leave no room to try it has only its details too.
    Low,
    /// The draft gets the room, and Details has what changed.
    Small,
    /// What changed stays in view beside the draft.
    Roomy,
}

impl Fit {
    /// The header and the buttons can each take two lines in a narrow window.
    /// Under 345 points a draft would then have less than 84 points, which
    /// cuts even the small counter of the tests.
    fn of(width: f32, height: f32) -> Self {
        if height < 345.0 {
            Fit::Low
        } else if width >= 520.0 && height >= 480.0 {
            Fit::Roomy
        } else {
            Fit::Small
        }
    }
}

/// How much of what changed stays beside the draft.
const SUMMARY_LINES: usize = 3;

/// The draft's page has both versions of the app, then the details.
const DETAILS: usize = 2;

impl Author {
    pub(super) fn request_page(&self, cx: &mut Cx<Self>) -> Element {
        let window = cx.viewport_size();
        let (width, height) = (f32::from(window.width), f32::from(window.height));
        let room = width - 2.0 * m::WINDOW_INSET;
        let fit = Fit::of(width, height);
        let parts = match self.changes.mode {
            Mode::Hidden | Mode::Opening => Vec::new(),
            Mode::Form | Mode::Revise => self.form(cx),
            Mode::Asked => self.asked(room, cx),
            Mode::Draft => self.draft_page(self.draft_fit(width, height), room, cx),
            Mode::On | Mode::Off => self.completed_page(room, cx),
        };
        let (now, stand) = self.steps(cx);
        let names = [en!("Describe the change"), en!("Claude Code writes a draft"), en!("Review the draft")];
        let steps = (fit != Fit::Low).then(|| Steps::new(names.into_iter().zip(stand), now, width));
        let page = div().flex_1().min_h_0().flex().flex_col().p(px(m::WINDOW_INSET)).gap(px(m::SPACING)).children(parts);
        let page = div().flex_1().min_h_0().flex().flex_col().children(steps).child(page);
        if self.changes.field().is_some() {
            page.capture_key_down(cx.listener(|a: &mut Author, event: &KeyDownEvent, cx| a.form_key(event, cx)))
        } else {
            page.on_window_key_down(cx.listener(|a: &mut Author, event: &KeyDownEvent, cx| a.page_key(event, cx)))
        }
    }

    /// What the page of a draft has room for. Its cautions are never cut, so
    /// the draft has only the height that they leave.
    fn draft_fit(&self, width: f32, height: f32) -> Fit {
        let cautions = &self.changes.details.cautions;
        // Each has a mark before its words.
        let room = width - 2.0 * m::WINDOW_INSET - m::CONTROL_HEIGHT;
        let lines: usize = cautions.iter().map(|words| StringView::new(words.clone()).lines_at(room)).sum();
        let taken = lines as f32 * style::PLAIN_SIZE * style::LINE_HEIGHT + cautions.len() as f32 * m::TIGHT;
        if Fit::of(width, height - taken) == Fit::Low { Fit::Low } else { Fit::of(width, height) }
    }

    /// The step the job is at, and how each of them stands.
    fn steps(&self, cx: &Cx<Self>) -> (usize, [StepState; 3]) {
        use StepState::{Done, Later, Stopped, Working, Yours};
        match (self.changes.mode, &self.changes.trouble) {
            (Mode::Hidden | Mode::Opening, _) => (0, [Later; 3]),
            (Mode::Form, _) => (0, [Yours, Later, Later]),
            (Mode::Asked, _) => match self.changes.work.state(cx).progress {
                // Nobody was asked yet.
                Progress::Saved => (0, [Yours, Later, Later]),
                progress => (1, [Done, working::mark(progress), Later]),
            },
            (Mode::Draft, Some(Trouble::Refused(_) | Trouble::Failed(_))) => (2, [Done, Done, Stopped]),
            (Mode::Draft, Some(_)) => (1, [Done, Stopped, Later]),
            (Mode::Draft | Mode::Revise, _) => (2, [Done, Done, if self.changes.busy == Some(Busy::Accepting) { Working } else { Yours }]),
            (Mode::On | Mode::Off, _) => (2, [Done; 3]),
        }
    }

    fn header(&self, stopped: bool, title: impl Into<SharedString>, said: impl Into<SharedString>) -> Element {
        working::header(stopped, &self.changes.icon, title, said)
    }

    /// A button for a command of the request, dimmed while it does nothing.
    fn act(&self, label: &'static str, command: &'static str, cx: &Cx<Self>) -> Button {
        Button::new(label).id(command).enabled(self.offers(command, cx)).on_click(cx.msg_with(move |_| Msg::Command(command)))
    }

    /// What the person asked for, with the rule it was asked from.
    fn asked_for(&self) -> (SharedString, String) {
        let question = self.work.question.as_ref();
        let rule = question.and_then(|question| question.request.rule.as_ref());
        let title = rule.map_or_else(|| tr!("Your request").to_owned(), |rule| tr!("Request for {}", rule));
        (title.into(), question.map(|question| question.words()).unwrap_or_default())
    }

    /// What should change, or what should be different about the draft.
    fn form(&self, cx: &mut Cx<Self>) -> Vec<Element> {
        let (changes, name) = (&self.changes, self.name());
        let revise = changes.mode == Mode::Revise;
        let header = if revise {
            self.header(false, en!("What should be different?"), tr!("Claude Code changes its draft and sends you a new one. {} stays as it is.", name))
        } else {
            self.header(false, tr!("What should change in {}?", name), tr!("Claude Code writes a draft for you to try. {} stays as it is until you accept the draft.", name))
        };
        let rule = self.work.question.as_ref().and_then(|question| question.request.rule.as_ref()).filter(|_| !revise);
        let field = div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap(px(m::TIGHT))
            .children(rule.map(|rule| StringView::new(tr!("Request for {}", rule)).cut(true)))
            .child(div().flex_1().min_h_0().children(changes.field()));
        let note = match &changes.note {
            Some(note) => inline_error(note.clone()),
            None if revise => div(),
            None => StringView::new("Your records and notes stay out of the request.").size(style::DETAIL_SIZE).dim(true).wrap(true).into_element(),
        };
        let back = revise.then(|| self.act(en!("Back"), "back-to-draft", cx));
        let ask = self.act(en!("Ask Claude Code"), "ask-claude", cx).default(true);
        let row = div().w_full().flex().items_center().flex_shrink_0().gap(px(m::SPACING));
        vec![header, field, row.child(div().flex_1().min_w_0().child(note)).children(back).child(ask)]
    }

    /// Claude Code has the request, or can have it.
    fn asked(&self, room: f32, cx: &mut Cx<Self>) -> Vec<Element> {
        let work = &self.changes.work;
        let header = work.header(&self.changes.icon, self.name(), cx);
        let (title, words) = self.asked_for();
        let main = work.body(Asked { title, words: &words }, |a: &mut Author| &mut a.changes.work, cx);
        let button = |act: Act, default: bool| {
            let command = act.command();
            work.button(act, default, self.offers(command, cx), cx).on_click(cx.msg_with(move |_| Msg::Command(command)))
        };
        let acts = work.acts(cx);
        let right = acts.right.map(|(act, default)| button(act, default));
        let buttons = working::buttons(vec![button(acts.left, false)], right.into_iter().collect(), room);
        vec![header, main, buttons]
    }

    /// The draft to try, or why there is none.
    fn draft_page(&self, fit: Fit, room: f32, cx: &mut Cx<Self>) -> Vec<Element> {
        let (changes, name) = (&self.changes, self.name());
        let page = |main: Element| div().flex_1().min_h_0().child(main);
        let header = match &changes.trouble {
            Some(Trouble::Checks) => self.header(true, en!("The draft didn’t pass its checks"), tr!("Ask again for a draft that passes. {} stays as it is.", name)),
            Some(Trouble::Unreadable(reason)) => self.header(true, en!("Your draft couldn’t be opened"), reason.clone()),
            Some(Trouble::Stale) => self.header(true, tr!("{} changed after this draft was written", name), tr!("Ask again for a draft that fits {} as it is now.", name)),
            Some(Trouble::Refused(reason) | Trouble::Failed(reason)) => self.header(true, en!("Your change couldn’t be turned on"), reason.clone()),
            None => {
                let said = match changes.busy {
                    Some(Busy::Accepting) => tr!("Turning on your change…").to_owned(),
                    Some(Busy::Reading) => tr!("OTalk is checking it before you try it.").to_owned(),
                    _ if changes.newer => tr!("Claude Code sent a newer draft. {} stays as it is until you accept it.", name),
                    _ if changes.problem.is_some() => tr!("{} can’t run here with example data. It stays as it is until you accept the draft.", name),
                    _ => match fit {
                        Fit::Low => tr!("Make this window taller to try the draft. {} stays as it is until you accept it.", name),
                        Fit::Small => tr!("{} stays as it is until you accept the draft.", name),
                        Fit::Roomy => tr!("Try it below with example data. {} stays as it is until you accept the draft.", name),
                    },
                };
                self.header(false, en!("Your draft is ready"), said)
            }
        };
        if let Some(Trouble::Checks | Trouble::Unreadable(_) | Trouble::Stale | Trouble::Failed(_)) = changes.trouble {
            let sections = if changes.details.is_empty() {
                let (title, words) = self.asked_for();
                vec![titled(title, StringView::new(words).wrap(true))]
            } else {
                changes.details.elements(matches!(changes.trouble, Some(Trouble::Failed(_))), None)
            };
            let again = self.act(Act::AskAgain.label(), "ask-again", cx).default(true);
            let buttons = working::buttons(vec![self.act(en!("Edit Request…"), "edit-request", cx)], vec![again], room);
            return vec![header, page(well(&changes.scroll, sections)), buttons];
        }
        self.note_seen(cx);
        // What changed stays in view beside the draft. Details has all of it
        // where that place is too small.
        let summary = Some(flat(&changes.details.summary)).filter(|words| fit == Fit::Roomy && !words.is_empty()).map(StringView::new);
        let whole = summary.as_ref().is_some_and(|words| words.lines_at(room) <= SUMMARY_LINES);
        let summary = summary.map(|words| words.lines(SUMMARY_LINES).into_element());
        let notes: Vec<_> = summary.into_iter().chain(changes.details.cautions.iter().map(|caution| inline_warning(caution.clone()))).collect();
        let notes = (!notes.is_empty()).then(|| div().w_full().flex().flex_col().flex_shrink_0().gap(px(m::TIGHT)).children(notes));
        // A low window has the cautions first among the details.
        let (notes, first) = if fit == Fit::Low { (None, notes) } else { (notes, None) };
        let details = || page(well(&changes.scroll, first.into_iter().chain(changes.details.elements(!whole, changes.problem.as_deref()))));
        let main = match changes.comparison.as_ref().filter(|_| fit != Fit::Low && changes.problem.is_none()) {
            Some(comparison) => {
                let names = [en!("Now"), en!("With the Change"), en!("Details")];
                let (tabs, left) = comparison::parts("draft-part", &names, changes.part, room, cx.msg_with(|part: &usize| Msg::Part(*part)));
                let (menu, shown) = if changes.part == DETAILS {
                    (None, details())
                } else {
                    let (id, part) = (changes.read.clone().unwrap_or_default(), changes.part);
                    (comparison.commands(part, "draft-commands", left, cx), comparison.body(part, move || Msg::Sample(id, part), cx))
                };
                let row = div().w_full().flex().items_center().flex_shrink_0().gap(px(m::SPACING)).child(tabs).children(menu);
                div().flex_1().min_h_0().flex().flex_col().gap(px(m::TIGHT)).child(row).child(shown)
            }
            None => details(),
        };
        let left = vec![self.act(en!("Decline…"), "decline-draft", cx), self.act(en!("Ask for Changes…"), "ask-for-changes", cx)];
        let mut parts = vec![header];
        parts.extend(notes);
        parts.extend([main, working::buttons(left, vec![self.accept_button(cx)], room)]);
        parts
    }

    /// Accept is never the default. A draft can arrive while the person
    /// presses Return for something else. It is in no menu either, so only a
    /// click or a key on this button accepts the draft that is on the page.
    fn accept_button(&self, cx: &Cx<Self>) -> Button {
        let id = self.reviewed().filter(|_| self.can_accept()).map(str::to_owned);
        Button::new("Accept").id("accept-draft").enabled(id.is_some()).on_click(cx.listener(move |a: &mut Author, _: &ClickEvent, cx| {
            if let Some(id) = &id {
                a.accept_review(id, cx);
            }
        }))
    }

    /// The change is on, or off again.
    fn completed_page(&self, room: f32, cx: &mut Cx<Self>) -> Vec<Element> {
        let changes = &self.changes;
        let Some(completed) = &changes.completed else { return Vec::new() };
        let header = if completed.off {
            self.header(false, en!("Your change is off"), tr!("{} is as it was before.", self.name()))
        } else {
            let said = if changes.busy == Some(Busy::Undoing) {
                tr!("Turning off your change…").to_owned()
            } else if completed.layered {
                tr!("To turn it off later, right-click the app’s title tab and choose “{}”.", tr!("Manage Layers…"))
            } else {
                tr!("To go back later, right-click the app’s title tab and choose “{}”. Then choose “{}” in the {} menu.", tr!("Edit Source…"), tr!("Undo Code Change"), tr!("Revision"))
            };
            self.header(false, en!("Your change is on"), said)
        };
        let (title, words) = if completed.off || completed.summary.is_empty() { (en!("Your request"), &completed.words) } else { (en!("What changed"), &completed.summary) };
        let main = div().flex_1().min_h_0().child(well(&changes.scroll, [titled(title, StringView::new(words.clone()).wrap(true))]));
        // The app asks as soon as the person goes back to it.
        let access = (completed.recheck && !completed.off).then(|| inline_warning(tr!("{} asks for access to its records again, because its code changed.", self.name())));
        let undo = (!completed.off).then(|| self.act(en!("Undo Change"), "undo-change", cx));
        let done = self.act(en!("Done"), "finish-change", cx).default(true);
        let mut parts = vec![header];
        parts.extend(access);
        parts.extend([main, working::buttons(undo.into_iter().collect(), vec![done], room)]);
        parts
    }

    /// What Escape does here.
    fn leaving(&self) -> &'static str {
        match self.changes.mode {
            Mode::Revise => "back-to-draft",
            _ if self.changes.standalone => "close",
            _ => "hide-request",
        }
    }

    /// The form hears these keys before its field does.
    fn form_key(&mut self, event: &KeyDownEvent, cx: &mut Cx<Self>) {
        let key = &event.keystroke;
        let composing = key.composing || self.changes.field().is_some_and(|field| field.read(cx).composing());
        if composing {
            return;
        }
        let mods = key.modifiers;
        let done = match key.key.as_str() {
            // The field would type it.
            "tab" if !mods.control && !mods.alt && !mods.platform => {
                cx.focus_next(mods.shift);
                true
            }
            _ if event.is_held => return,
            "enter" if mods.control && !mods.alt && !mods.shift => self.command("ask-claude", cx),
            "escape" if !mods.modified() => self.command(self.leaving(), cx),
            _ => return,
        };
        if done {
            cx.stop_propagation();
        }
    }

    /// Keys that nothing on a page took: Escape, and the keys that move
    /// through its text.
    fn page_key(&mut self, event: &KeyDownEvent, cx: &mut Cx<Self>) {
        let key = &event.keystroke;
        if key.composing || key.modifiers.modified() {
            return;
        }
        if key.key == "escape" {
            if !event.is_held && self.command(self.leaving(), cx) {
                cx.stop_propagation();
            }
            return;
        }
        let scroll = if self.changes.mode == Mode::Asked { self.changes.work.scroll() } else { &self.changes.scroll }.clone();
        let page = (f32::from(scroll.bounds().size.height) - m::LIST_ROW).max(m::LIST_ROW);
        let all = f32::from(scroll.max_offset().height);
        let by = match key.key.as_str() {
            "up" => m::LIST_ROW,
            "down" => -m::LIST_ROW,
            "pageup" => page,
            "pagedown" => -page,
            "home" => all,
            "end" => -all,
            _ => return,
        };
        scroll.scroll_by(cx, point(px(0.0), px(by)));
        cx.stop_propagation();
    }

    /// What can be done with the request, for its own window's menu and for
    /// the editor's Change menu.
    pub(super) fn request_items(&self, menu: Menu, cx: &Cx<Self>) -> Menu {
        let on = |command: &str| self.offers(command, cx);
        menu.item("Ask Claude Code", "ask-claude")
            .enabled(on("ask-claude"))
            .item(Act::AskAgain.label(), "ask-again")
            .enabled(on("ask-again"))
            .item("Edit Request…", "edit-request")
            .enabled(on("edit-request"))
            .item("Ask for Changes…", "ask-for-changes")
            .enabled(on("ask-for-changes"))
            .separator()
            .item("Stop…", "stop-request")
            .enabled(on("stop-request"))
            .item("Decline…", "decline-draft")
            .enabled(on("decline-draft"))
            .item("Undo Change", "undo-change")
            .enabled(on("undo-change"))
            .separator()
            .item("Save Without Asking", "save-request")
            .enabled(on("save-request"))
    }

    /// What can be done with Claude Code itself.
    pub(super) fn claude_menu(&self, cx: &Cx<Self>) -> Menu {
        let on = |command: &str| self.offers(command, cx);
        let shown = self.changes.mode == Mode::Asked && self.changes.work.terminal_shown(cx);
        Menu::new("Claude Code")
            .item(if shown { "Hide Terminal" } else { "Show Terminal" }, "show-terminal")
            .enabled(on("show-terminal"))
            .item(agent::rex_label(), "open-in-rex")
            .enabled(on("open-in-rex"))
            .item("Copy Prompt", "copy-prompt")
            .enabled(on("copy-prompt"))
            .separator()
            .item("Sign In…", "sign-in")
            .enabled(on("sign-in"))
            .item("Install Claude Code…", "install-claude")
            .enabled(on("install-claude"))
    }
}

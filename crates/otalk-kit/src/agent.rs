//! A local Rex terminal shared by Ask for a Change and New App. The
//! parent owns review and approval. A pane can only emit session events.

mod local;
mod memory;
mod stream;
mod terminal;

use std::{cell::Cell, path::PathBuf, rc::Rc, time::Duration};

use anyhow::{Context, Result};
use olo_kit::{
    Child, Cx, Element, ParentElement as _, ScrollHandle, Styled as _, View, div, metrics as m, px, size, style, theme,
    widgets::{Button, Column, ColumnListView, ListModel, ScrollView, Segment, SegmentedControl, SidePane, StringView, TextField, button_width, side_divider_within, text_field},
};
use olo_rex_manage::Otalk;

use self::{
    local::{Choice, Harness, Target},
    memory::Files,
    stream::Event,
    terminal::Pane,
};

/// The request owner rechecks the destination on Start. Keep its
/// locks until Rex has accepted the new tab.
pub type Launch = std::sync::Arc<dyn Fn() -> Result<(PathBuf, Vec<std::fs::File>)> + Send + Sync>;

#[derive(Clone)]
pub struct Request {
    pub launch: Launch,
    pub handoff: Otalk,
    pub profile: PathBuf,
    pub id: String,
}

const BOTH: f32 = 720.;
const MIN_TERMINAL: f32 = 400.;
const MIN_DETAIL: f32 = 280.;
const GUTTER: f32 = 16.;
const BAR: f32 = m::CONTROL_HEIGHT + 4.;
const DEFAULT_SHARE: f32 = 0.58;

struct Layout {
    width: Cell<f32>,
    share: Cell<f32>,
    resized: Cell<u64>,
    detail: Cell<bool>,
    split: SidePane,
    files: Files,
}

impl Layout {
    fn widths(&self, window: f32) -> (f32, f32) {
        let total = (window - 2. * m::SPACING).max(1.);
        if window < BOTH {
            return (total, total);
        }
        let space = total - GUTTER;
        let max = (space - MIN_DETAIL).max(MIN_TERMINAL);
        let left = if self.split.dragging() { self.split.width() } else { space * self.share.get() }.round().clamp(MIN_TERMINAL, max);
        (left, space - left)
    }

    fn show_terminal(&self) -> bool {
        self.width.get() >= BOTH || !self.detail.get()
    }
}

/// A terminal and a companion pane. Switching sides in a narrow window
/// keeps the same two children and the same Rex connection.
pub struct Workspace {
    session: Child<Session>,
    layout: Rc<Layout>,
    companion: &'static str,
}

enum Notice {
    Detach,
    Layout,
}

impl Workspace {
    pub fn new<V: View>(request: Request, companion: &'static str, on_detach: impl Fn(&mut V, &mut Cx<V>) + 'static, cx: &mut Cx<V>) -> Self {
        let viewport = cx.viewport_size();
        let (width, height) = (f32::from(viewport.width), f32::from(viewport.height));
        if width == 480. && (height == 320. || height == 432.) {
            cx.resize_window(size(px(840.), px(560.)));
        }
        let layout = Rc::new(Layout {
            width: Cell::new(width),
            share: Cell::new(DEFAULT_SHARE),
            resized: Cell::new(0),
            detail: Cell::new(false),
            split: SidePane::new(460., MIN_TERMINAL),
            files: Files::new(&request, companion),
        });
        let session = cx.new_view(|cx| Session::new(request.handoff, request.launch, layout.clone(), cx));
        let owner = Rc::downgrade(&layout);
        cx.subscribe(&session, move |v, notice: &Notice, cx| {
            if owner.upgrade().is_some() {
                if matches!(notice, Notice::Detach) {
                    on_detach(v, cx);
                }
                cx.invalidate();
            }
        });
        Self { session, layout, companion }
    }

    pub(crate) fn idle_picker<V: View>(&self, cx: &Cx<V>) -> bool {
        // A pane owns the connection from Start or Attach, before Rex
        // reports its target. Keep an edited prompt even when hidden.
        let session = self.session.read(cx);
        session.pane.is_none() && !session.editing && !session.placing && !session.opening && session.prompt.read(cx).text() == session.request.prompt.as_str()
    }

    pub fn companion_visible<V: View>(&self, cx: &Cx<V>) -> bool {
        f32::from(cx.viewport_size().width) >= BOTH || self.layout.detail.get()
    }

    pub fn companion_width<V: View>(&self, cx: &Cx<V>) -> f32 {
        self.layout.widths(f32::from(cx.viewport_size().width)).1
    }

    pub fn body<V: View>(&self, companion: Element, cx: &Cx<V>) -> Element {
        let window = f32::from(cx.viewport_size().width);
        self.layout.width.set(window);
        let (left, right) = self.layout.widths(window);
        let row = div().relative().flex().flex_1().min_h_0().min_w_0();
        if window < BOTH {
            let layout = self.layout.clone();
            let session = self.session.downgrade();
            let tabs = SegmentedControl::new("otalk-sides", [Segment::new("Terminal"), Segment::new(self.companion)], usize::from(layout.detail.get())).on_choose(cx.listener(
                move |_: &mut V, selected: &usize, cx| {
                    layout.detail.set(*selected == 1);
                    cx.blur();
                    if *selected == 0 {
                        session.send(cx, Msg::Focus);
                    }
                    cx.invalidate();
                },
            ));
            let side = if self.layout.detail.get() { companion } else { self.session.element() };
            return row.flex_col().gap(px(m::TIGHT)).child(tabs).child(div().flex().flex_col().flex_1().min_h_0().child(side));
        }
        let layout = self.layout.clone();
        // SidePane measures a drag from the shown pane width. Centre
        // the grip with a margin so the gutter never adds to the drag.
        if !layout.split.dragging() && layout.split.width() != left {
            layout.split.clone().restored(Some(left), false);
        }
        let divider = side_divider_within(
            &layout.split,
            left,
            olo_kit::words::tr("Terminal width"),
            cx.listener({
                let layout = layout.clone();
                move |_: &mut V, _, cx| {
                    if layout.split.collapsed() {
                        layout.split.set_collapsed(false);
                        layout.share.set(DEFAULT_SHARE);
                    } else {
                        let (left, right) = layout.widths(layout.width.get());
                        layout.share.set(left / (left + right));
                    }
                    let serial = layout.resized.get().wrapping_add(1);
                    layout.resized.set(serial);
                    let later = layout.clone();
                    cx.after_do(Duration::from_millis(300), move |_, _| {
                        if later.resized.get() == serial {
                            let (files, share) = (later.files.clone(), later.share.get());
                            olo_kit::app_kit::pool::run(move || files.width(share)).detach();
                        }
                    });
                    cx.invalidate();
                }
            }),
        )
        .ml(px((GUTTER - olo_kit::widgets::side_pane::GRIP) * 0.5));
        // The terminal and its companion lay out their rows independently.
        let column = |width| olo_kit::canvas(olo_kit::review::own_grid).paint_key(0).flex().flex_col().min_h_0().min_w_0().w(px(width)).overflow_hidden();
        row.flex_row().gap(px(GUTTER)).child(column(left).child(&self.session)).child(column(right).child(companion)).child(divider)
    }
}

fn run<T>(operation: impl Future<Output = Result<T>>) -> Result<T> {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    runtime.block_on(async { tokio::time::timeout(Duration::from_secs(12), operation).await.context("The local Rex server did not answer.")? })
}

#[derive(Default)]
struct Choices {
    rows: Vec<Target>,
    available: [bool; 5],
    resume: Option<Target>,
    previous: Option<Harness>,
    error: Option<String>,
}

impl Choices {
    fn load(files: &Files) -> (Self, Option<f32>) {
        let (resume, previous, ratio) = files.load();
        let mut choices = Self { resume, previous, available: Harness::ALL.map(Harness::available), ..Self::default() };
        match run(local::list()) {
            Ok(rows) => choices.rows = rows,
            Err(e) => choices.error = Some(e.to_string()),
        }
        (choices, ratio)
    }
}

enum Msg {
    Loaded(u64, Box<(Choices, Option<f32>)>),
    Focus,
    Opened(u64, Result<(), String>),
    Saved(u64, bool),
}

struct Session {
    launch: Launch,
    request: Otalk,
    layout: Rc<Layout>,
    choices: Choices,
    list: ListModel,
    loading: bool,
    serial: u64,
    pane: Option<Child<Pane>>,
    target: Option<Target>,
    harness: Option<Harness>,
    prompt: Child<TextField>,
    scroll: ScrollHandle,
    editing: bool,
    placing: bool,
    ready: bool,
    opening: bool,
    status: String,
    failed: bool,
}

impl Session {
    fn new(request: Otalk, launch: Launch, layout: Rc<Layout>, cx: &mut Cx<Self>) -> Self {
        let scroll = ScrollHandle::new();
        let prompt = text_field(cx, |f| f.name("Prompt").multiline(false).max_len(24 * 1024).scrolled_by(&scroll).with_text(request.prompt.clone()));
        let mut session = Self {
            launch,
            request,
            layout,
            choices: Choices::default(),
            list: ListModel::new(false),
            loading: false,
            serial: 0,
            pane: None,
            target: None,
            harness: None,
            prompt,
            scroll,
            editing: false,
            placing: false,
            ready: false,
            opening: false,
            status: String::new(),
            failed: false,
        };
        session.refresh(cx);
        session
    }

    fn status(&mut self, message: impl Into<String>, failed: bool, cx: &mut Cx<Self>) {
        let message = message.into();
        self.status = olo_kit::words::of_said(&message).replace(['\r', '\n'], " ");
        self.failed = failed;
        cx.invalidate();
    }

    fn refresh(&mut self, cx: &mut Cx<Self>) {
        if self.loading || self.pane.is_some() {
            return;
        }
        let paths = self.layout.files.clone();
        self.loading = true;
        self.serial += 1;
        let serial = self.serial;
        self.status("Looking for local agents…", false, cx);
        cx.work(move || Box::new(Choices::load(&paths)), move |rows| Msg::Loaded(serial, rows));
    }

    fn by_hand(&self, cx: &Cx<Self>) -> bool {
        !self.placing && !self.opening && self.layout.show_terminal() && cx.is_window_active() && !olo_kit::agent::invoking()
    }

    fn focus(&self, cx: &mut Cx<Self>) {
        if !self.layout.show_terminal() || !cx.is_window_active() {
            return;
        }
        if self.editing {
            self.prompt.focus(cx);
        } else if let Some(pane) = &self.pane {
            pane.update(cx, |view, cx| view.focus(cx));
        }
    }

    fn attach(&mut self, choice: Choice, cx: &mut Cx<Self>) {
        if !self.by_hand(cx) || self.pane.is_some() || self.loading || self.editing {
            return;
        }
        let h = match &choice {
            Choice::Start(h, _) => *h,
            Choice::Attach(t) => t.harness,
        };
        self.serial += 1;
        let serial = self.serial;
        let pane = cx.new_view(|cx| Pane::new(choice, cx));
        cx.subscribe(&pane, move |v, c: &Event, cx| {
            if v.serial == serial {
                v.event(c, cx);
            }
        });
        self.pane = Some(pane);
        self.harness = Some(h);
        self.target = None;
        self.ready = false;
        self.status(format!("Connecting to {}…", h.name()), false, cx);
        cx.send(Msg::Focus);
    }

    fn select(&mut self, index: usize, cx: &mut Cx<Self>) {
        if let Some(target) = self.choices.rows.get(index).cloned() {
            self.attach(Choice::Attach(target), cx);
        }
    }

    fn picker(&mut self, cx: &mut Cx<Self>) {
        if !self.by_hand(cx) {
            return;
        }
        self.serial += 1;
        self.target = None;
        self.pane = None;
        self.harness = None;
        self.ready = false;
        self.editing = false;
        self.refresh(cx);
    }

    fn handoff(&mut self, cx: &mut Cx<Self>) {
        if !self.by_hand(cx) {
            return;
        }
        let Some(target) = self.target.clone() else { return };
        let serial = self.serial;
        self.opening = true;
        self.status("Opening the tab in Rex…", false, cx);
        cx.work(move || run(local::open_in_rex(target)).map_err(|e| e.to_string()), move |result| Msg::Opened(serial, result));
    }

    fn event(&mut self, event: &Event, cx: &mut Cx<Self>) {
        match event {
            Event::Connected(target) => {
                self.target = Some(target.clone());
                self.choices.resume = Some(target.clone());
                let serial = self.serial;
                let save = self.layout.files.clone().remember(target.clone());
                cx.work(save, move |saved| Msg::Saved(serial, saved));
                self.status("Waiting for the agent’s prompt…", false, cx);
            }
            Event::Status { message, ready } => {
                self.ready = *ready;
                if !self.placing && !self.opening {
                    self.status(message.clone(), false, cx);
                }
            }
            Event::Placed => {
                self.placing = false;
                self.ready = false;
                self.editing = false;
                self.prompt.update(cx, |f, cx| f.set_enabled(true, cx));
                self.status("Prompt inserted. Press Return in the terminal to send it.", false, cx);
                self.focus(cx);
            }
            // A rejected local edit never reached the stream. Its
            // verified prompt can still be used, subject to the usual recheck.
            Event::InputError(reason) => self.status(reason.clone(), true, cx),
            Event::Error(reason) | Event::Closed(reason) => {
                self.placing = false;
                self.ready = false;
                self.prompt.update(cx, |f, cx| f.set_enabled(true, cx));
                if matches!(event, Event::Closed(_)) {
                    self.target = None;
                    // Open in Rex expects the other client to take the
                    // tab. Its completion tells us whether it succeeded.
                    if self.opening {
                        return;
                    }
                }
                self.status(reason.clone(), true, cx);
            }
            _ => {}
        }
    }

    fn deliver(&mut self, copy: bool, cx: &mut Cx<Self>) {
        if !self.by_hand(cx) {
            return;
        }
        self.request.prompt = self.prompt.read(cx).text().to_owned();
        if self.request.prompt.trim().is_empty() {
            self.status("Write a prompt first.", true, cx);
        } else if let Err(e) = self.request.validate() {
            self.status(e, true, cx);
        } else if copy {
            olo_kit::clipboard::write(olo_kit::ClipboardItem::new_string(self.request.prompt.clone()));
            self.status("Copied. Paste into the agent’s prompt when it’s ready.", false, cx);
        } else if self.ready
            && self.target.is_some()
            && let Some(pane) = &self.pane
        {
            let text = self.request.prompt.clone();
            match pane.update(cx, |v, cx| v.place(text, cx)) {
                Ok(()) => {
                    self.placing = true;
                    self.prompt.update(cx, |f, cx| f.set_enabled(false, cx));
                    self.status("Checking the agent’s prompt…", false, cx);
                }
                Err(reason) => self.status(reason.to_string(), true, cx),
            }
        }
    }

    fn chooser(&self, width: f32, compact: bool, resume: Option<Button>, cx: &mut Cx<Self>) -> Element {
        let free = !self.loading;
        let gap = if compact { m::TIGHT } else { m::SPACING };
        let mut head = row().child(div().flex_1().min_w_0().child(StringView::new("Running here").bold(true).cut(true))).children(resume);
        head = head.child(Button::new("Refresh").enabled(free).on_click(cx.listener(|v: &mut Self, _, cx| v.refresh(cx)))).child(
            Button::new("Use Tab").enabled(free && self.list.selected_row().is_some()).on_click(cx.listener(|v: &mut Self, _, cx| {
                if let Some(i) = v.list.selected_row() {
                    v.select(i, cx);
                }
            })),
        );
        let list = ColumnListView::new(
            cx,
            "running-agents",
            &self.list,
            vec![Column::new("Agent", 99.).no_sort(), Column::new("Session and folder", (width - 127.).max(80.)).no_sort()],
            self.choices.rows.len(),
            |v: &Self, cell, g| {
                if let Some(a) = v.choices.rows.get(cell.row) {
                    if cell.column == 0 {
                        cell.text(g, a.harness.name());
                    } else {
                        let folder = a.folder.replace(['\r', '\n'], " ");
                        let text = format!("{} / {}  ·  {}", a.session, a.tab, folder).replace(['\r', '\n'], " ");
                        let keep = folder.char_indices().rev().nth(7).map_or(0, |(i, _)| folder.len() - i);
                        let (start, end) = text.split_at(text.len() - keep);
                        cell.text_keeping(g, start, end);
                    }
                }
            },
        )
        .row_height(if compact { 26. } else { 32. })
        .no_header()
        .empty_text(if self.loading { "Looking for agents…" } else { "No local agents are running." })
        .on_select(cx.listener(|_: &mut Self, _, cx| cx.invalidate()))
        .on_open(cx.listener(|v: &mut Self, i: &usize, cx| v.select(*i, cx)));
        let mut content = div().flex().flex_col().flex_1().min_h_0().gap(px(gap)).child(head).child(div().min_h_0().flex_1().child(list));
        if !compact {
            content = content.child(StringView::new("Start in a new “otalk” tab").bold(true));
        }
        let entire = Harness::ALL.iter().map(|h| button_width(h.name(), false)).sum::<f32>() + 4. * m::TIGHT;
        for group in Harness::ALL.chunks(if width >= entire { 5 } else { 3 }) {
            let mut buttons = row();
            if group.len() == Harness::ALL.len() && width - entire < m::SPACING {
                buttons = buttons.justify_between();
            }
            for h in group.iter().copied() {
                let installed = self.choices.available[h as usize];
                let mut button = Button::new(h.name()).enabled(free && installed).on_click(cx.listener(move |v: &mut Self, _, cx| v.attach(Choice::Start(h, v.launch.clone()), cx)));
                if !installed && free {
                    button = button.tip(olo_kit::tr!("Install {} to start it here.", h.name()));
                } else if self.choices.previous == Some(h) {
                    button = button.tip(olo_kit::tr!("You last used {}. Start it in a new tab.", h.name()));
                }
                buttons = buttons.child(button);
            }
            content = content.child(buttons);
        }
        content
    }

    fn review(&mut self, cx: &mut Cx<Self>) {
        if self.placing || self.opening || self.prompt.read(cx).is_composing() {
            return;
        }
        self.editing = !self.editing;
        cx.invalidate();
        cx.send(Msg::Focus);
    }

    fn actions(&self, cx: &mut Cx<Self>) -> Element {
        let free = !self.placing && !self.opening;
        let mut buttons = row();
        if self.pane.is_some() && !self.editing {
            buttons = buttons.child(
                Button::new("Switch…")
                    .height(BAR)
                    .enabled(free)
                    .tip("Choose another agent. Press Ctrl+Shift+F6 to move focus out of the terminal.")
                    .on_click(cx.listener(|v: &mut Self, _, cx| v.picker(cx))),
            );
        }
        buttons =
            buttons.child(Button::new(if self.editing { "Hide Prompt" } else { "Prompt…" }).height(BAR).enabled(free).on_click(cx.listener(|v: &mut Self, _, cx| v.review(cx)))).child(div().flex_1());
        if self.ready && self.target.is_some() {
            buttons.child(Button::new("Insert Prompt").height(BAR).enabled(free).on_click(cx.listener(|v: &mut Self, _, cx| v.deliver(false, cx))))
        } else {
            buttons.child(Button::new("Copy Prompt").height(BAR).enabled(free).on_click(cx.listener(|v: &mut Self, _, cx| v.deliver(true, cx))))
        }
    }
}

fn row() -> Element {
    div().flex().flex_row().flex_shrink_0().gap(px(m::TIGHT)).items_center()
}

impl View for Session {
    type Message = Msg;

    fn message(&mut self, msg: Msg, cx: &mut Cx<Self>) {
        match msg {
            Msg::Loaded(serial, loaded) if serial == self.serial => {
                self.loading = false;
                let (choices, share) = *loaded;
                if self.layout.resized.get() == 0
                    && let Some(share) = share
                {
                    self.layout.share.set(share);
                    cx.emit(Notice::Layout);
                }
                self.choices = choices;
                self.list = ListModel::new(false);
                if let Some(reason) = self.choices.error.clone() {
                    self.status(reason, true, cx);
                } else if !self.choices.available.contains(&true) {
                    self.status("Install an agent or choose a running tab.", false, cx);
                } else {
                    self.status("", false, cx);
                }
            }
            Msg::Saved(serial, false) if serial == self.serial => self.status("Couldn’t save this tab for Resume. Use the running list to reconnect.", true, cx),
            Msg::Focus => self.focus(cx),
            Msg::Opened(serial, result) if serial == self.serial => {
                self.opening = false;
                match result {
                    Ok(()) => {
                        self.serial += 1;
                        self.pane = None;
                        cx.emit(Notice::Detach);
                    }
                    Err(reason) => self.status(reason, true, cx),
                }
            }
            _ => {}
        }
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let window = f32::from(cx.viewport_size().width);
        let width = self.layout.widths(window).0;
        let compact = f32::from(cx.viewport_size().height) < 435.;
        let choosing = self.pane.is_none() && !self.editing;
        let mut body = div().size_full().flex().flex_col().gap(px(m::TIGHT));
        let free = !self.placing && !self.opening;
        let name = if self.editing { "Prompt" } else { self.harness.map_or("Choose an Agent", Harness::name) };
        let mut head = row().child(div().flex_1().min_w_0().child(StringView::new(name).height(BAR).bold(true).cut(true)));
        if self.pane.is_some() {
            head = head.child(Button::new("Open in Rex").height(BAR).enabled(free && self.target.is_some()).on_click(cx.listener(|v: &mut Self, _, cx| v.handoff(cx))));
        }
        head = head.child(Button::new(if self.pane.is_some() { "Detach" } else { "Back" }).height(BAR).enabled(free).on_click(cx.listener(|v: &mut Self, _, cx| {
            if v.by_hand(cx) {
                v.serial += 1;
                v.pane = None;
                cx.emit(Notice::Detach);
            }
        })));
        let mut resume = self.choices.resume.as_ref().filter(|_| choosing).map(|target| {
            Button::new("Resume").enabled(!self.loading).tip(olo_kit::tr!("Reopen this request’s {} terminal.", target.harness.name())).on_click(cx.listener(|v: &mut Self, _, cx| {
                if let Some(target) = v.choices.resume.clone() {
                    v.attach(Choice::Attach(target), cx);
                }
            }))
        });
        if let Some(button) = &resume {
            let title = style::text_width(olo_kit::words::of("Running here"), style::PLAIN_SIZE, style::ui_font(olo_kit::FontWeight::BOLD));
            let buttons = button.natural_width() + button_width("Refresh", false) + button_width("Use Tab", false);
            // Keep Resume after Back in the tab order without taking a row from the list.
            if f32::from(title).ceil() + buttons + 3. * m::TIGHT > width {
                head = head.children(resume.take().map(|b| b.height(BAR)));
            }
        }
        body = body.child(head);
        if self.editing {
            let editor = ScrollView::new(&self.scroll)
                .auto_hide(true)
                .focused(self.prompt.read(cx).is_focused())
                .background(theme::palette().document_background)
                .child(div().flex().flex_col().p(px(m::TIGHT)).child(&self.prompt));
            body = body.child(div().flex_1().min_h_0().child(editor));
        } else if let Some(pane) = &self.pane {
            body = body.child(div().flex().flex_col().flex_1().min_h_0().min_w_0().overflow_hidden().child(pane));
        } else {
            body = body.child(self.chooser(width, compact, resume, cx));
        }
        if self.pane.is_some() || self.editing || (!self.status.is_empty() && !self.loading) {
            let message = if self.editing && self.status.is_empty() { olo_kit::words::tr("Edit the prompt before you insert it.") } else { &self.status };
            let mut text = StringView::new(message.to_owned()).lines(2).cut(true);
            if self.failed {
                text = text.color(style::c(theme::palette().failure));
            }
            body = body.child(div().flex().items_center().flex_shrink_0().h(px(2. * style::line_row(style::PLAIN_SIZE))).child(text));
        }
        body.child(self.actions(cx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_narrow_window_keeps_the_ratio_for_when_both_sides_fit() {
        let layout = Layout {
            width: Cell::new(840.),
            share: Cell::new(0.61),
            resized: Cell::new(0),
            detail: Cell::new(false),
            split: SidePane::new(460., MIN_TERMINAL),
            files: Files::new(
                &Request {
                    launch: std::sync::Arc::new(|| unreachable!()),
                    handoff: Otalk { title: String::new(), prompt: String::new(), folder: PathBuf::new() },
                    profile: PathBuf::new(),
                    id: String::new(),
                },
                "Review",
            ),
        };
        let original = layout.widths(900.);
        for width in [360., 480., 719.] {
            let (left, right) = layout.widths(width);
            assert_eq!(left, right);
            assert_eq!(left, width - 2. * m::SPACING);
        }
        for width in [720., 840., 1280.] {
            let (left, right) = layout.widths(width);
            assert!(left >= MIN_TERMINAL && right >= MIN_DETAIL);
            assert_eq!(left + right + GUTTER + 2. * m::SPACING, width);
        }
        assert_eq!(layout.widths(900.), original);
    }
}

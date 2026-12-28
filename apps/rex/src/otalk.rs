//! Olo Rex Client owns the choice of pane and the final review. An
//! incoming otalk request can open this window, never a terminal.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use olo_kit::{
    Child, Cx, Element, InteractiveElement as _, KeyDownEvent, Messenger, ParentElement as _, ScrollHandle, Styled as _, View, WindowHandle, WindowOptions, div, metrics as m, px, theme,
    widgets::{Button, Column, ColumnListView, ListModel, ScrollView, StringView, TextField, button_width, text_field},
};
use olo_rex_manage::Otalk;

use crate::{
    agent::AgentActivity,
    hub::{BlockKey, RexHub},
    otalk_delivery,
    otalk_tabs::{self, Harness, LocalAgent, LocalTab},
    ui,
};

struct Slot {
    window: WindowHandle<Picker>,
    key: Option<BlockKey>,
    queued: bool,
}

static OPEN: AtomicBool = AtomicBool::new(false);
static SLOT: Mutex<Option<Slot>> = Mutex::new(None);

// Keep the terminal's hot path free of locks while the picker is closed.
// While reviewing, coalesce bursts of output from the chosen pane only.
pub fn changed(key: Option<&BlockKey>) {
    if !OPEN.load(Ordering::Relaxed) {
        return;
    }
    let mut slot = SLOT.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(s) = slot.as_mut()
        && !s.queued
        && (key.is_none() || key == s.key.as_ref())
    {
        s.queued = s.window.messenger().send(Msg::Changed);
    }
}

pub fn open(hub: Arc<RexHub>, request: Otalk) -> Result<(), String> {
    if !olo_xdg::experimental::otalk_enabled() {
        return Err("Enable OTalk in Preferences ▸ Experimental first.".into());
    }
    request.validate()?;
    if let Some(s) = SLOT.lock().unwrap_or_else(|e| e.into_inner()).as_ref().filter(|s| s.window.is_open()) {
        s.window.with(|cx| cx.activate_window());
        return Err("Finish the open request in Olo Rex Client, then choose an agent again.".into());
    }
    let spec = WindowOptions::new("Choose an Agent", 560., 472.).floating().min_size(360., 320.);
    let window = olo_kit::open_window(spec, move |cx| Picker::new(hub, request, cx));
    *SLOT.lock().unwrap_or_else(|e| e.into_inner()) = Some(Slot { window, key: None, queued: false });
    OPEN.store(true, Ordering::Relaxed);
    Ok(())
}

/// Focus the chosen pane on the app looper. Raise the review after the
/// workspace has taken that message. Placing returns focus to the pane.
pub struct Focus {
    key: BlockKey,
    review: Messenger<Msg>,
}

impl Focus {
    pub fn show(&self) {
        if !olo_xdg::experimental::otalk_enabled() {
            return;
        }
        let review = self.review.clone();
        ui::review_otalk(&self.key, move || {
            review.send(Msg::Above);
        });
    }
}

#[derive(Clone)]
enum Target {
    Running(Arc<LocalAgent>),
    Started(LocalTab),
}

impl Target {
    fn key(&self) -> &BlockKey {
        match self {
            Self::Running(a) => &a.key,
            Self::Started(t) => &t.key,
        }
    }

    fn name(&self) -> &'static str {
        match self {
            Self::Running(a) => a.harness.name(),
            Self::Started(t) => t.harness.name(),
        }
    }

    fn agent(&self, hub: &RexHub) -> Result<Arc<LocalAgent>, String> {
        match self {
            Self::Running(a) if a.current(hub) => Ok(a.clone()),
            Self::Running(_) => Err("This tab changed. Choose another agent.".into()),
            Self::Started(t) => t.agent(hub)?.map(Arc::new).ok_or_else(|| "Waiting for the agent to open its prompt…".into()),
        }
    }
}

struct Choices {
    agents: Vec<LocalAgent>,
    available: [bool; 5],
    offline: Option<String>,
}

impl Choices {
    fn load(hub: &RexHub) -> Self {
        let available = Harness::ALL.map(Harness::available);
        match otalk_tabs::local(hub) {
            Ok(agents) => Self { agents, available, offline: None },
            Err(reason) => Self { agents: vec![], available, offline: Some(reason) },
        }
    }
}

enum Msg {
    Changed,
    Refresh,
    Loaded(u64, Choices),
    Started(Result<LocalTab, String>),
    Checked(u64, Result<Arc<LocalAgent>, String>),
    Placed(Result<(), String>),
    Above,
    Back,
    Expand,
}

struct Picker {
    hub: Arc<RexHub>,
    request: Otalk,
    choices: Choices,
    list: ListModel,
    field: Child<TextField>,
    scroll: ScrollHandle,
    expanded: bool,
    target: Option<Target>,
    ready: Option<Arc<LocalAgent>>,
    serial: u64,
    loading: bool,
    busy: bool,
    status: String,
    failed: bool,
    cancel: Arc<AtomicBool>,
}

fn activity(a: &LocalAgent) -> &'static str {
    match a.activity {
        Some(AgentActivity::Working) => "Working",
        Some(AgentActivity::Idle | AgentActivity::Done) => "Ready",
        Some(AgentActivity::Blocked | AgentActivity::Error) => "Needs you",
        None => "Unknown",
    }
}

impl Picker {
    fn new(hub: Arc<RexHub>, request: Otalk, cx: &mut Cx<Self>) -> Self {
        let scroll = ScrollHandle::new();
        let field = text_field(cx, |f| f.name("Prompt").multiline(false).max_len(24 * 1024).scrolled_by(&scroll).with_text(request.prompt.clone()));
        let mut this = Self {
            hub,
            request,
            choices: Choices { agents: vec![], available: [false; 5], offline: None },
            list: ListModel::new(false),
            field,
            scroll,
            expanded: false,
            target: None,
            ready: None,
            serial: 0,
            loading: false,
            busy: false,
            status: "Looking for local agents…".into(),
            failed: false,
            cancel: Arc::new(AtomicBool::new(false)),
        };
        this.refresh(cx);
        this
    }

    fn refresh(&mut self, cx: &mut Cx<Self>) {
        if self.busy || self.loading {
            return;
        }
        self.loading = true;
        let hub = self.hub.clone();
        let serial = self.serial;
        if let Some(target) = self.target.clone() {
            cx.work(
                move || {
                    let agent = target.agent(&hub)?;
                    otalk_delivery::readiness(&hub, &agent)?;
                    Ok(agent)
                },
                move |r| Msg::Checked(serial, r),
            );
        } else {
            cx.work(move || Choices::load(&hub), move |r| Msg::Loaded(serial, r));
        }
    }

    fn switch(&mut self, target: Option<Target>, cx: &mut Cx<Self>) {
        self.serial += 1;
        self.loading = false;
        self.failed = false;
        self.expanded = false;
        self.ready = None;
        self.target = target;
        cx.set_window_title(if self.target.is_some() { "Review Prompt" } else { "Choose an Agent" });
        if let Some(s) = SLOT.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            s.key = self.target.as_ref().map(|t| t.key().clone());
        }
        if let Some(target) = &self.target {
            self.status = "Checking the selected tab…".into();
            olo_kit::proxy().send(Focus { key: target.key().clone(), review: cx.messenger() });
        } else {
            self.status.clear();
            self.refresh(cx);
        }
        cx.invalidate();
    }

    fn by_hand(&self, cx: &Cx<Self>) -> bool {
        olo_xdg::experimental::otalk_enabled() && !self.busy && cx.is_window_active() && !olo_kit::agent::invoking()
    }

    fn start(&mut self, harness: Harness, cx: &mut Cx<Self>) {
        if !self.by_hand(cx) || self.target.is_some() {
            return;
        }
        self.busy = true;
        self.failed = false;
        self.status = format!("Opening {} in a new tab…", harness.name());
        let (hub, folder, to) = (self.hub.clone(), self.request.folder.clone(), cx.messenger());
        self.hub.spawn(async move {
            to.send(Msg::Started(otalk_tabs::start(&hub, harness, &folder).await));
        });
        cx.invalidate();
    }

    fn select(&mut self, i: usize, cx: &mut Cx<Self>) {
        if self.by_hand(cx)
            && self.target.is_none()
            && let Some(agent) = self.choices.agents.get(i)
        {
            self.switch(Some(Target::Running(Arc::new(agent.clone()))), cx);
        }
    }

    fn deliver(&mut self, copy: bool, cx: &mut Cx<Self>) {
        if !self.by_hand(cx) {
            return;
        }
        self.request.prompt = self.field.read(cx).text().to_owned();
        if self.request.prompt.trim().is_empty() {
            self.status = "Write a prompt first.".into();
            self.failed = true;
        } else if let Err(reason) = self.request.validate() {
            self.status = reason;
            self.failed = true;
        } else if copy {
            olo_kit::clipboard::write(olo_kit::ClipboardItem::new_string(self.request.prompt.clone()));
            self.status = "Copied. Paste into the agent’s prompt when it’s ready.".into();
            self.failed = true;
        } else if let Some(agent) = self.ready.take() {
            self.busy = true;
            self.failed = false;
            self.status = "Checking the tab before placing your prompt…".into();
            self.field.update(cx, |f, cx| f.set_enabled(false, cx));
            let (hub, prompt, cancel, to) = (self.hub.clone(), self.request.prompt.clone(), self.cancel.clone(), cx.messenger());
            self.hub.spawn(async move {
                to.send(Msg::Placed(otalk_delivery::prefill(&hub, agent, &prompt, cancel).await));
            });
        }
        cx.invalidate();
    }

    fn chooser(&self, cx: &mut Cx<Self>, width: f32, compact: bool) -> Element {
        let mut body = div().flex().flex_col().flex_1().min_h_0().gap(px(m::SPACING));
        let request = self.field.read(cx).text().to_owned();
        if !compact {
            let summary = request.lines().skip(1).skip_while(|l| l.is_empty()).take_while(|l| !l.is_empty()).collect::<Vec<_>>().join(" ");
            body = body.child(StringView::new(if summary.is_empty() { request } else { summary }).lines(2));
        }
        let rows = &self.choices.agents;
        let buttons = div()
            .flex()
            .items_center()
            .gap(px(m::SPACING))
            .child(StringView::new("Running here").bold(true))
            .child(div().flex_1())
            .child(Button::new("Refresh").enabled(!self.busy).on_click(cx.msg_with(|_| Msg::Refresh)))
            .child(Button::new("Use Tab").enabled(!self.busy && self.list.selected_row().is_some()).on_click(cx.listener(|v: &mut Self, _, cx| {
                if let Some(i) = v.list.selected_row() {
                    v.select(i, cx);
                }
            })));
        let list = ColumnListView::new(
            cx,
            "otalk-agents",
            &self.list,
            vec![Column::new("Agent", 99.).no_sort(), Column::new("Session and folder", (width - 216.).max(102.)).no_sort(), Column::new("Status", 82.).no_sort().right()],
            rows.len(),
            |v: &Self, cell, g| {
                if let Some(a) = v.choices.agents.get(cell.row) {
                    match cell.column {
                        0 => cell.text(g, a.harness.name()),
                        1 => {
                            let text = format!("{} / {}  ·  {}", a.session, a.tab, a.folder);
                            let keep = a.folder.char_indices().rev().nth(7).map_or(a.folder.len(), |(i, _)| a.folder.len() - i);
                            let (head, tail) = text.split_at(text.len() - keep);
                            cell.text_keeping(g, head, tail);
                        }
                        _ => cell.text(g, activity(a)),
                    }
                }
            },
        )
        .row_height(32.)
        .no_header()
        .empty_text("No local agents are running.")
        .on_select(cx.listener(|_: &mut Self, _, cx| cx.invalidate()))
        .on_open(cx.listener(|v: &mut Self, i: &usize, cx| v.select(*i, cx)));
        body = body.child(buttons).child(div().min_h_0().flex_1().child(list)).child(StringView::new("Start in a new “otalk” tab").bold(true));
        let sizes = Harness::ALL.map(|a| button_width(a.name(), false));
        let count = if sizes.iter().sum::<f32>() + 4. * m::SPACING <= width { 5 } else { 3 };
        for group in Harness::ALL.chunks(count) {
            let mut row = div().flex().items_center().gap(px(m::SPACING));
            for &h in group {
                let i = Harness::ALL.iter().position(|&a| a == h).unwrap();
                let installed = self.choices.available[i];
                let mut b = Button::new(h.name()).enabled(!self.busy && installed && self.choices.offline.is_none()).on_click(cx.listener(move |v: &mut Self, _, cx| v.start(h, cx)));
                if !installed {
                    b = b.tip(format!("Install {} to start it here.", h.binary()));
                }
                row = row.child(b);
            }
            body = body.child(row);
        }
        body
    }
}

impl View for Picker {
    type Message = Msg;

    fn message(&mut self, msg: Msg, cx: &mut Cx<Self>) {
        match msg {
            Msg::Changed => {
                cx.after(Duration::from_millis(150), Msg::Refresh);
                return;
            }
            Msg::Refresh => {
                if let Some(s) = SLOT.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
                    s.queued = false;
                }
                self.refresh(cx);
                return;
            }
            Msg::Loaded(serial, choices) if self.serial == serial => {
                self.loading = false;
                let selected = self.list.selected_row().and_then(|i| self.choices.agents.get(i));
                let index = selected.and_then(|a| choices.agents.iter().position(|b| a.key == b.key && a.pid == b.pid && a.start_ticks == b.start_ticks));
                if !self.busy && !self.failed {
                    self.status = choices.offline.clone().unwrap_or_default();
                }
                if let Some(i) = index {
                    self.list.select_row(i);
                } else if selected.is_some() {
                    self.list = ListModel::new(false);
                }
                self.choices = choices;
            }
            Msg::Checked(serial, state) if self.serial == serial => {
                self.loading = false;
                if !self.busy {
                    if !self.failed {
                        self.status = match &state {
                            Ok(_) => "Place the prompt, then press Return in the terminal to send it.".into(),
                            Err(reason) => reason.clone(),
                        };
                    }
                    self.ready = state.ok();
                }
            }
            Msg::Loaded(..) | Msg::Checked(..) => return,
            Msg::Started(result) => {
                self.busy = false;
                match result {
                    Ok(t) => self.switch(Some(Target::Started(t)), cx),
                    Err(reason) => {
                        self.failed = true;
                        self.status = reason;
                    }
                }
            }
            Msg::Placed(result) => {
                self.busy = false;
                if let Err(reason) = result {
                    self.field.update(cx, |f, cx| f.set_enabled(true, cx));
                    self.failed = true;
                    self.status = reason;
                    self.refresh(cx);
                } else if let Some(agent) = &self.target {
                    if cx.is_window_active() {
                        ui::placed_otalk(agent.key());
                    }
                    cx.close_window();
                }
            }
            Msg::Above => {
                cx.activate_window();
                self.field.update(cx, |field, cx| field.set_selection(0..0, cx));
                self.field.focus(cx);
                self.refresh(cx);
                cx.after(Duration::from_millis(200), Msg::Refresh);
            }
            Msg::Back if !self.busy => self.switch(None, cx),
            Msg::Expand if !self.busy => {
                self.expanded = true;
                self.field.update(cx, |field, cx| field.set_selection(0..0, cx));
                self.field.focus(cx);
            }
            _ => return,
        }
        cx.invalidate();
    }

    fn window_activated(&mut self, active: bool, cx: &mut Cx<Self>) {
        if active && self.target.is_some() {
            self.refresh(cx);
        }
    }

    fn window_closing(&mut self, _: &mut Cx<Self>) {
        self.cancel.store(true, Ordering::Release);
        OPEN.store(false, Ordering::Relaxed);
        SLOT.lock().unwrap_or_else(|e| e.into_inner()).take();
    }

    fn command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        match command {
            "refresh" => self.refresh(cx),
            "close" | "defer" => cx.request_close(),
            "switch-agent" if !self.busy => self.switch(None, cx),
            _ => return false,
        }
        true
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        // The request still belongs to the source app. Dismiss this
        // copy if the app has closed and the user turns OTalk off.
        if !olo_xdg::experimental::otalk_enabled() {
            self.cancel.store(true, Ordering::Release);
            cx.request_close();
            return div();
        }
        let viewport = cx.viewport_size();
        let width = f32::from(viewport.width) - 2. * m::WINDOW_INSET;
        let compact = f32::from(viewport.height) < 412.;
        let title = match &self.target {
            Some(a) => format!("{} for {}", self.request.title, a.name()),
            None => self.request.title.clone(),
        };
        let mut header = div().flex().items_center().gap(px(m::SPACING)).child(div().flex_1().min_w_0().child(StringView::new(title).cut(true).bold(true)));
        if self.target.is_none() && !self.expanded {
            header = header.child(Button::new("Show exact text").enabled(!self.busy).on_click(cx.msg_with(|_| Msg::Expand)));
        } else if self.target.is_some() {
            header = header.child(Button::new("Refresh").enabled(!self.busy).on_click(cx.listener(|v: &mut Self, _, cx| {
                v.failed = false;
                v.refresh(cx);
            })));
        }
        let mut page = div().size_full().flex().flex_col().p(px(m::WINDOW_INSET)).gap(px(m::SPACING)).child(header).on_window_key_down(cx.listener(|view: &mut Self, e: &KeyDownEvent, cx| {
            if e.keystroke.key == "escape" && !e.keystroke.modifiers.modified() && !e.is_held && !view.field.read(cx).is_composing() {
                cx.stop_propagation();
                cx.request_close();
            }
        }));
        let mut footer = div().flex().items_center().gap(px(if width < 455. { m::TIGHT } else { m::SPACING }));
        if self.expanded || self.target.is_some() {
            let doc = ScrollView::new(&self.scroll)
                .auto_hide(true)
                .focused(self.field.read(cx).is_focused())
                .background(theme::palette().document_background)
                .child(div().flex().flex_col().p(px(m::TIGHT)).child(&self.field));
            page = page.child(StringView::new("Prompt")).child(div().flex_1().min_h_0().child(doc));
            footer = footer.child(Button::new(if self.expanded { "Back" } else { "Switch Agent…" }).enabled(!self.busy).on_click(cx.msg_with(|_| Msg::Back)));
        } else {
            page = page.child(self.chooser(cx, width, compact));
        }
        if !self.status.is_empty() {
            page = page.child(StringView::new(self.status.clone()).wrap(true));
        } else if !compact {
            page = page.child(StringView::new("The prompt includes the otalk skill path and your request. You can edit it before placing it.").wrap(true).dim(true));
        }
        footer = footer.child(div().flex_1());
        footer = footer.child(Button::new("Defer").on_click(cx.listener(|_v: &mut Self, _, cx| cx.request_close())));
        if self.target.is_some() && width < 455. {
            page = page.child(footer);
            footer = div().flex().items_center().justify_end().gap(px(m::SPACING));
        }
        if self.expanded || self.target.is_some() {
            footer = footer.child(Button::new("Copy Prompt").default(self.ready.is_none() && !self.busy).enabled(!self.busy).on_click(cx.listener(|v: &mut Self, _, cx| v.deliver(true, cx))));
        }
        if self.target.is_some() {
            let place = self.ready.is_some() && !self.busy;
            footer = footer.child(Button::new("Place in Tab").default(place).enabled(place).on_click(cx.listener(|v: &mut Self, _, cx| v.deliver(false, cx))));
        } else if !self.expanded {
            footer = footer.child(Button::new("Cancel").on_click(cx.listener(|_v: &mut Self, _, cx| cx.request_close())));
        }
        page.child(footer)
    }
}

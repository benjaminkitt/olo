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

pub(crate) mod migration;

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
    open_picker(hub, request, None)
}

fn open_picker(hub: Arc<RexHub>, request: Otalk, migration: Option<migration::Review>) -> Result<(), String> {
    if !olo_xdg::experimental::otalk_enabled() {
        return Err("Enable OTalk in Preferences ▸ Experimental first.".into());
    }
    request.validate()?;
    if let Some(s) = SLOT.lock().unwrap_or_else(|e| e.into_inner()).as_ref().filter(|s| s.window.is_open()) {
        s.window.with(|cx| cx.activate_window());
        return Err("Finish the open request in Olo Rex Client, then choose an agent again.".into());
    }
    let title = if migration.is_some() { "Migrate Shortcuts" } else { "Choose an Agent" };
    let spec = WindowOptions::new(title, 560., 472.).floating().min_size(360., 320.).fits_content();
    let window = olo_kit::open_window(spec, move |cx| Picker::new(hub, request, migration, cx));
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
    Programs(u64, Vec<Harness>),
    Copied(bool),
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
    migration: Option<migration::Review>,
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
    fn new(hub: Arc<RexHub>, request: Otalk, migration: Option<migration::Review>, cx: &mut Cx<Self>) -> Self {
        let scroll = ScrollHandle::new();
        let field = text_field(cx, |f| f.name("Prompt").multiline(false).max_len(24 * 1024).scrolled_by(&scroll).with_text(request.prompt.clone()));
        let mut this = Self {
            hub,
            request,
            migration,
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
            status: olo_kit::words::tr("Looking for local agents…").into(),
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
        } else if self.migration.is_some() {
            cx.work(|| Harness::MIGRATION.into_iter().filter(|&h| otalk_tabs::MigrationAnchor::offers(h)).collect(), move |programs| Msg::Programs(serial, programs));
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
        cx.set_window_title(olo_kit::words::tr(if self.target.is_some() { "Review Prompt" } else { "Choose an Agent" }));
        if let Some(s) = SLOT.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            s.key = self.target.as_ref().map(|t| t.key().clone());
        }
        if let Some(target) = &self.target {
            self.status = olo_kit::words::tr("Checking the selected tab…").into();
            if self.migration.is_some() {
                // The server has already focused this split. A generic
                // focus request could take over a different workspace.
                self.refresh(cx);
                cx.after(Duration::from_millis(200), Msg::Refresh);
            } else {
                olo_kit::proxy().send(Focus { key: target.key().clone(), review: cx.messenger() });
            }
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
        if self.migration.is_some() || !self.by_hand(cx) || self.target.is_some() {
            return;
        }
        self.busy = true;
        self.failed = false;
        self.status = olo_kit::tr!("Opening {} in a new tab…", harness.name());
        let (hub, folder, to) = (self.hub.clone(), self.request.folder.clone(), cx.messenger());
        self.hub.spawn(async move {
            to.send(Msg::Started(otalk_tabs::start(&hub, harness, &folder).await));
        });
        cx.invalidate();
    }

    fn select(&mut self, i: usize, cx: &mut Cx<Self>) {
        if self.migration.is_none()
            && self.by_hand(cx)
            && self.target.is_none()
            && let Some(agent) = self.choices.agents.get(i)
        {
            self.switch(Some(Target::Running(Arc::new(agent.clone()))), cx);
        }
    }

    fn check_text(&mut self, cx: &mut Cx<Self>) -> bool {
        self.request.prompt = self.field.read(cx).text().to_owned();
        if self.request.prompt.trim().is_empty() {
            self.status = olo_kit::words::tr("Write a prompt first.").into();
            self.failed = true;
        } else if let Err(reason) = self.request.validate() {
            self.status = olo_kit::words::of_said(&reason);
            self.failed = true;
        } else {
            return true;
        }
        cx.invalidate();
        false
    }

    fn deliver(&mut self, copy: bool, cx: &mut Cx<Self>) {
        if !self.by_hand(cx) || !self.check_text(cx) {
            return;
        }
        if copy {
            let to = cx.messenger();
            self.busy = true;
            self.field.update(cx, |field, cx| field.set_enabled(false, cx));
            olo_kit::clipboard::write_then(olo_kit::ClipboardItem::new_string(self.request.prompt.clone()), move |ok| {
                to.send(Msg::Copied(ok));
            });
        } else if let Some(agent) = self.ready.take() {
            self.busy = true;
            self.failed = false;
            self.status = olo_kit::words::tr("Checking the tab before placing your prompt…").into();
            self.field.update(cx, |f, cx| f.set_enabled(false, cx));
            let (hub, prompt, cancel, to) = (self.hub.clone(), self.request.prompt.clone(), self.cancel.clone(), cx.messenger());
            self.hub.spawn(async move {
                to.send(Msg::Placed(otalk_delivery::prefill(&hub, agent, &prompt, cancel).await));
            });
        }
        cx.invalidate();
    }

    fn chooser(&self, cx: &mut Cx<Self>, width: f32, compact: bool) -> Element {
        let mut body = div().flex().flex_col().flex_1().gap(px(m::SPACING));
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
            .child(div().flex_1().min_w_0().child(StringView::new("Running here").bold(true).wrap(true)))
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
                        _ => cell.text(g, olo_kit::words::tr(activity(a))),
                    }
                }
            },
        )
        .row_height(32.)
        .no_header()
        .empty_text("No local agents are running.")
        .on_select(cx.listener(|_: &mut Self, _, cx| cx.invalidate()))
        .on_open(cx.listener(|v: &mut Self, i: &usize, cx| v.select(*i, cx)));
        body = body.child(buttons).child(div().min_h(px(olo_kit::widgets::list_height(2, 32., false))).flex_1().child(list)).child(StringView::new("Start in a new “otalk” tab").bold(true).wrap(true));
        let sizes = Harness::ALL.map(|a| button_width(a.name(), false));
        let count = if sizes.iter().sum::<f32>() + 4. * m::SPACING <= width { 5 } else { 3 };
        for group in Harness::ALL.chunks(count) {
            let mut row = div().flex().items_center().gap(px(m::SPACING));
            for &h in group {
                let i = Harness::ALL.iter().position(|&a| a == h).unwrap();
                let installed = self.choices.available[i];
                let mut b = Button::new(h.name()).enabled(!self.busy && installed && self.choices.offline.is_none()).on_click(cx.listener(move |v: &mut Self, _, cx| v.start(h, cx)));
                if !installed {
                    b = b.tip(olo_kit::tr!("Install {} to start it here.", h.binary()));
                }
                row = row.child(b);
            }
            body = body.child(row);
        }
        body
    }
}

// Keep room for the default ring while placement is busy. The spacer
// between the first two buttons adds one more gap.
fn prompt_footer(width: f32, buttons: &[f32]) -> (f32, bool) {
    let space = width - buttons.iter().sum::<f32>() - 2. * olo_kit::widgets::DEFAULT_RING;
    let gaps = buttons.len() as f32;
    if space >= gaps * m::SPACING {
        (m::SPACING, false)
    } else if space >= gaps * m::TIGHT {
        (m::TIGHT, false)
    } else {
        (m::SPACING, true)
    }
}

#[test]
fn prompt_footer_includes_the_spacer_and_the_default_ring() {
    let four = [128., 80., 132., 150.];
    let three = [80., 80., 132.];
    for buttons in [&four[..], &three[..]] {
        let faces = buttons.iter().sum::<f32>() + 2. * olo_kit::widgets::DEFAULT_RING;
        let wide = faces + buttons.len() as f32 * m::SPACING;
        let tight = faces + buttons.len() as f32 * m::TIGHT;
        assert_eq!(prompt_footer(wide, buttons), (m::SPACING, false));
        assert_eq!(prompt_footer(wide - 0.5, buttons), (m::TIGHT, false));
        assert_eq!(prompt_footer(tight, buttons), (m::TIGHT, false));
        assert_eq!(prompt_footer(tight - 0.5, buttons), (m::SPACING, true));
    }
    assert!(prompt_footer(455., &four).1);
    assert!(!prompt_footer(360. - 2. * m::WINDOW_INSET, &three).1);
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
                    self.status = choices.offline.as_deref().map(olo_kit::words::of_said).unwrap_or_default();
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
                            Ok(_) => olo_kit::words::tr("Place the prompt, then press Return in the terminal to send it.").into(),
                            Err(reason) => olo_kit::words::of_said(reason),
                        };
                    }
                    self.ready = state.ok();
                }
            }
            Msg::Programs(serial, offered) if self.serial == serial && self.target.is_none() => {
                self.loading = false;
                self.migration_loaded(offered);
            }
            Msg::Copied(ok) => {
                self.busy = false;
                self.field.update(cx, |f, cx| f.set_enabled(true, cx));
                self.status = olo_kit::words::tr(if ok { "Copied. Paste into the agent’s prompt when it’s ready." } else { "The clipboard didn’t accept the prompt." }).into();
                self.failed = true;
                self.refresh(cx);
            }
            Msg::Programs(..) | Msg::Loaded(..) | Msg::Checked(..) => return,
            Msg::Started(result) => {
                self.busy = false;
                if self.migration.is_some() {
                    self.field.update(cx, |field, cx| field.set_enabled(true, cx));
                }
                match result {
                    Ok(t) => self.switch(Some(Target::Started(t)), cx),
                    Err(reason) => {
                        self.failed = true;
                        self.status = olo_kit::words::of_said(&reason);
                    }
                }
            }
            Msg::Placed(result) => {
                self.busy = false;
                if let Err(reason) = result {
                    self.field.update(cx, |f, cx| f.set_enabled(true, cx));
                    self.failed = true;
                    self.status = olo_kit::words::of_said(&reason);
                    self.refresh(cx);
                } else if let Some(agent) = &self.target {
                    if cx.is_window_active() {
                        if let Some(review) = &self.migration {
                            ui::placed_in_split(review.origin, agent.key());
                        } else {
                            ui::placed_otalk(agent.key());
                        }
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
            Msg::Back if !self.busy && self.migration.is_none() => self.switch(None, cx),
            Msg::Expand if !self.busy && self.migration.is_none() => {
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
            "switch-agent" if !self.busy && self.migration.is_none() => self.switch(None, cx),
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
            Some(a) => olo_kit::tr!("{} for {}", self.request.title, a.name()),
            None => self.request.title.clone(),
        };
        let mut header = div().flex().items_center().gap(px(m::SPACING)).child(div().flex_1().min_w_0().child(StringView::new(title).cut(true).bold(true)));
        let assist = self.migration.is_some();
        let copy_only = matches!(&self.target, Some(Target::Started(t)) if t.harness == Harness::OpenCode);
        if !assist && self.target.is_none() && !self.expanded {
            header = header.child(Button::new("Show exact text").enabled(!self.busy).on_click(cx.msg_with(|_| Msg::Expand)));
        } else if !copy_only {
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
        let back = if self.expanded { "Back" } else { "Switch Agent…" };
        let measure = |label| button_width(label, false);
        let place_title = if assist { "Place in Pane" } else { "Place in Tab" };
        let cancel = if assist { "Close" } else { "Defer" };
        let (gap, split) = if assist {
            if self.target.is_none() {
                page = page.child(self.migration_options(cx, width));
            }
            prompt_footer(width, &[cancel, "Copy Prompt", if self.target.is_none() { "Open Split" } else { place_title }].map(measure))
        } else if self.target.is_some() {
            prompt_footer(width, &[back, "Defer", "Copy Prompt", "Place in Tab"].map(measure))
        } else if self.expanded {
            prompt_footer(width, &[back, "Defer", "Copy Prompt"].map(measure))
        } else {
            (m::SPACING, false)
        };
        let mut footer = div().flex().flex_shrink_0().items_center().gap(px(gap));
        if assist || self.expanded || self.target.is_some() {
            let doc = ScrollView::new(&self.scroll)
                .auto_hide(true)
                .focused(self.field.read(cx).is_focused())
                .background(theme::palette().document_background)
                .child(div().flex().flex_col().p(px(m::TIGHT)).child(&self.field));
            page = page.child(StringView::new("Prompt")).child(div().flex_1().min_h(px(2. * m::CONTROL_HEIGHT)).child(doc));
            if !assist {
                footer = footer.child(Button::new(back).enabled(!self.busy).on_click(cx.msg_with(|_| Msg::Back)));
            }
        } else {
            page = page.child(self.chooser(cx, width, compact));
        }
        if !self.status.is_empty() {
            page = page.child(StringView::new(self.status.clone()).wrap(true));
        } else if !compact && !assist {
            page = page.child(StringView::new("The prompt includes the otalk skill path and your request. You can edit it before placing it.").wrap(true).dim(true));
        }
        footer = footer.child(div().flex_1());
        footer = footer.child(Button::new(cancel).on_click(cx.listener(|_v: &mut Self, _, cx| cx.request_close())));
        if split {
            page = page.child(footer);
            footer = div().flex().flex_shrink_0().items_center().justify_end().gap(px(m::SPACING));
        }
        if assist || self.expanded || self.target.is_some() {
            footer =
                footer.child(Button::new("Copy Prompt").default(!assist && self.ready.is_none() && !self.busy).enabled(!self.busy).on_click(cx.listener(|v: &mut Self, _, cx| v.deliver(true, cx))));
        }
        if assist && self.target.is_none() {
            footer = footer.child(Button::new("Open Split").enabled(self.can_split()).on_click(cx.listener(|v: &mut Self, _, cx| v.start_split(cx))));
        } else if self.target.is_some() && !copy_only {
            let place = self.ready.is_some() && !self.busy;
            footer = footer.child(Button::new(place_title).default(!assist && place).enabled(place).on_click(cx.listener(|v: &mut Self, _, cx| v.deliver(false, cx))));
        } else if !assist && !self.expanded {
            footer = footer.child(Button::new("Cancel").on_click(cx.listener(|_v: &mut Self, _, cx| cx.request_close())));
        }
        page.child(footer)
    }
}

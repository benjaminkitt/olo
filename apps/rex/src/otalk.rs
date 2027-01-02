//! Migrate Shortcuts reviews its prompt here before an agent gets it. The
//! window opens the agent beside the setup pane. Only the person places
//! the prompt there.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use olo_kit::{
    Child, Cx, Element, InteractiveElement as _, KeyDownEvent, ParentElement as _, ScrollHandle, Styled as _, View, WindowHandle, WindowOptions, div, metrics as m, px, theme,
    widgets::{Button, ScrollView, StringView, TextField, button_width, text_field},
};
use olo_rex_manage::Otalk;

pub(crate) mod migration;

use crate::{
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

// Keep the terminal's hot path free of locks while the review is closed.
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

fn open(hub: Arc<RexHub>, request: Otalk, migration: migration::Review) -> Result<(), String> {
    if !olo_xdg::experimental::otalk_enabled() {
        return Err("Enable OTalk in Preferences ▸ Experimental first.".into());
    }
    request.validate()?;
    if let Some(s) = SLOT.lock().unwrap_or_else(|e| e.into_inner()).as_ref().filter(|s| s.window.is_open()) {
        // One review at a time. Its edited prompt stays as it is.
        s.window.with(|cx| cx.activate_window());
        return Ok(());
    }
    let spec = WindowOptions::new("Migrate Shortcuts", 560., 472.).floating().min_size(360., 320.).fits_content();
    let window = olo_kit::open_window(spec, move |cx| Picker::new(hub, request, migration, cx));
    *SLOT.lock().unwrap_or_else(|e| e.into_inner()) = Some(Slot { window, key: None, queued: false });
    OPEN.store(true, Ordering::Relaxed);
    Ok(())
}

enum Msg {
    Changed,
    Refresh,
    Programs(u64, Vec<Harness>),
    Copied(bool),
    Started(Result<LocalTab, String>),
    Checked(u64, Result<Arc<LocalAgent>, String>),
    Placed(Result<(), String>),
}

struct Picker {
    hub: Arc<RexHub>,
    request: Otalk,
    migration: migration::Review,
    field: Child<TextField>,
    scroll: ScrollHandle,
    target: Option<LocalTab>,
    ready: Option<Arc<LocalAgent>>,
    serial: u64,
    loading: bool,
    busy: bool,
    status: String,
    failed: bool,
    cancel: Arc<AtomicBool>,
}

impl Picker {
    fn new(hub: Arc<RexHub>, request: Otalk, migration: migration::Review, cx: &mut Cx<Self>) -> Self {
        let scroll = ScrollHandle::new();
        let field = text_field(cx, |f| f.name("Prompt").multiline(false).max_len(24 * 1024).scrolled_by(&scroll).with_text(request.prompt.clone()));
        let mut this = Self {
            hub,
            request,
            migration,
            field,
            scroll,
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
        let serial = self.serial;
        if let Some(tab) = self.target.clone() {
            let hub = self.hub.clone();
            cx.work(
                move || {
                    let agent = tab.agent(&hub)?.map(Arc::new).ok_or_else(|| "Waiting for the agent to open its prompt…".to_owned())?;
                    otalk_delivery::readiness(&hub, &agent)?;
                    Ok(agent)
                },
                move |r| Msg::Checked(serial, r),
            );
        } else {
            cx.work(|| Harness::MIGRATION.into_iter().filter(|&h| otalk_tabs::MigrationAnchor::offers(h)).collect(), move |programs| Msg::Programs(serial, programs));
        }
    }

    fn review(&mut self, tab: LocalTab, cx: &mut Cx<Self>) {
        self.serial += 1;
        self.loading = false;
        self.failed = false;
        self.ready = None;
        cx.set_window_title(olo_kit::words::tr("Review Prompt"));
        if let Some(s) = SLOT.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            s.key = Some(tab.key.clone());
        }
        self.target = Some(tab);
        self.status = olo_kit::words::tr("Checking the selected tab…").into();
        // The server has already focused this split.
        self.refresh(cx);
        cx.after(Duration::from_millis(200), Msg::Refresh);
        cx.invalidate();
    }

    fn by_hand(&self, cx: &Cx<Self>) -> bool {
        olo_xdg::experimental::otalk_enabled() && !self.busy && cx.is_window_active() && !olo_kit::agent::invoking()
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
}

// Leave the room a default button's ring needs, as the kit's alerts do.
// The spacer before Close adds one more gap.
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
    let buttons = [80., 80., 132.];
    let faces = buttons.iter().sum::<f32>() + 2. * olo_kit::widgets::DEFAULT_RING;
    let wide = faces + buttons.len() as f32 * m::SPACING;
    let tight = faces + buttons.len() as f32 * m::TIGHT;
    assert_eq!(prompt_footer(wide, &buttons), (m::SPACING, false));
    assert_eq!(prompt_footer(wide - 0.5, &buttons), (m::TIGHT, false));
    assert_eq!(prompt_footer(tight, &buttons), (m::TIGHT, false));
    assert_eq!(prompt_footer(tight - 0.5, &buttons), (m::SPACING, true));
    assert!(!prompt_footer(360. - 2. * m::WINDOW_INSET, &buttons).1);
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
            Msg::Programs(..) | Msg::Checked(..) => return,
            Msg::Copied(ok) => {
                self.busy = false;
                self.field.update(cx, |f, cx| f.set_enabled(true, cx));
                self.status = olo_kit::words::tr(if ok { "Copied. Paste into the agent’s prompt when it’s ready." } else { "The clipboard didn’t accept the prompt." }).into();
                self.failed = true;
                self.refresh(cx);
            }
            Msg::Started(result) => {
                self.busy = false;
                self.field.update(cx, |field, cx| field.set_enabled(true, cx));
                match result {
                    Ok(tab) => self.review(tab, cx),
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
                } else if let Some(tab) = &self.target {
                    if cx.is_window_active() {
                        ui::placed_in_split(self.migration.origin, &tab.key);
                    }
                    cx.close_window();
                }
            }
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
            _ => return false,
        }
        true
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        // The request still belongs to the setup page. Dismiss this
        // copy if the app has closed and the user turns OTalk off.
        if !olo_xdg::experimental::otalk_enabled() {
            self.cancel.store(true, Ordering::Release);
            cx.request_close();
            return div();
        }
        let width = f32::from(cx.viewport_size().width) - 2. * m::WINDOW_INSET;
        let title = match &self.target {
            Some(tab) => olo_kit::tr!("{} for {}", self.request.title, tab.harness.name()),
            None => self.request.title.clone(),
        };
        let mut header = div().flex().items_center().gap(px(m::SPACING)).child(div().flex_1().min_w_0().child(StringView::new(title).cut(true).bold(true)));
        let copy_only = self.target.as_ref().is_some_and(|tab| tab.harness == Harness::OpenCode);
        if !copy_only {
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
        if self.target.is_none() {
            page = page.child(self.migration_options(cx, width));
        }
        let action = if self.target.is_none() { "Open Split" } else { "Place in Pane" };
        let (gap, split) = prompt_footer(width, &["Close", "Copy Prompt", action].map(|label| button_width(label, false)));
        let doc = ScrollView::new(&self.scroll)
            .auto_hide(true)
            .focused(self.field.read(cx).is_focused())
            .background(theme::palette().document_background)
            .child(div().flex().flex_col().p(px(m::TIGHT)).child(&self.field));
        page = page.child(StringView::new("Prompt")).child(div().flex_1().min_h(px(2. * m::CONTROL_HEIGHT)).child(doc));
        if !self.status.is_empty() {
            page = page.child(StringView::new(self.status.clone()).wrap(true));
        }
        let close = Button::new("Close").on_click(cx.listener(|_v: &mut Self, _, cx| cx.request_close()));
        let mut footer = div().flex().flex_shrink_0().items_center().gap(px(gap)).child(div().flex_1()).child(close);
        if split {
            page = page.child(footer);
            footer = div().flex().flex_shrink_0().items_center().justify_end().gap(px(m::SPACING));
        }
        footer = footer.child(Button::new("Copy Prompt").enabled(!self.busy).on_click(cx.listener(|v: &mut Self, _, cx| v.deliver(true, cx))));
        if self.target.is_none() {
            footer = footer.child(Button::new(action).enabled(self.can_split()).on_click(cx.listener(|v: &mut Self, _, cx| v.start_split(cx))));
        } else if !copy_only {
            footer = footer.child(Button::new(action).enabled(self.ready.is_some() && !self.busy).on_click(cx.listener(|v: &mut Self, _, cx| v.deliver(false, cx))));
        }
        page.child(footer)
    }
}

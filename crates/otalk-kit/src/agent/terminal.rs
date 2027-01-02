//! A local Rex pane. The stream applies output and grid changes in server
//! order. Only this child owns the captured rows, selection gestures and focus.

mod input;

use std::{
    cell::Cell,
    collections::VecDeque,
    sync::{Arc, Mutex, TryLockError},
    time::{Duration, Instant},
};

use anyhow::{Result, ensure};
use olo_kit::{
    Bounds, ContentMask, CursorStyle, Cx, Element, FocusHandle, InteractiveElement as _, MouseButton, ParentElement as _, Pixels, RenderImage, Styled as _, TimerId, View, agent, div, px, style,
    theme, widgets::SlimScrollBar,
};
use olo_rex_term::{
    frame::Frame,
    settings::{PADDING, TermLook},
    terminal_pane::{self, Metrics, PanePaintArgs, PaneVisualState},
    themes,
};
use olo_rex_vt::{GhosttyTerminal, RenderState, ScrollbarState, TerminalTheme, input::MouseEncoder};

use super::{
    local::Choice,
    stream::{Event, Stream},
};
use input::Action;

const INSET: f32 = 2.0;

pub(super) enum Message {
    Transport(Box<Event>),
    Layout(Bounds<Pixels>),
    Caret(Bounds<Pixels>),
    Scroll(f32),
    Clipboard(u64, Option<String>),
    Picture(u64, (u32, u64), Option<Arc<RenderImage>>),
}

pub(super) struct Pane {
    stream: Stream,
    connected: bool,
    display: Option<Arc<Mutex<GhosttyTerminal>>>,
    render: Option<RenderState>,
    frame: Frame,
    visual: PaneVisualState,
    focus: FocusHandle,
    caret: Cell<Option<Bounds<Pixels>>>,
    preedit: String,
    command_chord: Option<String>,
    look: TermLook,
    metrics: Metrics,
    theme: TerminalTheme,
    palette_key: Option<u64>,
    bounds: Option<Bounds<Pixels>>,
    requested: Option<(u16, u16, u32, u32)>,
    grid: (u16, u16),
    history: ScrollbarState,
    mouse: Option<MouseEncoder>,
    held: Option<olo_rex_vt::input::MouseButton>,
    selected: bool,
    pending: VecDeque<Action>,
    next_paste: u64,
    retry: Option<TimerId>,
    updating: Option<(Instant, TimerId)>,
    revision: u64,
}

impl Pane {
    pub(super) fn new(choice: Choice, cx: &mut Cx<Self>) -> Self {
        let send = cx.messenger();
        let stream = Stream::start(choice, move |event| send.send(Message::Transport(Box::new(event))));
        let look = TermLook::default();
        Self {
            stream,
            connected: false,
            display: None,
            render: None,
            frame: Frame::new(),
            visual: PaneVisualState::default(),
            focus: FocusHandle::new(),
            caret: Cell::new(None),
            preedit: String::new(),
            command_chord: None,
            metrics: Metrics::from_settings(cx.scale_factor(), &look),
            theme: themes::resolve_theme(&look, &theme::palette()),
            look,
            palette_key: None,
            bounds: None,
            requested: None,
            grid: (0, 0),
            history: ScrollbarState::default(),
            mouse: None,
            held: None,
            selected: false,
            pending: VecDeque::new(),
            next_paste: 0,
            retry: None,
            updating: None,
            revision: 0,
        }
    }

    pub(super) fn focus(&self, cx: &mut Cx<Self>) {
        self.focus.focus(cx);
    }

    fn live(&self) -> bool {
        self.connected && self.display.is_some() && self.render.is_some()
    }

    pub(super) fn place(&mut self, prompt: String, cx: &mut Cx<Self>) -> Result<()> {
        ensure!(!agent::invoking(), "Place the prompt from the agent window.");
        ensure!(self.live() && cx.is_window_active(), "Wait for the agent terminal to connect.");
        ensure!(self.pending.is_empty() && self.preedit.is_empty(), "Finish typing or pasting in the terminal first.");
        self.stream.place(prompt)
    }

    fn transport(&mut self, event: Event, cx: &mut Cx<Self>) {
        match event {
            Event::Display(display) => {
                self.display = Some(display);
                self.render = RenderState::new().ok();
                if self.render.is_none() {
                    cx.emit(Event::Error("Couldn’t prepare the terminal display.".into()));
                }
                self.palette_key = None;
                self.fit(cx);
                cx.invalidate();
            }
            Event::Changed => cx.invalidate_at_frame(),
            event => {
                match &event {
                    Event::Connected(_) => {
                        self.connected = true;
                        self.fit(cx);
                        cx.invalidate();
                    }
                    Event::Closed { .. } => {
                        self.connected = false;
                        self.clear_input(cx);
                        self.preedit.clear();
                        self.held = None;
                        cx.invalidate();
                    }
                    Event::Error(_) => self.clear_input(cx),
                    _ => {}
                }
                cx.emit(event);
            }
        }
    }

    fn fit(&mut self, cx: &mut Cx<Self>) {
        let Some(bounds) = self.bounds.filter(|_| self.live()) else { return };
        let width = f32::from(bounds.size.width) - 2.0 * INSET;
        let height = f32::from(bounds.size.height) - 2.0 * INSET;
        if width <= 2.0 * PADDING.0 || height <= 2.0 * PADDING.1 {
            return;
        }
        let (cols, rows) = self.metrics.grid_size(width, height, PADDING);
        let (cw, ch) = self.metrics.device_cell();
        let size = (cols, rows, cw, ch);
        if self.requested != Some(size) {
            self.requested = Some(size);
            if let Err(error) = self.stream.resize(cols, rows, cw, ch) {
                cx.emit(Event::Error(error.to_string()));
            }
        }
    }

    // A worker can be applying a chunk of output. Retry only while it
    // holds the terminal, without making the window wait for it. Input
    // goes out first. A window out of sight can put off drawing until it
    // is back, and a paste answered there would wait with it.
    fn retry(&mut self, cx: &mut Cx<Self>) {
        if self.retry.is_none() {
            self.retry = Some(cx.after_do(Duration::from_millis(8), |this, cx| {
                this.retry = None;
                this.drain(cx);
                cx.invalidate_at_frame();
            }));
        }
    }

    fn prepare(&mut self, cx: &mut Cx<Self>) {
        self.stream.painted();
        if self.metrics.scale != cx.scale_factor() || self.metrics.size != self.look.font_size {
            self.metrics = Metrics::from_settings(cx.scale_factor(), &self.look);
            self.fit(cx);
        }
        self.drain(cx);
        let Some(display) = self.display.clone() else { return };
        let mut term = match display.try_lock() {
            Ok(term) => term,
            Err(TryLockError::WouldBlock) => return self.retry(cx),
            Err(TryLockError::Poisoned(_)) => {
                self.connected = false;
                self.display = None;
                self.clear_input(cx);
                cx.emit(Event::Error("The agent terminal stopped updating.".into()));
                return;
            }
        };
        let palette = theme::palette();
        let t = palette.terminal_in(palette.mode);
        let key = style::key((&t.name, t.background, t.foreground, t.cursor, t.selection, t.ansi));
        if self.palette_key != Some(key) {
            self.theme = themes::resolve_theme(&self.look, &palette);
            let _ = term.apply_theme(&self.theme);
            self.palette_key = Some(key);
        }
        // Keep the last complete screen during a synchronized update.
        // A program that never ends the update cannot freeze the pane.
        let limit = Duration::from_secs(1);
        if self.connected && term.dec_mode(2026) {
            let (since, _) = self.updating.get_or_insert_with(|| (Instant::now(), cx.after_do(limit, |_, cx| cx.invalidate())));
            if since.elapsed() < limit {
                return;
            }
        } else if let Some((_, timer)) = self.updating.take() {
            cx.cancel(timer);
        }
        let Some(render) = &mut self.render else { return };
        let Ok(missing) = self.frame.capture(render, &term) else { return };
        self.grid = term.size();
        self.history = term.scrollbar();
        self.selected = term.has_selection();
        drop(term);
        // The worker could have released the lock between drain and
        // capture. Keep the pending input's retry in that case.
        if self.pending.is_empty()
            && let Some(timer) = self.retry.take()
        {
            cx.cancel(timer);
        }
        for key in missing {
            let display = display.clone();
            let owner = self.frame.owner;
            cx.work(
                move || {
                    let image = display.lock().ok()?.kitty_image_rgba(key.0).filter(|img| img.generation == key.1)?;
                    terminal_pane::rgba_to_render_image(&image.rgba, image.width, image.height)
                },
                move |image| Message::Picture(owner, key, image),
            );
        }
    }

    fn paint(&self, g: &mut olo_kit::Painter, bounds: Bounds<Pixels>, focused: bool, active: bool) -> Option<Bounds<Pixels>> {
        let inner = style::inset(g, bounds, INSET);
        let mut caret = None;
        if let Some(display) = &self.display {
            if let Ok(mut term) = display.try_lock() {
                g.with_content_mask(Some(ContentMask { bounds: inner }), |g| {
                    caret = terminal_pane::paint_pane(
                        g,
                        inner,
                        PanePaintArgs {
                            term: &mut term,
                            frame: &self.frame,
                            theme: &self.theme,
                            metrics: &self.metrics,
                            focused: focused && self.live(),
                            window_active: active,
                            copy_mode: None,
                            search_matches: &[],
                            hover_link: None,
                            preedit: (!self.preedit.is_empty()).then_some(&self.preedit),
                            predicted: None,
                        },
                        &self.visual,
                    );
                });
            } else {
                g.paint_again_within(0.0);
            }
        } else {
            style::fill_rect(g, inner, themes::hsla(self.theme.background));
        }
        g.set_cursor_style(CursorStyle::IBeam, inner);
        style::sunken(g, bounds, &theme::palette(), focused && self.live());
        g.agent(agent::Node { role: "Terminal", name: Some("Agent terminal".into()), bounds, focused, enabled: self.live(), selected: Some(self.selected), ..Default::default() });
        caret
    }
}

impl View for Pane {
    type Message = Message;

    fn message(&mut self, msg: Message, cx: &mut Cx<Self>) {
        match msg {
            Message::Transport(event) => self.transport(*event, cx),
            Message::Layout(bounds) => {
                self.bounds = Some(bounds);
                self.fit(cx);
            }
            Message::Caret(bounds) => {
                if self.live() && self.focus.is_focused(cx) && self.caret.get() == Some(bounds) {
                    cx.set_ime_position(bounds);
                }
            }
            Message::Scroll(to) => self.enqueue(Action::Scroll(to), cx),
            Message::Clipboard(ticket, text) => self.pasted(ticket, text, cx),
            Message::Picture(owner, key, image) => {
                if owner == self.frame.owner
                    && let Some(slot) = self.frame.textures.get_mut(&key)
                {
                    *slot = image;
                    self.revision = self.revision.wrapping_add(1);
                    cx.invalidate();
                }
            }
        }
    }

    fn command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        self.focus.is_focused(cx) && self.edit(command, cx)
    }

    fn window_activated(&mut self, _: bool, cx: &mut Cx<Self>) {
        cx.invalidate();
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        self.prepare(cx);
        let focused = self.focus.is_focused(cx);
        let active = cx.is_window_active();
        if !focused {
            self.preedit.clear();
            self.caret.set(None);
        }
        let view = cx.view_ref();
        let at = self.history;
        let bar = SlimScrollBar::new("otalk-agent-scroll", at.offset as f32, at.len as f32, at.total as f32).on_scroll(move |to: &f32, wcx| view.send(wcx, Message::Scroll(*to)));
        let cursor = self.frame.header.as_ref().map(|(_, c)| (c.viewport_pos, c.visible, c.blinking, c.wide_tail, c.password_input, c.style as u8));
        let key = style::key((
            self.frame.owner,
            self.frame.revision,
            self.revision,
            self.palette_key,
            cursor,
            self.history.offset,
            self.live(),
            self.metrics.scale.to_bits(),
            self.metrics.size.to_bits(),
            focused,
            active,
            &self.preedit,
        ));
        let send = cx.messenger();
        div()
            .id("otalk-agent-terminal")
            .track_focus(&self.focus)
            .on_focus_changed(|_, cx| cx.invalidate_owner())
            .size_full()
            .relative()
            .on_key_down(cx.listener(Self::key_down))
            .on_text_input(cx.text_input())
            .text_purpose(olo_kit::TextPurpose::Terminal)
            .on_mouse_down(MouseButton::Left, cx.listener(Self::mouse_down))
            .on_mouse_down(MouseButton::Right, cx.listener(Self::context))
            .on_drag_move(cx.listener(Self::drag))
            .on_window_mouse_up(cx.listener(Self::release))
            .on_scroll_wheel(cx.listener(Self::wheel))
            .child(
                cx.canvas(move |this, g, b| {
                    let cursor = this.paint(g, b, focused, active);
                    if focused
                        && this.caret.replace(cursor) != cursor
                        && let Some(bounds) = cursor
                    {
                        send.send(Message::Caret(bounds));
                    }
                })
                .paint_key(key)
                .on_bounds_changed(cx.msg_with(|b: &Bounds<Pixels>| Message::Layout(*b)))
                .size_full(),
            )
            .child(div().absolute().inset(px(INSET)).child(bar))
    }
}

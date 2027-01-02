//! The window’s end of a request: what the engine said last, and the
//! terminal. The stream applies output and grid changes in server order.
//! Only this view owns the captured rows, a selection and the keyboard.

mod input;

use std::{
    cell::Cell,
    collections::VecDeque,
    mem,
    sync::{Arc, TryLockError},
    time::{Duration, Instant, SystemTime},
};

use olo_kit::{
    Bounds, ContentMask, CursorStyle, Cx, Element, FocusHandle, InteractiveElement as _, MouseButton, ParentElement as _, Pixels, RenderImage, Size, Styled as _, TimerId, View, agent, app_kit::pool,
    div, px, style, theme, tr, widgets::SlimScrollBar,
};
use olo_rex_term::{
    frame::Frame,
    settings::{PADDING, TermLook},
    terminal_pane::{self, Metrics, PanePaintArgs, PaneVisualState},
    themes,
};
use olo_rex_vt::{RenderState, ScrollbarState, TerminalTheme, input::MouseEncoder};
use tokio::sync::watch;

use super::{
    Notice, Request,
    engine::{Engine, News},
    memory::Files,
    progress::{Doing, Progress, State, Step},
    stream::{Colors, Link, Look, Terminal},
};
use input::Action;

const INSET: f32 = 2.0;
/// A key that was meant for the page must not answer a question that came
/// up in its place.
const UNREAD: Duration = Duration::from_millis(500);

pub(super) enum Message {
    News(News),
    Focus,
    Layout(Bounds<Pixels>),
    Caret(Bounds<Pixels>),
    Scroll(f32),
    Clipboard(u64, Option<String>),
    Picture(u64, (u32, u64), Option<Arc<RenderImage>>),
}

pub(super) struct Pane {
    /// None in a test that says itself how the request stands.
    engine: Option<Engine>,
    files: Option<Files>,
    pub state: Arc<State>,
    pub ready: bool,
    /// The person’s last choice of Show Terminal. None until it is read.
    shown: Option<bool>,
    /// The terminal’s share of New App, as the person left it.
    pub share: Option<f32>,
    link: Option<Link>,
    /// This window has the tab, and keys go there.
    ours: bool,
    /// The terminal came up by itself.
    revealed: Option<Instant>,
    /// What the tab is to look like, for the engine.
    wanted: watch::Sender<Look>,
    room: Option<Size<Pixels>>,
    display: Option<Terminal>,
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
    /// The display has the theme.
    themed: bool,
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
    pub(super) fn new(request: Option<Request>, cx: &mut Cx<Self>) -> Self {
        let look = TermLook::default();
        let (wanted, wants) = watch::channel(Look::default());
        let mut pane = Self {
            engine: None,
            files: request.as_ref().map(|request| Files::new(&request.profile, &request.id)),
            state: Arc::new(State::saved()),
            ready: false,
            shown: None,
            share: None,
            link: None,
            ours: false,
            revealed: None,
            wanted,
            room: None,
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
            themed: false,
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
        };
        // Claude Code’s first page already has the colors of this window.
        pane.recolor();
        let send = cx.messenger();
        pane.engine = request.map(|request| {
            let tell = Arc::new(move |news| {
                send.send(Message::News(news));
            });
            Engine::start(request, true, wants, tell)
        });
        pane
    }

    pub(super) fn ask(&mut self, cx: &mut Cx<Self>) {
        self.press(Engine::ask, Progress::Starting, cx);
    }

    pub(super) fn sign_in(&mut self, cx: &mut Cx<Self>) {
        self.press(Engine::sign_in, Progress::SigningIn, cx);
    }

    pub(super) fn stop(&mut self, cx: &mut Cx<Self>) {
        self.press(Engine::stop, Progress::Saved, cx);
    }

    /// Show at once what a press began. The engine says more in a moment.
    fn press(&mut self, order: fn(&Engine), progress: Progress, cx: &mut Cx<Self>) {
        self.recolor();
        if let Some(engine) = &self.engine {
            order(engine);
        }
        let mut steps = self.state.steps.clone();
        steps.retain(|step| !step.turning);
        if progress == Progress::Starting {
            steps.push(Step { doing: Doing::Starting, at: SystemTime::now(), turning: true });
        }
        self.state = Arc::new(State { progress, steps, ..State::saved() });
        self.ready = true;
        cx.emit(Notice::Changed);
    }

    pub(super) fn show_tab(&self) {
        if let Some(engine) = &self.engine {
            engine.show();
        }
    }

    pub(super) fn take_back(&self) {
        if let Some(engine) = &self.engine {
            engine.take_back();
        }
    }

    /// A test says how the request stands.
    #[cfg(test)]
    pub(super) fn tell(&mut self, state: State, cx: &mut Cx<Self>) {
        self.state = Arc::new(state);
        self.ready = true;
        cx.emit(Notice::Changed);
    }

    pub(super) fn focus(&self, cx: &mut Cx<Self>) {
        self.focus.focus(cx);
    }

    pub(super) fn revealed(&mut self) {
        self.revealed = Some(Instant::now());
    }

    fn unread(&self) -> bool {
        self.revealed.is_some_and(|at| at.elapsed() < UNREAD)
    }

    pub(super) fn shown(&self) -> bool {
        self.shown.unwrap_or(false)
    }

    pub(super) fn keep_shown(&mut self, shown: bool) {
        self.shown = Some(shown);
        if let Some(files) = self.files.clone() {
            pool::run(move || files.keep_shown(shown)).detach();
        }
    }

    /// The size of the box that the terminal stands in, frame included. It
    /// counts while the terminal is hidden too.
    pub(super) fn room(&mut self, room: Size<Pixels>) {
        self.room = Some(room);
        self.fit();
    }

    fn live(&self) -> bool {
        self.ours && self.link.is_some() && self.display.is_some() && self.render.is_some()
    }

    fn hear(&mut self, news: News, cx: &mut Cx<Self>) {
        match news {
            News::Kept { shown, share } => {
                self.shown.get_or_insert(shown);
                self.share = share;
                cx.emit(Notice::Changed);
            }
            News::State { order, ready, state } => {
                // An answer to an earlier press is old.
                let newest = self.engine.as_ref().is_some_and(|engine| engine.newest() == order);
                if newest && (self.ready != ready || self.state != state) {
                    self.ready = ready;
                    self.state = state;
                    cx.emit(Notice::Changed);
                }
            }
            News::Display(link, display) => {
                self.link = Some(link);
                self.display = Some(display);
                // Rows, pictures and a selection belong to one terminal.
                self.frame = Frame::new();
                self.visual = PaneVisualState::default();
                self.selected = false;
                if let Some((_, timer)) = self.updating.take() {
                    cx.cancel(timer);
                }
                self.render = RenderState::new().ok();
                if self.render.is_none() {
                    cx.emit(Notice::Failed(tr!("Couldn’t draw the terminal.").into()));
                }
                self.themed = false;
                cx.invalidate();
            }
            News::Changed => cx.invalidate_at_frame(),
            News::Held(ours) => {
                self.ours = ours;
                self.let_go(cx);
            }
            News::Closed => {
                self.link = None;
                self.ours = false;
                self.let_go(cx);
            }
            News::Failed(reason) => cx.emit(Notice::Failed(reason)),
        }
    }

    /// What was typed for one owner of the tab is not for the next one.
    fn let_go(&mut self, cx: &mut Cx<Self>) {
        self.clear_input(cx);
        self.preedit.clear();
        self.held = None;
        cx.invalidate();
    }

    fn fit(&self) {
        let Some(room) = self.room else { return };
        let width = f32::from(room.width) - 2.0 * INSET;
        let height = f32::from(room.height) - 2.0 * INSET;
        if width <= 2.0 * PADDING.0 || height <= 2.0 * PADDING.1 {
            return;
        }
        let (cols, rows) = self.metrics.grid_size(width, height, PADDING);
        let (cw, ch) = self.metrics.device_cell();
        let size = Some((cols, rows, cw, ch));
        self.wanted.send_if_modified(|look| mem::replace(&mut look.size, size) != size);
    }

    /// Take the colors that the window has now.
    fn recolor(&mut self) {
        let palette = theme::palette();
        let t = palette.terminal_in(palette.mode);
        let key = style::key((&t.name, t.background, t.foreground, t.cursor, t.selection, t.ansi));
        if self.palette_key.replace(key) != Some(key) {
            self.theme = themes::resolve_theme(&self.look, &palette);
            self.themed = false;
            let colors = Some(Colors::of(&self.theme));
            self.wanted.send_if_modified(|look| {
                let other = look.colors != colors;
                look.colors = colors;
                other
            });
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
        if let Some(link) = &self.link {
            link.painted();
        }
        if self.metrics.scale != cx.scale_factor() || self.metrics.size != self.look.font_size {
            self.metrics = Metrics::from_settings(cx.scale_factor(), &self.look);
            self.fit();
        }
        self.recolor();
        self.drain(cx);
        let Some(display) = self.display.clone() else { return };
        let mut term = match display.try_lock() {
            Ok(term) => term,
            Err(TryLockError::WouldBlock) => return self.retry(cx),
            Err(TryLockError::Poisoned(_)) => {
                self.display = None;
                self.clear_input(cx);
                cx.emit(Notice::Failed(tr!("Couldn’t draw the terminal.").into()));
                return;
            }
        };
        if !mem::replace(&mut self.themed, true) {
            let _ = term.apply_theme(&self.theme);
        }
        // Keep the last complete screen during a synchronized update.
        // A program that never ends the update cannot freeze the pane.
        let limit = Duration::from_secs(1);
        if self.link.is_some() && term.dec_mode(2026) {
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
            Message::News(news) => self.hear(news, cx),
            Message::Focus => self.focus(cx),
            Message::Layout(bounds) => self.room(bounds.size),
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

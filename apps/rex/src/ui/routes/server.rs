//! OTalk has its own management connection. Keep this window on that
//! connection even when the standalone Rex Client is also running.

use crate::{
    server::{self, Stage},
    ui::{managed_host, server_ask, the_hub},
};
use olo_kit::{
    Child, Cx, Element, InteractiveElement as _, KeyDownEvent, View, WindowHandle, WindowOptions, div, style, theme,
    widgets::{self, ListModel, TextView},
};
use olo_rex_client::SshTarget;
use olo_rex_panels::server_panel::{self, PersonRow, ServerAsk, ServerDo};
use std::{rc::Rc, sync::Mutex, time::Duration};

static WINDOW: Mutex<Option<WindowHandle<ServerWindow>>> = Mutex::new(None);

pub(crate) fn open(key: &str, update: bool) {
    let hub = the_hub();
    let Some((name, target)) = managed_host(hub, key) else { return };
    let window = WINDOW.lock().unwrap_or_else(|e| e.into_inner()).clone().filter(|w| w.is_open());
    if let Some(window) = &window
        && server::current().is_some_and(|current| matches!(current.stage, Stage::Working { .. } | Stage::Confirm { .. }))
    {
        window.with(|cx| cx.activate_window());
        return;
    }
    if update {
        server::open_for_update(hub, name, target);
    } else {
        server::open(hub, name, target);
    }
    if let Some(window) = window {
        window.messenger().send(Event::Changed);
        window.with(|cx| cx.activate_window());
        return;
    }
    let options = WindowOptions { fixed: true, ..WindowOptions::new("Rex Server", server_panel::SERVER_WIDTH, 120.).dialog() };
    *WINDOW.lock().unwrap_or_else(|e| e.into_inner()) = Some(crate::ui::open_tool_window(options, move |cx| {
        let log = widgets::text_view(cx, |v| v.mono(true).size(style::SMALL_SIZE).wrap(false).clear_top(true).empty_text("Reading the log…"));
        cx.send(Event::Changed);
        ServerWindow { list: ListModel::new(false), rows: Rc::default(), chosen: None, log, log_key: None, phase: 0., timer: None }
    }));
}

pub(crate) fn changed() {
    if let Some(window) = WINDOW.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        window.messenger().send(Event::Changed);
    }
}

enum Event {
    Changed,
    Tick,
    Chosen,
    Request(SshTarget, u64, ServerAsk),
}

struct ServerWindow {
    list: ListModel,
    rows: Rc<Vec<PersonRow>>,
    chosen: Option<String>,
    log: Child<TextView>,
    log_key: Option<u64>,
    phase: f32,
    timer: Option<olo_kit::TimerId>,
}

impl olo_rex_panels::Holds for ServerWindow {
    fn server_rows(&self) -> &[PersonRow] {
        &self.rows
    }
}

impl View for ServerWindow {
    type Message = Event;

    fn window_closing(&mut self, cx: &mut Cx<Self>) {
        let mut window = WINDOW.lock().unwrap_or_else(|e| e.into_inner());
        if window.as_ref().is_some_and(|w| w.id() == cx.window_id()) {
            *window = None;
            drop(window);
            server::close(the_hub());
        }
    }

    fn message(&mut self, event: Event, cx: &mut Cx<Self>) {
        let Some(current) = server::current() else { return cx.request_close() };
        match event {
            Event::Request(target, confirm, request) => {
                if target != current.target || confirm != current.confirm_id {
                    return;
                }
                if matches!(request, ServerAsk::Do(ServerDo::Close)) {
                    return cx.request_close();
                }
                server_ask(the_hub(), request);
            }
            Event::Changed => {
                cx.set_window_title(olo_kit::tr!("Rex Server on {}", current.target.display()));
                let busy = matches!(current.stage, Stage::Looking | Stage::Working { .. });
                if busy && self.timer.is_none() {
                    self.phase = 0.;
                    self.timer = Some(cx.every(Duration::from_millis(100), || Event::Tick));
                } else if !busy && let Some(timer) = self.timer.take() {
                    cx.cancel(timer);
                }
            }
            Event::Chosen => self.chosen = self.list.state().single().and_then(|i| self.rows.get(i)).map(|p| p.name.clone()),
            Event::Tick => self.phase = (self.phase + 0.05) % 1.,
        }
        cx.invalidate();
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let Some(current) = server::current() else { return div() };
        crate::ui::tool_confirmation(cx, matches!(current.stage, Stage::Confirm { .. }));
        self.rows = Rc::new(server_panel::person_rows(&current));
        let chosen = self.chosen.as_ref().and_then(|name| self.rows.iter().position(|p| &p.name == name));
        if self.list.state().single() != chosen {
            self.list.state_mut().selected.clear();
            if let Some(i) = chosen {
                self.list.select_row(i);
            }
        }
        let look = theme::palette();
        let key = style::key((olo_kit::words::current().code, &current.log, current.log_range, current.log_of, current.log_reading, look.document_text, look.warning, look.failure));
        if self.log_key != Some(key) {
            self.log_key = Some(key);
            let (text, runs) = server_panel::log_text(current.log.as_deref().unwrap_or_default());
            let waiting = current.log_reading || current.log.is_none();
            self.log.update(cx, move |v, cx| {
                v.set_empty_text(if waiting { "Reading the log…" } else { "Nothing was written in that time." }, cx);
                let changed = v.text() != text;
                v.set_text(text, Some(runs), cx);
                if changed {
                    v.scroll_to_end(cx);
                }
            });
        }
        let request = || {
            let (target, confirm) = (current.target.clone(), current.confirm_id);
            move |action| Event::Request(target.clone(), confirm, action)
        };
        let (button, key, page, person, range) = (request(), request(), request(), request(), request());
        let panel = server_panel::render_server_panel(
            cx,
            &current,
            self.phase,
            &self.list,
            &self.rows,
            chosen,
            Some(self.log.element()),
            cx.msg_with(move |what: &ServerDo| button(ServerAsk::Do(what.clone()))),
            cx.msg_with(move |i: &usize| key(ServerAsk::Key(*i))),
            cx.msg_with(move |i: &usize| page(ServerAsk::Page(*i))),
            cx.msg_with(move |i: &usize| person(ServerAsk::Person(*i))),
            cx.msg_with(move |i: &usize| range(ServerAsk::Range(*i))),
            cx.msg_with(|_: &()| Event::Chosen),
        );
        panel.on_key_down(cx.listener(|_: &mut Self, key: &KeyDownEvent, cx| {
            if key.keystroke.key == "escape" {
                cx.stop_propagation();
                match server::current().map(|s| s.stage) {
                    Some(Stage::Confirm { .. } | Stage::Failed { .. }) => server::back(),
                    Some(Stage::Working { .. }) => {}
                    _ => cx.request_close(),
                }
            }
        }))
    }
}

//! The first launch keeps all addresses in memory until the desktop
//! confirms the choice. Cancel drops them without opening a profile.
use crate::{AppEvent, app, launch, preferences, profile};
use olo_browser::profiles::Home;
use olo_browser_engine::{Backend, package::Installation};
use olo_kit::{
    ClickEvent, Cx, Element, FocusHandle, InteractiveElement as _, KeyDownEvent, ParentElement as _, Proxy, Styled as _, View, WindowHandle, WindowOptions, div, metrics as m, px, settings,
    widgets::{AlertFrame, Button, alert_title, alert_width, button_row, paragraph},
    words::tr,
};
use olo_protocol::{Client, Reply, Request, browser::Engine};
use std::{
    io,
    time::{Duration, Instant},
};

pub fn needed(home: &Home) -> io::Result<bool> {
    if home.screen().is_some() {
        // Agent Screens rely on Ladybird masking sensitive controls in
        // the renderer before the frame reaches a screen capture.
        if preferences::chosen_backend() == Some(Backend::Chromium) {
            return Err(io::Error::other("Chromium cannot mask fields on an Agent Screen"));
        }
        preferences::override_backend(Backend::Ladybird);
        return Ok(false);
    }
    if preferences::chosen_backend().is_some() || olo_protocol::socket_path().is_none() {
        return Ok(false);
    }
    // Older desktops have no engine setting or request to save one.
    let settings = settings::current().ok_or_else(|| io::Error::other("Could not read Browser settings"))?;
    match settings.browser.engine {
        Some(Engine::Ask) => return Ok(true),
        Some(Engine::Chromium) => preferences::override_backend(Backend::Chromium),
        Some(Engine::Ladybird) | None => preferences::override_backend(Backend::Ladybird),
    }
    Ok(false)
}

pub struct Pending {
    pub window: WindowHandle<Chooser>,
    pub launches: Proxy,
    pub starts: Vec<launch::Start>,
}

impl Pending {
    pub fn open(starts: Vec<launch::Start>, launches: Proxy) -> Self {
        let width = alert_width(&[tr("Cancel"), "Chromium", "Ladybird"]).max(438.);
        let window = olo_kit::open_window(WindowOptions::alert(tr("Browser"), width, 1.), |cx| {
            cx.work(|| profile::engine_directory().and_then(|root| Installation::choices(&root)).ok(), Message::Offered);
            Chooser { focus: FocusHandle::new(), offered: None, checking: true, saving: false, failed: false }
        });
        Self { window, launches, starts }
    }
}

pub struct Chooser {
    focus: FocusHandle,
    offered: Option<Vec<Backend>>,
    checking: bool,
    saving: bool,
    failed: bool,
}

pub enum Message {
    Offered(Option<Vec<Backend>>),
    Choose(Option<Backend>),
    Saved(Backend, bool),
}

impl Chooser {
    fn available(&self, engine: Backend) -> bool {
        // A missing package still permits a choice and the Start Page.
        self.offered.as_ref().is_none_or(|list| list.contains(&engine))
    }

    fn choose(&mut self, choice: Option<Backend>, cx: &mut Cx<Self>) {
        if self.saving {
            return;
        }
        let Some(backend) = choice else {
            olo_kit::quit();
            return;
        };
        if self.checking || !self.available(backend) {
            return;
        }
        self.saving = true;
        self.failed = false;
        cx.work(
            move || {
                let engine = match backend {
                    Backend::Chromium => Engine::Chromium,
                    Backend::Ladybird => Engine::Ladybird,
                };
                let reply = Client::connect_until(Instant::now() + Duration::from_secs(5)).and_then(|mut client| client.request(&Request::SetBrowserEngine { engine }));
                matches!(reply, Ok(Reply::Ok))
            },
            move |ok| Message::Saved(backend, ok),
        );
        cx.invalidate();
    }
}

impl View for Chooser {
    type Message = Message;

    fn message(&mut self, message: Message, cx: &mut Cx<Self>) {
        match message {
            Message::Offered(engines) => {
                self.offered = engines;
                self.checking = false;
            }
            Message::Choose(engine) => return self.choose(engine, cx),
            Message::Saved(backend, true) => app(AppEvent::Chosen(backend)),
            Message::Saved(_, false) => {
                self.saving = false;
                self.failed = true;
            }
        }
        cx.invalidate();
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        self.focus.focus_if_none(cx);
        let default = if self.available(Backend::Ladybird) { Backend::Ladybird } else { Backend::Chromium };
        let mut buttons = button_row().child(Button::new("Cancel").enabled(!self.saving).on_click(cx.msg_with(|_: &ClickEvent| Message::Choose(None))));
        let mut text = div()
            .flex()
            .flex_col()
            .gap(px(m::SPACING))
            .child(alert_title("Choose a browser engine").wrap(true))
            .child(paragraph("Browser will remember your choice. You can change it in Preferences under Browser."));
        for backend in [Backend::Chromium, Backend::Ladybird] {
            let available = self.available(backend);
            if !available {
                text = text.child(paragraph(olo_kit::tr!("This copy of Browser doesn’t include {}.", backend.name())));
            }
            buttons = buttons.child(
                Button::new(backend.name())
                    .default(default == backend)
                    .enabled(available && !self.saving && !self.checking)
                    .on_click(cx.msg_with(move |_: &ClickEvent| Message::Choose(Some(backend)))),
            );
        }
        if self.failed {
            text = text.child(paragraph("Browser couldn’t save your choice. Try again."));
        } else if self.saving {
            text = text.child(paragraph("Saving your choice…"));
        }
        div()
            .size_full()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(move |view: &mut Self, event: &KeyDownEvent, cx| {
                if event.keystroke.modifiers.modified() {
                    return;
                }
                match event.keystroke.key.as_str() {
                    "escape" => view.choose(None, cx),
                    "enter" => view.choose(Some(default), cx),
                    _ => return,
                }
                cx.stop_propagation();
            }))
            .child(AlertFrame::new("browser").child(text).child(div().h(px(m::WINDOW_INSET))).child(buttons))
    }
}

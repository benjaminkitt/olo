//! A sign-in question belongs to one unlocked desktop. Locking the
//! screen discards that question and any answer still in the window.
use crate::panels::{AskpassReply, AskpassRequest};
use olo_kit::{
    Child, Cx, Element, ParentElement as _, Styled as _, View, WindowHandle, WindowOptions, div, links, metrics as m, px,
    widgets::{self, Button, LinkKind, LinkText, StringView, TextControl, TextField, TextFieldEvent, Words, WordsLink},
};
use std::{
    collections::HashMap,
    sync::{Mutex, OnceLock, mpsc},
};
use tokio::sync::watch;

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) struct Screen {
    visible: bool,
    generation: u64,
}

struct Display {
    screen: watch::Sender<Screen>,
    prompts: Mutex<HashMap<u64, WindowHandle<Login>>>,
}

static DISPLAY: OnceLock<Display> = OnceLock::new();

impl Display {
    fn new() -> Self {
        Self { screen: watch::channel(Screen { visible: false, generation: 0 }).0, prompts: Mutex::default() }
    }

    fn visible(&self, visible: bool) {
        let mut open = self.prompts.lock().unwrap_or_else(|e| e.into_inner());
        let mut screen = *self.screen.borrow();
        if screen.visible == visible {
            return;
        }
        screen.visible = visible;
        screen.generation = screen.generation.wrapping_add(1);
        self.screen.send_replace(screen);
        if !visible {
            let retired = std::mem::take(&mut *open);
            drop(open);
            for (_, window) in retired {
                window.close();
            }
        }
    }
}

pub(super) fn start() {
    if crate::alternate::profile().is_none() || DISPLAY.set(Display::new()).is_err() {
        return;
    }
    olo_kit::settings::watch_power(|p| DISPLAY.get().unwrap().visible(!p.locked && !p.display_asleep && !p.screen_saver));
}

pub(crate) fn available() -> bool {
    screen().is_none_or(|s| s.visible)
}

pub(crate) fn screen() -> Option<Screen> {
    DISPLAY.get().map(|d| *d.screen.borrow())
}

/// A slow host can send its first question after the screen has locked
/// and unlocked, or after the user has removed the host. Tie both the
/// pending windows and any late questions to the original attempt.
pub(crate) struct Attempt {
    pub(crate) screen: Screen,
    windows: Mutex<Option<Vec<u64>>>,
}

pub(crate) struct SigningIn(pub(crate) std::sync::Arc<Attempt>);

impl SigningIn {
    pub(crate) fn new(screen: Screen) -> Self {
        Self(std::sync::Arc::new(Attempt { screen, windows: Mutex::new(Some(Vec::new())) }))
    }
}

impl Drop for SigningIn {
    fn drop(&mut self) {
        let ids = self.0.windows.lock().unwrap_or_else(|e| e.into_inner()).take();
        for id in ids.into_iter().flatten() {
            dismiss(id);
        }
    }
}

fn present(attempt: Option<&Attempt>, open: impl FnOnce() -> Option<u64>) -> Option<u64> {
    let Some(attempt) = attempt else { return open() };
    let mut windows = attempt.windows.lock().unwrap_or_else(|e| e.into_inner());
    let ids = windows.as_mut()?;
    // A banner or a completed challenge may already have gone away.
    if !ids.is_empty() {
        let shown = DISPLAY.get()?.prompts.lock().unwrap_or_else(|e| e.into_inner());
        ids.retain(|id| shown.contains_key(id));
    }
    let id = open()?;
    ids.push(id);
    Some(id)
}

/// Subscribe before checking so unlocking between the two cannot be lost.
pub(crate) async fn wait_for_desktop() -> Option<Screen> {
    let mut state = DISPLAY.get()?.screen.subscribe();
    let visible = state.wait_for(|s| s.visible).await.ok()?;
    Some(*visible)
}

fn words(text: &str) -> Words {
    if text.len() > 16 * 1024 {
        return Words { text: olo_kit::words::tr("The sign-in message was too long.").to_string(), ..Default::default() };
    }
    let found = links::find_with_policy(text, links::Policy::WebOnly)
        .into_iter()
        .filter(|link| {
            let Some(value) = text.get(link.range.clone()) else { return false };
            value.starts_with("https://")
                && value == link.target
                && value.len() <= 2048
                && !value.contains('\\')
                && !value.chars().any(links::hidden_in_link)
                && url::Url::parse(value).is_ok_and(|u| u.has_host() && u.username().is_empty() && u.password().is_none())
        })
        .map(|link| WordsLink { range: link.range, target: link.target.clone().into(), tip: link.target.into(), kind: LinkKind::Place, written: true })
        .collect();
    Words { text: text.to_owned(), links: found, ..Default::default() }
}

struct Login {
    id: u64,
    stamp: Screen,
    title: String,
    text: Child<LinkText>,
    open: Option<String>,
    field: Option<Child<TextField>>,
    reply: Option<mpsc::Sender<AskpassReply>>,
}

fn dismiss(id: u64) {
    if let Some(display) = DISPLAY.get() {
        let window = display.prompts.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
        if let Some(window) = window {
            window.close();
        }
    }
}

struct Notice(u64);
impl Drop for Notice {
    fn drop(&mut self) {
        dismiss(self.0);
    }
}

fn show(stamp: Screen, title: String, message: Words, echo: Option<bool>, reply: Option<mpsc::Sender<AskpassReply>>) -> Option<u64> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let display = DISPLAY.get()?;
    let mut prompts = display.prompts.lock().unwrap_or_else(|e| e.into_inner());
    if !stamp.visible || *display.screen.borrow() != stamp {
        return None;
    }
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    // A host can ask while another host's terminal has the keyboard.
    // Let the user return to that terminal without answering this question.
    let options = WindowOptions { fixed: true, ..WindowOptions::new("Sign In", 480., 160.).dialog().no_parent() };
    let window = olo_kit::open_window(options, move |cx| {
        olo_kit::agent::protect(cx, true);
        let open = (message.links.len() == 1).then(|| message.links[0].target.to_string());
        let text = widgets::link_text(cx, "sign-in-instructions");
        text.update(cx, |field, cx| field.set(message, Default::default(), cx));
        cx.subscribe(&text, |view: &mut Login, event: &widgets::LinkTextEvent, cx| {
            let widgets::LinkTextEvent::Go { target, .. } = event;
            if view.active(cx) {
                links::open_with_policy(target, links::Policy::WebOnly);
            }
        });
        let field = echo.map(|echo| {
            let entry = widgets::text_field(cx, |f| f.name("Answer").password(!echo));
            entry.focus(cx);
            cx.subscribe(&entry, |view: &mut Login, event: &TextFieldEvent, cx| {
                if matches!(event, TextFieldEvent::Entered) {
                    view.answer(cx);
                }
            });
            entry
        });
        Login { id, stamp, title, text, open, field, reply }
    });
    prompts.insert(id, window);
    Some(id)
}

pub(crate) fn ask(stamp: Screen, request: AskpassRequest, attempt: Option<&Attempt>) -> AskpassReply {
    let (title, body, echo) = match request {
        AskpassRequest::Secret { title, prompt, echo } => {
            if prompt.len() > 16 * 1024 || title.len() > 1024 {
                return AskpassReply::Secret(None);
            }
            (title, words(&prompt), Some(echo))
        }
        AskpassRequest::ConfirmHostKey { host, port, fingerprint, key_type, changed } => {
            if changed {
                return AskpassReply::Confirm(false);
            }
            let title = olo_kit::words::tr("Unknown SSH Host Key").to_string();
            let text = olo_kit::tr!("Check the key for {}:{} before connecting.\n{} · {}", host, port, key_type, fingerprint);
            (title, Words { text: text.to_string(), ..Default::default() }, None)
        }
    };
    let (send, receive) = mpsc::channel();
    let cancelled = || if echo.is_some() { AskpassReply::Secret(None) } else { AskpassReply::Confirm(false) };
    let Some(id) = present(attempt, || show(stamp, title, body, echo, Some(send))) else { return cancelled() };
    let response = receive.recv().ok();
    dismiss(id);
    let live = attempt.is_none_or(|a| a.windows.lock().unwrap_or_else(|e| e.into_inner()).is_some());
    response.filter(|_| live && screen() == Some(stamp)).unwrap_or_else(cancelled)
}

pub(crate) fn login_notice(host: &str, message: &str, attempt: Option<&Attempt>) -> Option<Box<dyn Send>> {
    let body = words(message);
    if body.links.is_empty() {
        return None;
    }
    let stamp = attempt.map(|a| a.screen).or_else(screen)?;
    let id = present(attempt, || show(stamp, host.to_owned(), body, None, None))?;
    Some(Box::new(Notice(id)))
}

pub(super) fn network_login(title: String, body: &str) {
    if let Some(current) = screen() {
        let _ = show(current, title, words(body), None, None);
    }
}

impl Login {
    // Closing a window posts to its looper. Ignore input that was already
    // queued when the connection or the desktop retired the window.
    fn active(&self, cx: &Cx<Self>) -> bool {
        cx.is_window_active() && screen() == Some(self.stamp) && DISPLAY.get().is_some_and(|d| d.prompts.lock().unwrap_or_else(|e| e.into_inner()).contains_key(&self.id))
    }

    fn answer(&mut self, cx: &mut Cx<Self>) {
        if !self.active(cx) {
            return;
        }
        if let Some(reply) = self.reply.take() {
            let response = if let Some(field) = &self.field {
                let text = field.read(cx).text().to_owned();
                field.update(cx, |f, cx| f.set_text("", cx));
                AskpassReply::Secret(Some(text))
            } else {
                AskpassReply::Confirm(true)
            };
            let _ = reply.send(response);
        }
        cx.request_close();
    }
}

impl View for Login {
    type Message = ();

    fn window_closing(&mut self, _: &mut Cx<Self>) {
        self.reply.take();
        if let Some(display) = DISPLAY.get() {
            display.prompts.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.id);
        }
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let mut page = div().w_full().flex().flex_col().gap(px(m::SECTION)).p(px(m::WINDOW_INSET)).child(StringView::new(self.title.clone()).bold(true).wrap(true)).child(self.text.element());
        if let Some(field) = &self.field {
            page = page.child(TextControl::new(cx, field));
        }
        let mut buttons = div().w_full().flex().items_center().gap(px(m::SPACING));
        if let Some(url) = self.open.clone() {
            buttons = buttons.child(Button::new("Open").on_click(cx.listener(move |view: &mut Self, _, cx| {
                if view.active(cx) {
                    links::open_with_policy(&url, links::Policy::WebOnly);
                }
            })));
        }
        buttons = buttons.child(div().flex_1());
        if self.reply.is_some() {
            let secret = self.field.is_some();
            buttons = buttons
                .child(Button::new(if secret { "Cancel" } else { "Reject" }).default(!secret).on_click(cx.listener(|_: &mut Self, _, cx| cx.request_close())))
                .child(Button::new(if secret { "Authenticate" } else { "Trust & Connect" }).default(secret).on_click(cx.listener(|view: &mut Self, _, cx| view.answer(cx))));
        } else {
            buttons = buttons.child(Button::new("Done").default(true).on_click(cx.listener(|_: &mut Self, _, cx| cx.request_close())));
        }
        page.child(buttons)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_locked_screen_retires_the_old_sign_in() {
        let display = Display::new();
        assert!(!display.screen.borrow().visible);
        display.visible(true);
        let before = *display.screen.borrow();
        display.visible(true);
        assert!(before == *display.screen.borrow());
        display.visible(false);
        display.visible(true);
        assert!(before != *display.screen.borrow());
    }

    #[test]
    fn locking_retires_the_visible_login_and_delays_a_new_one() {
        let Some(desk) = crate::ui::client_tests::Desk::open("ui::sign_in::tests::locking_retires_the_visible_login_and_delays_a_new_one") else { return };
        let display = DISPLAY.get_or_init(Display::new);
        display.visible(true);
        let first = screen().unwrap();
        let prompts = crate::panels::OloAskpass::new(|| {}, || {});
        let connecting = SigningIn::new(first);
        let delayed = prompts.during(&connecting);
        let (send, receive) = mpsc::channel();
        let id = show(first, "Host".into(), words("Visit https://example.com/login"), Some(false), Some(send)).unwrap();
        let window = display.prompts.lock().unwrap().get(&id).unwrap().clone();
        let options = olo_kit::lint::drawn(&window, |cx| cx.update_main_view(|login: &mut Login, _| (login.open.is_some(), login.field.is_some())).unwrap());
        assert_eq!(options, (true, true));
        display.visible(false);
        assert!(matches!(receive.recv_timeout(std::time::Duration::from_secs(5)), Err(mpsc::RecvTimeoutError::Disconnected)));
        assert!(show(first, "Host".into(), Words::default(), None, None).is_none());
        desk.hub.rt.block_on(async {
            let waiting = wait_for_desktop();
            tokio::pin!(waiting);
            tokio::select! {
                biased;
                _ = &mut waiting => panic!("a locked desktop must wait"),
                _ = tokio::task::yield_now() => {}
            }
            display.visible(true);
            let visible = tokio::time::timeout(std::time::Duration::from_secs(5), waiting).await.unwrap();
            assert!(visible == screen() && visible != Some(first));
        });
        assert!(available());
        assert!(show(first, "Host".into(), Words::default(), None, None).is_none());
        // An earlier connection may send its first question after unlock.
        // A removed address can still have a request in the worker queue.
        let removed = {
            let closing = SigningIn::new(screen().unwrap());
            prompts.during(&closing)
        };
        let (done, replies) = mpsc::channel();
        std::thread::spawn(move || {
            for login in [delayed, removed] {
                let _ = done.send(login.confirm_host_key("test.invalid", 22, "fixture", "ssh-ed25519", false));
            }
        });
        for _ in 0..2 {
            assert_eq!(replies.recv_timeout(std::time::Duration::from_secs(5)), Ok(false));
        }
        assert!(display.prompts.lock().unwrap().is_empty());
    }

    #[test]
    fn sign_in_links_must_be_explicit_https_addresses_without_credentials() {
        let message = words("Use https://example.com/sign-in or https://id.example.com/auth.");
        assert_eq!(message.links.len(), 2);
        assert_eq!(message.links[1].target.as_ref(), "https://id.example.com/auth");
        for bad in ["http://example.com", "www.example.com", "https://a:code@example.com", "file:///tmp", "rex://settings"] {
            assert!(words(bad).links.is_empty(), "{bad}");
        }
    }
}

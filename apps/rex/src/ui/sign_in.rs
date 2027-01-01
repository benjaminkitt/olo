//! A sign-in question belongs to one unlocked desktop. Locking the
//! screen discards that question and any answer still in the window.
use crate::panels::{AskpassReply, AskpassRequest};
use olo_kit::{
    Child, Cx, Element, ParentElement as _, SharedString, Styled as _, View, WindowHandle, WindowOptions, div, links, metrics as m, px,
    widgets::{self, Button, LinkKind, LinkText, StringView, TextControl, TextField, TextFieldEvent, Words, WordsLink},
};
use olo_rex_client::ssh::Verified;
use std::{
    collections::HashMap,
    net::Shutdown,
    os::unix::net::UnixStream,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
};
use tokio::sync::watch;
use zeroize::Zeroizing;

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) struct Screen {
    visible: bool,
    generation: u64,
}

struct Display {
    screen: watch::Sender<Screen>,
    prompts: Mutex<HashMap<u64, Prompt>>,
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
    host: String,
    current: Box<dyn Fn(&str) -> bool + Send + Sync>,
    windows: Mutex<Option<Vec<u64>>>,
}

pub(crate) struct SigningIn(pub(crate) std::sync::Arc<Attempt>);

impl SigningIn {
    pub(crate) fn new(screen: Screen, host: String, current: impl Fn(&str) -> bool + Send + Sync + 'static) -> Self {
        Self(Arc::new(Attempt { screen, host, current: Box::new(current), windows: Mutex::new(Some(Vec::new())) }))
    }
}

impl Attempt {
    fn is_current(&self) -> bool {
        screen() == Some(self.screen) && self.live() && (self.current)(&self.host)
    }

    fn live(&self) -> bool {
        self.windows.lock().unwrap_or_else(|e| e.into_inner()).is_some()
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

/// Only the worker receives a saved login. The window can request a
/// choice or cancel it, including while Passwords is still opening.
#[derive(Default)]
struct Choice {
    retired: AtomicBool,
    socket: Mutex<Option<UnixStream>>,
}

impl Choice {
    fn retired(&self) -> bool {
        self.retired.load(Ordering::Acquire)
    }

    fn keep(&self, socket: UnixStream) {
        let mut held = self.socket.lock().unwrap_or_else(|e| e.into_inner());
        if self.retired() {
            let _ = socket.shutdown(Shutdown::Both);
        } else {
            *held = Some(socket);
        }
    }

    fn stop(&self) {
        self.retired.store(true, Ordering::Release);
        if let Some(socket) = self.socket.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = socket.shutdown(Shutdown::Both);
        }
    }
}

struct Prompt {
    window: WindowHandle<Login>,
    choice: Option<Arc<Choice>>,
}

impl Prompt {
    fn close(self) {
        if let Some(choice) = self.choice {
            choice.stop();
        }
        self.window.close();
    }
}

pub(crate) fn retire_logins() {
    let Some(display) = DISPLAY.get() else { return };
    let prompts = display.prompts.lock().unwrap_or_else(|e| e.into_inner());
    for prompt in prompts.values() {
        if let Some(choice) = &prompt.choice {
            choice.stop();
            prompt.window.update(|_, cx| cx.invalidate());
        }
    }
}

enum Answer {
    Typed(AskpassReply),
    Choose,
}

struct Login {
    id: u64,
    stamp: Screen,
    title: SharedString,
    text: Child<LinkText>,
    open: Option<String>,
    field: Option<Child<TextField>>,
    reply: Option<mpsc::Sender<Answer>>,
    choice: Option<Arc<Choice>>,
    picking: bool,
    problem: Option<&'static str>,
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

fn show(stamp: Screen, title: SharedString, message: Words, echo: Option<bool>, reply: Option<mpsc::Sender<Answer>>, choice: Option<Arc<Choice>>) -> Option<u64> {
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
    let chooser = choice.clone();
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
        Login { id, stamp, title, text, open, field, reply, choice: chooser, picking: false, problem: None }
    });
    prompts.insert(id, Prompt { window, choice });
    Some(id)
}

pub(crate) fn ask(stamp: Screen, request: AskpassRequest, attempt: Option<&Attempt>) -> AskpassReply {
    let (title, body, echo) = match request {
        AskpassRequest::Secret { title, prompt, echo } => {
            if prompt.len() > 16 * 1024 || title.len() > 1024 {
                return AskpassReply::Secret(None);
            }
            (title.into(), words(&prompt), Some(echo))
        }
        AskpassRequest::ConfirmHostKey { host, port, fingerprint, key_type, changed } => {
            if changed {
                return AskpassReply::Confirm(false);
            }
            let text = olo_kit::tr!("Check the key for {}:{} before connecting.\n{} · {}", host, port, key_type, fingerprint);
            ("Unknown SSH Host Key".into(), Words { text: text.to_string(), ..Default::default() }, None)
        }
    };
    let (send, receive) = mpsc::channel();
    let cancelled = || if echo.is_some() { AskpassReply::Secret(None) } else { AskpassReply::Confirm(false) };
    let Some(id) = present(attempt, || show(stamp, title, body, echo, Some(send), None)) else { return cancelled() };
    let response = match receive.recv() {
        Ok(Answer::Typed(answer)) => Some(answer),
        _ => None,
    };
    dismiss(id);
    let live = attempt.is_none_or(Attempt::live);
    response.filter(|_| live && screen() == Some(stamp)).unwrap_or_else(cancelled)
}

/// Called on the SSH worker only for a verified destination password
/// request. A canceled choice leaves the typed answer in the same field.
pub(crate) fn password(attempt: &Attempt, peer: &Verified, prompt: &str) -> Option<Zeroizing<String>> {
    use olo_keychain::app_login::{self, Error};
    let stamp = attempt.screen;
    let Some(scope) = crate::app_ssh::login_scope(&attempt.host, peer).filter(|_| attempt.is_current()) else {
        let request = AskpassRequest::Secret { title: "SSH Password".into(), prompt: prompt.to_owned(), echo: false };
        return match ask(stamp, request, Some(attempt)) {
            AskpassReply::Secret(Some(s)) => Some(Zeroizing::new(s)),
            _ => None,
        };
    };
    let choice = Arc::new(Choice::default());
    let (send, receive) = mpsc::channel();
    let account = Words { text: format!("{}@{}", scope.user, scope.destination()), ..Default::default() };
    let id = present(Some(attempt), || show(stamp, "Password".into(), account, Some(false), Some(send), Some(choice.clone())))?;
    password_answer(attempt, id, choice, receive, |choice| {
        let valid = || crate::app_ssh::login_scope(&attempt.host, peer).as_ref() == Some(&scope) && attempt.is_current() && !choice.retired();
        if !valid() {
            return Err(Error::Stale);
        }
        let answer = app_login::use_once(scope.clone(), |socket| choice.keep(socket));
        if !valid() {
            return Err(Error::Stale);
        }
        let answer = answer?;
        if answer.scope() != &scope {
            return Err(Error::Stale);
        }
        answer.into_password()
    })
}

fn password_answer(
    attempt: &Attempt,
    id: u64,
    choice: Arc<Choice>,
    receive: mpsc::Receiver<Answer>,
    mut request: impl FnMut(&Choice) -> Result<Zeroizing<String>, olo_keychain::app_login::Error>,
) -> Option<Zeroizing<String>> {
    use olo_keychain::app_login::Error;
    let _close = Notice(id);
    loop {
        match receive.recv().ok()? {
            Answer::Typed(AskpassReply::Secret(Some(text))) => return attempt.is_current().then_some(Zeroizing::new(text)),
            Answer::Typed(_) => return None,
            Answer::Choose => {}
        }
        let selected = request(&choice);
        choice.socket.lock().unwrap_or_else(|e| e.into_inner()).take();
        if !attempt.is_current() {
            return None;
        }
        let window = DISPLAY.get()?.prompts.lock().unwrap_or_else(|e| e.into_inner()).get(&id)?.window.clone();
        let problem = match selected {
            Ok(password) if !choice.retired() => return Some(password),
            Ok(_) | Err(Error::Stale) => Some("This permission changed. Review it again."),
            Err(Error::Canceled) => None,
            Err(Error::Locked) => Some("Passwords is locked."),
            Err(_) => Some("Passwords couldn’t provide this login."),
        };
        window.update(move |view, cx| {
            view.picking = false;
            view.problem = problem;
            if let Some(entry) = &view.field {
                entry.focus(cx);
            }
            cx.invalidate();
        });
    }
}

pub(crate) fn login_notice(host: &str, message: &str, attempt: Option<&Attempt>) -> Option<Box<dyn Send>> {
    let body = words(message);
    if body.links.is_empty() {
        return None;
    }
    let stamp = attempt.map(|a| a.screen).or_else(screen)?;
    let id = present(attempt, || show(stamp, SharedString::new(host), body, None, None, None))?;
    Some(Box::new(Notice(id)))
}

pub(super) fn network_login(title: String, body: &str) {
    if let Some(current) = screen() {
        let _ = show(current, title.into(), words(body), None, None, None);
    }
}

impl Login {
    // Closing a window posts to its looper. Ignore input that was already
    // queued when the connection or the desktop retired the window.
    fn active(&self, cx: &Cx<Self>) -> bool {
        cx.is_window_active() && screen() == Some(self.stamp) && DISPLAY.get().is_some_and(|d| d.prompts.lock().unwrap_or_else(|e| e.into_inner()).contains_key(&self.id))
    }

    fn choose(&mut self, cx: &mut Cx<Self>) {
        if olo_kit::agent::invoking() || !cx.is_window_shown() || !self.active(cx) || self.picking || self.choice.as_ref().is_none_or(|p| p.retired()) {
            return;
        }
        self.picking = self.reply.as_ref().is_some_and(|reply| reply.send(Answer::Choose).is_ok());
        self.problem = None;
        cx.invalidate();
    }

    fn answer(&mut self, cx: &mut Cx<Self>) {
        if !self.active(cx) || self.picking {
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
            let _ = reply.send(Answer::Typed(response));
        }
        cx.request_close();
    }
}

impl View for Login {
    type Message = ();

    fn window_closing(&mut self, _: &mut Cx<Self>) {
        self.reply.take();
        if let Some(choice) = self.choice.take() {
            choice.stop();
        }
        if let Some(display) = DISPLAY.get() {
            display.prompts.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.id);
        }
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        cx.set_window_title(olo_kit::words::tr("Sign In"));
        let mut page = div().w_full().flex().flex_col().gap(px(m::SECTION)).p(px(m::WINDOW_INSET)).child(StringView::new(self.title.clone()).bold(true).wrap(true)).child(self.text.element());
        if let Some(field) = &self.field {
            page = page.child(TextControl::new(cx, field));
        }
        if let Some(choice) = &self.choice {
            let button = Button::new("Choose from Passwords…").enabled(!self.picking && !choice.retired()).on_click(cx.listener(|view: &mut Self, _, cx| view.choose(cx)));
            page = page.child(div().w_full().flex().child(button));
            let status = if choice.retired() {
                Some("This permission changed. Review it again.")
            } else if self.picking {
                Some("Asking Passwords…")
            } else {
                self.problem
            };
            if let Some(status) = status {
                page = page.child(StringView::new(status).wrap(true));
            }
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
                .child(Button::new(if secret { "Cancel" } else { "Reject" }).default(!secret).on_click(cx.listener(|view: &mut Self, _, cx| {
                    if let Some(choice) = &view.choice {
                        choice.stop();
                    }
                    cx.request_close();
                })))
                .child(Button::new(if secret { "Authenticate" } else { "Trust & Connect" }).enabled(!self.picking).default(secret).on_click(cx.listener(|view: &mut Self, _, cx| view.answer(cx))));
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
        let connecting = SigningIn::new(first, "saved".into(), |_| true);
        let delayed = prompts.during(&connecting);
        let (send, receive) = mpsc::channel();
        let id = show(first, "Host".into(), words("Visit https://example.com/login"), Some(false), Some(send), None).unwrap();
        let window = display.prompts.lock().unwrap().get(&id).unwrap().window.clone();
        let options = olo_kit::lint::drawn(&window, |cx| cx.update_main_view(|login: &mut Login, _| (login.open.is_some(), login.field.is_some())).unwrap());
        assert_eq!(options, (true, true));
        display.visible(false);
        assert!(matches!(receive.recv_timeout(std::time::Duration::from_secs(5)), Err(mpsc::RecvTimeoutError::Disconnected)));
        assert!(show(first, "Host".into(), Words::default(), None, None, None).is_none());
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
        assert!(show(first, "Host".into(), Words::default(), None, None, None).is_none());
        // An earlier connection may send its first question after unlock.
        // A removed address can still have a request in the worker queue.
        let removed = {
            let closing = SigningIn::new(screen().unwrap(), "saved".into(), |_| true);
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

    fn open_password_test(display: &Display) -> (WindowHandle<Login>, u64, Arc<Choice>, mpsc::Receiver<Answer>) {
        use olo_kit::lint::{drawn, settle};
        let (send, receive) = mpsc::channel();
        let choice = Arc::new(Choice::default());
        let id = show(screen().unwrap(), "Password".into(), words("deploy@ci.example.test:22"), Some(false), Some(send), Some(choice.clone())).unwrap();
        let window = display.prompts.lock().unwrap().get(&id).unwrap().window.clone();
        drawn(&window, |cx| cx.headless_active(true));
        settle(&window);
        (window, id, choice, receive)
    }

    fn click(window: &WindowHandle<Login>, label: &'static str) {
        use olo_kit::lint::{DRAWN_GUARD, drawn};
        let label = olo_kit::words::tr(label);
        let at = drawn(window, move |cx| cx.agent_nodes().into_iter().find(|n| n.name.as_ref().is_some_and(|s| s.as_ref() == label)).expect("sign-in button").bounds.center());
        drawn(window, move |cx| cx.headless_click(at)).recv_timeout(DRAWN_GUARD).unwrap();
    }

    #[test]
    fn typed_and_saved_answers_stay_with_the_original_ssh_prompt() {
        use olo_keychain::app_login::Error;
        use olo_kit::lint::{DRAWN_GUARD, drawn, until_drawn};
        let Some(_desk) = crate::ui::client_tests::Desk::open("ui::sign_in::tests::typed_and_saved_answers_stay_with_the_original_ssh_prompt") else { return };
        let display = DISPLAY.get_or_init(Display::new);
        display.visible(true);
        #[derive(Clone, Copy)]
        enum Trial {
            Typed,
            Retry,
            Saved,
            Replaced,
        }
        for trial in [Trial::Typed, Trial::Retry, Trial::Saved, Trial::Replaced] {
            let current = Arc::new(AtomicBool::new(true));
            let active = current.clone();
            let opening = SigningIn::new(screen().unwrap(), "build-first".into(), move |host| host == "build-first" && active.load(Ordering::Acquire));
            let (window, id, choice, receive) = open_password_test(display);
            let (started, waiting) = mpsc::channel();
            let (resume, paused) = mpsc::channel();
            let (done, result) = mpsc::channel();
            let attempt = opening.0.clone();
            let worker = std::thread::spawn(move || {
                let mut count = 0;
                let answer = password_answer(&attempt, id, choice, receive, |_| {
                    count += 1;
                    match trial {
                        Trial::Typed => panic!("typed sign-in asked Passwords"),
                        Trial::Retry if count == 1 => return Err(Error::Declined),
                        Trial::Retry => return Err(Error::Canceled),
                        Trial::Replaced => {
                            started.send(()).unwrap();
                            paused.recv_timeout(DRAWN_GUARD).unwrap();
                        }
                        Trial::Saved => {}
                    }
                    Ok(Zeroizing::new("selected test answer".to_owned()))
                });
                let correct = match trial {
                    Trial::Typed | Trial::Retry => answer.is_some_and(|s| s.as_str() == "typed test answer"),
                    Trial::Saved => answer.is_some_and(|s| s.as_str() == "selected test answer"),
                    Trial::Replaced => answer.is_none(),
                };
                done.send((count, correct)).unwrap();
            });
            drawn(&window, |cx| cx.headless_text_input(olo_kit::TextInputEvent::Insert("typed test answer".into())));
            assert!(drawn(&window, |cx| olo_kit::agent::tree(cx).nodes.is_empty()));
            let expected = match trial {
                Trial::Typed => {
                    click(&window, "Authenticate");
                    0
                }
                Trial::Retry => {
                    for (language, title, heading) in [("de", "Anmelden", "Passwort"), ("en", "Sign In", "Password")] {
                        olo_kit::words::set(language);
                        olo_kit::refresh_all_windows();
                        let button = olo_kit::words::tr("Authenticate");
                        until_drawn(&window, "translated sign-in button", move |_, cx| cx.agent_nodes().iter().any(|n| n.role == "Button" && n.name.as_ref().is_some_and(|s| s.as_str() == button)));
                        drawn(&window, move |cx| {
                            assert_eq!(cx.window_title(), title);
                            let nodes = cx.agent_nodes();
                            for label in [heading, "deploy@ci.example.test:22"] {
                                assert!(nodes.iter().any(|n| n.role == "Label" && n.name.as_ref().is_some_and(|s| s.as_str() == label)));
                            }
                        });
                    }
                    let unavailable = olo_kit::words::tr("Passwords couldn’t provide this login.");
                    click(&window, "Choose from Passwords…");
                    until_drawn(&window, "the refusal", move |_, cx| cx.agent_nodes().iter().any(|n| n.name.as_ref().map(|s| s.as_str()) == Some(unavailable)));
                    click(&window, "Choose from Passwords…");
                    until_drawn(&window, "manual entry after Cancel", move |_, cx| {
                        let nodes = cx.agent_nodes();
                        !nodes.iter().any(|n| n.name.as_ref().map(|s| s.as_str()) == Some(unavailable))
                            && nodes.iter().any(|n| n.role == "Button" && n.enabled && n.name.as_ref().map(|s| s.as_str()) == Some(olo_kit::words::tr("Authenticate")))
                    });
                    click(&window, "Authenticate");
                    2
                }
                Trial::Saved => {
                    click(&window, "Choose from Passwords…");
                    1
                }
                Trial::Replaced => {
                    click(&window, "Choose from Passwords…");
                    waiting.recv_timeout(DRAWN_GUARD).unwrap();
                    current.store(false, Ordering::Release);
                    resume.send(()).unwrap();
                    1
                }
            };
            assert_eq!(result.recv_timeout(DRAWN_GUARD).unwrap(), (expected, true));
            worker.join().unwrap();
            assert!(display.prompts.lock().unwrap().is_empty());
        }
    }

    #[test]
    fn locking_during_a_password_choice_cancels_the_native_request() {
        use olo_kit::lint::{drawn, settle};
        use std::{io::Read, time::Duration};
        let Some(_desk) = crate::ui::client_tests::Desk::open("ui::sign_in::tests::locking_during_a_password_choice_cancels_the_native_request") else { return };
        let display = DISPLAY.get_or_init(Display::new);
        display.visible(true);
        let wait = Duration::from_secs(5);
        let (window, _, choice, receive) = open_password_test(display);
        assert!(receive.try_recv().is_err());
        click(&window, "Choose from Passwords…");
        assert!(matches!(receive.recv_timeout(wait), Ok(Answer::Choose)));
        let (local, mut pending) = UnixStream::pair().unwrap();
        pending.set_read_timeout(Some(wait)).unwrap();
        choice.keep(local);
        display.visible(false);
        display.visible(true);
        assert_eq!(pending.read(&mut [0]).unwrap(), 0);
        assert!(matches!(receive.recv_timeout(wait), Err(mpsc::RecvTimeoutError::Disconnected)));
        let (late, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(wait)).unwrap();
        choice.keep(late);
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);

        // An app update retires the old choice and leaves manual sign-in available.
        let (window, _, _, receive) = open_password_test(display);
        let revision = crate::app_ssh::LoginRevision::new(1);
        revision.advance(2);
        settle(&window);
        let changed = olo_kit::words::tr("This permission changed. Review it again.");
        assert!(drawn(&window, move |cx| cx.agent_nodes().into_iter().any(|n| n.name.as_ref().is_some_and(|name| name.as_ref() == changed))));
        click(&window, "Authenticate");
        assert!(matches!(receive.recv_timeout(wait), Ok(Answer::Typed(AskpassReply::Secret(Some(text)))) if text.is_empty()));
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

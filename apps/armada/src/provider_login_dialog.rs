//! Native BeOS dialog for signing in to or switching a remote host's direct
//! provider account (`agy` / Antigravity, `claude` / Claude Code, or `codex` / Codex).
//!
//! Flow:
//! 1. Starts an isolated sign-in session on the host via `olo-armadad` (never touches
//!    the existing working account unless sign-in completes).
//! 2. Displays the generated OAuth / device verification URL with **Open in Browser**
//!    and **Copy URL**, plus the one-time verification code when using device-auth (Codex).
//! 3. Accepts the pasted authorization code (Antigravity / Claude Code), or follows the
//!    sign-in until the person approves the device code (Codex).
//! 4. On completion, `olo-armadad` installs the new credential (`0600`) atomically and
//!    schedules restarts for agents that use the host's own account.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use olo_armada_proto::{AgyAuthStatus, AgyLoginSession, AgyLoginState, CliKind, Request, ResponseData};
use olo_kit::{
    Child, ClipboardItem, Cx, Element, IntoElement as _, ParentElement as _, Styled as _, View, WindowOptions, clipboard, div, metrics as m, open_window, px, style,
    widgets::{BBox, Button, Light, StringView, TextControl, TextField, TextFieldEvent, button_row, divider_for, inline_error, light},
};

use crate::transport::ArmadaConn;

pub type OnProviderSignedIn = Arc<dyn Fn(CliKind, AgyAuthStatus, Option<Warned>, Option<usize>) + Send + Sync>;

/// Only the cause of the warning belongs in an alert. Older hosts send
/// free text that may include account names, file paths and system errors.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Warned {
    PreviousFile,
    Disk,
    Other,
}

impl Warned {
    pub fn from_host(warning: &str) -> Self {
        if warning.starts_with("The new account is in use, though the older sign-in file at ") {
            Self::PreviousFile
        } else if warning.starts_with("The new account is in use, though the folder could not be synced to disk") {
            Self::Disk
        } else {
            Self::Other
        }
    }

    pub fn message(self) -> &'static str {
        olo_kit::words::tr(match self {
            Self::PreviousFile => "The previous sign-in file is still on the host. Check its permissions before removing it.",
            Self::Disk => "The host couldn’t finish saving the new sign-in. If it loses power, you may need to sign in again.",
            Self::Other => "Check the new account in Providers.",
        })
    }
}

#[derive(PartialEq)]
enum CopyButton {
    Url,
    DeviceCode,
}

pub struct ProviderLoginDialog {
    cli: CliKind,
    host_label: String,
    is_local: bool,
    conn: Arc<ArmadaConn>,
    current_status: AgyAuthStatus,
    session: Option<AgyLoginSession>,
    url_field: Child<TextField>,
    code_field: Child<TextField>,
    busy: bool,
    pending_copy: Option<Arc<()>>,
    copied: Option<CopyButton>,
    error: Option<String>,
    on_complete: OnProviderSignedIn,
    /// The sign-in the dialog has on the host, shared with its follows ([`Self::follow`]).
    owned: Arc<Mutex<Owned>>,
}

/// The sign-in a dialog has on the host, which the dialog ends however it closes, whatever
/// answer is still on its way to it.
#[derive(Default)]
struct Owned {
    /// The number of the dialog's latest follow. An older follow stops, and its answer is
    /// dropped, unless it is a completion: that is the dialog's whichever follow hears it.
    following: u64,
    /// The unfinished sign-in to end when the dialog closes or requests a new link.
    login_id: Option<String>,
    /// The dialog has closed, which stops every follow.
    closed: bool,
    /// Completions a follow has heard that are not handed on yet. The dialog hands them on
    /// when it closes, without asking the host again.
    heard: Vec<AgyLoginSession>,
    /// The sign-ins whose completion has been handed on, each once.
    handed: Vec<String>,
}

/// Hands completed sign-in `sess` of `cli` to `told` (the main window), unless it has been
/// handed on already. The dialog, its follows and its cancels all hand on through here.
fn hand_on(owned: &Mutex<Owned>, cli: CliKind, told: &OnProviderSignedIn, sess: &AgyLoginSession) {
    {
        let mut owned = owned.lock().unwrap();
        if owned.handed.contains(&sess.login_id) {
            return;
        }
        owned.handed.push(sess.login_id.clone());
        owned.heard.retain(|heard| heard.login_id != sess.login_id);
    }
    let (status, warned) = signed_in(cli, sess);
    told(cli, status, warned, sess.restarting_agents);
}

/// Takes a completion a follow or a cancel heard. While the dialog is open, it joins the
/// completions heard and the dialog (`to_dialog`) is told, which hands it on and closes. Once
/// the dialog has closed, or with no way to tell it, it is handed on at once. The check and
/// the note share one lock, so the dialog's Drop cannot miss it, and a newer sign-in's note
/// stays as it is.
fn heard_completion(owned: &Mutex<Owned>, to_dialog: Option<&olo_kit::Messenger<ProviderLoginMsg>>, cli: CliKind, told: &OnProviderSignedIn, sess: &AgyLoginSession) {
    let open = {
        let mut noted = owned.lock().unwrap();
        let open = !noted.closed && to_dialog.is_some();
        if open {
            if !noted.handed.contains(&sess.login_id) && !noted.heard.iter().any(|heard| heard.login_id == sess.login_id) {
                noted.heard.push(sess.clone());
            }
            if noted.login_id.as_deref() == Some(sess.login_id.as_str()) {
                noted.login_id = None;
            }
        }
        open
    };
    // (A dialog whose looper has ended takes no message, so the completion is handed on
    // here. Its Drop may hand on the same one from `heard`; `hand_on` keeps it to once.)
    match to_dialog {
        Some(to_dialog) if open && to_dialog.send(ProviderLoginMsg::SessionUpdated(0, Ok(sess.clone()))) => {}
        _ => hand_on(owned, cli, told, sess),
    }
}

/// Ends sign-in `login_id` on the host, from a worker. A sign-in that had completed before
/// the cancel reached it is taken as any completion heard is ([`heard_completion`]).
fn cancel_on(conn: &Arc<ArmadaConn>, owned: &Arc<Mutex<Owned>>, login_id: String, cli: CliKind, told: OnProviderSignedIn, to_dialog: Option<olo_kit::Messenger<ProviderLoginMsg>>) {
    let (conn, owned) = (conn.clone(), owned.clone());
    olo_kit::app_kit::pool::run(move || {
        if let Ok(ResponseData::AgyLoginSession(sess)) = conn.call(Request::AgyLoginCancel { login_id })
            && sess.state == AgyLoginState::Completed
        {
            heard_completion(&owned, to_dialog.as_ref(), cli, &told, &sess);
        }
    })
    .detach();
}

/// What the main window is told of a sign-in to `cli` that completed: the host's account,
/// and the warning if the sign-in has one.
fn signed_in(cli: CliKind, sess: &AgyLoginSession) -> (AgyAuthStatus, Option<Warned>) {
    let status = AgyAuthStatus {
        cli_available: true,
        signed_in: true,
        email: sess.email.clone(),
        auth_method: Some("oauth".into()),
        expires_at: None,
        detail: Some(olo_kit::tr!("Direct host sign-in ({})", provider_name(cli))),
    };
    (status, sess.warning.as_deref().map(Warned::from_host))
}

fn login_error(why: &str, provider: &str) -> String {
    // Earlier hosts named a failed setup step or returned the session ID.
    if why.starts_with("unknown provider login session") {
        return olo_kit::words::tr("This sign-in is no longer available. Start a new sign-in.").into();
    }
    if why.starts_with("create staging dir") || why.starts_with("write xdg-open shim") || why.starts_with("chmod xdg-open shim") {
        return olo_kit::words::tr("The host couldn’t create a private sign-in folder. Check the folder’s permissions and free space.").into();
    }
    if (why.starts_with("spawn ") && why.contains(" sign-in")) || why.ends_with("was not found on this host.") {
        return olo_kit::tr!("The host couldn’t start {}. Check that the program is installed and can run.", provider);
    }
    if why.starts_with("send authorization code") {
        return olo_kit::words::tr("The host couldn’t send the code to the sign-in program. Start a new sign-in.").into();
    }
    if why.contains(" ended without a sign-in Armada can install:") {
        return olo_kit::tr!("The host couldn’t verify the sign-in file from {}. Start a new sign-in.", provider);
    }
    olo_kit::words::of_said(why)
}

#[derive(Clone)]
pub enum ProviderLoginMsg {
    /// What the host last said of the sign-in, to the follow numbered first. (A completion
    /// heard by a cancel comes as number 0, which no follow has: the dialog takes any
    /// completion.)
    SessionUpdated(u64, Result<AgyLoginSession, String>),
    OpenUrl,
    CopyUrl,
    CopyDeviceCode,
    SubmitCode,
    Restart,
    Cancel,
    CodeChanged,
}

fn provider_name(cli: CliKind) -> &'static str {
    match cli {
        CliKind::Claude => "Claude Code",
        CliKind::Codex => "Codex",
        CliKind::Antigravity => "Antigravity",
        CliKind::Pi => "Pi",
        CliKind::Command => "Command",
    }
}

/// How often the dialog asks the host how its sign-in stands while it waits on the host,
/// and while it waits for the browser. (In a test, at once: its
/// host answers made-up states.)
#[cfg(not(test))]
const ASK_EVERY: Duration = Duration::from_millis(500);
#[cfg(not(test))]
const BROWSER_ASK_EVERY: Duration = Duration::from_secs(1);
#[cfg(test)]
const ASK_EVERY: Duration = Duration::from_millis(1);
#[cfg(test)]
const BROWSER_ASK_EVERY: Duration = Duration::from_millis(1);

/// What a follow of the sign-in asks the host first ([`ProviderLoginDialog::follow`]).
enum Ask {
    Start(CliKind),
    Submit { login_id: String, code: String },
    Poll(String),
}

/// Whether the dialog waits on the host before the person has anything to do: the sign-in is
/// starting or exchanging the code, or in the device-code form (`device`) its code is still
/// to come. A sign-in with an error to show is not waited on.
fn waiting(sess: &AgyLoginSession, device: bool) -> bool {
    sess.error.is_none() && (matches!(sess.state, AgyLoginState::Starting | AgyLoginState::Exchanging) || (device && sess.state == AgyLoginState::AwaitingCode && sess.device_code.is_none()))
}

/// Whether the sign-in has ended without signing in, so nothing in the dialog that needs it
/// stays live.
fn over(sess: &AgyLoginSession) -> bool {
    matches!(sess.state, AgyLoginState::Failed | AgyLoginState::Cancelled)
}

/// Whether the sign-in has ended, either way.
fn finished(sess: &AgyLoginSession) -> bool {
    over(sess) || sess.state == AgyLoginState::Completed
}

/// Whether a device code is still waiting for the person's approval in the browser.
fn approving(sess: &AgyLoginSession) -> bool {
    !matches!(sess.state, AgyLoginState::Completed | AgyLoginState::Failed | AgyLoginState::Cancelled) && sess.error.is_none()
}

impl Drop for ProviderLoginDialog {
    /// A closed dialog follows its sign-in no further, and ends it on the host if it has not
    /// finished: after Cancel, the window's close box, or anything else that closes it. A
    /// completion a follow heard and the dialog has not handed on yet is handed on here,
    /// whatever becomes of the cancel.
    fn drop(&mut self) {
        let (heard, unfinished) = {
            let mut owned = self.owned.lock().unwrap();
            owned.closed = true;
            (std::mem::take(&mut owned.heard), owned.login_id.clone())
        };
        for sess in &heard {
            hand_on(&self.owned, self.cli, &self.on_complete, sess);
        }
        if let Some(login_id) = unfinished {
            cancel_on(&self.conn, &self.owned, login_id, self.cli, self.on_complete.clone(), None);
        }
    }
}

impl ProviderLoginDialog {
    pub fn open_for_provider(cli: CliKind, host_label: String, is_local: bool, conn: Arc<ArmadaConn>, current_status: AgyAuthStatus, on_complete: OnProviderSignedIn) {
        let name = provider_name(cli);
        let title = if current_status.signed_in { olo_kit::tr!("Switch {} Account", name) } else { olo_kit::tr!("Sign In to {}", name) };
        // (Fixed: it follows what each stage shows down as well as up.)
        let opts = WindowOptions { fixed: true, ..WindowOptions::new(title, 550.0, 320.0).dialog().child() };
        open_window(opts, move |cx| Self::new(cli, host_label, is_local, conn, current_status, on_complete, cx));
    }

    fn new(cli: CliKind, host_label: String, is_local: bool, conn: Arc<ArmadaConn>, current_status: AgyAuthStatus, on_complete: OnProviderSignedIn, cx: &mut Cx<Self>) -> Self {
        let url_field = cx.new_view(|_| TextField::new().name("Sign-In URL"));
        let code_field = cx.new_view(|_| TextField::new().name("Authorization Code").hint("Paste the authorization code returned by the browser…"));

        cx.subscribe(&code_field, |this, ev: &TextFieldEvent, cx| match ev {
            TextFieldEvent::Changed | TextFieldEvent::Typed(_) => this.message(ProviderLoginMsg::CodeChanged, cx),
            TextFieldEvent::Entered => this.message(ProviderLoginMsg::SubmitCode, cx),
        });

        let mut dlg = Self {
            cli,
            host_label,
            is_local,
            conn,
            current_status,
            session: None,
            url_field,
            code_field,
            busy: true,
            pending_copy: None,
            copied: None,
            error: None,
            on_complete,
            owned: Arc::default(),
        };
        dlg.start_session(cx);
        dlg
    }

    /// Asks the host for a sign-in, from the dialog's opening state: no link, no code and no
    /// error, at every step (the design's "Starting over").
    fn start_session(&mut self, cx: &mut Cx<Self>) {
        self.session = None;
        self.busy = true;
        self.error = None;
        self.pending_copy = None;
        self.copied = None;
        for field in [&self.url_field, &self.code_field] {
            field.update(cx, |f, cx| {
                f.set_text(String::new(), cx);
                f.set_enabled(true, cx);
            });
        }
        let device = self.cli == CliKind::Codex;
        self.follow(Ask::Start(self.cli), move |s| waiting(s, device), ASK_EVERY, cx);
        cx.invalidate();
    }

    /// Whether step 2 is the device-code form: Codex's, known when the dialog opens, or any
    /// sign-in the host gives a device code.
    fn device_form(&self) -> bool {
        self.cli == CliKind::Codex || self.session.as_ref().is_some_and(|s| s.device_code.is_some())
    }

    /// Whether "Complete Sign-In" is live, and Return in "Auth Code:" with it: the paste form,
    /// a link to sign in with, a code pasted, nothing being sent, and the sign-in not over.
    fn can_complete(&self, cx: &mut Cx<Self>) -> bool {
        let Some(sess) = &self.session else { return false };
        sess.auth_url.is_some() && !self.busy && !over(sess) && !self.device_form() && !self.code_field.read(cx).text().trim().is_empty()
    }

    /// Asks the host `first`, then asks how the sign-in stands every `every` while
    /// `keep_on` holds, and gives the dialog the last answer. It stops at an answer that
    /// fails, and stops without a word when the dialog starts another follow or closes,
    /// unless the answer is a completion, which it gives the dialog all the same, or hands
    /// on itself once the dialog has closed. It keeps no count of its own: the host ends a
    /// sign-in it has waited on for ten minutes.
    ///
    /// Each answer's sign-in is noted in [`Owned`] before anything else, while it has not
    /// finished, so the dialog can end it whichever way it closes: a failed answer leaves the
    /// last one noted. A follow that finds it has been replaced ends a sign-in it heard of
    /// that nothing follows now.
    fn follow(&mut self, first: Ask, keep_on: impl Fn(&AgyLoginSession) -> bool + Send + 'static, every: Duration, cx: &mut Cx<Self>) {
        let number = {
            let mut owned = self.owned.lock().unwrap();
            owned.following += 1;
            owned.following
        };
        let owned = self.owned.clone();
        let conn = self.conn.clone();
        let messenger = cx.messenger();
        let (cli, told) = (self.cli, self.on_complete.clone());
        let name = provider_name(cli);
        olo_kit::app_kit::pool::run(move || {
            let current = |owned: &Owned| !owned.closed && owned.following == number;
            // (A follow still queued when the dialog closed or started again sends nothing: a
            // start sent then would end a newer sign-in.)
            let mut starting = matches!(&first, Ask::Start(_));
            if matches!(&first, Ask::Poll(_)) {
                std::thread::sleep(every);
            }
            let previous = {
                let mut noted = owned.lock().unwrap();
                if !current(&noted) || !noted.heard.is_empty() {
                    return;
                }
                if starting { noted.login_id.take() } else { None }
            };
            // The browser can finish while the person asks for a new link. Check
            // the first sign-in before asking the host to replace it.
            if let Some(login_id) = previous {
                let ended = conn.call(Request::AgyLoginCancel { login_id: login_id.clone() });
                match ended {
                    Ok(ResponseData::AgyLoginSession(sess)) if sess.login_id == login_id && sess.state == AgyLoginState::Completed => {
                        heard_completion(&owned, Some(&messenger), cli, &told, &sess);
                        return;
                    }
                    Ok(ResponseData::AgyLoginSession(sess)) if sess.login_id == login_id && over(&sess) => {}
                    Err(ref why) if why.starts_with("unknown provider login session") || why == "This sign-in is no longer available. Start a new sign-in." => {}
                    _ => {
                        let mut noted = owned.lock().unwrap();
                        if current(&noted) {
                            noted.login_id = Some(login_id);
                            drop(noted);
                            let why = olo_kit::words::tr("The host couldn’t confirm how sign-in ended. Check the connection and try again.");
                            messenger.send(ProviderLoginMsg::SessionUpdated(number, Err(why.into())));
                        } else {
                            drop(noted);
                            cancel_on(&conn, &owned, login_id, cli, told, Some(messenger));
                        }
                        return;
                    }
                }
                let noted = owned.lock().unwrap();
                if !current(&noted) || !noted.heard.is_empty() {
                    return;
                }
            }
            let (request, unexpected) = match first {
                Ask::Start(cli) => (Request::ProviderLoginStart { cli }, olo_kit::tr!("Unexpected reply starting {} sign-in.", name)),
                Ask::Submit { login_id, code } => (Request::AgyLoginSubmitCode { login_id, code }, olo_kit::words::tr("Unexpected reply submitting authorization code.").into()),
                Ask::Poll(login_id) => (Request::AgyLoginPoll { login_id }, olo_kit::tr!("Unexpected reply starting {} sign-in.", name)),
            };
            let ask = |request| match conn.call(request)? {
                ResponseData::AgyLoginSession(s) => Ok(s),
                _ => Err(unexpected.clone()),
            };
            let mut got = ask(request);
            loop {
                // (A completion is the dialog's whichever follow hears it, a replaced one too,
                // and is handed on once: by the dialog as it closes on it, by the dialog's
                // closing if that comes first, or at once if it has closed.)
                if let Ok(sess) = &got
                    && sess.state == AgyLoginState::Completed
                {
                    heard_completion(&owned, Some(&messenger), cli, &told, sess);
                    return;
                }
                {
                    let mut noted = owned.lock().unwrap();
                    if !current(&noted) {
                        // (Replaced or closed while the host answered. A sign-in only this
                        // follow heard of ends here; one noted is the dialog's to end, or a
                        // newer follow's to go on with.)
                        if starting
                            && let Ok(sess) = &got
                            && !finished(sess)
                            && noted.login_id.as_deref() != Some(sess.login_id.as_str())
                        {
                            drop(noted);
                            cancel_on(&conn, &owned, sess.login_id.clone(), cli, told.clone(), Some(messenger.clone()));
                        }
                        return;
                    }
                    if let Ok(sess) = &got {
                        noted.login_id = (!finished(sess)).then(|| sess.login_id.clone());
                    }
                }
                let Ok(sess) = &got else { break };
                if !keep_on(sess) {
                    break;
                }
                let login_id = sess.login_id.clone();
                starting = false;
                std::thread::sleep(every);
                if !current(&owned.lock().unwrap()) {
                    return;
                }
                got = ask(Request::AgyLoginPoll { login_id });
            }
            messenger.send(ProviderLoginMsg::SessionUpdated(number, got));
        })
        .detach();
    }

    fn apply_session(&mut self, sess: AgyLoginSession, cx: &mut Cx<Self>) {
        if finished(&sess) || self.session.as_ref().is_none_or(|old| old.login_id != sess.login_id || old.auth_url != sess.auth_url || old.device_code != sess.device_code) {
            self.pending_copy = None;
            self.copied = None;
        }
        self.busy = waiting(&sess, self.cli == CliKind::Codex);
        if let Some(ref url) = sess.auth_url {
            let shown = middle_ellipsize(url, 60);
            if self.url_field.read(cx).text() != shown {
                self.url_field.update(cx, |f, cx| f.set_text(shown, cx));
            }
        }
        // (A sign-in that is over keeps its link and its code in view, disabled.)
        let live = !over(&sess);
        for field in [&self.url_field, &self.code_field] {
            field.update(cx, |f, cx| f.set_enabled(live, cx));
        }
        // (A device code this sign-in's approval is already followed for. A new sign-in's
        // code is followed afresh.)
        let followed = self.session.as_ref().filter(|s| s.login_id == sess.login_id).and_then(|s| s.device_code.as_ref()).is_some();
        if let Some(ref err) = sess.error {
            self.error = Some(err.clone());
        } else if sess.state == AgyLoginState::AwaitingCode && sess.auth_url.is_some() {
            self.error = None;
            if sess.device_code.is_some() && !followed {
                self.follow(Ask::Poll(sess.login_id.clone()), approving, BROWSER_ASK_EVERY, cx);
            } else if sess.device_code.is_none() {
                self.code_field.focus(cx);
            }
        }

        if sess.state == AgyLoginState::AwaitingCode && sess.auth_url.is_some() && sess.device_code.is_none() && self.cli != CliKind::Codex {
            self.wait_for_browser(sess.login_id.clone(), cx);
        }
        self.session = Some(sess);
        cx.invalidate();
    }

    fn copy(&mut self, button: CopyButton, cx: &mut Cx<Self>) {
        let Some(session) = self.session.as_ref().filter(|s| !finished(s)) else { return };
        let text = match button {
            CopyButton::Url => session.auth_url.as_ref(),
            CopyButton::DeviceCode => session.device_code.as_ref(),
        };
        let Some(text) = text else { return };
        let pending = Arc::new(());
        self.pending_copy = Some(pending.clone());
        self.copied = None;
        let dialog = cx.view_handle();
        clipboard::write_then(ClipboardItem::new_string(text.clone()), move |accepted| {
            dialog.update(move |d, cx| {
                if d.pending_copy.take_if(|p| Arc::ptr_eq(p, &pending)).is_some() && accepted {
                    d.copied = Some(button);
                    cx.invalidate();
                }
            });
        });
        cx.invalidate();
    }

    /// A browser can sign in locally even after the program asked for a code. Leave
    /// the person's edits, focus and any refusal in place until the sign-in ends.
    fn wait_for_browser(&mut self, login_id: String, cx: &mut Cx<Self>) {
        self.follow(Ask::Poll(login_id), |s| !finished(s), BROWSER_ASK_EVERY, cx);
    }

    /// Sends the pasted code: from "Complete Sign-In", and from Return in "Auth Code:", which
    /// does nothing while the button is off.
    fn submit_code(&mut self, cx: &mut Cx<Self>) {
        if !self.can_complete(cx) {
            return;
        }
        let Some(login_id) = self.session.as_ref().map(|s| s.login_id.clone()) else { return };
        let code = self.code_field.read(cx).text().trim().to_owned();
        self.busy = true;
        self.error = None;
        cx.invalidate();
        self.follow(Ask::Submit { login_id, code }, |s| waiting(s, false), ASK_EVERY, cx);
    }

}

impl View for ProviderLoginDialog {
    type Message = ProviderLoginMsg;

    fn message(&mut self, message: ProviderLoginMsg, cx: &mut Cx<Self>) {
        match message {
            // (A completion is the dialog's, also from a follow it has since replaced or from a
            // cancel: the host's account has changed, so the dialog says so and closes, which
            // ends a newer sign-in.)
            ProviderLoginMsg::SessionUpdated(_, Ok(sess)) if sess.state == AgyLoginState::Completed => {
                hand_on(&self.owned, self.cli, &self.on_complete, &sess);
                self.session = Some(sess);
                cx.close_window();
            }
            // (Any other answer to a follow the dialog has since replaced.)
            ProviderLoginMsg::SessionUpdated(number, _) if number != self.owned.lock().unwrap().following => {}
            ProviderLoginMsg::SessionUpdated(_, Ok(sess)) => self.apply_session(sess, cx),
            ProviderLoginMsg::SessionUpdated(_, Err(e)) => {
                if self.busy
                    && !self.device_form()
                    && let Some(sess) = &self.session
                    && sess.state == AgyLoginState::AwaitingCode
                {
                    self.wait_for_browser(sess.login_id.clone(), cx);
                }
                self.busy = false;
                self.error = Some(e);
                cx.invalidate();
            }
            ProviderLoginMsg::OpenUrl => {
                if let Some(url) = self.session.as_ref().and_then(|s| s.auth_url.clone()) {
                    open_url_in_browser(url);
                }
            }
            ProviderLoginMsg::CopyUrl => self.copy(CopyButton::Url, cx),
            ProviderLoginMsg::CopyDeviceCode => self.copy(CopyButton::DeviceCode, cx),
            ProviderLoginMsg::SubmitCode => self.submit_code(cx),
            ProviderLoginMsg::Restart => self.start_session(cx),
            // (Closing ends the sign-in on the host: the dialog's Drop.)
            ProviderLoginMsg::Cancel => cx.close_window(),
            ProviderLoginMsg::CodeChanged => {
                if self.error.is_some() {
                    self.error = None;
                }
                cx.invalidate();
            }
        }
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let name = provider_name(self.cli);
        let div_x = divider_for(&["Sign-In URL:", "Auth Code:"]);
        let has_url = self.session.as_ref().and_then(|s| s.auth_url.as_ref()).is_some();
        let device_code = self.session.as_ref().and_then(|s| s.device_code.clone());
        let ended = self.session.as_ref().is_some_and(over);
        let device = self.device_form();
        let code_ready = self.can_complete(cx);

        let current_line =
            if self.current_status.signed_in { olo_kit::tr!("Current host account: {}", self.current_status.email.as_deref().unwrap_or(olo_kit::words::tr("Signed in"))) } else { olo_kit::words::tr("Current host account: Not signed in").into() };

        let status_header = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(m::TIGHT))
            .w_full()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(m::TIGHT))
                    .child(light(if self.current_status.signed_in { Light::On } else { Light::Off }))
                    .child(StringView::new(current_line).bold(true).height(m::LABEL_ROW)),
            )
            .child(StringView::new("Direct sign-in").small(true).dim(true).height(m::LABEL_ROW).beside(style::PLAIN_SIZE));

        // (This host, or one by its name: each its own sentence.)
        let directly = if self.is_local {
            olo_kit::tr!("Signs in directly on this host without touching your active account until complete. Running {} agents restart when idle and resume their conversations.", name)
        } else {
            olo_kit::tr!("Signs in directly on host {} without touching your active account until complete. Running {} agents restart when idle and resume their conversations.", self.host_label, name)
        };
        let account_box = BBox::new(olo_kit::tr!("Host {} Account", name)).child(status_header).child(
            StringView::new(directly)
                .size(style::SMALL_SIZE)
                .dim(true)
                .wrap(true),
        );

        let url_actions = div()
            .pl(px(div_x))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(m::TIGHT))
            .child(Button::new("Open in Browser").enabled(has_url && !ended).on_click(cx.msg(ProviderLoginMsg::OpenUrl)))
            .child(Button::new(if self.copied == Some(CopyButton::Url) { "Copied!" } else { "Copy URL" }).enabled(has_url && !ended).on_click(cx.msg(ProviderLoginMsg::CopyUrl)))
            .child(Button::new("New Sign-In Link").enabled(!self.busy).on_click(cx.msg(ProviderLoginMsg::Restart)));

        let step1_box = BBox::new(olo_kit::tr!("1. Authenticate with {}", name)).child(TextControl::new(cx, &self.url_field).label("Sign-In URL:").divider(div_x)).child(url_actions);

        let detail = self.session.as_ref().and_then(|s| s.detail.as_deref().map(|text| (s.state, text)));
        let step2_status = match detail {
            // Older hosts use the previous spelling. A replacement sign-in
            // has the same state and a different explanation.
            Some((AgyLoginState::Cancelled, text)) if text.strip_prefix("Sign-in cancelled. Existing ").and_then(|s| s.strip_suffix(" account unchanged.")) == Some(name) => {
                olo_kit::tr!("Sign-in canceled. Existing {} account unchanged.", name)
            }
            Some((_, text)) => olo_kit::words::of_said(text),
            None if self.is_local => olo_kit::tr!("Requesting {} sign-in URL from this host…", name),
            None => olo_kit::tr!("Requesting {} sign-in URL from host {}…", name, self.host_label),
        };

        let step2_box = if device {
            // (The code's row keeps its height while the code is still to come, so the box does
            // not grow when it comes. Once the sign-in is over the code stays, in disabled ink.)
            let has_code = device_code.is_some();
            let mut shown = StringView::new(device_code.unwrap_or_default()).mono(true).bold(true).size(16.0).height(24.0);
            if ended {
                shown = shown.color(style::disabled_text(&olo_kit::theme::palette()));
            }
            BBox::new("2. Enter Device Code in Browser")
                .child(div().flex().flex_row().items_center().justify_between().gap(px(m::SPACING)).w_full().child(shown).child(
                    Button::new(if self.copied == Some(CopyButton::DeviceCode) { "Copied!" } else { "Copy Code" }).enabled(has_code && !ended).on_click(cx.msg(ProviderLoginMsg::CopyDeviceCode)),
                ))
                .child(StringView::new(step2_status).size(style::SMALL_SIZE).dim(true).wrap(true))
        } else {
            BBox::new("2. Paste Authorization Code")
                .child(StringView::new(step2_status).size(style::SMALL_SIZE).dim(true).wrap(true))
                .child(TextControl::new(cx, &self.code_field).label("Auth Code:").divider(div_x))
        };

        let mut col = div().w_full().flex().flex_col().gap(px(m::SECTION)).p(px(m::WINDOW_INSET)).child(account_box).child(step1_box).child(step2_box);

        if let Some(err) = &self.error {
            col = col.child(inline_error(login_error(err, name)));
        }

        // (The device-code form has nothing to complete: the sign-in ends by itself once the
        // person approves it, so Cancel stands alone and Return does nothing.)
        let submit_label = if self.busy && has_url { "Completing…" } else { "Complete Sign-In" };
        let mut buttons = button_row().child(Button::new("Cancel").on_click(cx.msg(ProviderLoginMsg::Cancel)));
        if !device {
            buttons = buttons.child(Button::new(submit_label).default(true).enabled(code_ready).on_click(cx.msg(ProviderLoginMsg::SubmitCode)));
        }

        let title = if self.current_status.signed_in { olo_kit::tr!("Switch {} Account", provider_name(self.cli)) } else { olo_kit::tr!("Sign In to {}", provider_name(self.cli)) };
        crate::dialog_csd_wrap(&title, "agy-login-border", col.child(buttons).into_element(), cx)
    }
}

fn middle_ellipsize(s: &str, max_chars: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max_chars || max_chars < 16 {
        return s.to_owned();
    }
    let head = (max_chars * 3) / 5;
    let tail = max_chars.saturating_sub(head + 1);
    let prefix: String = chars[..head].iter().collect();
    let suffix: String = chars[chars.len() - tail..].iter().collect();
    format!("{prefix}…{suffix}")
}

pub(crate) fn open_url_in_browser(url: String) {
    if !url.starts_with("https://") && !url.starts_with("http://") {
        return;
    }
    std::thread::spawn(move || {
        #[cfg(target_os = "macos")]
        {
            let _ = std::process::Command::new("/usr/bin/open").arg(&url).spawn();
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = olo_xdg::open::open(&olo_xdg::open::Target::Url(url));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::projects::test_host::{WAIT, ask, comes_to_show, serve, shows};
    use olo_armada_proto::{AuthLevel, UserIdentity};
    use olo_kit::WindowHandle;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc;

    /// Sign-in `id` of `cli` as the host says it stands, with its link.
    fn session_of(id: &str, cli: CliKind, state: AgyLoginState) -> AgyLoginSession {
        AgyLoginSession {
            login_id: id.into(),
            cli: Some(cli),
            state,
            auth_url: Some("https://accounts.google.com/o/oauth2/auth?state=s1".into()),
            device_code: None,
            email: (state == AgyLoginState::Completed).then(|| format!("{id}@example.com")),
            detail: None,
            error: None,
            warning: None,
            restarting_agents: None,
        }
    }

    /// What a dialog reports signed in: the account, and what the host said of a later step
    /// that failed.
    type SignedIn = (Option<String>, Option<Warned>);

    /// The sign-in dialog for `cli`, over the host on `sock`. What it reports signed in comes
    /// on the receiver.
    fn dialog(sock: &std::path::Path, cli: CliKind) -> (WindowHandle<ProviderLoginDialog>, mpsc::Receiver<SignedIn>) {
        let (done, signed_in) = mpsc::channel();
        (dialog_telling(sock, cli, done), signed_in)
    }

    /// The sign-in dialog for `cli`, over the host on `sock`, which sends what it reports
    /// signed in to `done`.
    fn dialog_telling(sock: &std::path::Path, cli: CliKind, done: mpsc::Sender<SignedIn>) -> WindowHandle<ProviderLoginDialog> {
        let user = UserIdentity { handle: "zoe".into(), email: String::new(), display_name: String::new(), auth_level: AuthLevel::LocalPeer { uid: 0 } };
        let conn = Arc::new(ArmadaConn::LocalUnix { sock_path: sock.to_owned(), user, next_id: Default::default(), wait: crate::transport::ANSWER_WAIT });
        let done = Mutex::new(done);
        let on_complete: OnProviderSignedIn = Arc::new(move |_, status, warning, _| {
            let _ = done.lock().unwrap().send((status.email, warning));
        });
        let opts = WindowOptions { fixed: true, ..WindowOptions::new("Sign In", 550.0, 320.0).dialog() };
        olo_kit::open_window(opts, move |cx| ProviderLoginDialog::new(cli, "build-box".into(), false, conn, AgyAuthStatus::default(), on_complete, cx))
    }

    /// Whether the control of `role` named `name` (in the person's language) is enabled, as
    /// agents read the window.
    fn enabled(window: &WindowHandle<ProviderLoginDialog>, role: &str, name: &'static str) -> bool {
        let name = olo_kit::words::tr(name);
        let nodes = olo_kit::lint::nodes(window);
        nodes.iter().find(|n| n.role == role && n.name.as_deref() == Some(name)).unwrap_or_else(|| panic!("no {role} {name}")).enabled
    }

    /// What the host's warning says in these tests.
    const WARNING: &str = "The new account is in use, though the older sign-in file at ~/.gemini/antigravity-cli/antigravity-oauth-token could not be removed: Is a directory (os error 21). You can remove that file by hand.";

    /// Waits until `window` has closed.
    fn closes<V: View>(window: &WindowHandle<V>) {
        let (ended, closed) = mpsc::channel();
        window.looper().on_end(move || {
            let _ = ended.send(());
        });
        closed.recv_timeout(WAIT).expect("the window stayed open");
    }

    /// The first sign-in the host is asked to end, from what it was asked.
    fn ended(asked: &mpsc::Receiver<Request>) -> Option<String> {
        let guard = std::time::Instant::now() + WAIT;
        loop {
            match asked.recv_timeout(guard.saturating_duration_since(std::time::Instant::now())) {
                Ok(Request::AgyLoginCancel { login_id }) => return Some(login_id),
                Ok(_) => {}
                Err(_) => return None,
            }
        }
    }

    /// Waits until `n` is at least `at`.
    fn reaches(n: &AtomicUsize, at: usize) {
        let guard = std::time::Instant::now() + WAIT;
        while n.load(Ordering::SeqCst) < at {
            assert!(std::time::Instant::now() < guard, "the dialog stopped asking");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// The dialog follows the host's sign-in for as long as the host exchanges the code, and
    /// closes as signed in when the host is done, passing on the host's warning. Return in
    /// the code field meanwhile sends nothing. (Faults: it stopped asking after 60 answers,
    /// about 15 seconds, and stayed on "Completing…" with New Sign-In Link off for good,
    /// 2026-12-18. Return sent the code again whatever the button showed. And a warning of a
    /// file left behind reached nobody, 2026-12-18 review.)
    #[test]
    fn the_dialog_follows_a_long_exchange_to_its_end() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("provider-login");
        let sock = dir.join("d.sock");
        let (polls, submits, done) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)), Arc::new(AtomicBool::new(false)));
        let (counted, sent, over) = (polls.clone(), submits.clone(), done.clone());
        let _asked = serve(&sock, move |request| match request {
            Request::ProviderLoginStart { .. } => Ok(ResponseData::AgyLoginSession(session_of("login-1", CliKind::Antigravity, AgyLoginState::AwaitingCode))),
            Request::AgyLoginSubmitCode { .. } => {
                sent.fetch_add(1, Ordering::SeqCst);
                Ok(ResponseData::AgyLoginSession(session_of("login-1", CliKind::Antigravity, AgyLoginState::Exchanging)))
            }
            Request::AgyLoginPoll { .. } => {
                if sent.load(Ordering::SeqCst) == 0 {
                    return Ok(ResponseData::AgyLoginSession(session_of("login-1", CliKind::Antigravity, AgyLoginState::AwaitingCode)));
                }
                counted.fetch_add(1, Ordering::SeqCst);
                let state = if over.load(Ordering::SeqCst) { AgyLoginState::Completed } else { AgyLoginState::Exchanging };
                let (detail, warning) = match state {
                    AgyLoginState::Completed => (Some("Signed in to Antigravity as login-1@example.com.".to_owned()), Some(WARNING.to_owned())),
                    _ => (None, None),
                };
                Ok(ResponseData::AgyLoginSession(AgyLoginSession { detail, warning, ..session_of("login-1", CliKind::Antigravity, state) }))
            }
            _ => Ok(ResponseData::Ok),
        });
        let (window, signed_in) = dialog(&sock, CliKind::Antigravity);
        let guard = std::time::Instant::now() + WAIT;
        while !ask(&window, |d, _| d.session.is_some()) {
            assert!(std::time::Instant::now() < guard, "no sign-in link came");
            std::thread::sleep(Duration::from_millis(20));
        }
        ask(&window, |d, cx| {
            d.code_field.update(cx, |f, cx| f.set_text("CODE-42", cx));
            d.message(ProviderLoginMsg::SubmitCode, cx);
        });
        // (The host exchanges for more answers than the dialog once asked for, and Return
        // comes meanwhile.)
        reaches(&polls, 100);
        ask(&window, |d, cx| d.message(ProviderLoginMsg::SubmitCode, cx));
        done.store(true, Ordering::SeqCst);
        let said = (Some("login-1@example.com".to_owned()), Some(Warned::PreviousFile));
        assert_eq!(signed_in.recv_timeout(WAIT), Ok(said), "the dialog stopped following the sign-in");
        assert_eq!(submits.load(Ordering::SeqCst), 1, "Return sent the code again while it was exchanged");
    }

    #[test]
    fn the_dialog_explains_a_refused_sign_in_in_german() {
        if !crate::projects::test_host::alone_in("de", "provider_login_dialog::tests::the_dialog_explains_a_refused_sign_in_in_german") {
            return;
        }
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("sign-in-words");
        let sock = dir.join("d.sock");
        let started = AtomicBool::new(false);
        let _asked = serve(&sock, move |request| match request {
            Request::ProviderLoginStart { .. } if started.swap(true, Ordering::SeqCst) => {
                Ok(ResponseData::AgyLoginSession(AgyLoginSession { detail: Some("A new sign-in replaced this one.".into()), ..session_of("replaced", CliKind::Antigravity, AgyLoginState::Cancelled) }))
            }
            Request::ProviderLoginStart { .. } => Ok(ResponseData::AgyLoginSession(AgyLoginSession {
                detail: Some("Existing Antigravity account was left untouched.".into()),
                error: Some("Google did not accept that authorization code. It may have expired or been used already. Start a new sign-in and try again.".into()),
                ..session_of("expired", CliKind::Antigravity, AgyLoginState::Failed)
            })),
            _ => Ok(ResponseData::Ok),
        });
        let (window, _) = dialog(&sock, CliKind::Antigravity);
        olo_kit::lint::until_drawn(&window, "the refusal", |d, _| d.error.is_some());
        assert!(shows(&window, "Das bisherige Antigravity-Konto bleibt unverändert."));
        assert!(shows(&window, "Google hat den Code abgelehnt. Er ist vielleicht abgelaufen oder wurde bereits verwendet. Melden Sie sich erneut an."));
        ask(&window, |d, cx| d.message(ProviderLoginMsg::Restart, cx));
        assert!(comes_to_show(&window, "Diese Anmeldung wurde durch eine neue ersetzt."));
        ask(&window, |d, cx| {
            let mut session = session_of("older-host", CliKind::Antigravity, AgyLoginState::Cancelled);
            session.detail = Some("Sign-in cancelled. Existing Antigravity account unchanged.".into());
            d.apply_session(session, cx);
        });
        assert!(comes_to_show(&window, "Anmeldung abgebrochen. Das bisherige Antigravity-Konto bleibt unverändert."));
        window.close();
    }

    #[test]
    fn a_new_link_checks_for_a_completed_sign_in_before_starting_another() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("sign-in-link");
        let sock = dir.join("d.sock");
        let starts = AtomicUsize::new(0);
        let cli = CliKind::Antigravity;
        let asked = serve(&sock, move |request| {
            let sess = match request {
                Request::ProviderLoginStart { .. } if starts.fetch_add(1, Ordering::SeqCst) == 0 => session_of("first", cli, AgyLoginState::AwaitingCode),
                Request::AgyLoginPoll { .. } => session_of("first", cli, AgyLoginState::AwaitingCode),
                Request::AgyLoginCancel { login_id } => session_of(login_id, cli, AgyLoginState::Completed),
                Request::ProviderLoginStart { .. } => session_of("second", cli, AgyLoginState::Completed),
                _ => return Ok(ResponseData::Ok),
            };
            Ok(ResponseData::AgyLoginSession(sess))
        });
        let (window, signed_in) = dialog(&sock, cli);
        olo_kit::lint::until_drawn(&window, "the sign-in link", |d, _| d.session.is_some());
        window.update(|d, cx| d.message(ProviderLoginMsg::Restart, cx));
        assert_eq!(signed_in.recv_timeout(WAIT).unwrap().0.as_deref(), Some("first@example.com"));
        closes(&window);
        assert_eq!(asked.try_iter().filter(|r| matches!(r, Request::ProviderLoginStart { .. })).count(), 1);
    }

    #[test]
    fn the_paste_form_notices_browser_completion_without_changing_the_code_or_focus() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("sign-in-browser");
        let sock = dir.join("d.sock");
        let (polls, done) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicBool::new(false)));
        let (counted, completed) = (polls.clone(), done.clone());
        let cli = CliKind::Antigravity;
        let _asked = serve(&sock, move |request| {
            let mut sess = session_of("browser", cli, AgyLoginState::AwaitingCode);
            match request {
                Request::ProviderLoginStart { .. } => {}
                Request::AgyLoginSubmitCode { .. } => sess.error = Some("Try a fresh code.".into()),
                Request::AgyLoginPoll { .. } => {
                    counted.fetch_add(1, Ordering::SeqCst);
                    if completed.load(Ordering::SeqCst) {
                        sess = session_of("browser", cli, AgyLoginState::Completed);
                    }
                }
                _ => return Ok(ResponseData::Ok),
            }
            Ok(ResponseData::AgyLoginSession(sess))
        });
        let (window, signed_in) = dialog(&sock, cli);
        olo_kit::lint::until_drawn(&window, "the sign-in link", |d, _| d.session.is_some());
        ask(&window, |d, cx| {
            d.code_field.update(cx, |f, cx| f.set_text("TEST-CODE", cx));
            d.message(ProviderLoginMsg::SubmitCode, cx);
        });
        assert!(comes_to_show(&window, "Try a fresh code."));
        ask(&window, |d, cx| d.url_field.focus(cx));
        reaches(&polls, polls.load(Ordering::SeqCst) + 2);
        assert!(shows(&window, "Try a fresh code."));
        assert!(ask(&window, |d, cx| d.url_field.read(cx).is_focused() && d.code_field.read(cx).text() == "TEST-CODE"));
        done.store(true, Ordering::SeqCst);
        assert_eq!(signed_in.recv_timeout(WAIT).unwrap().0.as_deref(), Some("browser@example.com"));
        closes(&window);
    }

    /// A Codex sign-in opens in the device-code form, with no Complete Sign-In and nothing
    /// to send. Its code is followed when it comes after the link, and a new link's code is
    /// followed to its approval. (Faults: the dialog stopped asking once the link came
    /// without the code. And after New Sign-In Link it took the new code for the one it
    /// followed already, so nothing closed the dialog, 2026-12-18 review.)
    #[test]
    fn a_device_code_is_followed_to_its_approval_after_a_new_link() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("provider-login");
        let sock = dir.join("d.sock");
        let (starts, second_polls) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let (started, counted) = (starts.clone(), second_polls.clone());
        let device = |id: &str, state| AgyLoginSession { device_code: Some(format!("CODE-{id}")), ..session_of(id, CliKind::Codex, state) };
        let asked = serve(&sock, move |request| match request {
            // (The first sign-in's link comes before its code, and its approval never does.)
            Request::ProviderLoginStart { .. } if started.fetch_add(1, Ordering::SeqCst) == 0 => Ok(ResponseData::AgyLoginSession(session_of("first", CliKind::Codex, AgyLoginState::AwaitingCode))),
            Request::ProviderLoginStart { .. } => Ok(ResponseData::AgyLoginSession(device("second", AgyLoginState::AwaitingCode))),
            Request::AgyLoginPoll { login_id } if login_id == "first" => Ok(ResponseData::AgyLoginSession(device("first", AgyLoginState::AwaitingCode))),
            Request::AgyLoginCancel { login_id } => Ok(ResponseData::AgyLoginSession(device(login_id, AgyLoginState::Cancelled))),
            Request::AgyLoginPoll { .. } => {
                let state = if counted.fetch_add(1, Ordering::SeqCst) < 50 { AgyLoginState::AwaitingCode } else { AgyLoginState::Completed };
                Ok(ResponseData::AgyLoginSession(device("second", state)))
            }
            _ => Ok(ResponseData::Ok),
        });
        let (window, signed_in) = dialog(&sock, CliKind::Codex);
        assert!(comes_to_show(&window, "CODE-first"), "the code that came after the link");
        assert!(!shows(&window, olo_kit::words::tr("Complete Sign-In")), "the device-code form offers Complete Sign-In");
        crate::tree_rows::refused_copy(|| {
            ask(&window, |d, cx| {
                d.message(ProviderLoginMsg::CopyUrl, cx);
                d.message(ProviderLoginMsg::CopyDeviceCode, cx);
            })
        });
        assert!(enabled(&window, "Button", "Copy URL") && enabled(&window, "Button", "Copy Code"), "the clipboard refused both copies");
        ask(&window, |d, cx| d.message(ProviderLoginMsg::CopyDeviceCode, cx));
        assert!(comes_to_show(&window, "Copied!"));
        ask(&window, |d, cx| d.message(ProviderLoginMsg::Restart, cx));
        assert_eq!(signed_in.recv_timeout(WAIT), Ok((Some("second@example.com".to_owned()), None)), "the new code was not followed");
        assert!(asked.try_iter().all(|r| !matches!(r, Request::AgyLoginSubmitCode { .. })), "a device-code sign-in sent a code");
    }

    /// A failed sign-in leaves New Sign-In Link and Cancel, and nothing that needs the
    /// sign-in. New Sign-In Link brings the opening state back, empty. A dialog closed while
    /// the host starts a sign-in ends that sign-in once the host answers. (Faults: Complete
    /// Sign-In, the link and the code stayed live after a failure, the old link and code
    /// stayed after New Sign-In Link, and a start answered after Cancel left its sign-in
    /// running on the host, 2026-12-18 review.)
    #[test]
    fn a_failed_sign_in_leaves_a_new_link_and_cancel() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("provider-login");
        let sock = dir.join("d.sock");
        let failed = "Antigravity sign-in exited before completing (exit 1).";
        let (hold, held) = mpsc::channel::<()>();
        let (arrive, arrived) = mpsc::channel::<()>();
        let (held, arrive) = (Mutex::new(held), Mutex::new(arrive));
        let starts = AtomicUsize::new(0);
        let asked = serve(&sock, move |request| match request {
            Request::ProviderLoginStart { .. } if starts.fetch_add(1, Ordering::SeqCst) == 0 => Ok(ResponseData::AgyLoginSession(session_of("first", CliKind::Antigravity, AgyLoginState::AwaitingCode))),
            Request::AgyLoginPoll { .. } => Ok(ResponseData::AgyLoginSession(session_of("first", CliKind::Antigravity, AgyLoginState::AwaitingCode))),
            Request::ProviderLoginStart { .. } => {
                let _ = arrive.lock().unwrap().send(());
                let _ = held.lock().unwrap().recv_timeout(WAIT);
                Ok(ResponseData::AgyLoginSession(session_of("second", CliKind::Antigravity, AgyLoginState::AwaitingCode)))
            }
            Request::AgyLoginSubmitCode { .. } => Ok(ResponseData::AgyLoginSession(AgyLoginSession {
                error: Some(failed.into()),
                detail: Some("Existing Antigravity account was left untouched.".into()),
                ..session_of("first", CliKind::Antigravity, AgyLoginState::Failed)
            })),
            _ => Ok(ResponseData::Ok),
        });
        let (window, _) = dialog(&sock, CliKind::Antigravity);
        let guard = std::time::Instant::now() + WAIT;
        while !ask(&window, |d, _| d.session.is_some()) {
            assert!(std::time::Instant::now() < guard, "no sign-in link came");
            std::thread::sleep(Duration::from_millis(20));
        }
        ask(&window, |d, cx| {
            d.code_field.update(cx, |f, cx| f.set_text("CODE-42", cx));
            d.message(ProviderLoginMsg::SubmitCode, cx);
        });
        assert!(comes_to_show(&window, failed));
        for (role, name, on) in [
            ("Button", "Complete Sign-In", false),
            ("Button", "Open in Browser", false),
            ("Button", "Copy URL", false),
            ("TextInput", "Sign-In URL", false),
            ("TextInput", "Authorization Code", false),
            ("Button", "New Sign-In Link", true),
            ("Button", "Cancel", true),
        ] {
            assert_eq!(enabled(&window, role, name), on, "{role} {name} after the failure");
        }

        ask(&window, |d, cx| d.message(ProviderLoginMsg::Restart, cx));
        assert!(!shows(&window, failed), "the error stayed");
        assert!(!shows(&window, "CODE-42"), "the code stayed");
        assert!(enabled(&window, "TextInput", "Authorization Code"), "the code field stayed off");
        // (Cancel while the host starts the new sign-in, the window gone before it answers.)
        arrived.recv_timeout(WAIT).expect("New Sign-In Link asked the host for nothing");
        window.update(|d, cx| d.message(ProviderLoginMsg::Cancel, cx));
        closes(&window);
        hold.send(()).unwrap();
        let guard = std::time::Instant::now() + WAIT;
        loop {
            match asked.recv_timeout(guard.saturating_duration_since(std::time::Instant::now())) {
                Ok(Request::AgyLoginCancel { login_id }) if login_id == "second" => break,
                Ok(_) => {}
                Err(_) => panic!("the sign-in that started after Cancel was left running"),
            }
        }
    }

    /// A dialog ends its sign-in on the host however it closes: Cancel pressed while the
    /// host's answer waits in the dialog's queue, the close box while a device code waits for
    /// approval, and Cancel after the host failed to answer how the sign-in stood. (Faults:
    /// each left its sign-in running on the host, which could still install an account the
    /// person had walked away from, 2026-12-18 review.)
    #[test]
    fn a_dialog_ends_its_sign_in_however_it_closes() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("provider-login");
        let sock = dir.join("d.sock");
        let device = |id: &str| AgyLoginSession { device_code: Some(format!("CODE-{id}")), ..session_of(id, CliKind::Codex, AgyLoginState::AwaitingCode) };
        let asked = serve(&sock, move |request| match request {
            Request::ProviderLoginStart { cli: CliKind::Codex } => Ok(ResponseData::AgyLoginSession(device("approving"))),
            Request::ProviderLoginStart { cli: CliKind::Claude } => Ok(ResponseData::AgyLoginSession(AgyLoginSession { auth_url: None, ..session_of("unanswered", CliKind::Claude, AgyLoginState::Starting) })),
            Request::ProviderLoginStart { .. } => Ok(ResponseData::AgyLoginSession(session_of("queued", CliKind::Antigravity, AgyLoginState::AwaitingCode))),
            Request::AgyLoginPoll { login_id } if login_id == "approving" => Ok(ResponseData::AgyLoginSession(device("approving"))),
            Request::AgyLoginPoll { .. } => Err(("io_error".into(), "the host went away".into())),
            _ => Ok(ResponseData::Ok),
        });

        // (Cancel handled before the answer the dialog has noted and queued. Each close is
        // sent with `update`: a closed window answers no `ask`.)
        let (window, _) = dialog(&sock, CliKind::Antigravity);
        window.update(|d, cx| {
            let guard = std::time::Instant::now() + WAIT;
            while d.owned.lock().unwrap().login_id.is_none() && std::time::Instant::now() < guard {
                std::thread::sleep(Duration::from_millis(5));
            }
            d.message(ProviderLoginMsg::Cancel, cx);
        });
        assert_eq!(ended(&asked).as_deref(), Some("queued"), "Cancel ahead of the host's answer");
        closes(&window);

        let (window, _) = dialog(&sock, CliKind::Codex);
        assert!(comes_to_show(&window, "CODE-approving"));
        window.update(|_, cx| cx.request_close());
        closes(&window);
        assert_eq!(ended(&asked).as_deref(), Some("approving"), "the close box while the code waited for approval");

        let (window, _) = dialog(&sock, CliKind::Claude);
        assert!(comes_to_show(&window, "the host went away"));
        window.update(|d, cx| d.message(ProviderLoginMsg::Cancel, cx));
        assert_eq!(ended(&asked).as_deref(), Some("unanswered"), "Cancel after a failed answer");
        closes(&window);
    }

    /// A host's answer held until the test opens the gate.
    #[derive(Clone, Default)]
    struct Gate(Arc<(Mutex<bool>, std::sync::Condvar)>);

    impl Gate {
        fn open(&self) {
            *self.0.0.lock().unwrap() = true;
            self.0.1.notify_all();
        }

        /// Waits until the gate is open, and fails where it never opens. (The guard ends only a
        /// test that hangs.)
        fn pass(&self) {
            let (open, opened) = &*self.0;
            let (_open, waited) = opened.wait_timeout_while(open.lock().unwrap(), WAIT, |open| !*open).unwrap();
            assert!(!waited.timed_out(), "the gate never opened");
        }
    }

    /// Everything the dialog whose callback sends on `reports` handed on, read until every
    /// holder of that callback (the dialog, its follows and its cancels) has ended.
    fn all_reports(reports: &mpsc::Receiver<SignedIn>) -> Vec<SignedIn> {
        let guard = std::time::Instant::now() + WAIT;
        let mut got = Vec::new();
        loop {
            match reports.recv_timeout(guard.saturating_duration_since(std::time::Instant::now())) {
                Ok(report) => got.push(report),
                Err(mpsc::RecvTimeoutError::Disconnected) => return got,
                Err(mpsc::RecvTimeoutError::Timeout) => panic!("the dialog's callback outlived it: {got:?}"),
            }
        }
    }

    /// The sign-ins the host on `asked` was asked to end.
    fn cancels(asked: &mpsc::Receiver<Request>) -> Vec<String> {
        asked.try_iter().filter_map(|request| if let Request::AgyLoginCancel { login_id } = request { Some(login_id) } else { None }).collect()
    }

    /// A completion the dialog has heard is handed to the main window once, with its warning,
    /// however the dialog ends, and without asking the host again. A completion a cancel
    /// brings back is handed on too, and a cancel answered Cancelled hands on nothing. Each
    /// case has a host and a channel of its own, read until no one holds the callback, so a
    /// report handed on twice would show. (Faults: a completion waiting in the dialog's queue
    /// was lost when the dialog closed first and its cancel failed, or when New Sign-In Link
    /// came ahead of it, and a closed dialog dropped what its cancel brought back, 2026-12-18
    /// review.)
    #[test]
    fn a_sign_in_that_beats_cancel_is_handed_on_once() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("provider-login");
        let completed = |id: &str| AgyLoginSession { detail: Some(format!("Signed in to Antigravity as {id}@example.com.")), warning: Some(WARNING.into()), ..session_of(id, CliKind::Antigravity, AgyLoginState::Completed) };
        let told = |id: &str| (Some(format!("{id}@example.com")), Some(Warned::PreviousFile));
        let device = |id: &str| AgyLoginSession { device_code: Some(format!("CODE-{id}")), ..session_of(id, CliKind::Codex, AgyLoginState::AwaitingCode) };
        let refused = || Err(("not_found".to_owned(), "unknown provider login session ID".to_owned()));
        // (Each close is sent with `update`, which holds the dialog's looper. A gate opened
        // there lets the host answer only then, so an answer the dialog hears waits in its
        // queue behind the close. `update` returns at once and a closed window answers no
        // `ask`, so the looper says on `held` whether the dialog was ready to close.)
        let close_when = |window: &WindowHandle<ProviderLoginDialog>, gate: Option<Gate>, ready: Box<dyn Fn(&Owned) -> bool + Send>, then: fn(&mut ProviderLoginDialog, &mut Cx<ProviderLoginDialog>)| {
            let (said, held) = mpsc::channel();
            window.update(move |d, cx| {
                if let Some(gate) = gate {
                    gate.open();
                }
                let guard = std::time::Instant::now() + WAIT;
                while !ready(&d.owned.lock().unwrap()) && std::time::Instant::now() < guard {
                    std::thread::sleep(Duration::from_millis(5));
                }
                let was = ready(&d.owned.lock().unwrap());
                let _ = said.send(was);
                if was {
                    then(d, cx);
                }
            });
            assert_eq!(held.recv_timeout(WAIT), Ok(true), "the dialog never came to the state to close in");
            closes(window);
        };
        let cancel: fn(&mut ProviderLoginDialog, &mut Cx<ProviderLoginDialog>) = |d, cx| d.message(ProviderLoginMsg::Cancel, cx);

        // (Completed waiting in the queue when Cancel is pressed, its Start's answer held until
        // the close has the looper. The dialog hands it on and asks the host nothing more.)
        let (gate, sock) = (Gate::default(), dir.join("queued.sock"));
        let held = gate.clone();
        let asked = serve(&sock, move |request| match request {
            Request::ProviderLoginStart { .. } => {
                held.pass();
                Ok(ResponseData::AgyLoginSession(completed("queued")))
            }
            _ => refused(),
        });
        let (done, reports) = mpsc::channel();
        let window = dialog_telling(&sock, CliKind::Antigravity, done);
        close_when(&window, Some(gate), Box::new(|owned| !owned.heard.is_empty()), cancel);
        assert_eq!(all_reports(&reports), [told("queued")], "Completed queued ahead of Cancel");
        assert_eq!(cancels(&asked), Vec::<String>::new(), "a known completion asked the host to cancel");

        // (The close box, its cancel answered Cancelled: nothing to hand on.)
        let sock = dir.join("walked.sock");
        let asked = serve(&sock, move |request| match request {
            Request::ProviderLoginStart { cli } => Ok(ResponseData::AgyLoginSession(session_of("walked", *cli, AgyLoginState::AwaitingCode))),
            Request::AgyLoginCancel { .. } => Ok(ResponseData::AgyLoginSession(session_of("walked", CliKind::Claude, AgyLoginState::Cancelled))),
            _ => refused(),
        });
        let (done, reports) = mpsc::channel();
        let window = dialog_telling(&sock, CliKind::Claude, done);
        close_when(&window, None, Box::new(|owned| owned.login_id.is_some()), |_, cx| cx.request_close());
        assert_eq!(all_reports(&reports), Vec::<SignedIn>::new(), "a cancelled sign-in");
        assert_eq!(cancels(&asked), ["walked"]);

        // (Cancel, answered by the host's Completed with a warning.)
        let sock = dir.join("late.sock");
        let asked = serve(&sock, move |request| match request {
            Request::ProviderLoginStart { cli } => Ok(ResponseData::AgyLoginSession(session_of("late", *cli, AgyLoginState::AwaitingCode))),
            Request::AgyLoginCancel { .. } => Ok(ResponseData::AgyLoginSession(completed("late"))),
            _ => refused(),
        });
        let (done, reports) = mpsc::channel();
        let window = dialog_telling(&sock, CliKind::Claude, done);
        close_when(&window, None, Box::new(|owned| owned.login_id.is_some()), cancel);
        assert_eq!(all_reports(&reports), [told("late")], "a cancel answered Completed");
        assert_eq!(cancels(&asked), ["late"]);

        // (A device code approved while its answer waits in the queue, with New Sign-In Link
        // ahead of it. The completion is the dialog's: it is handed on, the dialog closes, and
        // the newer sign-in, if its Start reached the host, is ended.)
        let (gate, sock) = (Gate::default(), dir.join("newer.sock"));
        let (held, starts) = (gate.clone(), Arc::new(AtomicUsize::new(0)));
        let started = starts.clone();
        let asked = serve(&sock, move |request| match request {
            Request::ProviderLoginStart { .. } => Ok(ResponseData::AgyLoginSession(device(if started.fetch_add(1, Ordering::SeqCst) == 0 { "approving" } else { "newer" }))),
            Request::AgyLoginPoll { login_id } if login_id == "approving" => {
                held.pass();
                Ok(ResponseData::AgyLoginSession(completed("approving")))
            }
            Request::AgyLoginPoll { login_id } => Ok(ResponseData::AgyLoginSession(device(login_id))),
            _ => refused(),
        });
        let (done, reports) = mpsc::channel();
        let window = dialog_telling(&sock, CliKind::Codex, done);
        assert!(comes_to_show(&window, "CODE-approving"));
        close_when(&window, Some(gate), Box::new(|owned| !owned.heard.is_empty()), |d, cx| d.message(ProviderLoginMsg::Restart, cx));
        assert_eq!(all_reports(&reports), [told("approving")], "New Sign-In Link ahead of a queued approval");
        let ended = cancels(&asked);
        assert!(!ended.iter().any(|id| id == "approving"), "a known completion asked the host to cancel");
        assert_eq!(ended.iter().any(|id| id == "newer"), starts.load(Ordering::SeqCst) == 2, "the newer sign-in outlived the dialog: {ended:?}");

        // (The dialog closes while the host answers its device code's approval. The host takes
        // the poll and holds its answer until it has taken the dialog's cancel, so the follow
        // hears the approval after the close. The cancel is refused, or brings back the same
        // completion, which the follow and the cancel then both hand on. The host's log of
        // each request comes once its answer is made, so a gate that never opened shows there.)
        for (id, cancel_says) in [("refused", None), ("twice", Some(completed("twice")))] {
            let (polling, gate, sock) = (Gate::default(), Gate::default(), dir.join(format!("{id}.sock")));
            let (polled, held, opens) = (polling.clone(), gate.clone(), gate.clone());
            let asked = serve(&sock, move |request| match request {
                Request::ProviderLoginStart { .. } => Ok(ResponseData::AgyLoginSession(device(id))),
                Request::AgyLoginPoll { .. } => {
                    polled.open();
                    held.pass();
                    Ok(ResponseData::AgyLoginSession(completed(id)))
                }
                Request::AgyLoginCancel { login_id } if login_id == id => {
                    opens.open();
                    match cancel_says.clone() {
                        Some(sess) => Ok(ResponseData::AgyLoginSession(sess)),
                        None => refused(),
                    }
                }
                _ => refused(),
            });
            let (done, reports) = mpsc::channel();
            let window = dialog_telling(&sock, CliKind::Codex, done);
            assert!(comes_to_show(&window, &format!("CODE-{id}")));
            polling.pass();
            close_when(&window, None, Box::new(|owned| owned.login_id.is_some()), cancel);
            assert_eq!(all_reports(&reports), [told(id)], "{id}: an approval heard after the close");
            let asked: Vec<Request> = asked.try_iter().collect();
            let polls = asked.iter().filter(|r| matches!(r, Request::AgyLoginPoll { login_id } if login_id == id)).count();
            let ends = asked.iter().filter(|r| matches!(r, Request::AgyLoginCancel { login_id } if login_id == id)).count();
            assert_eq!((polls, ends), (1, 1), "{id}: the host's poll and cancel");
        }

        // New Sign-In Link checks whether the host approved the first code even
        // when the answer to its last poll is still on the way.
        let (polling, gate, sock) = (Gate::default(), Gate::default(), dir.join("replaced.sock"));
        let (polled, held, starts) = (polling.clone(), gate.clone(), Arc::new(AtomicUsize::new(0)));
        let asked = serve(&sock, move |request| match request {
            Request::ProviderLoginStart { .. } => Ok(ResponseData::AgyLoginSession(device(if starts.fetch_add(1, Ordering::SeqCst) == 0 { "older" } else { "newer" }))),
            Request::AgyLoginPoll { login_id } if login_id == "older" => {
                polled.open();
                held.pass();
                Ok(ResponseData::AgyLoginSession(device("older")))
            }
            Request::AgyLoginPoll { login_id } => Ok(ResponseData::AgyLoginSession(device(login_id))),
            Request::AgyLoginCancel { login_id } if login_id == "older" => Ok(ResponseData::AgyLoginSession(completed("older"))),
            Request::AgyLoginCancel { login_id } => Ok(ResponseData::AgyLoginSession(session_of(login_id, CliKind::Codex, AgyLoginState::Cancelled))),
            _ => refused(),
        });
        let (done, reports) = mpsc::channel();
        let window = dialog_telling(&sock, CliKind::Codex, done);
        assert!(comes_to_show(&window, "CODE-older"));
        polling.pass();
        window.update(move |d, cx| {
            d.message(ProviderLoginMsg::Restart, cx);
            gate.open();
        });
        closes(&window);
        assert_eq!(all_reports(&reports), [told("older")], "a completion a replaced follow's cancel brought back");
        assert_eq!(cancels(&asked), ["older"]);
    }

    /// A Codex link that comes before its code leaves the dialog as it opened: the link's
    /// field empty, Open in Browser and Copy URL off, and step 2 still asking the host. The
    /// line for pasting a code never shows. (Fault: the line for pasting showed in the
    /// device-code form, which has nowhere to paste, 2026-12-18 review.)
    #[test]
    fn a_codex_link_before_its_code_keeps_the_dialog_as_it_opened() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("provider-login");
        let sock = dir.join("d.sock");
        let paste = "Open the URL in your browser, sign in, and paste the authorization code below.";
        let device = "Open the URL in your browser and enter the one-time code shown above. Sign-in finishes automatically.";
        let (polls, coded) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicBool::new(false)));
        let (counted, comes) = (polls.clone(), coded.clone());
        let answer = move || {
            let linked = AgyLoginSession { detail: Some(paste.into()), ..session_of("codex", CliKind::Codex, AgyLoginState::AwaitingCode) };
            if comes.load(Ordering::SeqCst) {
                return AgyLoginSession { device_code: Some("WXYZ-98765".into()), detail: Some(device.into()), ..linked };
            }
            linked
        };
        let _asked = serve(&sock, move |request| match request {
            Request::ProviderLoginStart { .. } => Ok(ResponseData::AgyLoginSession(answer())),
            Request::AgyLoginPoll { .. } => {
                counted.fetch_add(1, Ordering::SeqCst);
                Ok(ResponseData::AgyLoginSession(answer()))
            }
            _ => Ok(ResponseData::Ok),
        });
        let (window, _) = dialog(&sock, CliKind::Codex);
        reaches(&polls, 20);
        let asking = olo_kit::tr!("Requesting {} sign-in URL from host {}…", "Codex", "build-box");
        assert!(shows(&window, &asking), "step 2 stopped asking the host");
        let lines = olo_kit::lint::drawn(&window, olo_kit::review::drawn_text);
        assert!(!lines.iter().any(|line| line.label.starts_with("Waiting for Codex")), "the URL field repeats the request");
        assert!(!shows(&window, paste), "the line for pasting a code showed");
        for name in ["Open in Browser", "Copy URL", "Copy Code"] {
            assert!(!enabled(&window, "Button", name), "{name} was on before the code came");
        }
        coded.store(true, Ordering::SeqCst);
        assert!(comes_to_show(&window, "WXYZ-98765"));
        assert!(shows(&window, device));
        assert!(enabled(&window, "Button", "Open in Browser"));
        window.close();
    }
}

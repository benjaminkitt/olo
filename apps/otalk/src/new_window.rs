//! New App keeps the request, Claude Code and the running example in one window.
//! Only the window's own Create App button can approve a submission.

mod preview;

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use anyhow::{Context, Result, ensure};
use olo_kit::{
    Child, ClickEvent, Cx, Element, InteractiveElement as _, KeyDownEvent, MouseButton, MouseDownEvent, ParentElement as _, ScrollHandle, Styled as _, View, WindowOptions, div, metrics as m, px,
    style, theme,
    widgets::{Button, ScrollView, StringView, TextControl, TextField, TextFieldEvent, TextView, button_width, open_alert, text_field, text_view},
};
use otalk_kit::agent::{self, Pressed};
use serde::{Deserialize, Serialize};

use self::preview::{Live, Prepared};
use crate::{
    new_app::{self, Stage},
    profile::{self, Profile},
    rex,
};

const GAP: f32 = m::WINDOW_INSET / 2.;
const REQUEST_HEIGHT: f32 = 120.;
const ASK: &str = "Ask Claude Code";
const CREATE: &str = "Create App";
const EMPTY: &str = "No preview yet";
const CHANGED: &str = "The original request is saved. Ask Claude Code to work on this draft.";

// Labels and the Name field use the kit's single-line text layout.
fn single_line(text: &str) -> String {
    text.replace(['\n', '\r', '\t'], " ")
}

pub fn open(profile: Profile, resume: Option<&str>) -> Result<()> {
    let resume = resume.map(str::to_owned);
    olo_kit::run("olo.otalk.new-app", move |_| {
        let saved = olo_kit::restored_state().and_then(|s| serde_json::from_str::<Saved>(&s).ok());
        let options = WindowOptions::new("New App", 480., 432.).dialog().min_size(360., 320.);
        olo_kit::open_window(options, move |cx| NewApp::new(profile, saved.unwrap_or_else(|| Saved { request: resume, ..Default::default() }), cx));
    });
    Ok(())
}

#[derive(Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Form {
    name: String,
    text: String,
}

impl Form {
    fn empty(&self) -> bool {
        self.name.is_empty() && self.text.is_empty()
    }

    fn complete(&self) -> bool {
        !self.name.trim().is_empty() && !self.text.trim().is_empty()
    }

    fn matches(&self, stage: &Stage) -> bool {
        self.name == stage.name && self.text == stage.text
    }
}

#[derive(Default, Serialize, Deserialize)]
struct Saved {
    form: Form,
    request: Option<String>,
    installed: Option<String>,
    partial: Option<Form>,
    page: Option<Page>,
}

/// What a window showed of a saved request. Resume Latest and an earlier
/// release don’t say.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum Page {
    Form,
    Preview,
    /// The preview beside Claude Code.
    Claude,
}

// A form that cannot be submitted has no staging profile. Keep it separate from
// requests that an agent can open. Another window may have saved since.
fn unfinished(profile: &Profile) -> Result<Option<Form>> {
    let path = profile.root.join(".new-app-form.json");
    if !path.try_exists()? {
        return Ok(None);
    }
    let form: Form = serde_json::from_slice(&profile::read(&path, 128 * 1024)?)?;
    ensure!(form.name.chars().count() <= 256 && form.text.chars().count() <= 16 * 1024, "The saved form is too long.");
    Ok(Some(form))
}

fn save_form(profile: &Profile, previous: Option<&Form>, next: Option<&Form>) -> Result<()> {
    let lock = profile.lock("new-app-form")?;
    lock.try_lock().context("Another window is saving a draft. Try again.")?;
    let current = unfinished(profile)?;
    if current.as_ref() == next {
        return Ok(());
    }
    ensure!(current.as_ref() == previous, "Another draft is saved here. Finish both fields to save this request separately.");
    let path = profile.root.join(".new-app-form.json");
    match next {
        Some(form) => profile::replace(&path, &serde_json::to_vec(form)?),
        None => Ok(std::fs::remove_file(path)?),
    }
}

struct Checked {
    digest: String,
    sha256: String,
    summary: String,
    displayed: bool,
}

#[derive(Clone, PartialEq, Eq)]
enum Task {
    Load(String, Option<Page>),
    Save,
    Ask,
    Check,
    Install,
    Open,
}

struct Pending {
    task: Task,
    cancel: Arc<AtomicBool>,
}

impl Pending {
    fn loading(&self, form: &Form) -> Option<&str> {
        match &self.task {
            // A restored form already belongs to this request. Resume
            // Latest, by contrast, always starts with an empty form.
            Task::Load(id, _) if !form.empty() || !self.cancel.load(Ordering::Acquire) => Some(id),
            _ => None,
        }
    }
}

enum Done {
    /// An earlier request, what Claude Code needs for it if it was asked, and
    /// whether the preview comes up.
    Loaded(Stage, Option<Box<agent::Request>>, bool),
    /// A new one. Ask Claude Code for it, with the person’s press.
    Published(Stage, Option<Pressed>),
    Asked(Box<agent::Request>, Option<Pressed>),
    Reviewed(Box<Prepared>),
    Installed(String, Option<Pressed>),
    Close,
}

enum Msg {
    Available(Option<Form>, Option<String>),
    ClaudeInstalled(bool),
    Resume,
    Ask(Option<Pressed>),
    Preview,
    Edit,
    Check,
    Changed(Arc<AtomicBool>),
    Present(u64),
    Displayed(u64, String),
    Open,
    Stop(u64),
    Cancel,
    Defer,
    Finished(u64, Result<Done, String>),
}

struct NewApp {
    profile: Profile,
    name: Child<TextField>,
    request: Child<TextField>,
    summary: Child<TextView>,
    scroll: ScrollHandle,
    form_scroll: ScrollHandle,
    latest: Option<String>,
    unfinished: Option<Form>,
    partial: Option<Form>,
    stage: Option<Stage>,
    /// What Claude Code needs to go on with the stage, once it was asked.
    agent: Option<agent::Request>,
    checked: Option<Checked>,
    installed: Option<String>,
    workspace: Option<agent::Workspace>,
    previewing: bool,
    live: Live,
    listing: Arc<AtomicBool>,
    pending: Option<Pending>,
    serial: u64,
    closing: bool,
    status: String,
    error: bool,
}

impl Drop for NewApp {
    fn drop(&mut self) {
        self.listing.store(true, Ordering::Release);
        if let Some(job) = &self.pending {
            job.cancel.store(true, Ordering::Release);
        }
    }
}

impl NewApp {
    fn new(profile: Profile, saved: Saved, cx: &mut Cx<Self>) -> Self {
        let scroll = ScrollHandle::new();
        let name = text_field(cx, |f| f.name("Name").max_len(256).no_controls().keeps_enter().with_text(single_line(&saved.form.name)));
        let request = text_field(cx, |f| f.name("What should it do?").max_len(16 * 1024).multiline(false).scrolled_by(&scroll).with_text(saved.form.text));
        let summary = text_view(cx, |v| v.wrap(true).auto_hide(true).clear_foot(true).links(false).panel_well(true));
        for field in [&name, &request] {
            cx.subscribe(field, |view: &mut Self, e: &TextFieldEvent, cx| match e {
                TextFieldEvent::Changed => view.edited(cx),
                TextFieldEvent::Entered => view.request.focus(cx),
                _ => {}
            });
        }
        let mut view = Self {
            profile,
            name,
            request,
            summary,
            scroll,
            form_scroll: ScrollHandle::new(),
            latest: None,
            unfinished: None,
            partial: saved.partial,
            stage: None,
            agent: None,
            checked: None,
            installed: saved.installed,
            workspace: None,
            previewing: false,
            live: Live::default(),
            listing: Arc::default(),
            pending: None,
            serial: 0,
            closing: false,
            status: String::new(),
            error: false,
        };
        if view.installed.is_some() {
            view.enable_fields(false, cx);
            view.show("App created.", false, cx);
        } else if let Some(id) = saved.request {
            view.load(id, saved.page, cx);
        } else {
            view.name.focus(cx);
            view.show(EMPTY, false, cx);
            let p = view.profile.clone();
            let cancel = view.listing.clone();
            cx.work(
                move || (unfinished(&p).ok().flatten(), new_app::list_with_cancel(&p, &cancel).ok().and_then(|v| v.into_iter().next()).map(|s| s.id)),
                |(draft, latest)| Msg::Available(draft, latest),
            );
        }
        view
    }

    fn form(&self, cx: &Cx<Self>) -> Form {
        Form { name: self.name.read(cx).text().to_owned(), text: self.request.read(cx).text().to_owned() }
    }

    fn fill(&self, name: &str, text: &str, cx: &mut Cx<Self>) {
        self.name.update(cx, |f, cx| f.set_text(single_line(name), cx));
        self.request.update(cx, |f, cx| f.set_text(text, cx));
    }

    fn enable_fields(&self, on: bool, cx: &mut Cx<Self>) {
        for field in [&self.name, &self.request] {
            field.update(cx, |f, cx| f.set_enabled(on, cx));
        }
    }

    fn show(&mut self, status: &str, error: bool, cx: &mut Cx<Self>) {
        self.error = error;
        self.status = single_line(status);
        // Keep the original status for draft comparisons. A submission’s
        // summary belongs to the author and stays as written.
        let text = self.checked.as_ref().filter(|_| !error).map_or_else(|| olo_kit::words::of_said(status), |checked| checked.summary.clone());
        self.summary.update(cx, |v, cx| v.set_text(text, None, cx));
        cx.invalidate();
    }

    fn edited(&mut self, cx: &mut Cx<Self>) {
        let changed = self.stage.take().is_some();
        if changed {
            self.leave_preview(cx);
            self.agent = None;
            self.live = Live::default();
            self.checked = None;
        }
        if self.pending.as_ref().is_some_and(|p| p.task == Task::Check)
            && let Some(job) = self.pending.take()
        {
            job.cancel.store(true, Ordering::Release);
            self.serial = self.serial.wrapping_add(1);
            self.closing = false;
        }
        if self.pending.is_none() {
            let status = if changed || self.status == CHANGED { CHANGED } else { EMPTY };
            if self.status == status {
                cx.invalidate();
            } else {
                self.show(status, false, cx);
            }
        }
    }

    fn leave_preview(&mut self, cx: &mut Cx<Self>) {
        self.workspace = None;
        self.previewing = false;
        self.enable_fields(self.installed.is_none() && self.pending.as_ref().is_none_or(|p| p.task == Task::Check), cx);
        cx.invalidate();
    }

    fn work(&mut self, task: Task, status: &str, cx: &mut Cx<Self>, f: impl FnOnce(Profile, Arc<AtomicBool>) -> Result<Done> + Send + 'static) {
        self.serial = self.serial.wrapping_add(1);
        let serial = self.serial;
        let cancel = Arc::new(AtomicBool::new(false));
        let editable = task == Task::Check && !self.previewing;
        self.pending = Some(Pending { task, cancel: cancel.clone() });
        self.enable_fields(editable, cx);
        self.show(status, false, cx);
        let p = self.profile.clone();
        cx.work(move || f(p, cancel).map_err(|e| e.to_string()), move |answer| Msg::Finished(serial, answer));
    }

    fn load(&mut self, id: String, page: Option<Page>, cx: &mut Cx<Self>) {
        self.work(Task::Load(id.clone(), page), "Opening request…", cx, move |profile, cancel| {
            let stage = new_app::load(&profile, &id)?;
            // The form and the preview work without Claude Code.
            let agent = rex::new_app(&profile, &stage, &cancel).ok().filter(|request| page == Some(Page::Claude) || request.asked());
            let preview = page.map_or(agent.is_some(), |page| page != Page::Form);
            Ok(Done::Loaded(stage, agent.map(Box::new), preview))
        });
    }

    /// The form is about this request from now on.
    fn hold(&mut self, stage: Stage, cx: &mut Cx<Self>) {
        self.fill(&stage.name, &stage.text, cx);
        self.stage = Some(stage);
        self.partial = None;
        self.live = Live::default();
    }

    /// Save the form. Then ask Claude Code, or close the window.
    fn save(&mut self, ask: bool, press: Option<Pressed>, cx: &mut Cx<Self>) {
        let form = self.form(cx);
        if self.stage.as_ref().is_some_and(|s| form.matches(s)) {
            if ask {
                self.ask(press, cx);
            } else {
                cx.close_window();
            }
            return;
        }
        if ask && !form.complete() {
            self.show("Enter a name and describe what the app should do.", true, cx);
            return;
        }
        let partial = self.partial.clone();
        self.work(Task::Save, "Saving…", cx, move |p, cancel| {
            ensure!(!cancel.load(Ordering::Acquire), "Saving canceled.");
            let starter = new_app::prepare_request(&form.name, &form.text);
            if !ask && starter.is_err() {
                save_form(&p, partial.as_ref(), Some(&form))?;
                return Ok(Done::Close);
            }
            let stage = new_app::publish(&p, starter?)?;
            if partial.is_some() {
                // A different draft saved meanwhile still belongs to its author.
                let _ = save_form(&p, partial.as_ref(), None);
            }
            Ok(if ask { Done::Published(stage, press) } else { Done::Close })
        });
    }

    /// Show Claude Code beside the preview. Only a person’s press starts it.
    fn ask(&mut self, press: Option<Pressed>, cx: &mut Cx<Self>) {
        let Some(stage) = self.stage.clone().filter(|s| self.form(cx).matches(s)) else { return };
        self.live.invalidate();
        self.checked = None;
        self.work(Task::Ask, "Preparing the request…", cx, move |p, cancel| Ok(Done::Asked(Box::new(rex::new_app(&p, &stage, &cancel)?), press)));
    }

    fn show_preview(&mut self, cx: &mut Cx<Self>) {
        self.previewing = true;
        self.enable_fields(false, cx);
        self.workspace = self.agent.clone().map(|request| agent::Workspace::new(request, "Preview", Self::heard, cx));
        cx.invalidate();
    }

    fn lacks_claude(&self, cx: &Cx<Self>) -> bool {
        self.workspace.as_ref().is_some_and(|workspace| workspace.session().state(cx).progress == agent::Progress::Stopped(agent::Reason::NotInstalled))
    }

    fn heard(&mut self, notice: agent::Notice, cx: &mut Cx<Self>) {
        match notice {
            agent::Notice::Changed => {
                if let Some(workspace) = &self.workspace {
                    workspace.changed(cx);
                }
            }
            agent::Notice::LeftTerminal => cx.focus_next(false),
            agent::Notice::Failed(reason) => {
                open_alert(cx, "Claude Code", "warning", &reason, &["OK"], |_, _| {});
            }
        }
    }

    fn finish(&mut self, result: Result<Done, String>, cx: &mut Cx<Self>) {
        let Some(job) = self.pending.take() else { return };
        let cancelled = job.cancel.load(Ordering::Acquire);
        self.enable_fields(!self.previewing && self.installed.is_none(), cx);
        // Resume Latest offers a late Load again. A successful Save has
        // already published its request, so keep that stage below.
        if cancelled && let Task::Load(id, _) = &job.task {
            match result {
                Ok(Done::Loaded(stage, agent, _)) if &stage.id == id && self.form(cx).matches(&stage) => {
                    // Keep the restored form attached to its existing request.
                    // Defer or Ask Claude Code must not publish a second copy.
                    self.stage = Some(stage);
                    self.agent = agent.map(|request| *request);
                }
                _ => self.latest = Some(id.clone()),
            }
            self.show("Stopped.", false, cx);
            if std::mem::take(&mut self.closing) {
                cx.request_close();
            }
            return;
        }
        match result {
            Ok(Done::Close) => return cx.close_window(),
            Ok(Done::Installed(id, press)) => {
                self.installed = Some(id);
                // Claude Code has nothing more to do in its tab.
                if let (Some(workspace), Some(press)) = (&self.workspace, press) {
                    workspace.session().stop(press, cx);
                }
                self.leave_preview(cx);
                self.live = Live::default();
                self.stage = None;
                self.agent = None;
                self.show("App created.", false, cx);
            }
            Ok(Done::Loaded(stage, agent, preview)) => {
                self.hold(stage, cx);
                self.agent = agent.map(|request| *request);
                if preview {
                    self.show_preview(cx);
                }
                return self.refresh(false, cx);
            }
            Ok(Done::Published(stage, press)) => {
                self.hold(stage, cx);
                if !cancelled && !self.closing {
                    return self.ask(press, cx);
                }
                self.show(EMPTY, false, cx);
            }
            Ok(Done::Asked(request, press)) if !cancelled && !self.closing => {
                self.agent = Some(*request);
                self.show_preview(cx);
                if let (Some(workspace), Some(press)) = (&self.workspace, press) {
                    workspace.ask(press, cx);
                }
                return self.refresh(false, cx);
            }
            Ok(Done::Asked(..)) => {
                self.live.reset_signal();
                self.show("Stopped.", false, cx);
            }
            Ok(Done::Reviewed(build)) => self.prepared(*build, cancelled || self.closing, cx),
            Err(e) => {
                self.checked = None;
                if job.task == Task::Install || job.task == Task::Ask {
                    self.live.invalidate();
                    if self.live.reset_signal() && job.task == Task::Install && !self.closing {
                        return self.refresh(false, cx);
                    }
                }
                self.show(&e, true, cx);
            }
        }
        if std::mem::take(&mut self.closing) {
            cx.request_close();
        }
    }
}

impl View for NewApp {
    type Message = Msg;

    fn message(&mut self, msg: Msg, cx: &mut Cx<Self>) {
        match msg {
            Msg::Finished(serial, result) if serial == self.serial => self.finish(result, cx),
            Msg::Available(form, latest) => {
                self.unfinished = form;
                self.latest = latest;
                cx.invalidate();
            }
            // The draft waits for a press on Ask Claude Code again.
            Msg::ClaudeInstalled(installed) => {
                if installed && self.lacks_claude(cx) {
                    self.show_preview(cx);
                }
            }
            Msg::Changed(signal) => self.source_changed(signal, cx),
            Msg::Present(serial) => self.present(serial, cx),
            Msg::Displayed(serial, digest) => self.displayed(serial, &digest, cx),
            Msg::Stop(serial) if serial != self.serial => {}
            Msg::Cancel | Msg::Stop(_) => {
                if let Some(job) = &self.pending {
                    job.cancel.store(true, Ordering::Release);
                    self.closing = false;
                    self.show("Stopping…", false, cx);
                } else if self.live.opening() && self.preview_visible(cx) {
                    self.live.invalidate();
                    self.show("Stopped.", false, cx);
                } else if matches!(msg, Msg::Cancel) {
                    cx.close_window();
                }
            }
            Msg::Defer => cx.request_close(),
            Msg::Edit if self.previewing && self.pending.as_ref().is_none_or(|p| p.task == Task::Check) => self.leave_preview(cx),
            _ if self.pending.is_some() => {}
            Msg::Open => {
                let Some(app) = self.installed.clone() else { return };
                self.work(Task::Open, "Opening app…", cx, move |profile, cancel| {
                    ensure!(!cancel.load(Ordering::Acquire), "Opening canceled.");
                    rex::open_app(&profile, &app)?;
                    Ok(Done::Close)
                });
            }
            _ if self.installed.is_some() => {}
            Msg::Resume if self.form(cx).empty() => {
                if let Some(form) = self.unfinished.take() {
                    self.fill(&form.name, &form.text, cx);
                    self.partial = Some(form);
                    self.request.focus(cx);
                    self.show(EMPTY, false, cx);
                } else if let Some(id) = self.latest.take() {
                    self.load(id, None, cx);
                }
            }
            Msg::Ask(press) if !self.previewing => self.save(true, press, cx),
            Msg::Preview if self.stage.is_some() && !self.previewing => self.show_preview(cx),
            Msg::Check => self.refresh(true, cx),
            _ => {}
        }
    }

    fn command(&mut self, name: &str, cx: &mut Cx<Self>) -> bool {
        let message = match name {
            // A message comes after the command, and a program’s command is
            // no press.
            "ask-claude" => Msg::Ask(agent::pressed(cx)),
            "preview" => Msg::Preview,
            "edit-request" => Msg::Edit,
            "check-preview" | "restart-preview" => Msg::Check,
            "open-app" => Msg::Open,
            "resume-latest" => Msg::Resume,
            "defer" | "close" | "quit" => Msg::Defer,
            "cancel" => Msg::Cancel,
            _ => return false,
        };
        cx.send(message);
        true
    }

    fn window_activated(&mut self, active: bool, cx: &mut Cx<Self>) {
        // Claude Code can have been installed while this window was behind.
        if active && self.lacks_claude(cx) {
            cx.work(agent::installed, Msg::ClaudeInstalled);
        }
    }

    fn close_requested(&mut self, cx: &mut Cx<Self>) -> bool {
        if let Some(job) = &self.pending {
            self.closing = true;
            if job.task != Task::Save {
                job.cancel.store(true, Ordering::Release);
                self.show("Stopping…", false, cx);
            }
            return false;
        }
        let form = self.form(cx);
        if self.installed.is_some() || form.empty() || self.stage.as_ref().is_some_and(|s| form.matches(s)) {
            return true;
        }
        self.save(false, None, cx);
        false
    }

    fn save_state(&mut self, cx: &mut Cx<Self>) -> Option<String> {
        let form = self.form(cx);
        let request = self.stage.as_ref().filter(|s| form.matches(s)).map(|s| s.id.clone()).or_else(|| self.pending.as_ref()?.loading(&form).map(str::to_owned));
        let page = match &self.pending {
            Some(Pending { task: Task::Load(_, page), .. }) => *page,
            _ if !self.previewing => Some(Page::Form),
            _ => Some(if self.workspace.is_some() { Page::Claude } else { Page::Preview }),
        };
        serde_json::to_string(&Saved { form, request, installed: self.installed.clone(), partial: self.partial.clone(), page }).ok()
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let button_height = (style::line_row(style::PLAIN_SIZE) + m::LABEL_GAP).max(28.);
        if self.previewing {
            return self.preview_body(button_height, cx);
        }
        let free = self.pending.is_none();
        let installed = self.installed.is_some();
        let form = self.form(cx);
        let width = f32::from(cx.viewport_size().width);
        let height = f32::from(cx.viewport_size().height);
        let extra = (height - 432.).max(0.);
        let short = height < 420.;
        let request_height = if short { 40. + (height - 320.).max(0.) * 0.5 } else { REQUEST_HEIGHT + extra * 0.4 };
        let preview_height = if short { 58. + (height - 320.).max(0.) * 0.5 } else { (if self.checked.is_some() { 80. } else { 108. }) + extra * 0.6 };
        let button = |text: &'static str| Button::new(text).height(button_height);
        let row = || div().flex().flex_row().items_center().gap(px(GAP)).min_h(px(button_height + m::SELECTION_PAD));
        let mut name = row().child(div().flex_1().min_w_0().child(TextControl::new(cx, &self.name).label("Name")));
        if free && !installed && form.empty() && (self.unfinished.is_some() || self.latest.is_some()) {
            let label = if self.unfinished.is_some() { "Resume Draft" } else { "Resume Latest" };
            name = name.child(button(label).on_click(cx.msg_with(|_| Msg::Resume)));
        }
        let fill = if self.request.read(cx).enabled() { theme::palette().document_background } else { theme::palette().panel_background };
        let field = ScrollView::new(&self.scroll).auto_hide(true).focused(self.request.is_focused(cx)).background(fill).child(
            div().min_h(px(request_height - 4.)).flex().flex_col().px(px(m::TEXT_INSET)).py(px(m::TIGHT / 2.)).child(&self.request).child(div().flex_1().on_mouse_down(
                MouseButton::Left,
                cx.listener(|view: &mut Self, _: &MouseDownEvent, cx| {
                    view.request.focus(cx);
                    view.request.update(cx, |f, cx| f.caret_to_end(cx));
                }),
            )),
        );
        let request = div().flex().flex_col().gap(px(GAP)).child(StringView::new("What should it do?").height(m::LABEL_ROW)).child(div().h(px(request_height)).child(field));
        let label = if self.error {
            let p = theme::palette();
            StringView::new("Problem").color(style::failure_ink(&p, p.panel_background))
        } else {
            StringView::new(if self.stage.is_some() { "Status" } else { "Preview" })
        };
        let mut preview = row().child(div().flex_1().child(label.height(button_height).bold(true)));
        if self.stage.is_some() {
            preview = preview.child(button("Preview").enabled(free).on_click(cx.msg_with(|_| Msg::Preview)));
        }
        let mut result = div().flex().flex_col().gap(px(GAP)).child(preview).child(div().h(px(preview_height)).child(&self.summary));
        if !self.error && self.checked.is_some() && (!short || !free || installed) {
            result = result.child(StringView::new(olo_kit::words::of_said(&self.status)).wrap(true));
        }
        let form_view = div().w_full().flex().flex_col().gap(px(if short { GAP } else { m::WINDOW_INSET })).child(name).child(request).child(result);
        let actions = || div().flex().flex_row().items_center().justify_end().gap(px(GAP));
        let cancel = button(if installed && free { "Close" } else { "Cancel" }).on_click(cx.msg_with(|_| Msg::Cancel));
        let footer = if installed {
            actions().child(cancel).child(button("Open App").enabled(free).default(true).on_click(cx.msg_with(|_| Msg::Open)))
        } else {
            let defer = button("Defer").enabled(!form.empty() && free).on_click(cx.msg_with(|_| Msg::Defer));
            let ask = button(ASK).enabled(free && form.complete()).on_click(cx.listener(|view: &mut Self, _: &ClickEvent, cx| {
                let press = agent::pressed(cx);
                view.message(Msg::Ask(press), cx);
            }));
            let create = self.create_button(button_height, cx);
            let needed = ["Cancel", "Defer", ASK, CREATE].iter().map(|s| button_width(s, false)).sum::<f32>() + 3. * GAP + 2. * m::SPACING + m::TIGHT;
            if width < needed {
                div().flex().flex_col().gap(px(GAP)).child(actions().child(cancel).child(defer)).child(actions().child(ask).child(create))
            } else {
                actions().child(cancel).child(defer).child(ask).child(create)
            }
        };
        div()
            .size_full()
            .p(px(m::SPACING))
            .flex()
            .flex_col()
            .gap(px(m::WINDOW_INSET))
            .on_window_key_down(cx.listener(|view: &mut Self, e: &KeyDownEvent, cx| {
                let key = &e.keystroke;
                let m = &key.modifiers;
                if view.previewing || e.is_held || view.request.read(cx).is_composing() || view.name.read(cx).is_composing() {
                    return;
                }
                if key.key == "escape" && !m.modified() {
                    cx.stop_propagation();
                    cx.send(Msg::Defer);
                } else if key.key == "enter" && m.control && !m.alt && !m.shift && !m.platform {
                    cx.stop_propagation();
                    let press = agent::pressed(cx);
                    cx.send(Msg::Ask(press));
                }
            }))
            .child(div().flex_1().min_h_0().child(ScrollView::new(&self.form_scroll).auto_hide(true).border(false).child(form_view)))
            .child(footer.flex_shrink_0())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_form_can_exceed_the_byte_limits_without_exceeding_the_character_limits() {
        let name = "é".repeat(128);
        let text = "é".repeat(8192);
        assert!(new_app::prepare_request(&format!("  {name}  "), &format!("  {text}  ")).is_ok());
        assert!(new_app::prepare_request(&format!("{name}é"), &text).is_err());
        assert!(new_app::prepare_request(&name, &format!("{text}é")).is_err());
    }

    #[test]
    fn a_window_reload_can_resume_the_same_pending_request() {
        let pending = Pending { task: Task::Load("original".into(), None), cancel: Arc::default() };
        assert_eq!(pending.loading(&Form::default()), Some("original"));
        pending.cancel.store(true, Ordering::Release);
        assert_eq!(pending.loading(&Form::default()), None);
        let restored = Form { name: "Trips".into(), text: "Save train journeys.".into() };
        assert_eq!(pending.loading(&restored), Some("original"));
    }

    #[test]
    fn a_cancelled_resume_keeps_the_form_and_the_same_retry_target() -> Result<()> {
        use olo_kit::lint;
        let _lint = lint::Lint::new();
        let dir = tempfile::tempdir()?;
        let profile = Profile::new(Some(&dir.path().join("owner")))?;
        let stage = new_app::create(&profile, "Trips", "Save train journeys.")?;
        let window = olo_kit::open_window(WindowOptions::new("New App", 480., 432.), move |cx| NewApp::new(profile, Saved::default(), cx));
        lint::until_drawn(&window, "Resume Latest", |app, _| app.latest.is_some());
        lint::drawn(&window, move |cx| {
            cx.update_main_view(|app: &mut NewApp, cx| {
                app.message(Msg::Resume, cx);
                let serial = app.serial;
                app.message(Msg::Cancel, cx);
                app.message(Msg::Finished(serial, Ok(Done::Loaded(stage.clone(), None, false))), cx);
                assert!(app.form(cx).empty() && app.stage.is_none() && app.pending.is_none());
                assert_eq!(app.latest.as_deref(), Some(stage.id.as_str()));
                let saved: Saved = serde_json::from_str(&app.save_state(cx).unwrap()).unwrap();
                assert!(saved.request.is_none() && saved.form.empty());

                app.pending = Some(Pending { task: Task::Save, cancel: Arc::new(AtomicBool::new(true)) });
                app.finish(Ok(Done::Published(stage.clone(), None)), cx);
                assert!(app.form(cx).matches(&stage) && app.stage.as_ref() == Some(&stage));
                assert!(app.pending.is_none() && !app.previewing);
            })
            .unwrap();
        });
        window.close();
        Ok(())
    }

    #[test]
    fn stopping_a_reload_keeps_the_original_request_for_defer() -> Result<()> {
        use olo_kit::lint;
        let _lint = lint::Lint::new();
        let dir = tempfile::tempdir()?;
        let profile = Profile::new(Some(&dir.path().join("owner")))?;
        let stage = new_app::create(&profile, "Trips", "Save train journeys.")?;
        let original = stage.id.clone();
        let saved = Saved { form: Form { name: stage.name.clone(), text: stage.text.clone() }, request: Some(stage.id.clone()), ..Default::default() };
        let window = olo_kit::open_window(WindowOptions::new("New App", 480., 432.), move |cx| {
            let mut app = NewApp::new(profile, saved, cx);
            let serial = app.serial;
            app.message(Msg::Cancel, cx);
            app.message(Msg::Finished(serial, Ok(Done::Loaded(stage, None, false))), cx);
            app
        });
        let (form, request, closes) = lint::drawn(&window, |cx| {
            cx.update_main_view(|app: &mut NewApp, cx| {
                let saved: Saved = serde_json::from_str(&app.save_state(cx).unwrap()).unwrap();
                (saved.form, saved.request, app.stage.is_some() && app.close_requested(cx))
            })
            .unwrap()
        });
        assert_eq!(form.name, "Trips");
        assert_eq!(request, Some(original));
        assert!(closes);
        window.close();
        Ok(())
    }

    #[test]
    fn both_fields_must_still_match_the_checked_request() {
        let stage = Stage { id: "example".into(), root: "unused".into(), name: "Steps".into(), text: "Add two.\nShow the sum.".into() };
        let mut form = Form { name: stage.name.clone(), text: stage.text.clone() };
        assert!(form.complete() && form.matches(&stage));
        form.name.push('!');
        assert!(!form.matches(&stage));
        form.name.pop();
        form.text.push('\n');
        assert!(!form.matches(&stage));
    }

    #[test]
    fn an_incomplete_draft_survives_a_close_without_replacing_another_window() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let profile = Profile::new(Some(&dir.path().join("new")))?;
        let first = Form { name: "Steps".into(), text: String::new() };
        let other = Form { text: "Count rows.".into(), ..Default::default() };
        save_form(&profile, None, Some(&first))?;
        assert!(save_form(&profile, None, Some(&other)).is_err());
        assert!(unfinished(&profile)?.as_ref() == Some(&first));
        save_form(&profile, Some(&first), None)?;
        assert!(unfinished(&profile)?.is_none());
        Ok(())
    }
}

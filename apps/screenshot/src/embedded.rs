//! A Screenshot window arranges the preview, caption, folder menu and
//! individual buttons. All of them share one native capture session.
//! Only the native controls and the protected question start operations.

mod work;

use super::*;
use olo_kit::{
    ContentMask, InteractiveElement as _, IntoElement as _, ParentElement as _, Styled as _, ViewRef, WindowCx,
    app_access::RememberedAccess,
    icons, palette,
    widgets::alert::{Alert, open_protected_alert_over},
};
use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};
use work::{Destination, Folder, Picture, Recorder};

const PREVIEW: &str = "capture:preview";
const PREVIEW_LABEL: &str = "Screenshot previews";

/// The preview and direct-save paths can run in different windows of the
/// same process. Neither should capture a closing question from the other.
pub mod capture_prompt {
    use olo_kit::{WindowHandle, widgets::alert::Alert, words};

    pub const PERMISSION: &str = "Take a screenshot?";
    pub const COUNTDOWN: &str = "Screenshot countdown";
    pub const SAVE_AS: &str = "Save screenshot as…";
    pub const TAKE_NOW: &str = "Take Now";

    pub fn visible(window: &olo_protocol::WindowInfo) -> bool {
        !window.minimized && window.pid == Some(std::process::id() as i32) && [PERMISSION, COUNTDOWN, SAVE_AS].into_iter().any(|key| words::matches_loaded(key, &window.title))
    }

    pub fn message(left: u64) -> String {
        words::count(left, "Taking the screenshot in 1 second.", "Taking the screenshot in {n} seconds.")
    }

    pub fn update(alert: &WindowHandle<Alert>, left: u64) {
        alert.update(move |a, cx| {
            a.refresh_labels(COUNTDOWN, &[TAKE_NOW, "Cancel"], cx);
            a.set_message(message(left), cx);
        });
    }
}

/// The host owns all the views and subscribes to `session` before the
/// initial folder lookup finishes.
pub struct CaptureParts {
    pub session: Child<CaptureSession>,
    folder: Child<DestinationMenu>,
    caption: Child<Caption>,
    buttons: [Child<CaptureButton>; 4],
}

impl CaptureParts {
    pub fn new(cx: &mut WindowCx) -> Self {
        Self::open(cx, true)
    }

    /// Reopen an empty preview. Wait for New Screenshot before asking
    /// for permission to take another picture.
    pub fn restored(cx: &mut WindowCx) -> Self {
        Self::open(cx, false)
    }

    fn open(cx: &mut WindowCx, ask: bool) -> Self {
        Self::with_access(cx, ask, RememberedAccess::default(), String::new())
    }

    pub fn with_access(cx: &mut WindowCx, request_capture: bool, remembered: RememberedAccess, app: String) -> Self {
        let session = cx.new_view(move |cx| {
            let mut session = CaptureSession::open(cx, request_capture);
            session.epoch = remembered.epoch(PREVIEW);
            session.remembered = remembered;
            session.app = app;
            session
        });
        Self::attach(cx, session)
    }

    fn attach(cx: &mut WindowCx, session: Child<CaptureSession>) -> Self {
        let owner = session.downgrade();
        let folder = cx.new_view(|_| DestinationMenu { owner, source: None, name: None, enabled: false });
        let caption = cx.new_view(|_| Caption::default());
        let buttons = Control::ALL.map(|control| cx.new_view(|_| CaptureButton { owner, control, compact: false, enabled: false }));
        session.update(cx, |s, cx| {
            s.parts = Some(Controls { folder: folder.downgrade(), caption: caption.downgrade(), buttons: buttons.each_ref().map(|button| button.downgrade()) });
            s.controls(cx);
        });
        Self { session, folder, caption, buttons }
    }

    pub fn preview(&self) -> Element {
        self.session.element()
    }

    /// The host supplies the translated name. An unnamed picker uses
    /// Screenshot's own label in the desktop language.
    pub fn set_folder_name(&self, name: &str, cx: &mut WindowCx) {
        let name = (!name.trim().is_empty()).then_some(name);
        if self.folder.read(cx).name.as_ref().map(SharedString::as_str) != name {
            self.folder.update(cx, |f, cx| {
                f.name = name.map(|s| s.to_owned().into());
                cx.invalidate();
            });
        }
    }

    // A child lays out its own root. Keep the form's width and the gap
    // above the button row on elements the parent lays out.
    pub fn folder(&self) -> Element {
        div().flex().flex_col().min_w_0().child(self.folder.element())
    }

    pub fn set_caption_separate(&self, enabled: bool, cx: &mut WindowCx) {
        if self.session.read(cx).separate_caption != enabled {
            self.session.update(cx, |s, cx| {
                s.separate_caption = enabled;
                s.controls(cx);
                cx.invalidate();
            });
        }
    }

    pub fn caption(&self) -> Element {
        // This line centres on the window even when the form above it
        // scrolls or switches between stacked and side-by-side labels.
        div().relative().w_full().min_w_0().h(px(m::LABEL_ROW)).flex_shrink_0().child(canvas(olo_kit::review::own_grid).paint_key(0).absolute().inset_0()).child(self.caption.element())
    }

    pub fn button_width(kind: &str, compact: bool) -> Option<f32> {
        Control::by_kind(kind).map(|b| b.width(compact))
    }

    /// Draw the same controls before permission or in a sample. This
    /// opens no folder, screen or session and installs no handlers.
    pub fn inactive(kind: &str, name: &str, destination: &'static str, compact: bool) -> Option<Element> {
        let disabled = |c: Control| c.frame(compact, Button::new(c.label(compact)).id(c.id()).enabled(false).into_element().w_full());
        Some(match kind {
            "CaptureActions" => Self::action_bar(disabled),
            "CaptureDestination" => {
                let label = if name.trim().is_empty() { "Save in" } else { name };
                MenuField::new("capture-folder", vec![destination.into()], 0).name(label.to_owned()).enabled(false).into_element().w_full()
            }
            "CaptureCaption" => div().hidden(),
            _ => disabled(Control::by_kind(kind)?),
        })
    }

    fn button(&self, control: Control) -> Element {
        control.frame(false, self.buttons[control as usize].element())
    }

    /// Use the same button and shortcut when a narrow action bar wraps.
    pub fn copy_button(&self, compact: bool, cx: &mut WindowCx) -> Element {
        let copy = &self.buttons[Control::Copy as usize];
        if copy.read(cx).compact != compact {
            copy.update(cx, |b, cx| {
                b.compact = compact;
                cx.invalidate();
            });
        }
        Control::Copy.frame(compact, copy.element())
    }
    pub fn recording_button(&self) -> Element {
        self.button(Control::Record)
    }
    pub fn take_button(&self) -> Element {
        self.button(Control::Take)
    }
    pub fn save_button(&self) -> Element {
        self.button(Control::Save)
    }

    /// Retain the grouped footer for installed apps that use CaptureActions.
    pub fn actions(&self, cx: &mut WindowCx) -> Element {
        Self::action_bar(|control| if control == Control::Copy { self.copy_button(false, cx) } else { self.button(control) })
    }

    fn action_bar(mut button: impl FnMut(Control) -> Element) -> Element {
        let pair = || div().flex().flex_wrap().min_w_0().gap(px(m::SPACING));
        div()
            .flex()
            .flex_wrap()
            .flex_shrink_0()
            .justify_end()
            .items_center()
            .gap(px(m::SPACING))
            .child(pair().child(button(Control::Copy)).child(button(Control::Record)))
            .child(div().flex_1())
            .child(pair().justify_end().child(button(Control::Take)).child(button(Control::Save)))
    }
}

/// JSON describing the current preview. Pixels, file paths, permission
/// decisions and recorder identities stay in the native session.
pub struct CaptureChanged(pub String);

/// Only this module constructs or dispatches a capture message.
pub struct CaptureMessage(Event);

type Outcome<T> = Result<T, &'static str>;

enum Event {
    Initial(Outcome<Folder>, save_folder::Usual, bool),
    Chosen(Picked),
    Selected(Option<PathBuf>),
    Folder(Outcome<Folder>),
    Named(PathBuf, String),
    Button(&'static str, Bounds<Pixels>),
    Answer(u64, bool),
    Always(u64),
    Remembered(u64, bool),
    Tick(u64, u32),
    Taken(u64, Outcome<Arc<Picture>>),
    Preview(Wanted, Option<Arc<RenderImage>>),
    Destination(Outcome<Destination>),
    Saved(Outcome<bool>),
    Copied(Image),
    Menu(Bounds<Pixels>, Option<RecordOptions>, Option<Recorder>),
    Record(String),
    Recording(Outcome<bool>),
    Control(Outcome<()>),
}

#[derive(Clone, Copy, Default, PartialEq)]
struct Allowed {
    idle: bool,
    capture: bool,
    save: bool,
    copy: bool,
}

impl Allowed {
    fn allows(self, cmd: &str) -> bool {
        match cmd {
            "capture-new" => self.capture,
            "capture-save" => self.save,
            "capture-copy" => self.copy,
            "record" => self.idle,
            _ => false,
        }
    }
}

#[derive(Clone, Copy)]
struct Controls {
    folder: ViewRef<DestinationMenu>,
    caption: ViewRef<Caption>,
    buttons: [ViewRef<CaptureButton>; 4],
}

#[derive(Clone, Copy, PartialEq)]
enum Control {
    Copy,
    Record,
    Take,
    Save,
}

impl Control {
    const ALL: [Self; 4] = [Self::Copy, Self::Record, Self::Take, Self::Save];

    fn by_kind(kind: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|b| b.kind() == kind)
    }

    fn frame(self, compact: bool, button: Element) -> Element {
        div().w(px(self.width(compact))).h(px(m::CONTROL_HEIGHT)).flex_shrink_0().child(button)
    }

    fn width(self, compact: bool) -> f32 {
        let ring = if self == Self::Save { olo_kit::widgets::DEFAULT_RING } else { 0. };
        button_width(self.label(compact), false) + 2. * ring
    }

    fn kind(self) -> &'static str {
        match self {
            Self::Copy => "CopyScreenshot",
            Self::Record => "ScreenRecording",
            Self::Take => "TakeScreenshot",
            Self::Save => "SaveScreenshot",
        }
    }

    fn label(self, compact: bool) -> &'static str {
        match self {
            Self::Copy if compact => "Copy",
            Self::Copy => "Copy to Clipboard",
            Self::Record => "Record…",
            Self::Take => "New Screenshot",
            Self::Save => "Save",
        }
    }

    fn id(self) -> &'static str {
        match self {
            Self::Copy => "capture-copy",
            Self::Record => "record",
            Self::Take => "capture-new",
            Self::Save => "capture-save",
        }
    }
}

struct CaptureButton {
    owner: ViewRef<CaptureSession>,
    control: Control,
    compact: bool,
    enabled: bool,
}

fn direct(cx: &WindowCx) -> bool {
    cx.is_window_active() && !olo_kit::agent::invoking()
}

impl View for CaptureButton {
    type Message = ();

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let mut button = Button::new(self.control.label(self.compact));
        if self.compact && self.enabled {
            button = button.tip(self.control.label(false));
        }
        let face = button
            .id(self.control.id())
            .enabled(self.enabled)
            .default(self.control == Control::Save)
            .on_click(cx.listener(|s: &mut Self, _: &ClickEvent, cx| {
                if direct(cx) && s.enabled {
                    let at = cx.listener_bounds();
                    s.owner.send(cx, CaptureMessage(Event::Button(s.control.id(), at)));
                }
            }))
            .into_element();
        // The default button's ring takes its margins from the column.
        // A full-width face would push the right edge past the other row.
        div().flex().size_full().child(face.flex_1().min_w_0())
    }
}

#[derive(Default, PartialEq)]
struct Caption {
    text: SharedString,
    failed: bool,
}

impl Caption {
    fn label(&self) -> StringView {
        let label = StringView::new(self.text.clone()).height(m::LABEL_ROW).centred(true).cut(true);
        if self.failed {
            let p = theme::palette();
            label.color(style::c(palette::readable(p.failure, p.panel_background, 4.5)))
        } else {
            label.dim(true)
        }
    }
}

impl View for Caption {
    type Message = ();

    fn body(&mut self, _: &mut Cx<Self>) -> Element {
        self.label().into_element().w_full()
    }
}

struct DestinationMenu {
    owner: ViewRef<CaptureSession>,
    source: Option<(PathBuf, save_folder::Usual)>,
    name: Option<SharedString>,
    enabled: bool,
}

impl DestinationMenu {
    // Translate the usual folders when the picker is drawn. Changing the
    // desktop language leaves the selected folder and the capture alone.
    fn menu(&self) -> Option<FolderMenu> {
        let (path, usual) = self.source.as_ref()?;
        Some(FolderMenu::new(Some(path), path, usual, save_folder::PICTURE_FOLDERS))
    }
}

impl View for DestinationMenu {
    type Message = ();

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let Some(menu) = self.menu() else { return div().h(px(m::CONTROL_HEIGHT)) };
        menu.field("capture-folder")
            .name(self.name.clone().unwrap_or_else(|| "Save in".into()))
            .enabled(self.enabled)
            .on_change(cx.listener(move |s: &mut DestinationMenu, i: &usize, cx| {
                if !olo_kit::agent::invoking() && s.enabled && s.menu().as_ref() == Some(&menu) {
                    s.owner.send(cx, CaptureMessage(Event::Chosen(menu.picked(*i))));
                }
            }))
            .into_element()
            .w_full()
    }
}

enum Pending {
    First(Settings),
    Remembering(Settings),
    Countdown(Settings),
    Replace(Destination),
}

/// A retained native preview and the operations available to its owner.
/// A host can update the form without requesting any desktop operation.
pub struct CaptureSession {
    parts: Option<Controls>,
    separate_caption: bool,
    closed: Arc<AtomicBool>,
    settings: Settings,
    pending_form: bool,
    valid_delay: bool,
    valid_format: bool,
    name_issue: Option<work::NameIssue>,
    name: String,
    proposal: String,
    folder: Option<Folder>,
    usual: save_folder::Usual,
    busy: bool,
    status: &'static str,
    failed: bool,
    saved: bool,
    recorded: bool,
    approved: bool,
    remembered: RememberedAccess,
    app: String,
    epoch: u64,
    serial: u64,
    pending: Option<Pending>,
    question: Option<WindowHandle<Alert>>,
    panel: Option<WindowHandle<file_panel::PanelView>>,
    record_menu: Option<(RecordOptions, Option<Recorder>)>,
    picture: Option<Arc<Picture>>,
    taken: u64,
    previews: Previews,
    preview: Option<(Wanted, Arc<RenderImage>)>,
    preview_name: Option<SharedString>,
    room: (f32, f32),
}

impl Drop for CaptureSession {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Release);
        if let Some(window) = self.question.take() {
            window.close();
        }
        if let Some(panel) = self.panel.take() {
            panel.close();
        }
    }
}

impl CaptureSession {
    pub fn embedded(cx: &mut Cx<Self>) -> Self {
        Self::open(cx, true)
    }

    fn open(cx: &mut Cx<Self>, ask: bool) -> Self {
        cx.work(Folder::initial, move |(folder, usual)| CaptureMessage(Event::Initial(folder, usual, ask)));
        Self::empty()
    }

    fn initial(&mut self, folder: Outcome<Folder>, usual: save_folder::Usual, ask: bool) -> bool {
        self.usual = usual;
        self.folder = folder.ok();
        self.finish("");
        ask && self.allowed().capture
    }

    fn empty() -> Self {
        Self {
            parts: None,
            separate_caption: false,
            closed: Arc::new(AtomicBool::new(false)),
            settings: Settings::default(),
            pending_form: false,
            valid_delay: false,
            valid_format: false,
            name_issue: Some(work::NameIssue::Empty),
            name: String::new(),
            proposal: String::new(),
            folder: None,
            usual: Default::default(),
            busy: true,
            status: "",
            failed: false,
            saved: false,
            recorded: false,
            approved: false,
            remembered: Default::default(),
            app: String::new(),
            epoch: 0,
            serial: 0,
            pending: None,
            question: None,
            panel: None,
            record_menu: None,
            picture: None,
            taken: 0,
            previews: Default::default(),
            preview: None,
            preview_name: None,
            room: (0., 0.),
        }
    }

    /// Update form values. Only a direct request can use the new settings.
    #[allow(clippy::too_many_arguments)]
    pub fn configure(&mut self, window: bool, border: bool, pointer: bool, delay: i64, name: &str, format: i64, cx: &mut Cx<Self>) {
        let was = self.allowed();
        self.settings.window = window;
        self.settings.border = border;
        self.settings.pointer = pointer;
        self.valid_delay = (0..=60).contains(&delay);
        self.settings.delay = delay.clamp(0, 60) as u32;
        if self.configure_name(name, format) {
            self.changed(cx);
        } else if was != self.allowed() {
            self.controls(cx);
        }
    }

    // Changing the extension can put a name over the byte limit.
    // Report the issue when it changes. The field keeps the user's edit.
    fn configure_name(&mut self, name: &str, format: i64) -> bool {
        let format = usize::try_from(format).ok().and_then(|i| Format::ALL.get(i)).copied();
        self.valid_format = format.is_some();
        self.settings.format = format.unwrap_or(Format::Png);
        let issue = work::leaf(name, self.settings.format).err();
        self.name.clear();
        if issue.is_none() {
            self.name.push_str(name);
        }
        std::mem::replace(&mut self.name_issue, issue) != issue
    }

    /// A field can already show an edit that the host hasn't applied.
    /// Wait for its reply before taking a picture or saving the preview.
    pub fn pending_form(&mut self, pending: bool, cx: &mut Cx<Self>) {
        if self.pending_form != pending {
            self.pending_form = pending;
            if pending {
                self.record_menu = None;
            }
            self.controls(cx);
        }
    }

    fn allowed(&self) -> Allowed {
        let idle = !self.busy && !self.pending_form;
        let copy = idle && self.picture.is_some();
        let save = copy && self.folder.is_some() && self.valid_format && work::leaf(&self.name, self.settings.format).is_ok();
        Allowed { idle, copy, save, capture: idle && self.valid_delay }
    }

    /// Menus for the owning window. The recorder's menu is local to its button.
    pub fn otalk_menus(&self) -> Vec<Menu> {
        let allow = self.allowed();
        vec![
            Menu::new("Screenshot")
                .item("New Screenshot", "capture-new")
                .enabled(allow.capture)
                .item("Copy to Clipboard", "capture-copy")
                .enabled(allow.copy)
                .item("Save", "capture-save")
                .enabled(allow.save),
        ]
    }

    /// Called synchronously by the trusted window's menu handler.
    pub fn otalk_command(&mut self, cmd: &str, cx: &mut Cx<Self>) -> bool {
        if !direct(cx) || !self.allowed().allows(cmd) {
            return false;
        }
        match cmd {
            "capture-new" => self.request(cx),
            "capture-copy" => {
                let Some(picture) = self.picture.clone() else { return false };
                self.begin("Copying…");
                cx.work(move || Image::from_bytes(ImageFormat::Png, picture.png.clone()), |image| CaptureMessage(Event::Copied(image)));
            }
            "capture-save" => {
                let Some(folder) = self.folder.clone() else { return false };
                self.begin("Saving…");
                let (name, format) = (self.name.clone(), self.settings.format);
                cx.work(move || Destination::open(folder, &name, format), |r| CaptureMessage(Event::Destination(r)));
            }
            _ => return false,
        }
        self.changed(cx);
        true
    }

    fn controls(&self, cx: &mut Cx<Self>) {
        let Some(Controls { folder, buttons, caption }) = self.parts else { return };
        let allowed = self.allowed();
        let source = self.folder.as_ref().map(|f| (f.path.clone(), self.usual.clone()));
        folder.update(cx, move |f, cx| {
            if f.source != source || f.enabled != allowed.idle {
                f.source = source;
                f.enabled = allowed.idle;
                cx.invalidate();
            }
        });
        for button in buttons {
            button.update(cx, move |b, cx| {
                let enabled = allowed.allows(b.control.id());
                if b.enabled != enabled {
                    b.enabled = enabled;
                    cx.invalidate();
                }
            });
        }
        if self.separate_caption {
            let state = Caption { text: self.caption_source(), failed: self.failed };
            caption.update(cx, move |c, cx| {
                if *c != state {
                    *c = state;
                    cx.invalidate();
                }
            });
        }
    }

    fn report(&self) -> CaptureChanged {
        let (width, height) = self.picture.as_ref().map(|p| p.image.dimensions()).unwrap_or_default();
        let state = serde_json::json!({
            "filename": self.proposal, "nameIssue": self.name_issue, "busy": self.busy, "status": self.status, "loaded": self.picture.is_some(),
            "width": width, "height": height, "saved": self.saved, "recorded": self.recorded
        });
        CaptureChanged(state.to_string())
    }

    fn changed(&self, cx: &mut Cx<Self>) {
        self.controls(cx);
        cx.emit(self.report());
        cx.invalidate();
    }

    fn begin(&mut self, status: &'static str) {
        self.busy = true;
        self.status = status;
        self.failed = false;
        self.saved = false;
        self.recorded = false;
    }

    fn finish(&mut self, status: &'static str) {
        self.busy = false;
        self.status = status;
        self.failed = false;
    }

    fn fail(&mut self, message: &'static str) {
        self.finish(message);
        self.failed = message != "Canceled";
    }

    fn suggest(&self, cx: &mut Cx<Self>) {
        let Some(path) = self.folder.as_ref().map(|f| f.path.clone()) else { return };
        cx.work(
            move || {
                let name = capture::next_name(&path);
                (path, name)
            },
            |(path, name)| CaptureMessage(Event::Named(path, name)),
        );
    }

    fn choose(&mut self, at: Picked, cx: &mut Cx<Self>) {
        if !self.allowed().idle {
            return;
        }
        self.begin("");
        match at {
            Picked::Folder(path) => self.select(path, cx),
            Picked::Choose => {
                let to = cx.messenger();
                let start = self.folder.as_ref().map(|f| f.path.clone()).unwrap_or_default();
                self.panel = Some(file_panel::show_over(cx.window_id(), "Choose a Folder", FilePanel::folder(start), move |answer| {
                    let path = match answer.result {
                        PanelResult::Chosen(path) => Some(path),
                        _ => None,
                    };
                    to.send(CaptureMessage(Event::Selected(path)));
                }));
            }
        }
    }

    fn select(&mut self, path: PathBuf, cx: &mut Cx<Self>) {
        cx.work(move || Folder::open(path), |r| CaptureMessage(Event::Folder(r)));
    }

    fn ask(&mut self, pending: Pending, title: &'static str, describe: impl Fn() -> String + Send + 'static, yes: &'static str, cx: &mut Cx<Self>) {
        self.serial += 1;
        let serial = self.serial;
        let to = cx.messenger();
        let can_remember = matches!(pending, Pending::First(_)) && self.remembered.enabled();
        let counting = matches!(pending, Pending::Countdown(_));
        let buttons = if can_remember { vec!["Allow in This Window", "Always Allow", "Cancel"] } else { vec![yes, "Cancel"] };
        self.pending = Some(pending);
        let alert = open_protected_alert_over(cx.window_id(), olo_kit::words::tr(title), "screenshot", &describe(), &buttons, move |choice| {
            let answer = if can_remember && choice == Some(1) { Event::Always(serial) } else { Event::Answer(serial, choice == Some(0)) };
            to.send(CaptureMessage(answer));
        });
        // Each countdown tick already translates the remaining time.
        if !counting {
            alert.update(move |a, _| a.follow_language(title, &buttons, describe));
        }
        self.question = Some(alert);
    }

    /// Keep a picture the person has already taken. A new picture needs
    /// fresh consent, including when a countdown was already running.
    pub fn access_changed(&mut self, cx: &mut Cx<Self>) {
        let epoch = self.remembered.epoch(PREVIEW);
        // Another window can approve previews while this question is open.
        // Retire the duplicate without starting a second capture.
        let covered = matches!(self.pending, Some(Pending::First(_))) && self.remembered.allows(PREVIEW);
        if self.epoch == epoch && !covered {
            return;
        }
        self.epoch = epoch;
        self.approved = false;
        if matches!(self.pending, Some(Pending::First(_) | Pending::Remembering(_) | Pending::Countdown(_))) {
            self.serial += 1;
            self.pending = None;
            if let Some(question) = self.question.take() {
                question.close();
            }
            if !self.remembered.enabled() {
                self.fail("Couldn’t save this permission.");
            } else {
                self.finish(if covered { "" } else { "Canceled" });
            }
            self.changed(cx);
        }
    }

    fn request(&mut self, cx: &mut Cx<Self>) {
        self.access_changed(cx);
        self.begin("Taking a screenshot…");
        let settings = self.settings.clone();
        if self.approved || self.remembered.allows(PREVIEW) {
            self.delay(settings, cx);
            return;
        }
        let remember = self.remembered.enabled();
        let (window, delay, app) = (settings.window, settings.delay, self.app.clone());
        let describe = move || {
            let mut message = match (remember, window) {
                (true, true) => olo_kit::tr!("“{}” will show a screenshot of the active window.", app),
                (true, false) => olo_kit::tr!("“{}” will show a screenshot of the screen under the pointer.", app),
                (false, true) => olo_kit::tr!("Show a picture of the active window in this OTalk window?").to_owned(),
                (false, false) => olo_kit::tr!("Show a picture of the screen under the pointer in this OTalk window?").to_owned(),
            };
            if delay > 0 {
                message.push(' ');
                message.push_str(&olo_kit::words::count(u64::from(delay), "The countdown lasts one second.", "The countdown lasts {n} seconds."));
            }
            message.push(' ');
            message.push_str(olo_kit::tr!("You can review the picture before copying or saving it."));
            if remember {
                message.push_str("\n\n");
                message.push_str(olo_kit::tr!("Always Allow lets this app take screenshots in any of its windows, including when you open the app."));
            }
            message
        };
        self.ask(Pending::First(settings), capture_prompt::PERMISSION, describe, "Take Screenshot", cx);
    }

    fn delay(&mut self, settings: Settings, cx: &mut Cx<Self>) {
        let seconds = settings.delay;
        if seconds == 0 {
            self.take(settings, cx);
        } else {
            self.ask(Pending::Countdown(settings), capture_prompt::COUNTDOWN, move || capture_prompt::message(u64::from(seconds)), capture_prompt::TAKE_NOW, cx);
            self.tick(seconds, cx);
        }
    }

    fn tick(&self, seconds: u32, cx: &mut Cx<Self>) {
        cx.after(Duration::from_secs(1), CaptureMessage(Event::Tick(self.serial, seconds - 1)));
    }

    fn take(&mut self, settings: Settings, cx: &mut Cx<Self>) {
        let surface = cx.surface_id().unwrap_or_default();
        let closed = self.closed.clone();
        let remembered = self.remembered.clone();
        let epoch = self.epoch;
        cx.work(move || work::take(surface, settings, &closed, &remembered, epoch), move |r| CaptureMessage(Event::Taken(epoch, r)));
    }

    fn remember(&mut self, serial: u64, cx: &mut Cx<Self>) {
        if self.serial != serial || !self.remembered.enabled() || !matches!(self.pending, Some(Pending::First(_))) {
            return;
        }
        let Some(Pending::First(settings)) = self.pending.take() else { return };
        self.pending = Some(Pending::Remembering(settings));
        if let Some(question) = self.question.take() {
            question.close();
        }
        let remembered = self.remembered.clone();
        let closed = self.closed.clone();
        let epoch = self.epoch;
        cx.work(move || !closed.load(Ordering::Acquire) && remembered.remember_at(PREVIEW, PREVIEW_LABEL, epoch).is_ok(), move |ok| CaptureMessage(Event::Remembered(serial, ok)));
    }

    fn answer(&mut self, serial: u64, yes: bool, cx: &mut Cx<Self>) {
        if serial != self.serial {
            return;
        }
        let Some(pending) = self.pending.take() else { return };
        if let Some(q) = self.question.take() {
            q.close();
        }
        if !yes {
            self.finish("Canceled");
            return;
        }
        match pending {
            Pending::First(settings) => {
                self.approved = true;
                self.delay(settings, cx);
            }
            Pending::Remembering(settings) => self.delay(settings, cx),
            Pending::Countdown(settings) => self.take(settings, cx),
            Pending::Replace(target) => self.save(target, cx),
        }
    }

    fn save(&mut self, target: Destination, cx: &mut Cx<Self>) {
        let Some(picture) = self.picture.clone() else {
            self.finish("Take a screenshot first.");
            return;
        };
        let closed = self.closed.clone();
        cx.work(move || target.save(&picture, &closed), |r| CaptureMessage(Event::Saved(r)));
    }

    fn open_record(&mut self, at: Bounds<Pixels>, cx: &mut Cx<Self>) {
        if !self.allowed().idle || !direct(cx) {
            return;
        }
        self.begin("Reading recording settings…");
        self.record_menu = None;
        cx.work(
            || match Recorder::current() {
                Ok(Some(going)) => (Some(RecordOptions::default()), Some(going)),
                Ok(None) => (olo_kit::settings::current().map(|s| RecordOptions { recordings: s.screen_recording, encoders: Encoders::read() }), None),
                Err(()) => (None, None),
            },
            move |(options, going)| CaptureMessage(Event::Menu(at, options, going)),
        );
    }

    fn record(&mut self, cmd: String, cx: &mut Cx<Self>) {
        let Some((mut options, going)) = self.record_menu.take() else { return };
        if !self.allowed().idle || olo_kit::agent::invoking() || !options.record_menu(going.as_ref().map(|g| &g.shown)).find_action(&cmd).is_some_and(|a| a.enabled) {
            return;
        }
        let what = match cmd.as_str() {
            "screen" => Record::Screen,
            "window" => Record::Window,
            "region" => Record::Region,
            "library" | "pause" | "resume" | "stop" => {
                self.begin("");
                let closed = self.closed.clone();
                cx.work(move || work::control(&cmd, going, &closed), |r| CaptureMessage(Event::Control(r)));
                return;
            }
            _ => {
                if options.toggle(&cmd) {
                    self.begin("");
                    cx.work(move || work::recorder_settings(options.recordings), |r| CaptureMessage(Event::Control(r)));
                }
                return;
            }
        };
        let surface = cx.surface_id().unwrap_or_default();
        let pointer = self.settings.pointer;
        let closed = self.closed.clone();
        self.begin("Recording…");
        // Waiting for Stop can take hours. Leave the worker pool free.
        let to = cx.messenger();
        if std::thread::Builder::new()
            .name("screenshot-recorder".into())
            .spawn(move || {
                let result = work::record(surface, what, pointer, options.recordings, &closed);
                to.send(CaptureMessage(Event::Recording(result)));
            })
            .is_err()
        {
            self.fail("Couldn’t start the recorder.");
        }
    }
}

fn fitted(room: (f32, f32), scale: f32, image: (u32, u32)) -> Option<(u32, u32)> {
    let edge = 4. * style::line_pixels(scale);
    let width = (room.0 * scale).floor() - edge;
    let height = (room.1 * scale).floor() - edge;
    if width < 1. || height < 1. || image.0 == 0 || image.1 == 0 {
        return None;
    }
    let factor = (width / image.0 as f32).min(height / image.1 as f32).min(1.);
    let fit = |n| (n as f32 * factor).round().max(1.) as u32;
    Some((fit(image.0), fit(image.1)))
}

#[derive(Clone, Copy)]
struct PreviewFit {
    size: (u32, u32),
    beside: Option<f32>,
}

fn preview_fit(room: (f32, f32), scale: f32, image: (u32, u32), caption: &str) -> Option<PreviewFit> {
    let stacked = fitted((room.0, room.1 - m::LABEL_ROW - m::TIGHT), scale, image);
    let height = stacked.map_or(0, |(_, h)| h);
    if room.0 > room.1 && room.1 >= m::LABEL_ROW && (height as f32) < m::CONTROL_HEIGHT * scale && height < image.1 {
        // Reserve the translated line and one pixel for rounding its edges.
        let text = olo_kit::words::of(caption.to_owned());
        let width = f32::from(style::text_width(text, style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL))).ceil() + 1. / scale;
        if let Some(size) = fitted((room.0 - width - m::TIGHT, room.1), scale, image)
            && size.1 > height
        {
            return Some(PreviewFit { size, beside: Some(width) });
        }
    }
    stacked.map(|size| PreviewFit { size, beside: None })
}

fn drawing_size(width: f32, height: f32) -> Option<f32> {
    let room = width.min(height) - 2. * m::TIGHT;
    [48., 32.].into_iter().find(|&side| side <= room)
}

fn empty_well(p: &palette::Palette) -> palette::Rgba {
    if p.is_dark() { palette::mix(p.document_background, p.status_bar, 0.04) } else { palette::mix(p.panel_background, p.status_bar, 0.09) }
}

// A resize can change the frame while the same thumbnail is on screen.
// Both sizes belong in the paint key until the worker catches up.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
enum PreviewLook {
    Empty,
    Pending,
    Resizing { shown: Wanted, wanted: Wanted },
    Image(Wanted),
}

impl CaptureSession {
    /// The host supplies the translated name on each revision.
    pub fn set_preview_name(&mut self, name: &str, cx: &mut Cx<Self>) {
        let name = (!name.trim().is_empty()).then_some(name);
        if self.preview_name.as_ref().map(SharedString::as_str) != name {
            self.preview_name = name.map(|s| s.to_owned().into());
            cx.invalidate();
        }
    }

    fn preview_look(&self, shown: Option<Wanted>) -> PreviewLook {
        match (shown, self.previews.asked) {
            (Some(shown), Some(wanted)) if shown != wanted => PreviewLook::Resizing { shown, wanted },
            (Some(key), _) => PreviewLook::Image(key),
            (None, _) if self.picture.is_some() => PreviewLook::Pending,
            (None, _) => PreviewLook::Empty,
        }
    }

    // Keep a separate caption in its source language. StringView translates it
    // again when the desktop language changes, even while capture is idle.
    fn caption_source(&self) -> SharedString {
        match &self.picture {
            Some(p) if self.status.is_empty() => format!("{} × {} px", p.image.width(), p.image.height()).into(),
            None if self.status.is_empty() => "No screenshot yet".into(),
            _ => self.status.into(),
        }
    }

    fn caption(&self) -> SharedString {
        // The inline layout needs the translated width. The VM keeps its original status.
        olo_kit::words::of(self.caption_source())
    }

    fn image(&mut self, size: (u32, u32), cx: &mut Cx<Self>) -> Option<(Wanted, Arc<RenderImage>)> {
        let picture = self.picture.as_ref()?;
        let wanted = (self.taken, size);
        let have = self.preview.as_ref().map(|p| p.0);
        if self.previews.want(wanted, have).is_some() {
            let picture = picture.clone();
            cx.work(move || preview_of(&picture.image, size.0, size.1), move |image| CaptureMessage(Event::Preview(wanted, image)));
        }
        self.preview.as_ref().filter(|((taken, _), _)| *taken == self.taken).cloned()
    }
}

impl View for CaptureSession {
    type Message = CaptureMessage;

    fn message(&mut self, CaptureMessage(event): CaptureMessage, cx: &mut Cx<Self>) {
        self.access_changed(cx);
        match event {
            Event::Initial(folder, usual, ask) => {
                let request = self.initial(folder, usual, ask);
                self.suggest(cx);
                if request {
                    self.request(cx);
                }
            }
            Event::Chosen(at) => self.choose(at, cx),
            Event::Selected(path) => {
                self.panel = None;
                if let Some(path) = path {
                    self.select(path, cx);
                } else {
                    self.finish("");
                }
            }
            Event::Folder(Ok(folder)) => {
                olo_kit::store::save(work::folder_file(), &folder.path);
                self.folder = Some(folder);
                self.suggest(cx);
                self.finish("");
            }
            Event::Named(path, name) => {
                if self.folder.as_ref().is_none_or(|folder| path != folder.path) || self.proposal == name {
                    return;
                }
                self.proposal = name;
            }
            Event::Button("record", at) => self.open_record(at, cx),
            Event::Button(cmd, _) => {
                self.otalk_command(cmd, cx);
                return;
            }
            Event::Answer(serial, yes) => self.answer(serial, yes, cx),
            Event::Always(serial) => self.remember(serial, cx),
            Event::Remembered(serial, ok) => {
                if serial != self.serial || !matches!(self.pending, Some(Pending::Remembering(_))) {
                    return;
                }
                if ok {
                    self.answer(serial, true, cx);
                } else {
                    self.pending = None;
                    self.fail("Couldn’t save this permission.");
                }
            }
            Event::Tick(serial, left) => {
                if self.serial != serial || !matches!(self.pending, Some(Pending::Countdown(_))) {
                    return;
                }
                if left == 0 {
                    self.answer(serial, true, cx);
                } else if let Some(q) = &self.question {
                    capture_prompt::update(q, u64::from(left));
                    self.tick(left, cx);
                    return;
                }
            }
            Event::Taken(epoch, _) if epoch != self.epoch => self.finish("Canceled"),
            Event::Taken(_, Ok(picture)) => {
                self.picture = Some(picture);
                self.taken += 1;
                self.preview = None;
                self.finish("");
                self.suggest(cx);
            }
            Event::Preview(wanted, image) => {
                if self.previews.made(wanted, image.is_some())
                    && wanted.0 == self.taken
                    && let Some(image) = image
                {
                    self.preview = Some((wanted, image));
                }
                cx.invalidate();
                return;
            }
            Event::Destination(Ok(target)) => {
                if let Some(message) = target.question() {
                    self.ask(Pending::Replace(target), "Replace", message, "Replace", cx);
                } else {
                    self.save(target, cx);
                }
            }
            Event::Saved(Ok(copied)) => {
                self.saved = true;
                if copied {
                    self.finish("Saved and copied to the clipboard");
                } else {
                    self.fail("Saved. Couldn’t copy to the clipboard.");
                }
            }
            Event::Copied(image) => {
                clipboard::write(ClipboardItem::from_entries(vec![ClipboardEntry::Image(image)]));
                self.finish("Copied to the clipboard");
            }
            Event::Menu(at, options, going) => {
                self.finish("");
                if let Some(options) = options {
                    if direct(cx) {
                        let menu = options.record_menu(going.as_ref().map(|g| &g.shown));
                        self.record_menu = Some((options, going));
                        let chosen = cx.msg_with(|command: &str| CaptureMessage(Event::Record(command.to_owned())));
                        menu::popup(cx, menu, at, Corner::BottomLeft, chosen);
                    }
                } else {
                    self.fail("Couldn’t read recording settings.");
                }
            }
            Event::Record(cmd) => self.record(cmd, cx),
            Event::Recording(Ok(made)) => {
                self.recorded = made;
                self.finish(if made { "Recording finished" } else { "Canceled" });
            }
            Event::Control(Ok(())) => self.finish(""),
            Event::Folder(Err(e)) | Event::Taken(_, Err(e)) | Event::Destination(Err(e)) | Event::Saved(Err(e)) | Event::Recording(Err(e)) | Event::Control(Err(e)) => {
                self.fail(e);
                open_alert(cx, "Screenshot", "warning", e, &["OK"], |_, _| {});
            }
        }
        self.changed(cx);
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let caption = (!self.separate_caption).then(|| Caption { text: self.caption(), failed: self.failed });
        let scale = cx.scale_factor();
        let fit = self.picture.as_ref().and_then(|p| {
            if let Some(caption) = &caption {
                preview_fit(self.room, scale, p.image.dimensions(), &caption.text)
            } else {
                fitted(self.room, scale, p.image.dimensions()).map(|size| PreviewFit { size, beside: None })
            }
        });
        let preview = fit.and_then(|f| self.image(f.size, cx));
        let look = self.preview_look(preview.as_ref().map(|(key, _)| *key));
        let wanted = fit.map(|f| (self.taken, f.size));
        let busy = wanted.is_some() && wanted != self.previews.unmade && !matches!(look, PreviewLook::Image(_));
        // When the icon and caption cannot fit together, centre the
        // caption in the well. An empty strip above it looks like a field.
        let border = 4. * style::line_pixels(scale) / scale;
        let caption_in_well = look == PreviewLook::Empty && caption.is_some() && drawing_size(self.room.0 - border, self.room.1 - border - m::LABEL_ROW - m::TIGHT).is_none();
        let picture = canvas(move |g, area| {
            let p = theme::palette();
            let frame = if let Some(PreviewFit { size: (width, height), .. }) = fit {
                let scale = g.scale_factor();
                let edge = 4. * style::line_pixels(scale);
                style::snap_centred(g, area.center(), (width as f32 + edge) / scale, (height as f32 + edge) / scale)
            } else {
                style::snap(g, area)
            };
            let inner = style::inset(g, frame, 2.);
            if inner.size.width <= px(0.) || inner.size.height <= px(0.) {
                return;
            }
            if let Some(((_, (width, height)), image)) = &preview {
                // Retain one texel per device pixel even across a scale
                // change. The new well clips any excess until replacement.
                let scale = g.scale_factor();
                let bounds = style::snap_centred(g, inner.center(), *width as f32 / scale, *height as f32 / scale);
                g.with_content_mask(Some(ContentMask { bounds: inner }), |g| {
                    let _ = g.paint_image(bounds, Corners::default(), image.clone(), 0, false);
                });
            } else if look == PreviewLook::Empty {
                style::fill_rect(g, inner, style::c(empty_well(&p)));
                if !caption_in_well && let Some(side) = drawing_size(inner.size.width.into(), inner.size.height.into()) {
                    let rect = style::snap_centred(g, inner.center(), side, side);
                    icons::paint(g, rect, "screenshot");
                }
            }
            style::sunken(g, frame, &p, false);
        })
        .paint_key(style::key((look, wanted, caption_in_well)))
        .size_full();
        // Measure the full area so the caption's position cannot change
        // the amount of room used to choose the next layout.
        let area = div().relative().flex().gap(px(m::TIGHT)).min_w_0().min_h_0().size_full().child(canvas(olo_kit::review::own_grid).paint_key(0).absolute().inset_0());
        let slot = div().min_w_0().min_h_0().overflow_hidden();
        let frame = |pixels: u32| px((pixels as f32 + 4. * style::line_pixels(scale)) / scale);
        let area = if let Some(caption) = caption {
            if caption_in_well {
                area.items_center().px(px(m::TIGHT)).child(picture.absolute().inset_0()).child(caption.label().into_element().min_w_0().flex_1())
            } else if let Some(PreviewFit { size: (w, h), beside: Some(width) }) = fit {
                area.items_center().justify_center().child(slot.w(frame(w)).h(frame(h)).child(picture)).child(caption.label().into_element().w(px(width)))
            } else {
                let slot = if let Some(f) = fit { slot.h(frame(f.size.1)) } else { slot.flex_1() };
                area.flex_col().child(slot.child(picture)).child(caption.label())
            }
        } else {
            area.child(slot.size_full().child(picture))
        };
        let name = self.preview_name.clone().unwrap_or_else(|| olo_kit::words::of("Screenshot"));
        area.agent("Image", name).agent_busy(busy).on_bounds_changed(cx.listener(|s: &mut Self, bounds: &Bounds<Pixels>, cx| {
            let room = (f32::from(bounds.size.width), f32::from(bounds.size.height));
            if s.room != room {
                s.room = room;
                cx.invalidate();
            }
        }))
    }
}

#[cfg(test)]
mod tests;

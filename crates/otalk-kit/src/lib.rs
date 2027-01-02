//! A checked otalk view in a native Olo window. The looper owns the
//! children and the event queue. It lends the VM to one worker at a time.

#![forbid(unsafe_code)]

mod access;
pub mod agent;
mod assets;
mod author;
mod bridge;
mod catalog;
mod comparison;
mod controls;
mod document_requests;
mod drafts;
mod editor;
mod ending;
mod files;
mod inputs;
mod native;
mod opening;
mod permissions;
pub mod program_panel;
mod request_notice;
mod table;
#[cfg(test)]
mod test_request;
mod timing;
mod tones;
mod updates;
mod worker;
mod working;

use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::{Arc, atomic::AtomicBool, mpsc},
};

pub use access::{AccessRequest, ReviewWindow};
pub use author::preview_controls;
use bridge::{Message, Snapshot, Window};
pub use catalog::PreviewCatalog;
pub use document_requests::DocumentRequest;
use drafts::{Owner, Panel};
use olo_kit::{Proxy, WindowHandle, WindowOptions, instance};
pub use olo_rex::app_ssh::LoginRevision;
pub use olo_rex::automation as terminal_automation;
pub use olo_rex::one_client;
pub use olo_rex::program_ui;

/// The launcher and the running terminal must agree on which links
/// belong to a workspace and which belong to Tracker.
pub fn accepts_terminal_link(raw: &str) -> Result<bool, String> {
    olo_rex::HostedRex::accepts_link(raw)
}

/// Follows the icon the person chose for Rex, both now and whenever it changes.
pub fn follow_terminal_icon(told: impl Fn(&'static str) + Send + Sync + 'static) {
    olo_rex::HostedRex::follow_icon(told)
}
pub use opening::opening_size;
use otalk_runtime::InputDraft;
use otalk_sandbox::{PendingWindow, Runtime};
use serde_json::Value;

/// The host can use an empty worker that started while the publisher
/// saved the decision. This value is consumed on a build thread.
#[derive(Default)]
pub struct WindowStart {
    pub cancel: Arc<AtomicBool>,
    pub pending: Option<PendingWindow>,
    pub display: Option<otalk_runtime::WindowDisplay>,
}

type Build = Arc<dyn Fn(WindowStart) -> anyhow::Result<(Runtime, Vec<InputDraft>)> + Send + Sync>;

fn ordinary_builder<R: Into<Runtime>>(build: impl Fn(WindowStart) -> anyhow::Result<R> + Send + Sync + 'static) -> Build {
    Arc::new(move |start| Ok((build(start)?.into(), Vec::new())))
}

type Import = Arc<dyn Fn(u64, &mut Runtime) -> anyhow::Result<()> + Send + Sync>;
type Rendered = Arc<dyn Fn(&str, bool) + Send + Sync>;

/// A local request contains only the author's words, the selected rule
/// and the revision against which an answer must be checked.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct ChangeRequest {
    pub id: String,
    pub base: String,
    pub rule: Option<String>,
    pub text: String,
}

/// The host resolves the opaque operation again at confirmation time.
#[derive(Clone, Debug)]
pub struct Permission {
    pub label: String,
    /// Show field limits alongside the selected operation so they wrap
    /// without making the menu wider than the screen.
    pub detail: Option<String>,
    pub operation: String,
    pub can_revoke: bool,
}

/// The trusted desktop owns the preview and confirmation windows.
/// The kit runs these calls outside the editor and app loopers.
pub trait TrustedHost: Send + Sync {
    fn compare(&self, draft: &str) -> anyhow::Result<String>;
    /// Both versions, for the person to try in the window that shows the
    /// reply. They open where its example ends. The active one comes first.
    /// The token is the receipt for the question and the saved edits.
    fn compare_live(&self, _reply: &otalk_tools::requests::CheckedReply, _token: &otalk_tools::requests::ReviewToken, _cancel: otalk_check::StopFlag) -> anyhow::Result<Box<[Desktop; 2]>> {
        anyhow::bail!("This host can’t run a draft here.")
    }
    /// Use the same example records as Compare, even when someone has
    /// edited their local copy of those records.
    fn review_example(&self) -> anyhow::Result<otalk_check::Fixture> {
        Ok(otalk_check::Fixture::default())
    }
    fn stop_preview(&self, screen: &str) -> anyhow::Result<()>;
    fn permissions(&self) -> anyhow::Result<Vec<Permission>>;
    /// Open a separate protected confirmation for either decision.
    fn review(&self, operation: &str, revoke: bool, window: ReviewWindow) -> anyhow::Result<()>;
    /// Post a new request, or get the checked draft ID for a prior one.
    fn ask(&self, request: &ChangeRequest) -> anyhow::Result<Option<String>>;
    /// Hosts with saved explanations return the words belonging to the
    /// exact draft. A host that only has the ID can still offer a review.
    fn ask_with_summary(&self, request: &ChangeRequest) -> anyhow::Result<Option<otalk_tools::requests::CheckedReply>> {
        Ok(self.ask(request)?.map(|draft| otalk_tools::requests::CheckedReply { draft, summary: None, example: None }))
    }
    /// What Claude Code needs to work on a saved request, with the folder it
    /// runs in. It starts nothing. Call this on a worker.
    fn agent_request(&self, _request: &ChangeRequest, _cancel: &AtomicBool) -> anyhow::Result<agent::Request> {
        anyhow::bail!("This host can only save requests here.")
    }
    fn new_app(&self) -> anyhow::Result<()> {
        anyhow::bail!("This host can’t open New App.")
    }
}

/// A request for an operation in one revision. The window checks its
/// current declaration before asking the host to consume a grant. Without
/// a selector, the first open window receives the request.
pub struct Offer {
    pub caller: String,
    pub window: Option<u64>,
    pub revision: String,
    pub acts: bool,
    pub action: String,
    pub args: Vec<Value>,
    pub authorize: Box<dyn FnOnce() -> Result<(), String> + Send>,
    pub reply: mpsc::Sender<Result<Value, String>>,
}

/// One request from the package broker. After every window drains its
/// current turn, the broker may publish the receipt. A closed channel
/// abandons this request. `complete` reports the result of staging the
/// published revision in all the windows. `resume` releases the queues
/// once every other host has reported its result too.
pub struct Barrier {
    pub ready: mpsc::Sender<Result<(), String>>,
    pub published: mpsc::Receiver<Result<(), String>>,
    pub complete: mpsc::Sender<Result<(), String>>,
    pub resume: mpsc::Receiver<Result<(), String>>,
}

/// Configuration for one registered app and its windows.
pub struct Desktop {
    options: Options,
    terminal: Option<olo_rex::HostedRex>,
    login_revision: Option<LoginRevision>,
    quick: bool,
    force_window: bool,
    terminal_link: Option<String>,
    offers: Option<mpsc::Receiver<Offer>>,
    document_requests: Option<mpsc::Receiver<DocumentRequest>>,
    barriers: Option<mpsc::Receiver<Barrier>>,
    files: Vec<PathBuf>,
}

/// A live sample with its own controls and sandbox worker. The parent
/// keeps the previous child until the replacement has opened.
pub struct EmbeddedPreview(olo_kit::Child<Window>);

impl EmbeddedPreview {
    /// Lay out the replacement at its final size. The empty child measures
    /// the available space behind the previous, still interactive sample.
    pub fn preparing(&self, previous: Option<&Self>) -> olo_kit::Element {
        Self::surface(previous, Some(self))
    }

    /// A result for the current layout is available. It can be a build error.
    pub fn ready<V: olo_kit::View>(&self, cx: &olo_kit::Cx<V>) -> bool {
        self.0.read(cx).sample_ready()
    }

    /// Call after layout, while the pane is visible. None means the pane
    /// changed size in the meantime and its next result is still pending.
    pub fn present<V: olo_kit::View>(&self, cx: &mut olo_kit::Cx<V>) -> Option<Result<(), String>> {
        self.0.update(cx, Window::show_sample)
    }

    /// Put the sample app’s Commands menu in its own header. Give each
    /// visible pane a separate button ID. The child handles every choice
    /// in its own worker without adding commands to the parent window.
    pub fn commands<V: olo_kit::View>(&self, id: &'static str, room: f32, cx: &mut olo_kit::Cx<V>) -> Option<olo_kit::Element> {
        self.0.update(cx, |window, cx| controls::keypad::sample_button(window, id, room, cx))
    }

    pub fn body(&self) -> olo_kit::Element {
        Self::surface(Some(self), None)
    }

    fn surface(current: Option<&Self>, pending: Option<&Self>) -> olo_kit::Element {
        use olo_kit::{InteractiveElement as _, ParentElement as _, Styled as _, canvas, div, metrics as m, px, style, theme};
        let frame = canvas(|g, b| style::sunken(g, style::snap(g, b), &theme::palette(), false)).absolute().inset_0();
        let slot = || div().absolute().inset(px(m::TIGHT)).overflow_hidden();
        let mut panel = div().relative().flex_1().min_w_0().min_h_0().overflow_hidden().bg(style::c(theme::palette().panel_background)).child(frame);
        if let Some(next) = pending {
            panel = panel.child(slot().id("preview-measure").child(&next.0));
        }
        if let Some(shown) = current {
            panel = panel.child(slot().id("preview-app").child(&shown.0));
        }
        panel
    }
}

/// The desktop chooses a foundation for an installed app. Personal
/// document models also need the window's protected approval.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub enum Foundation {
    #[default]
    None,
    Files,
    Storage,
    Activity,
    RemoteDisplay,
    Rex,
    Capture,
    Calculator,
    VectorCanvas,
    WaveEditor,
    SheetEditor,
    ComparisonView,
    DatabaseBrowser,
    FontBrowser,
    PaintCanvas,
}

pub fn prepare_folder_previews() {
    olo_tracker::HostedFolders::prepare_previews();
}

pub use controls::platform::rex_tools::open_rex_tool;
pub(crate) type RexToolsLaunch = Arc<dyn Fn(&'static str, Option<String>) -> Result<(), String> + Send + Sync>;

struct Options {
    releases: Option<Arc<updates::Releases>>,
    rex_tools: Option<RexToolsLaunch>,
    foundation: Foundation,
    native_base: Option<otalk_package::Package>,
    assets: Option<assets::Source>,
    app_id: String,
    title: String,
    preview_title: Option<&'static str>,
    size: (f32, f32),
    build: Build,
    clock: Option<(i64, std::time::Instant)>,
    drafts: Option<PathBuf>,
    document_files: native::Files,
    document_models: bool,
    added_models: AtomicBool,
    protection: drafts::Protection,
    remembered: olo_kit::app_access::RememberedAccess,
    login: Option<olo_kit::app_access::InstalledApp>,
    revisions: Option<(PathBuf, Build)>,
    installation: Option<(otalk_package::Registry, String)>,
    refresh: Option<PathBuf>,
    subscription: Option<(PathBuf, String)>,
    inspection: Option<PathBuf>,
    authoring: Option<(PathBuf, String)>,
    trusted: Option<Arc<dyn TrustedHost>>,
    access: Option<Arc<access::Hooks>>,
    import: Option<Import>,
    rendered: Option<Rendered>,
    private: bool,
    preview: bool,
    comparison: bool,
    preview_catalog: Option<PreviewCatalog>,
    embedded: bool,
    timings: Option<PathBuf>,
}

impl Desktop {
    /// Supply a fresh VM with its host attached. The desktop calls open
    /// once for a new window and restores a saved window without replaying it.
    pub fn new<R: Into<Runtime>>(app_id: &str, title: &str, build: impl Fn() -> anyhow::Result<R> + Send + Sync + 'static) -> Self {
        Self::cancellable(app_id, title, move |_| build())
    }

    /// Pass the window's cancellation flag to the VM before it evaluates
    /// initializers or waits for a provider.
    pub fn cancellable<R: Into<Runtime>>(app_id: &str, title: &str, build: impl Fn(Arc<AtomicBool>) -> anyhow::Result<R> + Send + Sync + 'static) -> Self {
        Self::with_start(app_id, title, move |start| build(start.cancel))
    }

    /// Supply the measured size and palette when building the first window.
    pub fn with_start<R: Into<Runtime>>(app_id: &str, title: &str, build: impl Fn(WindowStart) -> anyhow::Result<R> + Send + Sync + 'static) -> Self {
        Self::with_builder(app_id, title, ordinary_builder(build))
    }

    /// Start a simulated comparison where the checked steps left it,
    /// including unfinished numbers and dates in this window.
    pub fn comparison(app_id: &str, title: &str, build: impl Fn(Arc<AtomicBool>) -> anyhow::Result<(Runtime, Vec<InputDraft>)> + Send + Sync + 'static) -> Self {
        let mut desktop = Self::with_builder(app_id, title, Arc::new(move |start| build(start.cancel))).preview();
        desktop.options.comparison = true;
        desktop
    }

    /// Keep the version visible at the start of a comparison tab, even
    /// when the app changes its title or there’s no room for the full name.
    pub fn comparison_side(mut self, side: otalk_tools::PreviewSide) -> Self {
        self.options.preview_title = Some(match side {
            otalk_tools::PreviewSide::Before => olo_kit::words::en("Before"),
            otalk_tools::PreviewSide::After => olo_kit::words::en("After"),
        });
        self.preview()
    }

    /// Keep the private preview label in the desktop language. Only
    /// the installed name can follow it, even if the draft sets a title.
    pub fn private_preview(mut self) -> Self {
        self.options.preview_title = Some(olo_kit::words::en("Private Preview"));
        self.private(true).preview()
    }

    /// What its first window is called until the app sets a title.
    pub fn window_title(&self) -> String {
        self.options.window_title()
    }

    fn with_builder(app_id: &str, title: &str, build: Build) -> Self {
        Self {
            options: Options {
                releases: None,
                rex_tools: None,
                foundation: Foundation::None,
                native_base: None,
                assets: None,
                app_id: app_id.into(),
                title: title.into(),
                preview_title: None,
                size: (700.0, 520.0),
                build,
                clock: None,
                drafts: None,
                document_files: native::Files::default(),
                document_models: false,
                added_models: AtomicBool::new(false),
                protection: drafts::Protection::default(),
                remembered: Default::default(),
                login: None,
                revisions: None,
                installation: None,
                refresh: None,
                subscription: None,
                inspection: None,
                authoring: None,
                trusted: None,
                access: None,
                import: None,
                rendered: None,
                private: false,
                preview: false,
                comparison: false,
                preview_catalog: None,
                embedded: false,
                timings: None,
            },
            offers: None,
            document_requests: None,
            terminal: None,
            login_revision: None,
            quick: false,
            force_window: false,
            terminal_link: None,
            barriers: None,
            files: vec![],
        }
    }

    pub fn rex_tools_root(mut self, root: &std::path::Path, launch: impl Fn(&std::path::Path, &'static str, Option<String>) -> Result<(), String> + Send + Sync + 'static) -> Self {
        let root = root.to_path_buf();
        self.options.rex_tools = Some(Arc::new(move |action, token| launch(&root, action, token)));
        self
    }

    pub fn foundation(mut self, foundation: Foundation, base: otalk_package::Package) -> Self {
        self.options.foundation = foundation;
        self.options.native_base = Some(base);
        self
    }

    /// Prepare the installed terminal profile before the UI starts. A personal
    /// tool's SSH decisions belong to its verified caller. Vault stays local.
    pub fn terminal_profile(
        mut self,
        dir: &std::path::Path,
        quick: bool,
        force_window: bool,
        link: Option<&str>,
        ssh: Option<(olo_kit::app_access::RememberedAccess, String, String)>,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(
            self.options.foundation == Foundation::Rex && !self.options.private && !self.options.preview && !self.options.embedded,
            "Only an installed terminal app can open this profile."
        );
        if self.options.native_base.as_ref().is_some_and(|base| base.manifest.id == "rex") {
            olo_rex::vault_controls::set_rex_access(self.options.remembered.clone());
            if let Some(revision) = self.login_revision.take()
                && let Some(app) = self.options.login.clone().filter(|app| app.app_id() == "rex" && self.options.remembered.installation() == Some(app.installation()) && app.current())
            {
                olo_rex::app_ssh::install_login(app, revision);
            }
            if let Some((access, app_id, app)) = ssh {
                olo_rex::app_ssh::install(access, app_id, app);
            }
        }
        self.terminal = Some(olo_rex::HostedRex::prepare(dir)?);
        olo_rex::TerminalSurface::prepare_session_colors(dir);
        self.quick = quick;
        self.force_window = force_window;
        self.terminal_link = link.map(str::to_owned);
        Ok(self)
    }

    /// Supply the effective package assets for a standalone preview or a
    /// safe launch. Installed windows use the assets of their own revision.
    pub fn assets(mut self, files: BTreeMap<String, Vec<u8>>) -> Self {
        self.options.assets = Some(assets::Source::Files(Arc::new(files)));
        self
    }

    /// Decode a complete set of supplied PNGs on a worker before replacing
    /// an interactive preview. The windows share the checked pixels.
    pub fn preview_assets(mut self, files: &BTreeMap<String, Vec<u8>>, cancel: &AtomicBool) -> anyhow::Result<Self> {
        self.options.assets = Some(assets::Source::checked(files, cancel)?);
        Ok(self.preview())
    }

    pub fn size(mut self, width: f32, height: f32) -> Self {
        self.options.size = (width, height);
        self
    }

    pub fn drafts(mut self, dir: impl Into<PathBuf>) -> Self {
        self.options.drafts = Some(dir.into());
        self
    }

    /// A host can recover legacy app data for a fresh ordinary window.
    /// The callback runs on the worker after the access check. A saved
    /// window, a live revision transfer or a revoked grant skips it.
    pub fn import_window(mut self, import: impl Fn(u64, &mut Runtime) -> anyhow::Result<()> + Send + Sync + 'static) -> Self {
        self.options.import = Some(Arc::new(import));
        self
    }

    /// Watch the registry's active revision file. Each window builds a
    /// candidate in parallel with input and transfers its latest state.
    pub fn revisions<R: Into<Runtime>>(self, path: impl Into<PathBuf>, build: impl Fn() -> anyhow::Result<R> + Send + Sync + 'static) -> Self {
        self.cancellable_revisions(path, move |_| build())
    }

    /// A candidate can prepare while the current window is still editing.
    /// Cancelling its build leaves that window's VM running.
    pub fn cancellable_revisions<R: Into<Runtime>>(mut self, path: impl Into<PathBuf>, build: impl Fn(Arc<AtomicBool>) -> anyhow::Result<R> + Send + Sync + 'static) -> Self {
        self.options.revisions = Some((path.into(), ordinary_builder(move |start| build(start.cancel))));
        self.options.installation = None;
        self
    }

    /// Every installed window follows its receipt, including settings
    /// changes in a private window with no authoring controls. Ordinary
    /// windows can start an empty process while the publisher saves.
    pub fn sandboxed_revisions(mut self, registry: &otalk_package::Registry, app: &str, build: impl Fn(WindowStart) -> anyhow::Result<Runtime> + Send + Sync + 'static) -> anyhow::Result<Self> {
        self.options.revisions = Some((registry.active_path(app)?, ordinary_builder(build)));
        self.options.installation = Some((registry.clone(), app.into()));
        Ok(self)
    }

    pub fn rendered(mut self, callback: impl Fn(&str, bool) + Send + Sync + 'static) -> Self {
        self.options.rendered = Some(Arc::new(callback));
        self
    }

    /// Open the caller's selection in a new window. Native document apps
    /// open a window per file, or per pair or three-way merge in Compare.
    pub fn open_files(mut self, paths: Vec<PathBuf>) -> Self {
        self.files = paths;
        self
    }

    pub fn offers(mut self, requests: mpsc::Receiver<Offer>) -> Self {
        self.offers = Some(requests);
        self
    }

    pub fn barriers(mut self, requests: mpsc::Receiver<Barrier>) -> Self {
        self.barriers = Some(requests);
        self
    }

    pub fn refresh_on(mut self, path: impl Into<PathBuf>) -> Self {
        self.options.refresh = Some(path.into());
        self
    }

    pub fn subscribe(mut self, socket_path: impl Into<PathBuf>, app_id: &str) -> Self {
        self.options.subscription = Some((socket_path.into(), app_id.into()));
        self
    }

    pub fn clock(mut self, millis: i64) -> Self {
        self.options.clock = Some((millis, std::time::Instant::now()));
        self
    }

    pub fn authoring(mut self, profile: impl Into<PathBuf>, app_id: &str) -> Self {
        self.options.authoring = Some((profile.into(), app_id.into()));
        self
    }

    /// Share a native permission book across the windows of this
    /// installation. The VM never receives the book or its path.
    pub fn remembered_access(mut self, access: olo_kit::app_access::RememberedAccess) -> Self {
        self.options.remembered = access;
        self
    }

    /// The app launcher verified this installation. Only registered native
    /// controls and the protected access window receive its identity.
    pub fn installed_login(mut self, app: olo_kit::app_access::InstalledApp, revision: Option<LoginRevision>) -> Self {
        if permissions::login_owner(&app).valid() {
            self.options.login = Some(app);
            self.login_revision = revision;
        }
        self
    }

    pub fn trusted_host(mut self, host: impl TrustedHost + 'static) -> Self {
        self.options.trusted = Some(Arc::new(host));
        self
    }

    /// Ask the host which records this window needs. The host opens a
    /// protected review when the user chooses Review Access. Both calls
    /// run outside the window looper and the app's script.
    pub fn access(self, check: impl Fn() -> anyhow::Result<Option<AccessRequest>> + Send + Sync + 'static, review: impl Fn(&AccessRequest) -> anyhow::Result<()> + Send + Sync + 'static) -> Self {
        self.access_over(check, move |request, _| review(request))
    }

    /// Like [`Self::access`], with the native window for a separate review helper.
    pub fn access_over(
        mut self,
        check: impl Fn() -> anyhow::Result<Option<AccessRequest>> + Send + Sync + 'static,
        review: impl Fn(&AccessRequest, ReviewWindow) -> anyhow::Result<()> + Send + Sync + 'static,
    ) -> Self {
        self.options.access = Some(Arc::new(access::Hooks { check: Box::new(check), review: Some(Box::new(review)) }));
        self
    }

    /// Private and safe windows can retry without asking for new grants.
    pub fn access_check(mut self, check: impl Fn() -> anyhow::Result<Option<AccessRequest>> + Send + Sync + 'static) -> Self {
        self.options.access = Some(Arc::new(access::Hooks { check: Box::new(check), review: None }));
        self
    }

    /// Capture one compositor sight mark per activated revision. Each
    /// window keeps its last measurement in window-<id>.json and up to
    /// 100,000 worker turn timings in jobs-<id>.jsonl.
    pub fn timings(mut self, dir: impl Into<PathBuf>) -> Self {
        self.options.timings = Some(dir.into());
        self
    }

    pub fn inspection(mut self, dir: impl Into<PathBuf>) -> Self {
        self.options.inspection = Some(dir.into());
        self
    }

    /// Suppress tree inspection, authoring, private draft files and state
    /// transfer to a replacement process.
    pub fn private(mut self, private: bool) -> Self {
        self.options.private = private;
        self
    }

    /// Keep the fixture's simulated file panels and data. The ordinary
    /// Olo tree stays available for driving the example on an Agent Screen.
    pub fn preview(mut self) -> Self {
        self.options.preview = true;
        self
    }

    /// Use the checked package’s captions without opening a profile.
    pub fn preview_catalog(mut self, catalog: PreviewCatalog) -> Self {
        self.options.preview_catalog = Some(catalog);
        self.preview()
    }

    /// Prepare a synthetic preview for a trusted parent. Use
    /// [`EmbeddedPreview::preparing`] until [`EmbeddedPreview::present`]
    /// succeeds, then show [`EmbeddedPreview::body`]. A hidden pane waits
    /// for layout without starting a worker or taking the keyboard.
    pub fn embed<V: olo_kit::View>(mut self, on_frame: impl Fn(&mut V, &Result<(), String>, &mut olo_kit::Cx<V>) + 'static, cx: &mut olo_kit::Cx<V>) -> EmbeddedPreview {
        self.isolate_preview();
        self.options.preview = true;
        self.options.embedded = true;
        let options = Arc::new(self.options);
        let child = cx.new_view(move |cx| Window::new(1, options, olo_kit::proxy(), None, cx));
        cx.subscribe(&child, on_frame);
        EmbeddedPreview(child)
    }

    fn isolate_preview(&mut self) {
        self.files.clear();
        self.offers = None;
        self.document_requests = None;
        self.barriers = None;
        self.login_revision = None;
        let options = &mut self.options;
        options.foundation = Foundation::None;
        options.native_base = None;
        options.document_models = false;
        options.drafts = None;
        options.revisions = None;
        options.installation = None;
        options.login = None;
        options.remembered = Default::default();
        options.refresh = None;
        options.subscription = None;
        options.releases = None;
        options.authoring = None;
        options.trusted = None;
        options.access = None;
        options.import = None;
        options.inspection = None;
        options.timings = None;
        options.rendered = None;
    }

    pub fn run(self) {
        let args: Vec<_> = self.files.iter().map(|path| instance::file_argument(path)).collect();
        if !self.options.preview && instance::forward(&self.options.app_id, &args) {
            return;
        }
        self.run_local();
    }

    /// The host has already tried forwarding this launch and holds the
    /// app's exclusive registration for live changes.
    pub fn run_local(self) {
        self.run_local_with_ready(|| {});
    }

    /// Release the caller's launch lock once another request can reach
    /// this process, including during a simultaneous first launch.
    pub fn run_local_with_ready(mut self, ready: impl FnOnce()) {
        let preview = self.options.preview;
        if preview {
            self.isolate_preview();
        }
        if self.options.private || self.options.installation.is_none() || self.options.foundation == Foundation::Rex && self.terminal.is_none() {
            self.options.foundation = Foundation::None;
            self.options.native_base = None;
            self.options.document_models = false;
            self.options.login = None;
            self.options.remembered = Default::default();
        }
        self.options.login =
            self.options.login.take().filter(|app| self.options.remembered.installation() == Some(app.installation()) && self.options.installation.as_ref().is_some_and(|(_, id)| id == app.app_id()));
        let mut options = self.options;
        let terminal = options.foundation == Foundation::Rex;
        let id = options.app_id.clone();
        let installed = if options.document_models && options.foundation == Foundation::None && !options.embedded { options.revision().ok().flatten() } else { None };
        match options.foundation {
            Foundation::Storage => olo_kit::keys::use_command_profile("olo.disk-usage"),
            Foundation::Files => olo_kit::keys::use_command_profile("olo.tracker"),
            Foundation::Activity => olo_kit::keys::use_command_profile("olo.activity"),
            Foundation::Rex => olo_kit::keys::use_command_profile("olo.rex"),
            host if host.workspace_profile().is_some() => olo_kit::keys::use_command_profile(host.workspace_profile().unwrap()),
            Foundation::Calculator => olo_kit::keys::use_command_profile("olo.deskcalc"),
            _ if options.document_models => olo_kit::keys::use_command_profile("olo.otalk"),
            _ => {}
        }
        olo_kit::app_menu::set_app_name(options.title.clone());
        olo_kit::run(&id, |app| {
            let proxy = olo_kit::proxy();
            let mut saved = if preview { vec![] } else { olo_kit::restored_state().and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok()).unwrap_or_default() };
            if terminal && let Some(rex) = self.terminal.take() {
                rex.start(&mut saved);
            }
            // The original window may have grown a second model since it
            // opened. Determine its tab host before starting any looper.
            let saved: Vec<_> = saved.into_iter().map(|data| serde_json::from_str::<Snapshot>(&data).map_err(|_| data)).collect();
            if let Some(revision) = installed.as_deref() {
                for window in saved.iter().filter_map(|s| s.as_ref().ok()) {
                    options.resume_document_host(window, revision);
                }
                if let Some(profile) = options.foundation.workspace_profile() {
                    olo_kit::keys::use_command_profile(profile);
                }
            }
            let options = Arc::new(options);
            options.register_upgrade();
            if options.foundation.workspace().is_some() || options.document_models {
                ending::serve(app, proxy.clone());
            }
            if options.accepts_documents()
                && let Some(requests) = self.document_requests.take()
            {
                document_requests::serve(proxy.clone(), requests);
            }
            let mut folders = (options.foundation == Foundation::Files).then(olo_tracker::HostedFolders::new);
            let mut services = options.document_models && !options.private && !options.preview && options.installation.is_some();
            if folders.is_some() || services {
                olo_tracker::HostedFolders::prepare_host();
                olo_kit::upgrade_waits_while(olo_tracker::HostedFolders::busy);
            }
            let mut activity = (options.foundation == Foundation::Activity || services).then(olo_activity::HostedActivity::new);
            let mut hub = Hub::new(options, proxy.clone());
            if let Some(barriers) = self.barriers {
                let to = proxy.clone();
                std::thread::spawn(move || {
                    for request in barriers {
                        to.send(HubEvent::Barrier(request));
                    }
                });
            }
            if let Some(offers) = self.offers {
                std::thread::spawn(move || {
                    for offer in offers {
                        proxy.send(offer);
                    }
                });
            }
            let mut dialogs = Vec::new();
            for data in saved {
                match data {
                    Ok(snapshot) if snapshot.app == id && snapshot.version == 1 && !hub.options.private => hub.open(Some(snapshot)),
                    Err(data) => {
                        if let Ok(work) = serde_json::from_str::<author::Work>(&data)
                            && hub.options.authoring.as_ref().is_some_and(|(_, id)| id == &work.app)
                        {
                            hub.author("otalk-source", Some(work), None);
                        } else if let Ok(panel) = serde_json::from_str::<drafts::Panel>(&data)
                            && hub.options.authoring.as_ref().is_some_and(|(_, id)| panel.for_app(id))
                        {
                            match panel {
                                Panel::Ask(work) => hub.author("otalk-ask", Some(work), None),
                                dialog => dialogs.push(dialog),
                            }
                        }
                    }
                    _ => {}
                }
            }
            if hub.windows.is_empty() {
                if terminal {
                    if let Some(link) = self.terminal_link.take() {
                        hub.terminal_link(&link);
                    } else if self.quick {
                        olo_kit::stay_resident();
                        olo_rex::toggle_quick_terminal();
                    } else if !self.force_window && self.files.is_empty() && !olo_rex::HostedRex::show_window() {
                        olo_kit::stay_resident();
                    } else {
                        hub.terminal_launch(self.files);
                    }
                } else {
                    hub.launch(self.files);
                }
            }
            for dialog in dialogs {
                hub.restore_dialog(dialog);
            }
            olo_kit::message_handler(app, move |message, app| {
                if matches!(message.downcast_ref::<HubEvent>(), Some(HubEvent::ModelsAdded)) {
                    // A live update can add a first editor. No watcher,
                    // sampler or document starts here. Each window still
                    // requests permission for the particular model.
                    if !services && hub.options.models_ready() {
                        services = true;
                        olo_kit::keys::use_command_profile("olo.otalk");
                        if hub.options.foundation.workspace().is_none() {
                            ending::serve(app, hub.proxy.clone());
                        }
                        if folders.is_none() {
                            olo_tracker::HostedFolders::prepare_host();
                            olo_kit::upgrade_waits_while(olo_tracker::HostedFolders::busy);
                        }
                        activity.get_or_insert_with(olo_activity::HostedActivity::new);
                    }
                } else if let Some(launch) = message.downcast_ref::<instance::Launch>() {
                    let files = launch.args.iter().filter_map(|arg| instance::argument_path(arg)).collect();
                    if terminal && launch.args.as_slice() == ["--quick-terminal"] {
                        olo_rex::toggle_quick_terminal();
                    } else if terminal
                        && let [link] = launch.args.as_slice()
                        && link.starts_with("rex://")
                    {
                        hub.terminal_link(link);
                    } else if terminal {
                        hub.terminal_launch(files);
                    } else {
                        hub.launch(files);
                    }
                } else if message.is::<HubEvent>() {
                    hub.event(*message.downcast::<HubEvent>().unwrap());
                } else if message.is::<Offer>() {
                    hub.offer(*message.downcast::<Offer>().unwrap());
                } else if services && folders.is_none() && olo_tracker::HostedFolders::is_request(message.as_ref()) {
                    folders.insert(olo_tracker::HostedFolders::new()).message(message);
                } else if let Some(folders) = &mut folders
                    && olo_tracker::HostedFolders::accepts(message.as_ref())
                {
                    folders.message(message);
                } else if let Some(activity) = &mut activity
                    && olo_activity::HostedActivity::accepts(message.as_ref())
                {
                    activity.message(message);
                } else if terminal {
                    if message.is::<olo_rex::ShowWorkspace>() {
                        if !olo_rex::automation::activate_workspace() {
                            hub.terminal_launch(Vec::new());
                        }
                    } else if message.is::<olo_rex::NewWorkspace>() {
                        let request = *message.downcast::<olo_rex::NewWorkspace>().unwrap();
                        hub.launch_window(vec![], Some(WindowTarget::Terminal(request)));
                    } else {
                        olo_rex::HostedRex::message(message);
                    }
                }
            });
            if !preview {
                instance::listen(&id, olo_kit::proxy());
            }
            ready();
        });
    }
}

impl Options {
    // Other packages and explicit Title controls can use the same name.
    fn manifest_title(&self) -> &str {
        if self.foundation == Foundation::Activity && self.title == "Activity (otalk)" { olo_kit::words::tr("Activity (otalk)") } else { &self.title }
    }

    fn window_title(&self) -> String {
        self.labeled_title(self.manifest_title())
    }

    fn preview_label(&self) -> Option<&'static str> {
        self.preview_title.map(olo_kit::words::tr)
    }

    fn labeled_title(&self, name: &str) -> String {
        if let Some(label) = self.preview_label() { format!("{label} · {name}") } else { name.to_owned() }
    }

    fn register_upgrade(self: &Arc<Self>) {
        if self.preview || self.embedded {
            return;
        }
        let save = Arc::downgrade(self);
        olo_kit::on_upgrade(move |windows| save.upgrade()?.handoff(windows));
        if !self.private && self.installation.is_some() {
            // An update can add the first editor after launch. Its unsaved
            // document travels only in the kit handoff, never in the draft.
            let needs = Arc::downgrade(self);
            olo_kit::upgrade_requires_state_while(move || needs.upgrade().is_some_and(|options| options.foundation.workspace().is_some() || options.models_ready()));
        }
    }

    fn models_ready(&self) -> bool {
        self.document_models || self.added_models.load(std::sync::atomic::Ordering::Acquire)
    }
}

enum HubEvent {
    ModelsAdded,
    Document(document_requests::Pick),
    Session(ending::Check),
    OpenFolder(String),
    OpenDocuments(Vec<PathBuf>),
    Compared(Vec<PathBuf>, usize, olo_kit::ExpectedWindow),
    New,
    Author(Owner, String, Option<String>),
    RequestShown(agent::Job, bool),
    RequestFound(agent::Job, u64, Box<agent::Request>),
    RequestMoved(agent::Job, u64, Arc<agent::State>),
    RequestLater(agent::Job),
    RequestFinished(Option<String>),
    VaultAccess(u64, olo_rex::vault_controls::ReviewOrigin),
    RestoreDialog(Box<Panel>),
    UpdateNotice,
    AccessChanged,
    RecordAccessChanged(u64),
    Closed(u64),
    Refresh,
    Changed,
    Barrier(Barrier),
    Ready { window: u64, turn: u64 },
    Published(u64, Result<(), String>),
    Resume(u64, Result<(), String>),
    Staged { window: u64, turn: u64, revision: Result<String, String> },
    Cancel(u64),
}

// No looper waits for another. Once a window votes, later actions queue
// behind the decision. If a window goes away, the rest can still vote.
struct Decision {
    waiting: BTreeSet<u64>,
    revision: Option<String>,
    broker: Option<Broker>,
}

struct Broker {
    ready: Option<mpsc::Sender<Result<(), String>>>,
    complete: Option<mpsc::Sender<Result<(), String>>>,
    published: bool,
    restoring: bool,
    failed: Option<String>,
}

enum WindowTarget {
    Folder(String),
    Documents(Vec<PathBuf>),
    Terminal(olo_rex::NewWorkspace),
}

// A third file is the common ancestor. A folder following a pair
// belongs to another comparison. Call on a worker.
fn comparison_count(paths: &[PathBuf]) -> usize {
    if paths.len() == 3 && paths.iter().all(|path| path.is_file()) { 3 } else { 2 }
}

struct Hub {
    options: Arc<Options>,
    proxy: Proxy,
    windows: BTreeMap<u64, WindowHandle<Window>>,
    author: Option<WindowHandle<author::Author>>,
    /// The document window that the editor was opened from.
    author_from: Option<u64>,
    unattended: request_notice::Unattended,
    updates: Option<WindowHandle<updates::Updater>>,
    access: Option<WindowHandle<permissions::Access>>,
    next: u64,
    turn: u64,
    decision: Option<Decision>,
    session: Option<Box<olo_kit::save_all::Act<bool, (), ()>>>,
    launches: Vec<(Vec<PathBuf>, Option<WindowTarget>)>,
    _watches: Vec<olo_kit::watch::Watch>,
}

impl Hub {
    fn new(options: Arc<Options>, proxy: Proxy) -> Self {
        let mut watches = Vec::new();
        if options.remembered.enabled() {
            let to = proxy.clone();
            options.remembered.on_change(move || to.send(HubEvent::AccessChanged));
            if options.rex_tools.is_some() || options.login.is_some() {
                // The app's own Rex process can change its forwarding decision.
                options.remembered.watch_external();
            }
        }
        for (path, active) in [(options.refresh.as_ref(), false), (options.revisions.as_ref().map(|r| &r.0), true)] {
            if let Some(path) = path {
                let to = proxy.clone();
                if let Some(watch) = olo_kit::watch::watch([path.clone()], move |_| {
                    to.send(if active { HubEvent::Changed } else { HubEvent::Refresh });
                }) {
                    watches.push(watch);
                }
            }
        }
        let mut unattended = request_notice::Unattended::default();
        for job in [agent::Job::Change, agent::Job::Update] {
            unattended.look(job, &options, &proxy);
        }
        Self {
            options,
            proxy,
            windows: BTreeMap::new(),
            author: None,
            author_from: None,
            unattended,
            updates: None,
            access: None,
            next: 1,
            turn: 0,
            decision: None,
            session: None,
            launches: Vec::new(),
            _watches: watches,
        }
    }

    fn terminal_link(&mut self, raw: &str) {
        fn report(result: Result<(), String>) {
            if let Err(message) = result {
                olo_kit::widgets::open_app_alert("Couldn’t open the Rex link", "warning", &message, &["OK"], |_| {});
            }
        }
        if !self.windows.values().any(|window| window.is_open()) {
            self.launch_window(Vec::new(), None);
        }
        match olo_rex::HostedRex::activate_link(raw, report) {
            Ok(true) => {}
            Ok(false) => report(Err("Open remote file paths in Tracker.".into())),
            Err(message) => report(Err(message)),
        }
    }

    fn terminal_launch(&mut self, folders: Vec<PathBuf>) {
        if folders.is_empty() || !self.windows.values().any(|window| window.is_open()) {
            self.launch_window(Vec::new(), None);
        }
        if !folders.is_empty()
            && let Err(message) = olo_rex::HostedRex::open_folders(folders)
        {
            olo_kit::widgets::open_app_alert("Couldn’t open the folder", "warning", &message, &["OK"], |_| {});
        }
    }

    fn launch(&mut self, paths: Vec<PathBuf>) {
        if paths.is_empty() || self.options.foundation.workspace().is_none() {
            return self.launch_window(paths, None);
        }
        if self.options.private || self.options.preview {
            return;
        }
        if paths.len() > 32 || paths.iter().any(|path| !path.is_absolute()) {
            olo_kit::widgets::open_app_alert("Couldn’t open these items", "warning", "Choose up to 32 items with absolute paths.", &["OK"], |_| {});
            return;
        }
        // A launch never replaces the document in a running window.
        // Keep paths off the worker queue, even during a live update.
        let compare = self.options.foundation == Foundation::ComparisonView;
        if compare && paths.len() == 3 {
            let to = self.proxy.clone();
            let hold = olo_kit::expect_window();
            olo_kit::app_kit::pool::run(move || {
                let count = comparison_count(&paths);
                to.send(HubEvent::Compared(paths, count, hold));
            })
            .detach();
        } else {
            self.open_groups(&paths, if compare { 2 } else { 1 });
        }
    }

    fn open_groups(&mut self, paths: &[PathBuf], count: usize) {
        for files in paths.chunks(count) {
            self.launch_window(Vec::new(), Some(WindowTarget::Documents(files.to_vec())));
        }
    }

    fn launch_window(&mut self, paths: Vec<PathBuf>, target: Option<WindowTarget>) {
        if matches!(&target, Some(WindowTarget::Terminal(request)) if request.cancelled()) {
            return;
        }
        if self.broker().is_some() {
            self.launches.push((paths, target));
            return;
        }
        let id = self.next;
        self.open_target(None, target);
        if !paths.is_empty()
            && let Some(window) = self.windows.get(&id)
        {
            window.messenger().send(Message::OpenFiles(paths));
        }
    }

    fn open(&mut self, state: Option<Snapshot>) {
        self.open_target(state, None)
    }

    fn open_target(&mut self, state: Option<Snapshot>, target: Option<WindowTarget>) {
        // Activity has one sampler and set of inspectors per app.
        // Both a restored window and a second launch use this path.
        if self.options.foundation == Foundation::Activity
            && let Some(w) = self.windows.values().find(|w| w.is_open())
        {
            w.with(|cx| cx.activate_window());
            return;
        }
        let id = state.as_ref().map_or(self.next, |s| s.window);
        if self.windows.contains_key(&id) {
            return;
        }
        self.next = self.next.max(id.saturating_add(1));
        let options = self.options.clone();
        if let Some(kind) = options.foundation.workspace()
            && let Some(saved) = state.as_ref().filter(|s| s.version == 1 && s.app == options.app_id)
        {
            options.document_files.reserve_tabs(id, kind, &saved.native);
        }
        let (w, h) = state.as_ref().map_or(options.size, |s| s.size);
        let spec = WindowOptions::new(options.window_title(), w, h).restore_key(id.to_string());
        let spec = match options.foundation {
            Foundation::Calculator => spec.min_size(216., 84.).floating(),
            Foundation::Files => spec.min_size(240., 160.),
            Foundation::Rex => {
                let pin = match &target {
                    Some(WindowTarget::Terminal(request)) => request.pinned(),
                    _ => state.as_ref().and_then(|s| olo_rex::PinnedWorkspace::restored(s.native.get("workspace")?.as_str()?)),
                };
                pin.map_or_else(|| spec.min_size(346., 220.), |p| p.options())
            }
            Foundation::Activity | Foundation::Storage | Foundation::RemoteDisplay => spec.min_size(346., 220.),
            host if host.workspace().is_some() => spec.min_size(346., 220.),
            _ => spec.min_size(320., 176.),
        };
        let to = self.proxy.clone();
        let handle = olo_kit::open_window(spec, move |cx| {
            let mut window = Window::new(id, options, to, state, cx);
            match target {
                Some(WindowTarget::Folder(state)) => window.controls.platform.new_folder(state),
                Some(WindowTarget::Documents(files)) => window.documents = files,
                Some(WindowTarget::Terminal(request)) => window.controls.platform.workspace = Some(request),
                None => {}
            }
            window
        });
        if let Some(notice) = self.unattended.notice() {
            handle.messenger().send(Message::Request(Some(notice)));
        }
        self.windows.insert(id, handle);
        if self.session.is_some() {
            self.answer_session(ending::Check::Opened(id));
        }
        if let Some(choice) = &mut self.decision {
            choice.waiting.insert(id);
            self.windows[&id].messenger().send(Message::Prepare(self.turn));
        }
    }

    fn parent(&self, owner: Owner) -> Option<olo_kit::WindowId> {
        match owner {
            Owner::Document(id) => self.windows.get(&id).filter(|w| w.is_open()).map(WindowHandle::id),
            Owner::Author => self.author.as_ref().filter(|w| w.is_open()).map(WindowHandle::id),
        }
    }

    // The display creates each surface on its own looper. Restore the
    // dialog after the owner's first layout so the compositor can match
    // the saved parent even before keyboard focus returns.
    fn restore_dialog(&mut self, mut panel: Panel) {
        let owner = match &mut panel {
            Panel::Update(owner, _) | Panel::Access(owner) => owner,
            Panel::Ask(_) => return,
        };
        let proxy = self.proxy.clone();
        let reopen = move |panel| {
            move |cx: &mut olo_kit::WindowCx| {
                cx.after_flush(move |_| proxy.send(HubEvent::RestoreDialog(Box::new(panel))));
            }
        };
        if let Owner::Author = owner
            && let Some(w) = self.author.as_ref().filter(|w| w.is_open())
        {
            w.with(reopen(panel));
            return;
        }
        let document = match *owner {
            Owner::Document(id) => self.windows.get_key_value(&id).filter(|(_, w)| w.is_open()),
            Owner::Author => None,
        };
        // A protected document can be left out of the handoff. Its
        // review can still open over the new, empty document.
        if let Some((&id, window)) = document.or_else(|| self.windows.iter().find(|(_, w)| w.is_open())) {
            *owner = Owner::Document(id);
            window.with(reopen(panel));
        }
    }

    // A title menu or Deskbar received the click on a different
    // connection. Its activation belongs to the panel the person chose.
    fn bring_forward<V: olo_kit::View>(window: &WindowHandle<V>, activation: Option<String>) {
        window.with(move |cx| match activation {
            Some(token) => cx.activate_window_with_token(&token),
            None => cx.activate_window(),
        });
    }

    fn review(&mut self, owner: Owner, resume: Option<updates::Resume>, activation: Option<String>) {
        if self.options.private || self.options.authoring.is_none() {
            return;
        }
        if let Some(window) = self.updates.as_ref().filter(|w| w.is_open()) {
            Self::bring_forward(window, activation);
        } else if let (Some(source), Some(host)) = (self.options.releases.clone(), self.options.trusted.clone()) {
            self.unattended.release(agent::Job::Update);
            self.tell_request();
            self.updates = Some(updates::open(&self.options.title, source, host, self.proxy.clone(), resume, owner, self.parent(owner)));
        }
    }

    fn access(&mut self, owner: Owner, activation: Option<String>) {
        if self.options.private || self.options.authoring.is_none() {
            return;
        }
        if let Some(window) = self.access.as_ref().filter(|w| w.is_open()) {
            Self::bring_forward(window, activation);
        } else if let Some(host) = self.options.trusted.clone() {
            self.access = Some(permissions::open(
                &bridge::model_access::requester(&self.options),
                host,
                owner,
                self.parent(owner),
                self.options.remembered.clone(),
                self.options.login.clone(),
                self.options.installation.as_ref().map(|(registry, _)| registry.clone()),
            ));
        }
    }

    fn author(&mut self, command: &str, restore: Option<author::Work>, activation: Option<String>) {
        let Some((profile, app)) = &self.options.authoring else { return };
        if self.options.private {
            return;
        }
        if let Some(window) = &self.author
            && window.is_open()
        {
            window.messenger().send(match command {
                "otalk-ask" => author::Msg::Command("ask-change"),
                "otalk-rules" => author::Msg::Tab(1),
                "otalk-layers" => author::Msg::Tab(2),
                _ => author::Msg::Tab(0),
            });
            Self::bring_forward(window, activation);
        } else {
            let actions = self.options.trusted.clone().map(|host| author::Actions { host, hub: self.proxy.clone() });
            self.author = Some(author::open(profile, app, &self.options.title, command, restore, actions));
        }
        if let Some(rule) = command.strip_prefix("otalk-rule:")
            && let Some(window) = &self.author
        {
            window.messenger().send(author::Msg::Rule(rule.into()));
        }
    }

    fn tell_request(&self) {
        for window in self.windows.values() {
            window.messenger().send(Message::Request(self.unattended.notice()));
        }
    }

    fn offer(&self, request: Offer) {
        let target = match request.window {
            Some(id) => self.windows.get(&id),
            None => self.windows.values().next(),
        };
        if let Some(window) = target {
            window.messenger().send(Message::Offer(request));
        } else {
            let _ = request.reply.send(Err("That window has closed.".into()));
        }
    }

    fn broker(&self) -> Option<&Broker> {
        self.decision.as_ref()?.broker.as_ref()
    }

    fn send_all(&mut self, request: fn(u64) -> Message) -> BTreeSet<u64> {
        self.windows.retain(|_, w| w.is_open());
        self.windows.iter().filter_map(|(&id, w)| w.messenger().send(request(self.turn)).then_some(id)).collect()
    }

    fn pause(&mut self, request: Barrier) {
        let Barrier { ready, published, complete, resume } = request;
        if self.broker().is_some() || self.options.revisions.is_none() {
            let result = Err("This app can’t start another update right now.".to_owned());
            let _ = ready.send(result.clone());
            let _ = complete.send(result);
            return;
        }
        // Pause replaces any pending watch in every window. A partial
        // watch vote must never make just one window switch revisions.
        self.decision = None;
        self.turn += 1;
        let turn = self.turn;
        let waiting = self.send_all(Message::Pause);
        let broker = Broker { ready: Some(ready), complete: Some(complete), published: false, restoring: false, failed: None };
        self.decision = Some(Decision { waiting, revision: None, broker: Some(broker) });
        let proxy = self.proxy.clone();
        std::thread::spawn(move || {
            let result = published.recv().unwrap_or_else(|_| Err("The update was disconnected.".into()));
            let committed = result.is_ok();
            proxy.send(HubEvent::Published(turn, result));
            if committed {
                let resume = resume.recv().unwrap_or_else(|_| Err("The update was disconnected.".into()));
                proxy.send(HubEvent::Resume(turn, resume));
            }
        });
    }

    fn invalidate_login_review(&self) {
        if let Some(review) = &self.access {
            review.messenger().send(permissions::Msg::LoginPolicy);
        }
    }

    fn recover(&mut self) {
        self.invalidate_login_review();
        // The registry has restored the old receipt. Reopen the matching
        // host before replaying input, even when its source is unchanged.
        self.turn += 1;
        let waiting = self.send_all(Message::Restore);
        if let Some(d) = &mut self.decision {
            d.waiting = waiting;
            d.revision = None;
            d.broker.as_mut().unwrap().restoring = true;
        }
    }

    fn event(&mut self, event: HubEvent) {
        match event {
            HubEvent::Session(check) => self.answer_session(check),
            HubEvent::Document(pick) => self.document_request(pick),
            HubEvent::New => self.launch(Vec::new()),
            HubEvent::OpenFolder(state) if self.options.foundation == Foundation::Files => self.launch_window(Vec::new(), Some(WindowTarget::Folder(state))),
            HubEvent::OpenDocuments(paths) if self.options.foundation.workspace().is_some() => self.launch(paths),
            HubEvent::Compared(paths, count, _hold) if self.options.foundation == Foundation::ComparisonView => self.open_groups(&paths, count),
            HubEvent::Author(owner, command, activation) => match command.as_str() {
                "otalk-update" => self.review(owner, None, activation),
                "otalk-access" => self.access(owner, activation),
                _ => {
                    if let Owner::Document(id) = owner {
                        self.author_from = Some(id);
                    }
                    self.author(&command, None, activation);
                }
            },
            // A window shows the request, or it no longer does.
            HubEvent::RequestShown(job, shown) => {
                if shown {
                    self.unattended.release(job);
                } else {
                    self.unattended.look(job, &self.options, &self.proxy);
                }
                self.tell_request();
            }
            HubEvent::RequestFound(job, turn, request) => self.unattended.follow(job, turn, *request, &self.proxy),
            HubEvent::RequestMoved(job, turn, state) => {
                if self.unattended.moved(job, turn, &state) {
                    self.tell_request();
                }
            }
            HubEvent::RequestLater(job) => {
                self.unattended.later(job);
                self.tell_request();
            }
            // The press on Done brings the app to the front.
            HubEvent::RequestFinished(activation) => {
                let asked = self.author_from.and_then(|id| self.windows.get(&id)).filter(|window| window.is_open());
                if let Some(window) = asked.or_else(|| self.windows.values().find(|window| window.is_open())) {
                    Self::bring_forward(window, activation);
                }
            }
            HubEvent::VaultAccess(id, origin) => {
                if self.options.foundation == Foundation::Rex
                    && !self.options.private
                    && self.options.authoring.is_some()
                    && self.windows.get(&id).is_some_and(|w| w.is_open())
                    && let Some(parent) = origin.parent()
                    && let Some(host) = self.options.trusted.clone()
                {
                    if let Some(window) = self.access.as_ref().filter(|w| w.is_open()) {
                        Self::bring_forward(window, None);
                    } else {
                        let window = permissions::open_for_vault(&bridge::model_access::requester(&self.options), host, parent, self.options.remembered.clone());
                        origin.attach(window.clone());
                        self.access = Some(window);
                    }
                }
            }
            HubEvent::RestoreDialog(dialog) => match *dialog {
                Panel::Update(owner, resume) => self.review(owner, Some(resume), None),
                Panel::Access(owner) => self.access(owner, None),
                Panel::Ask(_) => {}
            },
            HubEvent::AccessChanged => {
                if self.options.foundation == Foundation::Rex {
                    olo_rex::vault_controls::rex_access_changed();
                }
                for window in self.windows.values() {
                    window.messenger().send(Message::AccessChanged);
                }
                if let Some(review) = &self.access {
                    review.messenger().send(permissions::Msg::Reload);
                }
            }
            HubEvent::RecordAccessChanged(source) => {
                // Every open window gets the same change. Refresh the
                // permission labels once, through the first open window.
                if let Some(review) = &self.access
                    && review.is_open()
                    && let Some((&first, _)) = self.windows.iter().find(|(_, w)| w.is_open())
                    && first == source
                {
                    review.messenger().send(permissions::Msg::Reload);
                }
            }
            HubEvent::UpdateNotice => {
                for window in self.windows.values() {
                    window.messenger().send(Message::UpdateNotice);
                }
            }
            HubEvent::Closed(window) => {
                self.windows.remove(&window);
                if self.session.is_some() {
                    self.answer_session(ending::Check::Closed(window));
                }
                if let Some(choice) = &mut self.decision {
                    choice.waiting.remove(&window);
                }
            }
            HubEvent::Refresh => {
                for window in self.windows.values() {
                    window.messenger().send(Message::Refresh);
                }
            }
            HubEvent::Barrier(request) => self.pause(request),
            HubEvent::Ready { window, turn } if turn == self.turn => {
                if let Some(d) = &mut self.decision
                    && d.broker.as_ref().is_some_and(|b| b.ready.is_some())
                {
                    d.waiting.remove(&window);
                }
            }
            HubEvent::Published(turn, result) if turn == self.turn => {
                let Some(broker) = self.broker() else { return };
                if let Err(why) = result {
                    self.finish(Err(why));
                } else if broker.ready.is_some() {
                    self.finish(Err("The update arrived before all windows were ready.".into()));
                } else {
                    self.invalidate_login_review();
                    let waiting = self.send_all(Message::Prepare);
                    if let Some(d) = &mut self.decision {
                        d.waiting = waiting;
                        d.broker.as_mut().unwrap().published = true;
                    }
                }
            }
            HubEvent::Resume(turn, result) if turn == self.turn => {
                let Some(broker) = self.broker() else { return };
                if result.is_ok() && broker.complete.is_none() && broker.failed.is_none() {
                    self.finish(Ok(()));
                } else {
                    self.recover();
                }
            }
            // The receipt watch can fire before the broker sends Published.
            // Its notification and the broker's refer to the same revision.
            HubEvent::Changed if self.broker().is_some() => {}
            HubEvent::Changed => {
                self.invalidate_login_review();
                if self.decision.is_some() {
                    self.finish(Err("A newer revision arrived.".into()));
                }
                self.turn += 1;
                let waiting = self.send_all(Message::Prepare);
                self.decision = Some(Decision { waiting, revision: None, broker: None });
            }
            HubEvent::Staged { window, turn, revision } if turn == self.turn => {
                let Some(choice) = &mut self.decision else { return };
                if !choice.waiting.remove(&window) {
                    return;
                }
                let failure = match revision {
                    Err(why) => Some(why),
                    Ok(revision) if choice.revision.as_ref().is_some_and(|v| v != &revision) => Some("Another revision arrived while these windows were updating.".into()),
                    Ok(revision) => {
                        choice.revision = Some(revision);
                        None
                    }
                };
                if let Some(why) = failure {
                    if let Some(broker) = &mut choice.broker
                        && broker.published
                        && !broker.restoring
                    {
                        broker.failed = Some(why);
                    } else {
                        self.finish(Err(why));
                    }
                }
            }
            HubEvent::Cancel(turn) if turn == self.turn && !self.broker().is_some_and(|b| b.ready.is_none()) => self.finish(Err("The update was canceled.".into())),
            _ => {}
        }
        if let Some(choice) = &mut self.decision
            && choice.waiting.is_empty()
        {
            if let Some(broker) = &mut choice.broker
                && !broker.restoring
            {
                if !broker.published {
                    if let Some(reply) = broker.ready.take()
                        && reply.send(Ok(())).is_err()
                    {
                        self.finish(Err("The update was disconnected.".into()));
                    }
                } else if let Some(reply) = broker.complete.take()
                    && reply.send(broker.failed.clone().map_or(Ok(()), Err)).is_err()
                {
                    self.recover();
                }
            } else {
                self.finish(Ok(()));
            }
        }
    }

    fn finish(&mut self, result: Result<(), String>) {
        if let Some(choice) = self.decision.take() {
            for window in self.windows.values() {
                window.messenger().send(Message::Decision(self.turn, result.clone()));
            }
            if result.is_ok()
                && let Some(revision) = choice.revision
                && let Some(editor) = self.author.as_ref().filter(|window| window.is_open())
            {
                editor.messenger().send(author::Msg::Installed(revision));
            }
            if let Some(broker) = choice.broker {
                if let Some(ready) = broker.ready {
                    let _ = ready.send(result.clone());
                }
                if let Some(complete) = broker.complete {
                    let _ = complete.send(result);
                }
            }
            for (paths, target) in std::mem::take(&mut self.launches) {
                self.launch_window(paths, target);
            }
        }
    }
}

//! A detached tab and Quick Terminal both show one server tab. Hiding
//! the window drops its view. No close or transfer RPC is involved.

use super::*;
use crate::hub::client::Source;
use olo_rex_manage::serving::Client;
use std::{
    io::{self, Read},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::Path,
    sync::{LazyLock, RwLock},
};

pub(super) mod layout;

const FILE: &str = "quick-terminal.json";
const MAX_BYTES: u64 = 64 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub(super) struct Address {
    host: String,
    session: String,
    tab: String,
}

impl Address {
    pub(super) fn new(host: &str, session: &str, tab: &str) -> Self {
        Self { host: host.into(), session: session.into(), tab: tab.into() }
    }

    fn valid(&self) -> bool {
        [&self.host, &self.session, &self.tab].iter().all(|id| !id.is_empty() && !id.chars().any(char::is_control))
    }

    // A workspace normally chooses a neighbour when its session goes
    // away. Returning a pinned tab must not select that neighbour.
    fn available(&self, state: &HubState, owner: &Source) -> bool {
        if owner.host != self.host || !owner.current(state) {
            return false;
        }
        let host = &state.hosts[&self.host];
        host.session_summaries.iter().any(|s| s.session_id == self.session)
            && host.sessions.get(&self.session).is_some_and(|s| s.session_id == self.session && s.windows.iter().any(|w| w.window_id == self.tab))
    }

    fn select(&self, owner: &Source) -> bool {
        let hub = the_hub();
        let available = self.available(&hub.state.lock().unwrap_or_else(|e| e.into_inner()), owner);
        available && hub.select_if_current(&self.host, &self.session, &self.tab, None, Some(owner))
    }

    fn transferred(&mut self, moved: &crate::workspace::Transfer) -> bool {
        if self.host == moved.host && self.session == moved.from && moved.moved(&self.tab) {
            self.session.clone_from(&moved.to);
            true
        } else {
            false
        }
    }
}

/// Only the native client selects the server, session and tab.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PinnedWorkspace {
    address: Address,
    quick: bool,
    #[serde(skip)]
    source: Option<WinId>,
    #[serde(skip)]
    drag: bool,
    #[serde(skip)]
    opening: std::sync::Weak<std::sync::Mutex<Option<Opening>>>,
}

impl crate::NewWorkspace {
    pub fn pinned(&self) -> Option<PinnedWorkspace> {
        self.state.as_ref()?.pinned.clone()
    }
}

impl PinnedWorkspace {
    pub fn restored(snapshot: &str) -> Option<Self> {
        let state: SavedWorkspaceState = serde_json::from_str(snapshot).ok()?;
        let pin = state.pinned?;
        (pin.address.valid() && pin.address.host == state.active_host && state.active_session.as_ref() == Some(&pin.address.session)).then_some(pin)
    }

    pub fn options(&self) -> WindowOptions {
        if self.quick {
            return preferences().options();
        }
        let mut opts = WindowOptions::new("Rex Tab", 840.0, 520.0).min_size(320.0, 220.0).no_parent();
        opts.under_pointer = self.drag;
        opts.keep_size = Some("rex-detached".into());
        use std::hash::{DefaultHasher, Hash, Hasher};
        let mut key = DefaultHasher::new();
        self.address.hash(&mut key);
        opts.restore_key(format!("rex-tab-{:016x}", key.finish()))
    }

    fn state(self) -> SavedWorkspaceState {
        SavedWorkspaceState {
            active_host: self.address.host.clone(),
            active_session: Some(self.address.session.clone()),
            session_index: 0,
            sidebar_collapsed: true,
            sidebar_width: SIDE_LEAST,
            active_screen: None,
            active_screen_tab: None,
            went: Default::default(),
            pinned: Some(self),
            groups: Default::default(),
            host_filter: Default::default(),
        }
    }

    pub(super) fn quick(&self) -> bool {
        self.quick
    }

    // A delayed mount can arrive after the command timed out. Take only
    // its own reservation. The next launch may already have another.
    pub(super) fn acknowledge(&self, id: WinId, sender: tokio::sync::oneshot::Sender<u64>) -> bool {
        let Some(opening) = self.opening.upgrade() else { return false };
        let Some(_ticket) = opening.lock().unwrap_or_else(|e| e.into_inner()).take() else { return false };
        sender.send(id.0).is_ok()
    }

    pub(super) fn tab(&self) -> &str {
        &self.address.tab
    }

    pub(super) fn resolve(&self, state: &HubState) -> Option<(String, olo_rex_client::SessionView)> {
        let host = state.hosts.get(&self.address.host)?;
        if host.conn_state != HostConnState::Connected {
            return None;
        }
        self.project(host.sessions.get(&self.address.session)?).map(|s| (self.address.host.clone(), s))
    }

    fn project(&self, session: &olo_rex_client::SessionView) -> Option<olo_rex_client::SessionView> {
        if session.session_id != self.address.session || !session.windows.iter().any(|w| w.window_id == self.address.tab) {
            return None;
        }
        let mut shown = session.clone();
        shown.active_window_id = Some(self.address.tab.clone());
        Some(shown)
    }

    pub(super) fn recovery(&self, source: WinId) -> Button {
        let target = self.address.clone();
        Button::new("Return to Workspace").default(true).on_click(move |_, _| return_tab(&target, Some(source)))
    }

    pub(super) fn select(&self) {
        let addr = &self.address;
        the_hub().select_window(&addr.host, &addr.session, &addr.tab);
    }

    pub(super) fn location(&self) -> (&str, &str) {
        (&self.address.host, &self.address.session)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
enum Display {
    #[default]
    Active,
    Pointer,
    Primary,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
enum Edge {
    #[default]
    Top,
    Bottom,
    Left,
    Right,
    Free,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
enum Chrome {
    #[default]
    Always,
    Hover,
    Hidden,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
enum Appearance {
    #[default]
    Inherit,
    Light,
    Dark,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Preferences {
    target: Option<Address>,
    display: Display,
    edge: Edge,
    appearance: Appearance,
    chrome: Chrome,
    hide_on_blur: bool,
    size: Option<(u16, u16)>,
    #[serde(skip_serializing_if = "Option::is_none")]
    proportion: Option<(u8, u8)>,
}

impl Edge {
    fn anchor(self) -> (bool, bool, bool, bool) {
        (self == Self::Top, self == Self::Bottom, self == Self::Left, self == Self::Right)
    }
}

impl Preferences {
    fn options(&self) -> WindowOptions {
        let (width, height) = self.size.unwrap_or((880, 380));
        let mut opts = WindowOptions::new("Quick Terminal", width.clamp(320, 1200) as f32, height.clamp(220, 740) as f32).no_parent().min_size(320.0, 220.0).restore_key("rex-quick");
        if self.edge == Edge::Free {
            opts.keep_size = Some("rex-quick".into());
            return opts.floating();
        }
        let namespace = match self.display {
            Display::Active => "rex-quick-terminal-active",
            Display::Pointer => "rex-quick-terminal-pointer",
            Display::Primary => "rex-quick-terminal",
        };
        // The first activation releases the keyboard to OnDemand. A
        // click outside can then return focus to the previous window.
        opts.layer(namespace, olo_kit::LayerShellLayer::Top, self.edge.anchor()).layer_options(|layer| layer.keyboard = olo_kit::LayerKeyboard::Exclusive)
    }
}

static CHOICES: LazyLock<RwLock<Preferences>> = LazyLock::new(Default::default);
static WRITER: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn preferences() -> Preferences {
    CHOICES.read().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Where the choices are kept. The desktop's two clients share them, so
/// the shortcut shows the same tab in whichever one runs. A demo keeps none.
fn folder() -> Option<PathBuf> {
    match crate::alternate::client() {
        Some(Client::Standalone) => Some(olo_xdg::data_dir().join("otalk/rex/terminal")),
        _ => crate::alternate::profile().map(Path::to_owned),
    }
}

/// For the standalone client, as it starts. OTalk loads them as it prepares
/// its own.
pub(crate) fn restore_quick_terminal() {
    if let Some(dir) = folder()
        && let Err(e) = load_quick_terminal(&dir)
    {
        tracing::warn!(%e, "Could not read Quick Terminal settings");
    }
}

pub(crate) fn load_quick_terminal(dir: &Path) -> io::Result<()> {
    let file = match std::fs::File::options().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(dir.join(FILE)) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "Quick Terminal needs a regular settings file."));
    }
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "The Quick Terminal settings file is too large."));
    }
    let prefs: Preferences = serde_json::from_slice(&bytes)?;
    if prefs.target.as_ref().is_some_and(|t| !t.valid()) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "The saved Quick Terminal tab is invalid."));
    }
    if prefs.proportion.is_some_and(|(w, h)| !(10..=100).contains(&w) || !(10..=100).contains(&h)) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "The Quick Terminal size is invalid."));
    }
    *CHOICES.write().unwrap_or_else(|e| e.into_inner()) = prefs;
    Ok(())
}

fn write_preferences(dir: &Path, prefs: &Preferences) -> io::Result<()> {
    let bytes = serde_json::to_vec_pretty(prefs)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "The Quick Terminal settings file is too large."));
    }
    // (The standalone client can be first here. OTalk refuses a folder that
    // others can open.)
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    olo_kit::store::write_private(&dir.join(FILE), &bytes)
}

fn save() {
    let Some(dir) = folder() else { return };
    the_hub().rt.spawn_blocking(move || {
        let _guard = WRITER.lock().unwrap_or_else(|e| e.into_inner());
        if let Err(e) = write_preferences(&dir, &preferences()) {
            tracing::warn!(%e, "Could not save Quick Terminal settings");
        }
    });
    broadcast_to_role(WinRole::Workspace, || WinMsg::Redraw);
}

fn window_for(address: &Address) -> Option<WindowHandle<RexWindow>> {
    wins().map.values().find(|s| s.selection.pinned.as_ref().is_some_and(|p| &p.address == address)).map(|s| s.handle.clone())
}

fn quick_window() -> Option<WindowHandle<RexWindow>> {
    wins().map.values().find(|s| s.selection.pinned.as_ref().is_some_and(|p| p.quick)).map(|s| s.handle.clone())
}

fn reveal(window: WindowHandle<RexWindow>) {
    window.update(|w, cx| w.reveal_presentation(cx));
}

impl RexWindow {
    pub(super) fn reveal_presentation(&self, cx: &mut olo_kit::Cx<Self>) {
        if cx.is_shell_surface() && !cx.is_window_active() && self.presentation.pinned.as_ref().is_some_and(PinnedWorkspace::quick) {
            // A visible layer no longer holds the keyboard after a click outside.
            // Release it again on activation, as on the first presentation.
            cx.set_layer_keyboard(olo_kit::LayerKeyboard::Exclusive);
        } else {
            cx.activate_window();
        }
        self.focus.focus(cx);
    }
}

fn hide(window: WindowHandle<RexWindow>) {
    window.update(|w, cx| {
        w.close_presentation(cx);
    });
}

pub(super) fn markers(host: &str, session: &str) -> HashMap<String, &'static str> {
    let mut marks = HashMap::new();
    for slot in wins().map.values() {
        if let Some(pin) = &slot.selection.pinned
            && pin.location() == (host, session)
        {
            marks.insert(pin.address.tab.clone(), if pin.quick { "Quick Terminal" } else { "In another window" });
        }
    }
    // OTalk marks its tab while it is hidden too, and the tab's menu there
    // can return it. The standalone client has no such menu, so its tab is
    // an ordinary one until the shortcut shows it again.
    if crate::alternate::profile().is_some()
        && let Some(address) = &CHOICES.read().unwrap_or_else(|e| e.into_inner()).target
        && address.host == host
        && address.session == session
    {
        marks.insert(address.tab.clone(), "Quick Terminal");
    }
    marks
}

use crate::workspace::HOST_CHANGED;

pub(super) fn host_changed() {
    HOST_CHANGED.notify_waiters();
}

async fn create_tab() -> Result<Address, String> {
    let hub = the_hub();
    let host = "local";
    let control = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let changed = HOST_CHANGED.notified();
            {
                let state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
                let server = state.hosts.get(host).ok_or("This computer has no Rex server.")?;
                if let Some(ctrl) = server.control.clone() {
                    break Ok::<_, String>(ctrl);
                }
                if let HostConnState::Error(why) = &server.conn_state {
                    return Err(why.clone());
                }
            }
            changed.await;
        }
    })
    .await
    .map_err(|_| "Connect this computer to Rex before opening Quick Terminal.")??;
    let view = hub.automation_create(host, &control, None, Some("Quick Terminal".into()), None, None).await?;
    let tab = view.active_window().ok_or("The first Quick Terminal tab closed.")?;
    let address = Address::new(host, &view.session_id, &tab.window_id);
    CHOICES.write().unwrap_or_else(|e| e.into_inner()).target = Some(address.clone());
    save();
    Ok(address)
}

/// Multiple key repeats before an attach finishes are one request. A
/// canceled launch releases its reservation even if the RPC failed.
static OPENING: LazyLock<std::sync::Mutex<HashSet<Option<Address>>>> = LazyLock::new(Default::default);

struct Opening {
    quick: bool,
    target: Option<Address>,
}

impl Opening {
    // None reserves the one Quick Terminal. Reserve its tab as well so
    // a simultaneous detach cannot open a second view of the same tab.
    fn reserve(quick: bool, target: Option<Address>) -> Option<Self> {
        let mut busy = OPENING.lock().unwrap_or_else(|e| e.into_inner());
        if (quick && busy.contains(&None)) || (target.is_some() && busy.contains(&target)) {
            return None;
        }
        if quick {
            busy.insert(None);
        }
        if target.is_some() {
            busy.insert(target.clone());
        }
        Some(Self { quick, target })
    }

    // The command owns its reservation until the view mounts, or until
    // the command fails or is dropped. An old response must never clear
    // the reservation for a window opened in the meantime.
    fn pin(self, address: Address, source: Option<WinId>, drag: bool) -> (PinnedWorkspace, Arc<std::sync::Mutex<Option<Self>>>) {
        let quick = self.quick;
        let opening = Arc::new(std::sync::Mutex::new(Some(self)));
        let pin = PinnedWorkspace { address, quick, source, drag, opening: Arc::downgrade(&opening) };
        (pin, opening)
    }
}

impl Drop for Opening {
    fn drop(&mut self) {
        let mut busy = OPENING.lock().unwrap_or_else(|e| e.into_inner());
        if self.quick {
            busy.remove(&None);
        }
        if self.target.is_some() {
            busy.remove(&self.target);
        }
    }
}

fn present(source: Option<WinId>, ticket: Opening, drag: bool) -> ProviderRun {
    if let Some(window) = ticket.target.as_ref().and_then(window_for) {
        reveal(window);
        return ProviderRun::done(Value::Null);
    }
    ProviderRun::pending(async move {
        let opening = ticket;
        let address = match opening.target.clone() {
            Some(a) => a,
            None if opening.quick => create_tab().await?,
            None => return Err("Choose a tab.".into()),
        };
        let (pin, reservation) = opening.pin(address, source, drag);
        let id = crate::alternate::open_workspace(pin.state()).await?;
        drop(reservation);
        Ok(json!({"window": id}))
    })
}

/// Opens a window that [`present`] or [`return_tab`] asked the standalone
/// client for. OTalk opens those of its own.
pub(crate) fn open_requested(request: crate::NewWorkspace) {
    if request.cancelled() {
        return;
    }
    let crate::NewWorkspace { state, opened, .. } = request;
    let pin = state.as_ref().and_then(|state| state.pinned.clone());
    let id = open_native_workspace(state);
    let Some(opened) = opened else { return };
    let Some(pin) = pin.filter(PinnedWorkspace::quick) else {
        let _ = opened.send(id.0);
        return;
    };
    // (From here on the shortcut hides it. The command that asked for it
    // can have given up meanwhile.)
    if !pin.acknowledge(id, opened)
        && let Some(window) = wins().map.get(&id).map(|slot| slot.handle.clone())
    {
        hide(window);
    }
}

pub(super) fn toggle(source: Option<WinId>) -> ProviderRun {
    let Some(ticket) = Opening::reserve(true, preferences().target) else { return ProviderRun::done(Value::Null) };
    if let Some(view) = quick_window() {
        hide(view);
        return ProviderRun::done(Value::Null);
    }
    present(source, ticket, false)
}

/// Desktop shortcuts can arrive before any normal workspace was opened.
pub fn toggle_quick_terminal() {
    let Some(hub) = app_hub() else { return };
    let source = wins().map.iter().find(|(_, s)| s.role == WinRole::Workspace && s.selection.active && s.selection.pinned.is_none()).map(|(id, _)| *id);
    let run = toggle(source);
    hub.rt.spawn(async move {
        if let Err(e) = run.finish().await {
            if let Some(id) = source {
                Feedback::start(id).problem("Couldn’t show Quick Terminal.", e.message);
            } else {
                widgets::open_app_alert("Quick Terminal", "warning", &e.message, &["OK"], |_| {});
            }
        }
    });
}

pub(super) fn detach(source: WinId, host: &str, session: &str, tab: &str, drag: bool) -> ProviderRun {
    let target = Address::new(host, session, tab);
    let quick = preferences().target.as_ref() == Some(&target);
    let Some(ticket) = Opening::reserve(quick, Some(target)) else { return ProviderRun::refused("This window is already opening.") };
    present(Some(source), ticket, drag)
}

pub(super) fn reveal_tab(source: WinId, host: &str, session: &str, tab: &str) -> bool {
    if !markers(host, session).contains_key(tab) {
        return false;
    }
    detach(source, host, session, tab, false).local(source);
    true
}

pub(super) fn return_tab(address: &Address, source: Option<WinId>) {
    let (from, to) = {
        let registry = wins();
        let from = registry.map.values().find(|s| s.selection.pinned.as_ref().is_some_and(|p| &p.address == address));
        let original = from.and_then(|s| s.selection.pinned.as_ref()?.source).or(source);
        let to = registry
            .map
            .iter()
            .filter(|(_, s)| s.role == WinRole::Workspace && s.selection.pinned.is_none())
            .filter(|(id, s)| Some(**id) == original || s.selection.matches(&address.host, Some(&address.session), None))
            .min_by_key(|(id, _)| (Some(**id) != original, **id))
            .map(|(_, s)| s.handle.clone());
        (from.map(|s| s.handle.clone()), to)
    };
    if preferences().target.as_ref() == Some(address) {
        CHOICES.write().unwrap_or_else(|e| e.into_inner()).target = None;
        save();
    }
    let owner = Source::capture(&the_hub().state.lock().unwrap_or_else(|e| e.into_inner()), &address.host);
    let address = address.clone();
    if let Some(window) = to {
        window.update(move |view, cx| {
            if owner.is_some_and(|pin| address.select(&pin)) {
                view.message(WinMsg::SelectSession(address.host, address.session), cx);
            }
            // Return Tab can come from automation with the workspace minimized.
            windows::raise_panel(&cx.view_handle());
        });
    } else if let Some(pin) = owner.filter(|pin| address.select(pin)) {
        let mut state = PinnedWorkspace { address: address.clone(), quick: false, source: None, drag: false, opening: Default::default() }.state();
        state.pinned = None;
        let current = move || address.available(&the_hub().state.lock().unwrap_or_else(|e| e.into_inner()), &pin);
        olo_kit::proxy().send(crate::NewWorkspace::restore(Some(state)).while_current(current));
    } else if let Some(window) = workspace() {
        window.messenger().send(WinMsg::Raise);
    }
    if let Some(window) = from {
        hide(window);
    }
}

pub(super) fn transferred(moved: &crate::workspace::Transfer) {
    let changed = CHOICES.write().unwrap_or_else(|e| e.into_inner()).target.as_mut().is_some_and(|t| t.transferred(moved));
    if changed {
        save();
    }
}

impl RexWindow {
    pub(super) fn close_presentation(&self, cx: &mut olo_kit::Cx<Self>) -> bool {
        if self.presentation.pinned.is_none() {
            return false;
        }
        cx.request_close();
        true
    }

    pub(super) fn moved_presentation(&mut self, moved: &crate::workspace::Transfer) {
        if let Some(pin) = &mut self.presentation.pinned
            && pin.address.transferred(moved)
        {
            self.active_session = Some(pin.address.session.clone());
            if let Some(slot) = wins().map.get_mut(&self.id) {
                slot.selection.pinned = Some(pin.clone());
            }
        }
    }

    /// On a fresh connection, request the pinned tab once without
    /// taking size ownership from another client. Later activations
    /// are a deliberate choice of this window.
    pub(super) fn present_pinned_tab(&mut self, shown: Option<&(String, olo_rex_client::SessionView)>) {
        let Some(pin) = &self.presentation.pinned else { return };
        let Some((host, session)) = shown.filter(|_| self.window_active) else { return };
        let hub = the_hub();
        let fresh = {
            let state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(control) = state.hosts.get(host).and_then(|h| h.control.as_ref()) else { return };
            self.presentation.presented_on.as_ref().is_none_or(|was| !was.same_connection(control)).then(|| control.clone())
        };
        if let Some(control) = fresh {
            let request = hub.reveal_workspace(host, &control, session, pin.tab(), None);
            self.presentation.presented_on = Some(control);
            ProviderRun::pending(request).local(self.id);
        } else if self.presentation.waiting_for_tab {
            pin.select();
        }
        self.presentation.waiting_for_tab = false;
    }

    pub(super) fn activate_presentation(&mut self, active: bool, cx: &mut olo_kit::Cx<Self>) {
        let Some(pin) = &self.presentation.pinned else { return };
        self.presentation.waiting_for_tab = active;
        if active {
            if pin.quick {
                cx.set_layer_keyboard(olo_kit::LayerKeyboard::OnDemand);
            }
        } else if self.window_active && pin.quick && preferences().hide_on_blur {
            cx.request_close();
        }
    }

    pub(super) fn mount_presentation(&self, cx: &mut olo_kit::Cx<Self>) {
        let Some(pin) = &self.presentation.pinned else { return };
        if pin.drag {
            olo_kit::begin_move(cx);
        }
        broadcast_to_role(WinRole::Workspace, || WinMsg::Redraw);
    }
}

pub(super) fn tab_menu(menu: Menu, address: &Address) -> Menu {
    if crate::alternate::profile().is_none() {
        return menu;
    }
    let settings = preferences();
    let current = settings.target.as_ref() == Some(address);
    let detached = window_for(address).is_some();
    let menu = if current || detached {
        let show = if current { "Show Quick Terminal" } else { "Show Tab Window" };
        menu.item(show, "tab.reveal").item("Return Tab", "tab.return")
    } else {
        menu.item("Move Tab to New Window", "tab.detach")
    };
    let submenu = Menu::new("Quick Terminal").item("Use This Tab", "quick.use").checked(current).enabled(!detached && !current && quick_window().is_none()).submenu(settings.menu());
    menu.submenu(submenu).separator()
}

impl Preferences {
    fn menu(&self) -> Menu {
        Menu::new("Placement and Appearance")
            .submenu(
                Menu::new("Display")
                    .item("Active Window", "quick.active")
                    .checked(self.display == Display::Active)
                    .item("Pointer", "quick.pointer")
                    .checked(self.display == Display::Pointer)
                    .item("Primary", "quick.primary")
                    .checked(self.display == Display::Primary),
            )
            .submenu(
                Menu::new("Pin to Edge")
                    .item("Top", "quick.top")
                    .checked(self.edge == Edge::Top)
                    .item("Bottom", "quick.bottom")
                    .checked(self.edge == Edge::Bottom)
                    .item("Left", "quick.left")
                    .checked(self.edge == Edge::Left)
                    .item("Right", "quick.right")
                    .checked(self.edge == Edge::Right)
                    .item("Floating Window", "quick.free")
                    .checked(self.edge == Edge::Free),
            )
            .submenu(
                Menu::new("Size")
                    .item("Small", "quick.small")
                    .checked(self.proportion.is_none() && self.size == Some((560, 280)))
                    .item("Medium", "quick.medium")
                    .checked(self.proportion.is_none() && self.size.is_none())
                    .item("Large", "quick.large")
                    .checked(self.proportion.is_none() && self.size == Some((1080, 600))),
            )
            .submenu(
                Menu::new("Colors")
                    .item("Use Rex Colors", "quick.inherit")
                    .checked(self.appearance == Appearance::Inherit)
                    .item("Light", "quick.light")
                    .checked(self.appearance == Appearance::Light)
                    .item("Dark", "quick.dark")
                    .checked(self.appearance == Appearance::Dark),
            )
            .submenu(
                Menu::new("Controls")
                    .item("Always Show", "quick.always")
                    .checked(self.chrome == Chrome::Always)
                    .item("Show on Hover", "quick.hover")
                    .checked(self.chrome == Chrome::Hover)
                    .item("Hide", "quick.hidden")
                    .checked(self.chrome == Chrome::Hidden),
            )
            .item("Hide When Inactive", "quick.blur")
            .checked(self.hide_on_blur)
    }

    fn change(&mut self, command: &str) -> bool {
        if matches!(command, "quick.small" | "quick.medium" | "quick.large") {
            self.proportion = None;
        }
        match command {
            "quick.active" => self.display = Display::Active,
            "quick.pointer" => self.display = Display::Pointer,
            "quick.primary" => self.display = Display::Primary,
            "quick.top" => self.edge = Edge::Top,
            "quick.bottom" => self.edge = Edge::Bottom,
            "quick.left" => self.edge = Edge::Left,
            "quick.right" => self.edge = Edge::Right,
            "quick.free" => self.edge = Edge::Free,
            "quick.small" => self.size = Some((560, 280)),
            "quick.medium" => self.size = None,
            "quick.large" => self.size = Some((1080, 600)),
            "quick.inherit" => self.appearance = Appearance::Inherit,
            "quick.light" => self.appearance = Appearance::Light,
            "quick.dark" => self.appearance = Appearance::Dark,
            "quick.always" => self.chrome = Chrome::Always,
            "quick.hover" => self.chrome = Chrome::Hover,
            "quick.hidden" => self.chrome = Chrome::Hidden,
            "quick.blur" => self.hide_on_blur = !self.hide_on_blur,
            _ => return false,
        }
        true
    }
}

pub(super) fn tab_command(command: &str, source: WinId, address: &Address) {
    match command {
        "tab.detach" | "tab.reveal" => detach(source, &address.host, &address.session, &address.tab, false).local(source),
        "tab.return" => return_tab(address, Some(source)),
        "quick.use" => {
            let Some(ticket) = Opening::reserve(true, Some(address.clone())) else {
                Feedback::start(source).problem("Couldn’t use this tab.", "This window is already opening.");
                return;
            };
            if quick_window().is_some() || window_for(address).is_some() {
                Feedback::start(source).problem("Couldn’t use this tab.", "Return the other tab to its workspace first.");
                return;
            }
            let live = the_hub()
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .hosts
                .get(&address.host)
                .and_then(|h| h.sessions.get(&address.session))
                .is_some_and(|s| s.windows.iter().any(|w| w.window_id == address.tab));
            if !live {
                Feedback::start(source).problem("Couldn’t use this tab.", "The tab is no longer in this session.");
                return;
            }
            CHOICES.write().unwrap_or_else(|e| e.into_inner()).target = Some(address.clone());
            save();
            present(Some(source), ticket, false).local(source);
        }
        _ => {
            let changed = CHOICES.write().unwrap_or_else(|e| e.into_inner()).change(command);
            if changed {
                save();
                if let Some(view) = quick_window() {
                    view.update(|window, cx| {
                        if let Some(child) = &window.panes_view {
                            child.update(cx, |_, cx| cx.invalidate());
                        }
                        cx.invalidate();
                    });
                }
            }
        }
    }
}

pub(super) fn theme_for(quick: bool, original: Arc<TerminalTheme>, settings: &Settings) -> Arc<TerminalTheme> {
    if !quick {
        return original;
    }
    let (mode, scheme) = match preferences().appearance {
        Appearance::Inherit => return original,
        Appearance::Light => ("light", SchemeChoice::Light),
        Appearance::Dark => ("dark", SchemeChoice::Dark),
    };
    if crate::alternate::profile().is_none() {
        let settings = Settings { scheme_choice: scheme, ..settings.clone() };
        return Arc::new(crate::themes::resolve_theme(&settings, &theme::palette()));
    }
    let mut choice = crate::settings::otalk::current().as_ref().clone();
    if choice.apply("client.setting.interface.appearance.scheme", &json!({"value":mode})).is_err() {
        return original;
    }
    Arc::new(choice.preview(settings, &theme::palette()))
}

pub(super) fn placeholder(source: WinId, pin: PinnedWorkspace) -> Element {
    let target = pin.address;
    let message = if pin.quick { "This tab is open in Quick Terminal." } else { "This tab is open in another window." };
    let show = target.clone();
    div().flex_1().min_w_0().min_h_0().flex().flex_col().items_center().justify_center().gap(px(m::SPACING)).child(StringView::new(message).cut(true)).child(
        div()
            .flex()
            .flex_row()
            .gap(px(m::SPACING))
            .child(Button::new("Show Window").on_click(move |_, _| {
                if let Some(window) = window_for(&show) {
                    reveal(window);
                }
            }))
            .child(Button::new("Return Tab").on_click(move |_, _| return_tab(&target, Some(source)))),
    )
}

impl RexWindow {
    pub(super) fn elsewhere(&self, session: &olo_rex_client::SessionView) -> Option<PinnedWorkspace> {
        if self.presentation.pinned.is_some() {
            return None;
        }
        let tab = session.active_window().or_else(|| session.windows.first())?;
        let target = Address::new(&self.active_host, &session.session_id, &tab.window_id);
        wins().map.values().find_map(|slot| slot.selection.pinned.as_ref().filter(|p| p.address == target).cloned())
    }

    pub(super) fn pinned_controls(&self, cx: &mut olo_kit::Cx<Self>) -> Option<Element> {
        let pin = self.presentation.pinned.as_ref()?;
        let chrome = if pin.quick { preferences().chrome } else { Chrome::Always };
        if chrome == Chrome::Hidden {
            return None;
        }
        let mut row = div().w_full().flex_shrink_0().flex().flex_row().items_center().justify_end().gap(px(m::TIGHT)).px(px(m::TIGHT));
        if chrome == Chrome::Hover {
            row = row.on_hover(cx.listener(|window, over: &bool, cx| {
                if window.presentation.hovered != *over {
                    window.presentation.hovered = *over;
                    cx.invalidate();
                }
            }));
            if !self.presentation.hovered {
                return Some(row.h(px(m::TIGHT)));
            }
        }
        let source = self.id;
        let address = pin.address.clone();
        if pin.quick {
            let anchor = address.clone();
            row = row.child(Button::new("Quick Terminal").small().on_click(move |event, cx| {
                let anchor = anchor.clone();
                menu::context_menu(cx, preferences().menu(), event.position(), move |cmd, _| tab_command(cmd, source, &anchor));
            }));
        }
        row = row.child(Button::new("Return Tab").small().on_click(move |_, _| return_tab(&address, Some(source))));
        if pin.quick {
            row = row.child(Button::new("Hide").small().on_click(|_, cx| cx.request_close()));
        }
        Some(row.py(px(m::TIGHT)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::{Tab, Transfer};
    use olo_rex_client::{SessionView, WindowView};

    fn pinned() -> PinnedWorkspace {
        PinnedWorkspace { address: Address::new("lab", "work", "editor"), quick: false, source: Some(WinId(9)), drag: true, opening: Default::default() }
    }

    #[test]
    fn pinned_tab_survives_upgrade_without_replaying_the_drag_or_a_stale_window_id() {
        let pin = pinned();
        let mut saved = pin.clone().state();
        let snapshot = serde_json::to_string(&saved).unwrap();
        let reopened = PinnedWorkspace::restored(&snapshot).unwrap();
        assert_eq!(reopened.address, pin.address);
        assert!(!reopened.drag);
        assert!(reopened.source.is_none());
        assert!(!snapshot.contains("source"));
        saved.active_host = "local".into();
        assert!(PinnedWorkspace::restored(&serde_json::to_string(&saved).unwrap()).is_none());
        saved.pinned = None;
        let ordinary = serde_json::to_string(&saved).unwrap();
        assert!(!ordinary.contains("pinned"));
        assert!(serde_json::from_str::<SavedWorkspaceState>(&ordinary).unwrap().pinned.is_none());
        assert!(PinnedWorkspace::restored(&ordinary).is_none());
    }

    #[test]
    fn quick_terminal_coalesces_repeats_without_replacing_a_pending_target() {
        use super::super::client_tests::{Desk, select_copy_test_pane};

        let Some(desk) = Desk::open_otalk("ui::quick_terminal::tests::quick_terminal_coalesces_repeats_without_replacing_a_pending_target") else { return };
        let _pane = select_copy_test_pane(&desk);
        let source = olo_kit::lint::drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, _| v.id).unwrap());
        let target = Address::new("work", "S", "W");
        let original = pinned().address;
        CHOICES.write().unwrap().target = Some(original.clone());

        // Leave the first launch queued. A second shortcut is harmless,
        // but choosing another tab must fail without changing the target.
        let opening = toggle(None);
        assert!(matches!(opening, ProviderRun::Pending(_)));
        let repeat = toggle(Some(source));
        tab_command("quick.use", source, &target);
        assert_eq!(preferences().target, Some(original));
        assert!(matches!(repeat, ProviderRun::Ready(Ok(Value::Null))));
        assert!(matches!(toggle(None), ProviderRun::Ready(Ok(Value::Null))));
        // The isolated desk has no window launcher. A failed launch must
        // release both the quick shortcut and the requested tab.
        assert!(desk.hub.rt.block_on(opening.finish()).is_err());
        assert!(matches!(toggle(None), ProviderRun::Pending(_)));

        let detached = detach(source, &target.host, &target.session, &target.tab, false);
        assert!(matches!(detached, ProviderRun::Pending(_)));
        assert!(matches!(detach(source, &target.host, &target.session, &target.tab, false), ProviderRun::Ready(Err(_))));
        tab_command("quick.use", source, &target);
        assert_eq!(preferences().target, Some(pinned().address));
    }

    #[test]
    fn a_visible_quick_terminal_can_hide_and_reopen_before_the_first_command_returns() {
        use super::super::client_tests::{Desk, select_copy_test_pane};

        let Some(desk) = Desk::open_otalk("ui::quick_terminal::tests::a_visible_quick_terminal_can_hide_and_reopen_before_the_first_command_returns") else { return };
        let _pane = select_copy_test_pane(&desk);
        let target = Address::new("work", "S", "W");
        CHOICES.write().unwrap().target = Some(target.clone());
        let launch = || {
            let (pin, pending) = Opening::reserve(true, Some(target.clone())).unwrap().pin(target.clone(), None, false);
            let mut request = crate::NewWorkspace::restore(Some(pin.state()));
            let (send, opened) = tokio::sync::oneshot::channel();
            request.opened = Some(send);
            (request, pending, opened)
        };

        struct Panel(TerminalSurface);
        impl View for Panel {
            type Message = ();

            fn body(&mut self, _: &mut olo_kit::Cx<Self>) -> Element {
                self.0.element()
            }

            fn window_closing(&mut self, cx: &mut olo_kit::Cx<Self>) {
                self.0.close(cx);
            }
        }

        let mount = |request, saved: Option<String>| {
            let panel = olo_kit::open_window(WindowOptions::new("Quick Terminal", 880., 380.), move |cx| Panel(TerminalSurface::new(cx, saved.as_deref(), request)));
            let (closed, done) = std::sync::mpsc::channel();
            panel.looper().on_end(move || {
                let _ = closed.send(());
            });
            (panel, done)
        };

        // A timed-out command reaches the window after its replacement
        // has reserved the same tab. It must not leave a second panel.
        let (late, expired, receiver) = launch();
        drop(receiver);
        drop(expired);
        let (request, pending, mut opened) = launch();
        let (_, late_close) = mount(Some(late), None);
        late_close.recv_timeout(Duration::from_secs(5)).expect("the expired request left a duplicate window");
        assert!(matches!(toggle(None), ProviderRun::Ready(Ok(Value::Null))));

        // Hold the caller until the user has already hidden the panel
        // and started opening it again.
        let saved = serde_json::to_string(request.state.as_ref().unwrap()).unwrap();
        let (panel, done) = mount(Some(request), None);
        olo_kit::lint::drawn(&panel, |_| ());
        assert!(matches!(toggle(None), ProviderRun::Ready(Ok(Value::Null))));
        done.recv_timeout(Duration::from_secs(5)).expect("the shortcut should dismiss the mounted terminal");
        let reopening = toggle(None);
        assert!(matches!(reopening, ProviderRun::Pending(_)));
        assert!(opened.try_recv().is_ok(), "the dismissed panel did open");
        drop(pending);
        assert!(matches!(toggle(None), ProviderRun::Ready(Ok(Value::Null))));
        drop(reopening);

        // A desktop reload brings the pinned view back without a caller.
        let (restored, gone) = mount(None, Some(saved));
        olo_kit::lint::drawn(&restored, |_| ());
        assert!(matches!(toggle(None), ProviderRun::Ready(Ok(Value::Null))));
        gone.recv_timeout(Duration::from_secs(5)).expect("the restored terminal should hide too");
        assert!(matches!(toggle(None), ProviderRun::Pending(_)));
    }

    /// The desktop's shortcut reaches the standalone client while that one
    /// runs. It has no OTalk kit to open the window for it.
    #[test]
    fn the_standalone_client_shows_and_hides_quick_terminal_in_place_of_its_tab() {
        use super::super::client_tests::{Desk, select_copy_test_pane};
        use olo_kit::lint::drawn;

        let Some(desk) = Desk::open("ui::quick_terminal::tests::the_standalone_client_shows_and_hides_quick_terminal_in_place_of_its_tab") else { return };
        let _pane = select_copy_test_pane(&desk);
        let target = Address::new("work", "S", "W");
        CHOICES.write().unwrap().target = Some(target.clone());
        let covered = || drawn(&desk.window, |cx| cx.agent_nodes().iter().any(|n| n.name.as_ref().is_some_and(|name| name.as_ref() == "This tab is open in Quick Terminal.")));
        assert!(!covered(), "the tab is an ordinary one while Quick Terminal is hidden");

        let request = || {
            let (pin, pending) = Opening::reserve(true, Some(target.clone())).unwrap().pin(target.clone(), None, false);
            let mut request = crate::NewWorkspace::restore(Some(pin.state()));
            let (send, opened) = tokio::sync::oneshot::channel();
            request.opened = Some(send);
            (request, pending, opened)
        };
        let (shown, _pending, mut opened) = request();
        open_requested(shown);
        assert!(opened.try_recv().is_ok(), "the command hears of the window");
        let quick = quick_window().expect("Quick Terminal is open");
        let (closed, done) = std::sync::mpsc::channel();
        quick.looper().on_end(move || {
            let _ = closed.send(());
        });
        assert!(drawn(&quick, |cx| cx.agent_nodes().iter().any(|n| n.name.as_ref().is_some_and(|name| name.as_ref() == "Return Tab"))));
        assert!(covered(), "one tab in two windows would have two sizes");
        let refused = drawn(&quick, |cx| cx.update_main_view(|view: &mut RexWindow, cx| matches!(view.run_command("client.tab.new", None, cx), ProviderRun::Ready(Err(_)))).unwrap());
        assert!(refused, "a new tab would open out of sight");

        assert!(matches!(toggle(None), ProviderRun::Ready(Ok(Value::Null))));
        done.recv_timeout(Duration::from_secs(5)).expect("the shortcut hides it again");
        assert!(!covered());

        // The command gave up before the window opened.
        let (late, _pending, receiver) = request();
        drop(receiver);
        open_requested(late);
        assert!(quick_window().is_none());
    }

    #[test]
    fn quick_terminal_return_keeps_the_current_workspace_when_the_tab_is_gone() {
        use super::super::client_tests::{Desk, select_copy_test_pane};
        use olo_kit::lint::drawn;
        use olo_rex_client::SessionSummary;

        let Some(desk) = Desk::open_otalk("ui::quick_terminal::tests::quick_terminal_return_keeps_the_current_workspace_when_the_tab_is_gone") else { return };
        let _pane = select_copy_test_pane(&desk);
        let selection = || drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, _| (v.id, v.active_host.clone(), v.active_session.clone())).unwrap());
        let original = selection();
        assert!(original.2.is_some());
        let (control, _requests) = desk.hub.rt.block_on(desk.hub.test_replies());
        let session = SessionView {
            session_id: "project".into(),
            active_window_id: Some("other".into()),
            windows: ["other", "editor"].map(|id| WindowView { window_id: id.into(), ..Default::default() }).into(),
            ..Default::default()
        };
        let mut host = crate::hub::HostRuntime::test_connected("offline", [("project".into(), session)].into());
        host.session_summaries.push(SessionSummary { session_id: "project".into(), label: "Project".into() });
        host.conn_state = HostConnState::Disconnected;
        desk.hub.state.lock().unwrap().hosts.insert("offline".into(), host);
        let restore = |host: &str, session: &str, tab: &str| {
            let address = Address::new(host, session, tab);
            let source = original.0;
            drawn(&desk.window, move |_| return_tab(&address, Some(source)));
            selection()
        };
        assert_eq!(restore("offline", "project", "editor"), original);
        assert_eq!(restore("removed", "project", "editor"), original);
        {
            let mut state = desk.hub.state.lock().unwrap();
            let host = state.hosts.get_mut("offline").unwrap();
            assert!(host.conn_state == HostConnState::Disconnected && host.control.is_none());
            assert_eq!(host.sessions["project"].active_window_id.as_deref(), Some("other"));
            host.control = Some(control);
            host.conn_state = HostConnState::Connected;
        }
        assert_eq!(restore("offline", "missing", "editor"), original);
        assert_eq!(restore("offline", "project", "gone"), original);
        assert_eq!(restore("offline", "project", "editor"), (original.0, "offline".into(), Some("project".into())));
        assert_eq!(desk.hub.state.lock().unwrap().hosts["offline"].sessions["project"].active_window_id.as_deref(), Some("editor"));
    }

    #[test]
    fn another_clients_active_tab_and_reuse_of_a_tab_position_cannot_redirect_input() {
        let pin = pinned();
        let mut session = SessionView {
            session_id: "work".into(),
            active_window_id: Some("build".into()),
            windows: ["editor", "build"].map(|id| WindowView { window_id: id.into(), ..Default::default() }).into(),
            ..Default::default()
        };
        let shown = pin.project(&session).unwrap();
        assert_eq!(shown.active_window().unwrap().window_id, "editor");
        assert_eq!(session.active_window().unwrap().window_id, "build");
        assert!(crate::workspace::Pin::new(&shown).check(&session).is_err());
        session.windows.swap(0, 1);
        assert_eq!(pin.project(&session).unwrap().active_window().unwrap().window_id, "editor");
        session.windows[1].window_id = "new".into();
        assert!(pin.project(&session).is_none());
        session.windows[1].window_id = "editor".into();
        session.session_id = "other".into();
        assert!(pin.project(&session).is_none());
    }

    #[test]
    fn quick_terminal_restores_choice_and_position_and_follows_only_its_transfer() {
        let mut prefs = Preferences { target: Some(pinned().address), ..Default::default() };
        for command in ["quick.pointer", "quick.right", "quick.blur", "quick.dark", "quick.hover", "quick.large"] {
            assert!(prefs.change(command));
        }
        let encoded = serde_json::to_vec(&prefs).unwrap();
        let restored: Preferences = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(restored.target, prefs.target);
        assert_eq!(restored.edge, Edge::Right);
        assert_eq!(restored.display, Display::Pointer);
        assert!(restored.hide_on_blur);
        assert_eq!(restored.chrome, Chrome::Hover);
        assert_eq!(restored.appearance, Appearance::Dark);
        assert_eq!(restored.size, Some((1080, 600)));
        let mut moved = Transfer { host: "other".into(), from: "work".into(), to: "week".into(), tabs: vec![Tab { id: "editor".into(), blocks: HashSet::new() }] };
        let target = prefs.target.as_mut().unwrap();
        assert!(!target.transferred(&moved));
        moved.host = "lab".into();
        moved.tabs[0].id = "new".into();
        assert!(!target.transferred(&moved));
        moved.tabs[0].id = "editor".into();
        assert!(target.transferred(&moved));
        assert_eq!(target, &Address::new("lab", "week", "editor"));
    }

    #[test]
    fn only_a_pinned_quick_terminal_requests_a_layer() {
        for (edge, anchors) in
            [(Edge::Top, (true, false, false, false)), (Edge::Bottom, (false, true, false, false)), (Edge::Left, (false, false, true, false)), (Edge::Right, (false, false, false, true))]
        {
            let prefs = Preferences { edge, display: Display::Pointer, ..Default::default() };
            let layer = prefs.options().layer.unwrap();
            assert_eq!(layer.namespace, "rex-quick-terminal-pointer");
            assert_eq!(layer.anchor, anchors);
            assert_eq!(layer.exclusive_zone, 0);
        }
        let free = Preferences { edge: Edge::Free, ..Default::default() }.options();
        assert!(free.floating && free.layer.is_none());
        let detached = pinned().options();
        assert!(detached.under_pointer && detached.layer.is_none() && !detached.floating);
    }
}

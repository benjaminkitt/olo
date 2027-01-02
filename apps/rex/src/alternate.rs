//! The OTalk client has its own profile and runs in its own process.
//!
//! Here too is which of the two clients this process is. Either one serves
//! the desktop while it runs ([`serve`]), and only one of them does at a
//! time ([`one_client`]). Tracker, Preferences, Agent Screens and the
//! palette work with whichever it is.

use std::path::{Path, PathBuf};
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

static PROFILE: OnceLock<PathBuf> = OnceLock::new();
static PERSONAL: OnceLock<bool> = OnceLock::new();

/// A tool opened by another app uses its own installed copy of Rex.
pub(crate) fn personal() -> bool {
    PERSONAL.get() == Some(&true)
}

fn tool_profile(dir: &Path) -> io::Result<bool> {
    let Some(root) = dir.parent().and_then(Path::parent).filter(|r| r.file_name().is_some_and(|n| n == "rex-tools")) else { return Ok(false) };
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::symlink_metadata(root)?;
    // SAFETY: geteuid has no arguments.
    let uid = unsafe { libc::geteuid() };
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let mut marker = std::fs::File::options().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(root.join(".fixture"))?;
    let info = marker.metadata()?;
    let mut contents = [0; 3];
    if !metadata.is_dir()
        || metadata.uid() != uid
        || metadata.mode() & 0o077 != 0
        || root.canonicalize()? != root
        || dir != root.join("rex/terminal")
        || !info.is_file()
        || info.len() != 3
        || info.uid() != uid
        || marker.read_exact(&mut contents).is_err()
        || contents != *b"rex"
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(true)
}

// The desktop shortcut always launches the default profile. A separate
// --profile can show its own panel but must not promise this shortcut.
static DESKTOP_PROFILE: OnceLock<bool> = OnceLock::new();

pub(crate) fn desktop_profile() -> bool {
    DESKTOP_PROFILE.get() == Some(&true) && olo_xdg::experimental::otalk_enabled()
}

pub(crate) fn profile() -> Option<&'static Path> {
    PROFILE.get().map(PathBuf::as_path)
}

use std::{any::Any, io, os::unix::fs::DirBuilderExt};
use tokio::{
    net::{UnixListener, UnixStream},
    runtime::Handle,
};

use crate::{SavedAppState, Settings, hub::RexHub, manage, one_client, settings, shared, ui};
use olo_deskbar_item::{Appearance, DeskbarItem, Placement};
use olo_protocol::RexSettings;
use olo_rex_manage::{
    Profile,
    serving::{self, Client},
};

static DESKBAR: OnceLock<DeskbarItem> = OnceLock::new();

/// Deskbar requests activation on the app thread, including when the
/// user started Rex with no open workspace.
pub struct ShowWorkspace;

fn appearance(launcher: settings::otalk::Launcher) -> Appearance {
    let placement = match launcher.presence {
        "dock_and_menu_bar" => Placement::Both,
        "menu_bar_only" => Placement::Tray,
        _ => Placement::Applications,
    };
    let icon = match launcher.icon {
        "bright" => "otalk-rex-bright",
        "twilight" => "otalk-rex-twilight",
        "vibe" => "otalk-rex-vibe",
        "shell" => "otalk-rex-shell",
        "spook" => "otalk-rex-spook",
        _ => "rex",
    };
    Appearance { placement, icon }
}

type IconChosen = Box<dyn Fn(&'static str) + Send + Sync>;
static ICON_CHOSEN: OnceLock<IconChosen> = OnceLock::new();

pub(crate) fn refresh_launcher(launcher: settings::otalk::Launcher) {
    if let Some(told) = ICON_CHOSEN.get() {
        told(appearance(launcher).icon);
    }
    if let Some(item) = DESKBAR.get() {
        item.show(appearance(launcher));
    }
}

/// Only the app launcher can prepare the terminal host. The VM never
/// receives a server handle or a path to the native settings file.
pub struct HostedRex(Settings, Vec<String>);

// The startup snapshot and the existing settings subscription are the
// only writers. Odd revisions mean app_server adds Shift to Command.
static TERMINAL_KEYS: AtomicU64 = AtomicU64::new(0);

pub(crate) fn keyboard_generation() -> u64 {
    olo_kit_base::keys::generation().wrapping_add(TERMINAL_KEYS.load(Ordering::Acquire))
}

pub(crate) fn apply_terminal_keys(ids: &[String]) -> bool {
    let id = olo_kit_base::keys::app_id();
    let terminal = !id.is_empty() && ids.iter().any(|app| app == id);
    if terminal == HostedRex::terminal_keys() {
        return false;
    }
    TERMINAL_KEYS.fetch_add(1, Ordering::AcqRel);
    true
}

/// A request made by a workspace on its window looper.
pub struct NewWorkspace {
    pub(crate) state: Option<crate::SavedWorkspaceState>,
    pub(crate) opened: Option<tokio::sync::oneshot::Sender<u64>>,
    current: Option<Box<dyn Fn() -> bool + Send + Sync>>,
}

impl NewWorkspace {
    pub(crate) fn restore(state: Option<crate::SavedWorkspaceState>) -> Self {
        Self { state, opened: None, current: None }
    }

    pub(crate) fn while_current(mut self, current: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        self.current = Some(Box::new(current));
        self
    }

    pub fn cancelled(&self) -> bool {
        self.opened.as_ref().is_some_and(|sender| sender.is_closed()) || self.current.as_ref().is_some_and(|check| !check())
    }
}

pub(crate) async fn open_workspace(state: crate::SavedWorkspaceState) -> Result<u64, String> {
    open_workspace_if(state, None).await
}

/// A chooser can lose its destination while an earlier window opens.
pub(crate) async fn open_workspace_if(state: crate::SavedWorkspaceState, current: Option<Box<dyn Fn() -> bool + Send + Sync>>) -> Result<u64, String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    olo_kit::proxy().send(NewWorkspace { state: Some(state), opened: Some(tx), current });
    tokio::time::timeout(std::time::Duration::from_secs(15), rx)
        .await
        .map_err(|_| "The new Rex window took too long to open.".to_owned())?
        .map_err(|_| "The workspace closed before it appeared.".to_owned())
}

impl HostedRex {
    /// Whether this process is an OTalk Rex client. False in the
    /// standalone client and in every other OTalk app.
    pub fn runs_here() -> bool {
        profile().is_some()
    }

    /// The user can put this OTalk app in Keyboard's list of terminals.
    pub fn terminal_keys() -> bool {
        TERMINAL_KEYS.load(Ordering::Acquire) & 1 != 0
    }

    pub fn show_window() -> bool {
        personal() || settings::otalk::current().launcher().show_window
    }

    /// Calls `told` with the icon the person chose for Rex, now and after
    /// each change. A change is told on the UI thread.
    pub fn follow_icon(told: impl Fn(&'static str) + Send + Sync + 'static) {
        if ICON_CHOSEN.set(Box::new(told)).is_ok() {
            refresh_launcher(settings::otalk::current().launcher());
        }
    }

    pub fn prepare(dir: &Path) -> io::Result<Self> {
        let tool = tool_profile(dir)?;
        std::fs::DirBuilder::new().mode(0o700).recursive(true).create(dir)?;
        if tool && dir.canonicalize()? != dir {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        PROFILE.set(dir.to_owned()).map_err(|_| io::Error::new(io::ErrorKind::AlreadyExists, "Rex already has a profile."))?;
        let _ = PERSONAL.set(tool);
        let desktop = olo_xdg::data_dir().join("otalk").canonicalize().is_ok_and(|root| root.join("rex/terminal") == dir);
        let _ = DESKTOP_PROFILE.set(desktop);
        crate::keymap::load_shortcuts(dir);
        let mut settings = Settings::load();
        let mut terminal_apps = Vec::new();
        let mut title_size = olo_kit::style::PLAIN_SIZE;
        if let Some(desktop) = olo_kit_base::settings::current() {
            title_size = desktop.tab_font_size;
            terminal_apps = desktop.keyboard.terminal_apps;
            let rex = carry_over(desktop.rex);
            shared::apply(&rex, &mut settings);
            if settings.carried_look_to_preferences {
                shared::take_look(&rex.look, &mut settings);
            }
        }
        settings::otalk::initialize(dir, &settings)?;
        settings::otalk::follow_title_size(title_size);
        ui::load_quick_terminal(dir)?;
        settings::otalk::current().apply_to(&mut settings);
        Ok(Self(settings, terminal_apps))
    }

    pub fn start(self, saved: &mut Vec<String>) {
        let again = !saved.is_empty() || olo_kit::restore::restarted();
        starts(again);
        if !again {
            one_client::reopen(saved);
        }
        let proxy = olo_kit::proxy();
        let initial = appearance(settings::otalk::current().launcher());
        if !personal()
            && let Ok(item) = DeskbarItem::publish("olo-otalk-rex", olo_kit::tr!("Olo Rex Client (otalk)").to_owned(), initial, move || {
                proxy.send(ShowWorkspace);
            })
        {
            let _ = DESKBAR.set(item);
            olo_kit::on_looper_exit(|| {
                if let Some(item) = DESKBAR.get() {
                    item.withdraw();
                }
            });
        }
        // The process record never enters a window draft. It includes
        // deliberate disconnects, which must take effect before connecting.
        let record = take_record(saved);
        if !personal() {
            crate::restore_connections(record.as_ref(), &workspaces(saved));
        }
        olo_screen_pane::screens::clear_controlled_by_me();
        // The kit sets the real application ID between prepare and start.
        apply_terminal_keys(&self.1);
        ui::init_app(self.0);
        olo_kit_base::settings::watch(|s| {
            let sidebar_changed = settings::otalk::follow_title_size(s.tab_font_size);
            if apply_terminal_keys(&s.keyboard.terminal_apps) {
                crate::keymap::refresh_profile();
                olo_kit::refresh_all_windows();
            }
            if sidebar_changed {
                ui::preferences::sidebar_changed();
            }
            if personal() {
                let mut scoped = s.rex;
                scoped.kept.clear();
                scoped.kept_forwards.clear();
                scoped.carry_choices.clear();
                ui::follow_desktop_settings(&scoped);
            } else {
                ui::follow_desktop_settings(&s.rex);
            }
        });
    }

    pub fn handoff(mut windows: Vec<String>) -> Vec<String> {
        windows.extend(crate::save_connections(vec![]).map(|record| format!("{HANDOFF}{record}")));
        windows
    }

    pub fn message(message: Box<dyn Any + Send>) {
        if let Some(req) = message.downcast_ref::<ui::OpenHostOnApp>() {
            ui::open_host_on_app(&req.host_key, req.tab);
        } else if let Some(asked) = message.downcast_ref::<manage::Asked>()
            && let Some(hub) = ui::app_hub()
        {
            asked.go(&hub);
        } else if message.is::<one_client::Reopened>() {
            one_client::windows_are_open();
        }
    }
}

#[cfg(test)]
pub(crate) mod tests;

#[test]
fn launcher_choices_name_distinct_icons_and_retain_an_activation_target() {
    use std::collections::HashSet;
    let launch = |icon: &str, presence: &str| {
        let mut choices = settings::otalk::SettingsModel::from_native(&Settings::default());
        for (key, value) in [("selection", icon), ("show_app_icon", presence)] {
            choices.apply(&format!("client.setting.interface.app_icon.{key}"), &serde_json::json!({"value":value})).unwrap();
        }
        appearance(choices.launcher())
    };
    let icons = ["default", "bright", "twilight", "vibe", "shell", "spook"].map(|icon| launch(icon, "dock_only").icon);
    assert_eq!(HashSet::from(icons).len(), icons.len());
    assert_eq!(icons, ["rex", "otalk-rex-bright", "otalk-rex-twilight", "otalk-rex-vibe", "otalk-rex-shell", "otalk-rex-spook"]);
    assert_eq!(launch("default", "dock_only"), Appearance { placement: Placement::Applications, icon: "rex" });
    assert_eq!(launch("shell", "dock_and_menu_bar").placement, Placement::Both);
    assert_eq!(launch("spook", "menu_bar_only").placement, Placement::Tray);
}

/// Of the rows that a client saves, each is a window's. One that begins so
/// is the process record, which is about its hosts.
pub(crate) const HANDOFF: &str = "rex-host-v1:";

/// Takes the process record from the other rows.
pub(crate) fn take_record(rows: &mut Vec<String>) -> Option<SavedAppState> {
    let record = rows.remove(rows.iter().position(|row| row.starts_with(HANDOFF))?);
    serde_json::from_str(&record[HANDOFF.len()..]).ok()
}

/// What the windows show whose rows OTalk saved.
fn workspaces(rows: &[String]) -> Vec<crate::SavedWorkspaceState> {
    let workspace = |row: &String| serde_json::from_str::<serde_json::Value>(row).ok()?["native"]["workspace"].as_str().map(str::to_owned);
    rows.iter().filter_map(workspace).filter_map(|saved| serde_json::from_str(&saved).ok()).collect()
}

/// Which of the desktop's two clients this is. None: a personal app, an
/// OTalk client in another profile or a demo. They serve only themselves.
pub(crate) fn client() -> Option<Client> {
    if crate::server::demo_mode() {
        return None;
    }
    match profile() {
        None => Some(Client::Standalone),
        Some(_) => (DESKTOP_PROFILE.get() == Some(&true)).then_some(Client::Otalk),
    }
}

/// What both clients do as they start, on the thread their windows are
/// opened from. `again`: Olo ran this one again, for an upgrade or a new
/// session, and the person didn't.
pub(crate) fn starts(again: bool) {
    olo_kit::app_menu::on_settings(open_own_settings);
    let Some(client) = client() else { return };
    if let Err(why) = serving::note_start(client, again) {
        tracing::warn!("Couldn’t remember which Rex client was used last: {why}");
    }
    if client == Client::Otalk {
        // Every OTalk app is the same program. The supervisor knows this
        // one by its name in the kernel (`olo_protocol::performance::tier`).
        let _ = std::fs::write("/proc/self/comm", "olo-otalk-rex");
    }
    // (Its windows' threads at the shell's tier, as Terminal's are: a key's
    // echo is drawn there. Its I/O threads raise themselves: hub.rs.)
    olo_system::priority::raise_self_patiently(olo_protocol::performance::SHELL_NICE);
}

static SERVING: AtomicBool = AtomicBool::new(false);

/// Whether the desktop's other programs find this client under the
/// ordinary names.
pub(crate) fn serving() -> bool {
    SERVING.load(Ordering::Acquire)
}

/// No older client answers there any more.
pub(crate) fn began_serving() {
    SERVING.store(true, Ordering::Release);
}

/// Answer under the ordinary names, if this is the desktop's client. This
/// has a thread of its own, because an older client, or one on another
/// display, can still have one of those names.
pub(crate) fn serve(hub: &Arc<RexHub>) {
    if one_client::role().is_none() {
        return;
    }
    let hub = hub.clone();
    if let Err(why) = std::thread::Builder::new().name("rex-serving".into()).spawn(move || hub.serve_shared_names()) {
        tracing::warn!("This client can’t serve the desktop: {why}");
    }
}

/// The app has quit, and its hub's runtime is ending. The process can run
/// on without windows for hours, while the clipboard has what it copied. The
/// other client can open now: the role goes with the last socket.
pub(crate) fn quits() {
    SERVING.store(false, Ordering::Release);
    if let Some(hub) = ui::app_hub() {
        hub.serve_desktop(false);
    }
    crate::moving::quits();
    one_client::let_go();
}

/// What this client's own names are made from. None: a demo of the
/// standalone client. Its test desktop's ordinary names are its own.
fn scope() -> Option<&'static Path> {
    profile().or_else(|| (!crate::server::demo_mode()).then(Profile::standalone))
}

/// This client's own names beside the ordinary one at `base`.
pub(crate) fn own(base: &Path) -> Profile {
    Profile::for_endpoint(scope(), base)
}

/// This client's own name beside the ordinary one at `path`, in the same
/// protected runtime folder. It always answers there. The ordinary name can
/// be another client's: this one is a personal app's or another profile's,
/// or the desktop's own client is on another display.
pub(crate) fn endpoint(path: PathBuf) -> PathBuf {
    own(&path).endpoint(&path)
}

/// [`serving::listen`], for the hub's runtime.
pub(crate) fn listen(rt: &Handle, path: &Path, wait: bool) -> io::Result<Option<(UnixListener, std::fs::File)>> {
    let Some((listener, lock)) = serving::listen(path, wait)? else { return Ok(None) };
    listener.set_nonblocking(true)?;
    let _runtime = rt.enter();
    Ok(Some((UnixListener::from_std(listener)?, lock)))
}

/// Answers at `path` until the app quits: `serve` has each connection, on
/// the hub's runtime. False if another process answers there, unless this
/// waits for it to end (`wait`).
pub(crate) fn answer(rt: &Handle, path: &Path, wait: bool, serve: impl Fn(UnixStream) + Send + 'static) -> io::Result<bool> {
    let Some((listener, lock)) = listen(rt, path, wait)? else { return Ok(false) };
    tracing::info!("Rex answers at {}", path.display());
    let path = path.to_owned();
    // (Dropped in this order when the runtime ends. The other client can
    // start once the role has gone too, and by then nobody answers here.)
    let open = (listener, lock, one_client::role());
    rt.spawn(async move {
        let open = open;
        loop {
            match open.0.accept().await {
                Ok((stream, _)) => serve(stream),
                Err(e) => {
                    tracing::warn!("{}: {e}", path.display());
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                }
            }
        }
    });
    Ok(true)
}

/// The names for a Preferences window opened from here. None: the
/// desktop's ordinary ones, which the standalone client uses for as long
/// as it answers there (`answers`). The OTalk one's window has settings of
/// its own, so it keeps that client's names.
fn windows(answers: bool) -> Option<&'static Path> {
    scope().filter(|_| profile().is_some() || !answers)
}

/// The names for an Agent Screens window opened from here. None: the
/// desktop's ordinary ones, so that the window goes on with the client
/// that runs after this one.
pub(crate) fn viewers() -> Option<&'static Path> {
    scope().filter(|_| !serving())
}

/// The management service and its Preferences windows share an identifier.
/// Other panels (Keyboard, Sound, Notifications) still open on the desktop.
pub(crate) fn preferences(panel: &str, tab: Option<&str>) -> Result<(), String> {
    let program = olo_xdg::find_program("olo-preferences").ok_or("Couldn’t find Preferences.")?;
    let destination = Profile::for_endpoint(windows(manage::answers_desktop()), &olo_rex_manage::socket_path());
    let mut argv = vec![program.into_os_string()];
    argv.extend(destination.preferences_args(panel, tab).into_iter().map(std::ffi::OsString::from));
    olo_xdg::open::spawn(&argv).map_err(|e| e.to_string())
}

pub(crate) fn open_settings(target: &str) {
    if !open_own_settings(target) {
        olo_kit::app_menu::open_settings(target);
    }
}

/// False where the desktop's ordinary window is this client's.
fn open_own_settings(target: &str) -> bool {
    if windows(manage::answers_desktop()).is_none() {
        return false;
    }
    let target = target.to_owned();
    olo_kit::app_kit::pool::run(move || {
        let (panel, tab) = target.split_once('/').map_or((target.as_str(), None), |(p, t)| (p, Some(t)));
        if let Err(why) = preferences(panel, tab) {
            tracing::warn!("Couldn’t open Rex preferences. {why}");
        }
    })
    .detach();
    true
}

/// What a release from before the desktop's settings had Rex's hosts left
/// in the standalone client's file: its hosts, permissions and notices, and
/// how it types. That client carries them into the desktop's settings as
/// it starts (`shared::adopt`). This one does too, for a person who never
/// starts the other. The file says when it is done.
fn carry_over(desktop: RexSettings) -> RexSettings {
    let path = olo_xdg::config_dir().join("rex.json");
    let Some(text) = (client() == Some(Client::Otalk)).then(|| std::fs::read_to_string(&path).ok()).flatten() else { return desktop };
    if serde_json::from_str::<Settings>(&text).is_err() {
        return desktop;
    }
    let mut native = Settings::read(Some(&text));
    if native.before_preferences.is_none() && native.carried_typing_to_preferences {
        return desktop;
    }
    let mut rex = shared::adopt(&mut native, desktop);
    let typing = |r: &RexSettings| (r.show_typing_at_once, r.typing_helper, r.keep_going_says.clone());
    if !std::mem::replace(&mut native.carried_typing_to_preferences, true) && typing(&rex) == typing(&RexSettings::default()) {
        let take = move |r: &mut RexSettings, n: &Settings| (r.show_typing_at_once, r.typing_helper, r.keep_going_says) = (n.type_ahead, n.host_helper, n.keep_going_message.clone());
        take(&mut rex, &native);
        let native = native.clone();
        olo_kit::settings::update(move |desktop| take(&mut desktop.rex, &native));
    }
    olo_kit::store::save(path, &native);
    rex
}

/// These paths belong only in shells created on this computer.
pub(crate) fn local_launcher() -> Option<(&'static str, &'static str)> {
    static EXE: OnceLock<Option<PathBuf>> = OnceLock::new();
    let root = profile()?.parent()?.parent()?.to_str()?;
    let program = EXE.get_or_init(|| std::env::current_exe().ok()).as_ref()?.to_str()?;
    Some((program, root))
}

//! The OTalk client has its own profile and runs in its own process.

use std::path::{Path, PathBuf};
use std::sync::{
    OnceLock,
    atomic::{AtomicU64, Ordering},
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

use crate::{SavedAppState, Settings, manage, otalk, settings, shared, ui};
use olo_deskbar_item::{Appearance, DeskbarItem, Placement};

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

pub(crate) fn refresh_launcher(launcher: settings::otalk::Launcher) {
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
    /// The user can put this OTalk app in Keyboard's list of terminals.
    pub fn terminal_keys() -> bool {
        TERMINAL_KEYS.load(Ordering::Acquire) & 1 != 0
    }

    pub fn show_window() -> bool {
        personal() || settings::otalk::current().launcher().show_window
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
            shared::apply(&desktop.rex, &mut settings);
            if settings.carried_look_to_preferences {
                shared::take_look(&desktop.rex.look, &mut settings);
            }
        }
        settings::otalk::initialize(dir, &settings)?;
        settings::otalk::follow_title_size(title_size);
        ui::load_quick_terminal(dir)?;
        settings::otalk::current().apply_to(&mut settings);
        Ok(Self(settings, terminal_apps))
    }

    pub fn start(self, saved: &mut Vec<String>) {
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
        let state = saved.iter().position(|s| s.starts_with(HANDOFF)).and_then(|i| {
            let row = saved.remove(i);
            serde_json::from_str::<SavedAppState>(&row[HANDOFF.len()..]).ok()
        });
        if !personal() {
            crate::restore_connections(state.as_ref());
        }
        olo_screen_pane::screens::clear_controlled_by_me();
        // The kit sets the real application ID between prepare and start.
        apply_terminal_keys(&self.1);
        ui::init_app(self.0, None, vec![]);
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
        if !windows.is_empty()
            && let Some(record) = crate::save_connections(vec![])
        {
            windows.push(format!("{HANDOFF}{record}"));
        }
        windows
    }

    pub fn message(message: Box<dyn Any + Send>) {
        if let Some(req) = message.downcast_ref::<ui::OpenHostOnApp>() {
            ui::open_host_on_app(&req.host_key, req.tab);
        } else if let Some(target) = message.downcast_ref::<otalk::Focus>() {
            target.show();
        } else if let Some(asked) = message.downcast_ref::<manage::Asked>()
            && let Some(hub) = ui::app_hub()
        {
            asked.go(&hub);
        }
    }

    pub fn shutdown() {
        ui::shutdown_app();
    }
}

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

const HANDOFF: &str = "rex-host-v1:";

/// The standalone client may already be serving Tracker, Preferences
/// and Agent Screens. Give this instance its own endpoints in the same
/// protected runtime directory.
pub(crate) fn endpoint(path: PathBuf) -> PathBuf {
    olo_rex_manage::Profile::for_endpoint(profile(), &path).endpoint(&path)
}

/// The management service and its Preferences windows share an identifier.
/// Other panels (Keyboard, Sound, Notifications) still open on the desktop.
pub(crate) fn preferences(panel: &str, tab: Option<&str>) -> Result<(), String> {
    let program = olo_xdg::find_program("olo-preferences").ok_or("Couldn’t find Preferences.")?;
    let destination = olo_rex_manage::Profile::for_endpoint(profile(), &olo_rex_manage::socket_path());
    let mut argv = vec![program.into_os_string()];
    argv.extend(destination.preferences_args(panel, tab).into_iter().map(std::ffi::OsString::from));
    olo_xdg::open::spawn(&argv).map_err(|e| e.to_string())
}

pub(crate) fn open_settings(target: &str) {
    if profile().is_none() {
        return olo_kit::app_menu::open_settings(target);
    }
    let target = target.to_owned();
    olo_kit::app_kit::pool::run(move || {
        let (panel, tab) = target.split_once('/').map_or((target.as_str(), None), |(p, t)| (p, Some(t)));
        if let Err(why) = preferences(panel, tab) {
            tracing::warn!("Couldn’t open Rex preferences. {why}");
        }
    })
    .detach();
}

/// These paths belong only in shells created on this computer.
pub(crate) fn local_launcher() -> Option<(&'static str, &'static str)> {
    static EXE: OnceLock<Option<PathBuf>> = OnceLock::new();
    let root = profile()?.parent()?.parent()?.to_str()?;
    let program = EXE.get_or_init(|| std::env::current_exe().ok()).as_ref()?.to_str()?;
    Some((program, root))
}

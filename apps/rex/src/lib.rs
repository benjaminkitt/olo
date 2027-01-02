//! Rex workspaces, connections and desktop services shared by both clients.

// (The Host and Rex Server pages are drawn by the crate both this app and
// its pane in Preferences build with; under their old names here.)
use olo_rex_panels::{host_panel, server_panel};

#[cfg(test)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;
#[cfg(test)]
#[path = "../../../tools/dev/test_isolated.rs"]
mod test_isolated;

mod account;
mod activity_marks;
mod activity_screens;
mod activity_watch;
mod agent;
mod alternate;
pub mod app_ssh;
mod asks;
mod attach;
mod attention;
mod audio;
mod backup;
mod bridge;
mod bridge_run;
mod carry;
mod files_sock;
mod forwards;
mod git;
mod host;
mod host_screens;
mod hub;
mod keymap;
mod link;
mod manage;
mod moving;
pub mod one_client;
mod otalk;
mod otalk_delivery;
mod otalk_tabs;
mod overlays;
mod panels;
mod pool;
pub mod program_ui;
mod screens_sock;
mod server;
mod settings;
mod setup;
mod shared;
mod subagents;
mod tailscale;
mod transcript_view;
mod ui;
mod vault;
mod went;
mod workspace;

use std::path::Path;

// (The terminal as it is drawn and typed into is `olo-rex-term`'s, shared with Olo Agent
// Armada: here under the names its modules had as this app's own.)
use olo_kit::instance::{self, Launch};
use olo_rex_manage::open::Request;
use olo_rex_term::{copy_mode, frame, links, predict, terminal_pane, themes};

use crate::{
    settings::Settings,
    ui::{APP_ID, LaunchTarget, SavedAppState, SavedWorkspaceState},
};

#[derive(Default)]
struct CliArgs {
    new_window: bool,
    show: bool,
    quick_terminal: bool,
    open_settings: bool,
    open_hosts: bool,
    open_diagnostics: bool,
    open_qr: bool,
    dir: Option<String>,
    session: Option<(String, String)>,
    focus_host: Option<String>,
    focus_block: Option<(String, String, String)>,
}

impl CliArgs {
    /// What they ask to see, in the order [`follow_launch`] has. None: the
    /// person opened this client and asked for nothing else.
    fn place(&self) -> Option<Request> {
        let link = |link: &str| Some(Request::Link(link.to_owned()));
        if let Some((host, session, block)) = self.focus_block.clone() {
            Some(Request::Pane { host, session, block })
        } else if let Some(host) = self.focus_host.clone() {
            Some(Request::Host { host })
        } else if let Some((host, session)) = self.session.clone() {
            Some(Request::Session { host, session })
        } else if self.show {
            Some(Request::Client)
        } else if self.quick_terminal {
            Some(Request::QuickTerminal)
        } else if self.open_settings || self.open_hosts {
            link("rex://settings")
        } else if self.open_diagnostics {
            link("rex://diagnostics")
        } else if self.open_qr {
            link("rex://pairing")
        } else {
            self.dir.as_ref().map(|dir| Request::Folder(dir.into()))
        }
    }
}

/// `cwd` is where the launch came from. A client that is running already
/// has a working directory of its own.
fn parse_args(args: &[String], cwd: Option<&Path>) -> CliArgs {
    let folder = |dir: &str| {
        let dir = cwd.unwrap_or(Path::new("")).join(dir);
        std::path::absolute(&dir).unwrap_or(dir).to_string_lossy().into_owned()
    };
    let mut out = CliArgs::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--new-window" => out.new_window = true,
            "--show" => out.show = true,
            "--quick-terminal" => out.quick_terminal = true,
            "--settings" => out.open_settings = true,
            "--hosts" => out.open_hosts = true,
            "--diagnostics" => out.open_diagnostics = true,
            "--qr" => out.open_qr = true,
            "--dir" | "-d" => {
                if let Some(v) = args.get(i + 1) {
                    out.dir = Some(folder(v));
                    i += 1;
                }
            }
            "--session" => {
                if let (Some(h), Some(s)) = (args.get(i + 1), args.get(i + 2)) {
                    out.session = Some((h.clone(), s.clone()));
                    i += 2;
                }
            }
            "--focus-host" => {
                if let Some(h) = args.get(i + 1) {
                    out.focus_host = Some(h.clone());
                    i += 1;
                }
            }
            "--focus-block" => {
                if let (Some(h), Some(s), Some(b)) = (args.get(i + 1), args.get(i + 2), args.get(i + 3)) {
                    out.focus_block = Some((h.clone(), s.clone(), b.clone()));
                    i += 3;
                }
            }
            other if !other.starts_with('-') && out.dir.is_none() => {
                out.dir = Some(folder(other)).filter(|dir| Path::new(dir).is_dir());
            }
            _ => {}
        }
        i += 1;
    }
    out
}

/// Do what a launch asks. One that started this client has a workspace
/// open already.
fn follow_launch(asked: CliArgs, launch: LaunchTarget) {
    let running = launch == LaunchTarget::Existing;
    if let Some((h, s, b)) = asked.focus_block {
        ui::focus_block_from_cli(h, s, b, launch);
    } else if let Some(host) = asked.focus_host {
        ui::RexWindow::show_host(&host, launch);
    } else if let Some((h, s)) = asked.session {
        ui::select_session_from_cli(h, s, launch);
    } else if asked.show && running {
        // (Another program's way here. A plain launch opens another
        // window.)
        ui::RexWindow::come_forward();
    } else if asked.quick_terminal {
        ui::toggle_quick_terminal();
    } else if asked.open_settings {
        ui::open_settings_from_cli();
    } else if asked.open_hosts {
        ui::open_section_from_cli("hosts");
    } else if asked.open_diagnostics {
        ui::open_section_from_cli("diagnostics");
    } else if asked.open_qr {
        ui::open_section_from_cli("remote-access");
    } else if asked.new_window && running {
        ui::open_workspace_window(None);
    } else if let Some(dir) = asked.dir {
        ui::create_session_from_cli(dir, launch);
    } else if running {
        ui::open_workspace_window(None);
    }
}

pub use alternate::{HostedRex, NewWorkspace, ShowWorkspace};
pub use hub::program_panels::ProgramOrigin;
pub use keymap::{CommandBrowser, CommandPage, WorkspaceKey, command_report, set_command_browser, set_workspace_keys};
pub use ui::automation;
pub use ui::menu_provider::{MenuEntry, MenuRole, WorkspaceMenu};
pub use ui::navigation_rail;
pub use ui::preferences::bridge as preferences;
pub use ui::status_parts::StatusParts;
pub use ui::vault_controls;
pub use ui::{PaneControl, PaneHeader, PinnedWorkspace, TerminalLayout, TerminalSheet, TerminalSurface, WorkspaceArea, toggle_quick_terminal};

/// `windows` are those that come back with what is restored.
fn restore_connections(restored: Option<&SavedAppState>, windows: &[SavedWorkspaceState]) {
    // (Not connected to as Rex starts: what the person let go of before an
    // upgrade. A host that a move has stopped isn't connected to either,
    // but the hub shows why and brings it back if the move is undone.)
    let mut let_go = restored.map(|a| a.let_go.clone()).unwrap_or_default();
    let_go.retain(|host| moving::held(host).is_none());
    hub::set_let_go(let_go);
    // (v2027.01.01 and earlier don't say which hosts were connected. The
    // sessions that the windows show tell of some.)
    let connected = restored.and_then(|a| a.connected.clone());
    hub::set_were_connected(connected.unwrap_or_else(|| windows.iter().filter(|w| w.active_session.is_some()).map(|w| w.active_host.clone()).collect()));
    hub::set_helps(restored.map(|a| a.help.clone()).unwrap_or_default());
    hub::set_saved_forwards(restored.map(|a| a.forwards.clone()).unwrap_or_default());
    hub::listeners::restore(restored.map(|a| a.listeners.clone()).unwrap_or_default());
    hub::set_saved_host_screens(restored.map(|a| a.cached_host_screens.clone()).unwrap_or_default());
}

fn save_connections(workspaces: Vec<SavedWorkspaceState>) -> Option<String> {
    // (The hub taken from the app's lock before its own is.)
    let (connected, forwards, cached_host_screens, listeners) =
        ui::app_hub().map(|hub| (hub.saved_connected(), hub.saved_forwards(), hub.saved_host_screens(), hub.saved_listeners())).unwrap_or_default();
    serde_json::to_string(&SavedAppState { workspaces, let_go: hub::let_go(), connected: Some(connected), help: hub::helps(), forwards, cached_host_screens, listeners }).ok()
}

/// Launch the standalone Rex client.
pub fn run() {
    // (To stderr, as every Olo program logs: its own set-up wrote to
    // stdout, which goes nowhere for a program Deskbar starts.)
    olo_kit::log_to_stderr();

    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    if one_client::forward(APP_ID, &raw_args) {
        return;
    }
    let cli = parse_args(&raw_args, std::env::current_dir().ok().as_deref());
    let _only = match one_client::standalone(&raw_args, cli.place()) {
        Ok(only) => only,
        Err(other) => {
            if let Err(why) = other.finish() {
                tracing::error!("{why}");
                std::process::exit(1);
            }
            return;
        }
    };
    // Clear any desktop Agent Screen `.control` leases left behind by our own
    // PID across an in-place upgrade `exec` so agents are never locked out (Astra #5).
    olo_screen_pane::screens::clear_controlled_by_me();

    let restored_raw = olo_kit::restored_state();
    let fresh = restored_raw.is_none() && !one_client::again();
    // (What this client had when it last ended for the other one.)
    let mut kept = if fresh { one_client::windows() } else { Vec::new() };
    let reopens = !kept.is_empty();
    let restored: Option<SavedAppState> = match &restored_raw {
        Some(state) => serde_json::from_str(state).ok(),
        None => alternate::take_record(&mut kept),
    };
    let mut workspaces = restored.as_ref().map(|a| a.workspaces.clone()).unwrap_or_default();
    workspaces.extend(kept.iter().filter_map(|window| serde_json::from_str::<SavedWorkspaceState>(window).ok()));
    restore_connections(restored.as_ref(), &workspaces);

    // Register multi-window in-place upgrade hook so windows & sessions survive Olo upgrades!
    olo_kit::on_upgrade(|per_window| {
        let workspaces: Vec<SavedWorkspaceState> = per_window.into_iter().filter_map(|s| serde_json::from_str::<SavedWorkspaceState>(&s).ok()).collect();
        save_connections(workspaces)
    });

    let mut settings = Settings::load();
    // The hosts, what each may do here and the notices are the desktop's
    // (Preferences ▸ Rex): read before anything is connected. The first
    // time, what Rex's own file held of them is carried over; the
    // settings are told on a thread of their own, and this start goes by
    // the same merged values meanwhile.
    if let Some(desktop) = olo_kit_base::settings::current() {
        let rex = shared::adopt(&mut settings, desktop.rex);
        shared::apply(&rex, &mut settings);
        // (How its windows look, where that has been carried there: its
        // first window opens as the pane's Appearance says, changed or
        // not while the app wasn't running.)
        if settings.carried_look_to_preferences {
            shared::take_look(&rex.look, &mut settings);
        }
        settings.save();
    }

    alternate::starts(!fresh);
    ui::restore_quick_terminal();
    olo_kit::run(APP_ID, move |app_cx| {
        instance::listen(APP_ID, olo_kit::proxy());

        olo_kit::message_handler(app_cx, |msg, _| {
            let msg = match msg.downcast::<NewWorkspace>() {
                Ok(request) => return ui::open_requested(*request),
                Err(msg) => msg,
            };
            // (The kit has taken the launch, or it wouldn't be here: not
            // asked again. Asked a second time it could be told "no"
            // after the launcher had been told "yes", and the launch
            // went nowhere: a second `olo-rex --hosts`, the palette's
            // jump to a pane.)
            if let Some(req) = msg.downcast_ref::<ui::OpenHostOnApp>() {
                ui::open_host_on_app(&req.host_key, req.tab);
            } else if let Some(asked) = msg.downcast_ref::<manage::Asked>() {
                // (What the manage socket was asked: done here, as a
                // window's button does it.)
                if let Some(hub) = ui::app_hub() {
                    asked.go(&hub);
                }
            } else if let Some(launch) = msg.downcast_ref::<Launch>() {
                follow_launch(parse_args(&launch.args, launch.cwd.as_deref()), LaunchTarget::Existing);
            }
        });

        ui::init_app(settings.clone());
        // And followed from then on: a host added or removed in
        // Preferences appears or goes at once, a permission withdrawn
        // stops the next request.
        olo_kit_base::settings::watch(|s| ui::follow_desktop_settings(&s.rex));

        if workspaces.is_empty() {
            ui::open_workspace_window(None);
        }
        for ws in workspaces {
            ui::open_workspace_window(Some(ws));
        }
        if reopens {
            one_client::windows_are_open();
        }

        // (An upgraded client is given the arguments it was first started
        // with. Its windows come back where they were, and a folder it
        // opened then isn't opened again.)
        if fresh {
            follow_launch(cli, LaunchTarget::Opening);
        }
        if let Ok(mode) = std::env::var("OLO_REX_DEMO_RUN")
            && !mode.trim().is_empty()
        {
            ui::open_demo_run_approve(mode.trim());
        }
        if let Ok(mode) = std::env::var("OLO_REX_DEMO_ACTIVITY")
            && !mode.trim().is_empty()
        {
            ui::open_demo_activity(mode.trim());
        }
    });
}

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

// (The terminal as it is drawn and typed into is `olo-rex-term`'s, shared with Olo Agent
// Armada: here under the names its modules had as this app's own.)
use olo_kit::instance::{self, Launch};
use olo_rex_term::{copy_mode, frame, links, predict, terminal_pane, themes};

use crate::{
    settings::Settings,
    ui::{APP_ID, SavedAppState, SavedWorkspaceState},
};

struct CliArgs {
    new_window: bool,
    open_settings: bool,
    open_hosts: bool,
    open_diagnostics: bool,
    open_qr: bool,
    dir: Option<String>,
    session: Option<(String, String)>,
    focus_host: Option<String>,
    focus_block: Option<(String, String, String)>,
}

fn parse_args(args: &[String]) -> CliArgs {
    let mut out = CliArgs { new_window: false, open_settings: false, open_hosts: false, open_diagnostics: false, open_qr: false, dir: None, session: None, focus_host: None, focus_block: None };
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--new-window" => out.new_window = true,
            "--settings" => out.open_settings = true,
            "--hosts" => out.open_hosts = true,
            "--diagnostics" => out.open_diagnostics = true,
            "--qr" => out.open_qr = true,
            "--dir" | "-d" => {
                if let Some(v) = args.get(i + 1) {
                    out.dir = Some(v.clone());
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
                if std::path::Path::new(other).is_dir() {
                    out.dir = Some(other.to_owned());
                }
            }
            _ => {}
        }
        i += 1;
    }
    out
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

fn restore_connections(restored: Option<&SavedAppState>) {
    // (Not connected to as Rex starts: what the person let go of before an
    // upgrade, and the source of a move Rex closed in the middle of: its
    // Rex would start again there, mid-move.)
    let mut let_go = restored.map(|a| a.let_go.clone()).unwrap_or_default();
    for held in moving::held_hosts() {
        if !let_go.contains(&held) {
            let_go.push(held);
        }
    }
    hub::set_let_go(let_go);
    hub::set_helps(restored.map(|a| a.help.clone()).unwrap_or_default());
    hub::set_saved_forwards(restored.map(|a| a.forwards.clone()).unwrap_or_default());
    hub::listeners::restore(restored.map(|a| a.listeners.clone()).unwrap_or_default());
    hub::set_saved_host_screens(restored.map(|a| a.cached_host_screens.clone()).unwrap_or_default());
}

fn save_connections(workspaces: Vec<SavedWorkspaceState>) -> Option<String> {
    // (The hub taken from the app's lock before its own is.)
    let (forwards, cached_host_screens, listeners) = ui::app_hub().map(|hub| (hub.saved_forwards(), hub.saved_host_screens(), hub.saved_listeners())).unwrap_or_default();
    let let_go = hub::let_go();
    let help = hub::helps();
    if workspaces.is_empty() && let_go.is_empty() && help.is_empty() && forwards.is_empty() && cached_host_screens.is_empty() && listeners.is_empty() {
        None
    } else {
        serde_json::to_string(&SavedAppState { workspaces, let_go, help, forwards, cached_host_screens, listeners }).ok()
    }
}

/// Launch the standalone Rex client.
pub fn run() {
    // (To stderr, as every Olo program logs: its own set-up wrote to
    // stdout, which goes nowhere for a program Deskbar starts.)
    olo_kit::log_to_stderr();

    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    if instance::forward(APP_ID, &raw_args) {
        return;
    }
    // Clear any desktop Agent Screen `.control` leases left behind by our own
    // PID across an in-place upgrade `exec` so agents are never locked out (Astra #5).
    olo_screen_pane::screens::clear_controlled_by_me();

    let cli = parse_args(&raw_args);
    let restored_raw = olo_kit::restored_state();
    let restored: Option<SavedAppState> = restored_raw.as_deref().and_then(|s| serde_json::from_str::<SavedAppState>(s).ok());
    restore_connections(restored.as_ref());
    let restored_workspaces: Vec<SavedWorkspaceState> = restored.map(|a| a.workspaces).unwrap_or_default();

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

    // (Its window's thread at the shell's tier, as Terminal's is: a key's
    // echo is drawn there. Its I/O threads raise themselves: hub.rs.)
    olo_system::priority::raise_self_patiently(olo_protocol::performance::SHELL_NICE);
    olo_kit::run(APP_ID, move |app_cx| {
        instance::listen(APP_ID, olo_kit::proxy());

        olo_kit::message_handler(app_cx, |msg, _| {
            // (The kit has taken the launch, or it wouldn't be here: not
            // asked again. Asked a second time it could be told "no"
            // after the launcher had been told "yes", and the launch
            // went nowhere: a second `olo-rex --hosts`, the palette's
            // jump to a pane.)
            if let Some(req) = msg.downcast_ref::<ui::OpenHostOnApp>() {
                ui::open_host_on_app(&req.host_key, req.tab);
            } else if let Some(target) = msg.downcast_ref::<otalk::Focus>() {
                target.show();
            } else if let Some(asked) = msg.downcast_ref::<manage::Asked>() {
                // (What the manage socket was asked: done here, as a
                // window's button does it.)
                if let Some(hub) = ui::app_hub() {
                    asked.go(&hub);
                }
            } else if let Some(launch) = msg.downcast_ref::<Launch>() {
                let req = parse_args(&launch.args);
                if let Some((h, s, b)) = req.focus_block {
                    ui::focus_block_from_cli(h, s, b);
                } else if let Some(host) = req.focus_host {
                    ui::show_target(attention::Target::Host(host), None);
                } else if let Some((h, s)) = req.session {
                    ui::select_session_from_cli(h, s, ui::LaunchTarget::Existing);
                } else if req.open_settings {
                    ui::open_settings_from_cli();
                } else if req.open_hosts {
                    ui::open_section_from_cli("hosts");
                } else if req.open_diagnostics {
                    ui::open_section_from_cli("diagnostics");
                } else if req.open_qr {
                    ui::open_section_from_cli("remote-access");
                } else if req.new_window {
                    ui::open_workspace_window(None);
                } else if let Some(dir) = req.dir {
                    ui::create_session_from_cli(dir);
                } else {
                    ui::open_workspace_window(None);
                }
            }
        });

        ui::init_app(settings.clone(), cli.dir.clone(), restored_workspaces.clone());
        // And followed from then on: a host added or removed in
        // Preferences appears or goes at once, a permission withdrawn
        // stops the next request.
        olo_kit_base::settings::watch(|s| ui::follow_desktop_settings(&s.rex));

        if !restored_workspaces.is_empty() {
            for ws in restored_workspaces {
                ui::open_workspace_window(Some(ws));
            }
        } else {
            ui::open_workspace_window(None);
        }
        // (A move Rex closed in the middle of, shown again: gone on, or
        // gone back from.)
        if moving::resume_unfinished() {
            olo_kit::app_menu::open_settings("rex/move");
        }

        if let Some((h, s, b)) = cli.focus_block {
            ui::focus_block_from_cli(h, s, b);
        } else if let Some(host) = cli.focus_host {
            ui::show_target(attention::Target::Host(host), None);
        } else if let Some((h, s)) = cli.session {
            ui::select_session_from_cli(h, s, ui::LaunchTarget::Opening);
        }
        if cli.open_settings {
            ui::open_settings_from_cli();
        }
        if cli.open_hosts {
            ui::open_section_from_cli("hosts");
        }
        if cli.open_diagnostics {
            ui::open_section_from_cli("diagnostics");
        }
        if cli.open_qr {
            ui::open_section_from_cli("remote-access");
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
    ui::shutdown_app();
}

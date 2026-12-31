//! Top-level Update bar always visible in the main window whenever the connected host has
//! a piece behind this app's release `X` (Daemon, Token Manager, Agent Screens, Helper, Skills)
//! or when the desktop's session `Heard` file reports a newer Olo release `Y > X`.
//!
//! Hidden when disconnected or when every installed piece is current. Placed directly under
//! the menu bar in normal windows, and in the menu bar's right side on short tiles (below
//! [`crate::settings_notice::ROW_UNDER`]) so horizontal thirds lose zero vertical height.

use std::path::{Path, PathBuf};

use olo_armada_proto::{
    DaemonStatus, PieceSyncState,
    release::{compare_release_tags, format_release_name},
};
use olo_kit::{
    Bounds, Cx, Element, InteractiveElement as _, IntoElement, ParentElement as _, Size, Styled as _, canvas, div, fill, metrics as m, point, px, style, theme,
    widgets::{Button, StringView, WARNING_AMBER},
};
use olo_pool_ui::remote::PoolStands;

use crate::{ArmadaApp, Msg, settings_notice};

/// Height of the full-width top-level Update strip under the menu bar.
pub const UPDATE_BAR_HEIGHT: f32 = m::CONTROL_HEIGHT + 8.0;

const DOT_WIDTH: f32 = 8.0;

/// What pressing the Update bar's button does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpdateAction {
    /// Opens Set Up Again… (`HostSetupWizard::open_for`) for the connected host.
    OpenSetupWizard,
    /// Switches to the Agent Screens tab and starts updating Agent Screens (`--tag X --no-chrome`).
    UpdateAgentScreens,
    /// Switches to the Agent Screens tab to view running screens holding the update (never reloads them).
    ShowScreensTab,
    /// Updates the host's Token Manager in place, as Providers does. `rest`: the bar named
    /// pieces the daemon updates by itself (Agent Screens, Skills) too, and nothing is
    /// updating or holding them, so it is asked to try those again.
    UpdateTokenManager { rest: bool },
    /// Retries daemon-side host sync (for example Skills).
    RetryHostSync,
    /// Opens About Olo's Software Update (`olo-preferences about`) on an Olo desktop.
    OpenAboutOlo,
}

/// What became of a Token Manager update asked for over this connection, in the Update bar
/// or in Providers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PoolUpdate<'a> {
    #[default]
    NotAsked,
    /// Being put there, or put there and being asked how it stands.
    Running,
    /// Why it couldn't be, in words.
    Failed(&'a str),
    /// The program there says it is this app's, whatever the daemon last said of it.
    Done,
    /// It ended well, and the program there is still behind, or couldn't be asked.
    StillBehind,
}

/// Visual tone of the Update bar (neutral BeOS chrome + single semantic accent).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpdateTone {
    /// Ready to update (neutral accent blue).
    Ready,
    /// Waiting on running screens or failed/out-of-date warning (true amber).
    Warning,
    /// Desktop release notice or in-progress background update (neutral accent blue).
    Info,
}

/// Computed state of the main-window Update bar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostUpdateBanner {
    /// Concise single-line label shown in the bar.
    pub summary: String,
    /// Only an ordinary update offer can give up its summary in the menu bar.
    /// Keep the translated names separately so versions and instructions go first.
    components: Option<String>,
    /// Full tooltip / detail shown on hover and to accessibility tools.
    pub detail: String,
    /// Label of the action button on the right of the bar, or `None` when informational only.
    pub button_label: Option<String>,
    /// What clicking the button does, or `None` when informational only.
    pub action: Option<UpdateAction>,
    /// Visual tone.
    pub tone: UpdateTone,
    /// Screens holding the Agent Screens update, if any.
    pub held_by: Vec<String>,
}

/// Inputs to [`compute_host_update`], separated from UI state so every boundary is unit-tested.
#[derive(Clone, Debug, Default)]
pub struct UpdateCheck<'a> {
    pub connected: bool,
    pub status: Option<&'a DaemonStatus>,
    pub daemon_behind: bool,
    pub person_on_command_line: bool,
    pub pool_stands: Option<&'a PoolStands>,
    pub pool_carried: bool,
    /// This app can update the host's Token Manager without Set Up Again….
    pub pool_updates_here: bool,
    /// The older host's installed helper matches its requested release.
    pub matching_helper: bool,
    pub pool_update: PoolUpdate<'a>,
    /// `(installed_version_or_tag, supports_screens_state)` from the Agent Screens tab helper.
    pub screens_helper: Option<(Option<&'a str>, bool)>,
    /// Olo Desktop updates these tools independently of the host daemon.
    pub screens_desktop_managed: bool,
    /// Live screens holding a UI-triggered `screen install`, if any.
    pub screens_held_live: &'a [String],
    pub screen_details: &'a [olo_armada_proto::RemoteScreenInfo],
    pub project: Option<&'a str>,
    /// Human-readable release name of this desktop app (`v2026.12.10.3`), or `None` in dev builds.
    pub app_release: Option<&'a str>,
    /// A standalone Linux AppImage updates separately from Olo Desktop.
    pub appimage: bool,
    /// Whether this Olo desktop has a session `Heard` file (false on standalone desktops).
    pub has_heard_file: bool,
    /// Newer Olo release tag `Y` read from the Olo session's `Heard` file, or `None`.
    pub desktop_newer: Option<&'a str>,
}

/// Pure decision function for the main-window Update bar.
pub fn compute_host_update(check: &UpdateCheck<'_>) -> Option<HostUpdateBanner> {
    if !check.connected {
        return None;
    }

    let status = check.status;
    let host_pieces = status.and_then(|s| s.host_pieces.as_ref());
    let daemon_rel_owned = status.and_then(|s| format_release_name(s.release_tag.as_deref(), s.release_version.as_deref()));
    let daemon_rel = daemon_rel_owned.as_deref();
    let app_rel = check.app_release.map(str::trim).filter(|s| !s.is_empty());

    // Never offer to downgrade a host whose daemon is a newer Olo release than this app.
    // Say so once; offer Software Update… only where this desktop has a Heard file.
    if let (Some(host_r), Some(app_r)) = (daemon_rel, app_rel)
        && compare_release_tags(host_r, app_r) == std::cmp::Ordering::Greater
    {
        let summary = olo_kit::tr!("This host runs Olo {}, newer than this app ({})", host_r, app_r);
        let detail = if check.appimage {
            format!("{summary}\n{}", olo_kit::words::tr("Download the latest Olo Agent Armada AppImage from GitHub Releases."))
        } else {
            olo_kit::tr!("This host runs Olo {}, newer than this app ({}). Update this computer before updating this host.", host_r, app_r)
        };
        let (button_label, action) = if check.has_heard_file || check.desktop_newer.is_some() {
            (Some(olo_kit::words::tr("Software Update…").to_owned()), Some(UpdateAction::OpenAboutOlo))
        } else {
            (None, None)
        };
        return Some(HostUpdateBanner {
            components: None,
            summary,
            detail,
            button_label,
            action,
            tone: UpdateTone::Info,
            held_by: Vec::new(),
        });
    }

    let mut pieces = Vec::new();
    let mut names = Vec::new();
    let mut add_piece = |name: &'static str, from: Option<&str>, to: Option<&str>| {
        let label = olo_kit::words::tr(name);
        names.push(label);
        pieces.push(format_piece(label, from, to));
    };
    let mut needs_wizard = false;
    let mut skills_only_behind = false;
    let mut held_by: Vec<String> = Vec::new();
    let mut screens_updating = false;
    let mut failed_reason: Option<String> = None;
    let mut warn = check.person_on_command_line;

    // 1. Daemon: behind when older by release tag, or by hash when either side is a dev build.
    let daemon_behind_eff = match (daemon_rel, app_rel) {
        (Some(h), Some(a)) => check.person_on_command_line || compare_release_tags(h, a) == std::cmp::Ordering::Less,
        _ => check.daemon_behind || check.person_on_command_line,
    };
    if daemon_behind_eff {
        needs_wizard = true;
        add_piece("Daemon", daemon_rel, app_rel);
    }

    let target_for_host = app_rel.or(daemon_rel);
    // Agent Screens follow the host's daemon (or the app's release when the daemon itself is
    // being upgraded along with it). Never compare against `app_release` alone when the daemon
    // is already current.
    let screens_target = if daemon_behind_eff { app_rel.or(daemon_rel) } else { daemon_rel };

    // 2. Agent Screens
    let mut screens_behind = false;
    let mut screens_from: Option<String> = None;
    if let Some(hp) = host_pieces {
        if hp.screens.installed && !check.screens_desktop_managed {
            screens_from = hp.screens.release.clone();
            let screens_is_newer = olo_armada_proto::release::release_ordering(
                screens_from.as_deref(), hp.screens.version.as_deref(), daemon_rel, None,
            ) == Some(std::cmp::Ordering::Greater);
            match &hp.screens.sync {
                PieceSyncState::Held { screens } => {
                    screens_behind = true;
                    held_by = if hp.can_update_running_screens { check.screens_held_live.to_vec() } else { screens.clone() };
                    warn = true;
                }
                PieceSyncState::NeedsHelper => {
                    screens_behind = true;
                    needs_wizard = true;
                    warn = true;
                }
                PieceSyncState::Failed { reason } => {
                    if !screens_is_newer {
                        screens_behind = true;
                        failed_reason = Some(reason.clone());
                        warn = true;
                    }
                }
                PieceSyncState::Pending { .. } => {
                    if !hp.screens_isolate || !screens_is_newer {
                        screens_behind = true;
                        if !hp.screens_isolate {
                            warn = true;
                        }
                    }
                }
                PieceSyncState::Updating => {
                    screens_behind = true;
                    screens_updating = true;
                }
                PieceSyncState::Current | PieceSyncState::NotInstalled | PieceSyncState::Unknown => {
                    if !screens_is_newer && !hp.screens_isolate {
                        screens_behind = true;
                        warn = true;
                    } else if !screens_is_newer
                        && let Some(d_rel) = daemon_rel
                        && let Some(sc_rel) = hp.screens.release.as_deref()
                        && compare_release_tags(sc_rel, d_rel) == std::cmp::Ordering::Less
                    {
                        screens_behind = true;
                    }
                }
            }
        }
    } else if !check.screens_desktop_managed
        && let Some((ver, has_isolation)) = check.screens_helper
        && !has_isolation
    {
        screens_behind = true;
        warn = true;
        screens_from = ver.and_then(|v| format_release_name(None, Some(v)));
    }
    if screens_behind && !screens_updating && held_by.is_empty() && !check.screens_held_live.is_empty() {
        held_by = check.screens_held_live.to_vec();
        warn = true;
    }
    if screens_behind {
        add_piece("Agent Screens", screens_from.as_deref(), screens_target.or(target_for_host));
    }

    // 3. Token Manager: never mark a pool newer than the target release as behind.
    let mut pool_behind = false;
    let mut pool_from: Option<String> = None;
    if let Some(hp) = host_pieces
        && hp.pool.installed
    {
        pool_from = hp.pool.release.clone();
        let order = pool_from.as_deref().zip(target_for_host).map(|(from, to)| compare_release_tags(from, to));
        pool_behind = match &hp.pool.sync {
            PieceSyncState::Pending { .. } | PieceSyncState::Failed { .. } => order.is_none_or(|order| order.is_lt()),
            PieceSyncState::Current => {
                let updating_to_dev = daemon_behind_eff && app_rel.is_none();
                let same_pool = check.pool_stands.filter(|probe| probe.release.as_deref() == pool_from.as_deref());
                let use_build_id = updating_to_dev || (order.is_none() && (app_rel.is_none() || pool_from.is_none()));
                check.pool_carried && (order.is_some_and(|order| order.is_lt()) || use_build_id && same_pool.is_some_and(|probe| probe.behind_for(true, app_rel)))
            }
            _ => check.pool_stands.is_some_and(|pool| pool.behind_for(check.pool_carried, app_rel)),
        };
    } else if let Some(ps) = check.pool_stands
        && ps.behind_for(check.pool_carried, app_rel)
    {
        pool_behind = true;
        pool_from = ps.release.clone();
    }
    // A pending daemon report can outlive the service it describes. A probe
    // can rule out Update. Install and Start belong in Providers.
    if pool_behind && let Some(probe) = check.pool_stands {
        pool_behind = probe.running && probe.link.is_some() && probe.behind_for(true, app_rel);
    }
    // (The daemon looks at a new program a moment after it runs.)
    pool_behind &= check.pool_update != PoolUpdate::Done;
    if pool_behind {
        needs_wizard |= !check.pool_updates_here || check.pool_update == PoolUpdate::StillBehind;
        add_piece("Token Manager", pool_from.as_deref(), target_for_host);
    }

    // 4. Host Helper
    if let Some(hp) = host_pieces
        && matches!(hp.helper.sync, PieceSyncState::NeedsHelper)
    {
        let helper_newer = match (hp.helper.release.as_deref(), target_for_host) {
            (Some(h), Some(t)) => compare_release_tags(h, t) == std::cmp::Ordering::Greater,
            _ => false,
        };
        if !helper_newer {
            // A previous daemon only knows the full operator retry. Offer
            // that explicitly if the only stale item is a working helper.
            needs_wizard |= hp.can_refresh_helper || !check.matching_helper || screens_behind || pool_behind;
            if !screens_behind {
                add_piece("Helper", hp.helper.release.as_deref(), target_for_host);
            }
        }
    }

    // 5. Skills
    if let Some(hp) = host_pieces
        && matches!(hp.skills.sync, PieceSyncState::Pending { .. } | PieceSyncState::Failed { .. })
    {
        skills_only_behind = true;
        add_piece("Skills", None, None);
    }

    if !pieces.is_empty() {
        let joined = pieces.join(", ");
        // Token Manager being updated here, or not updated and why.
        let update_pool = |rest| UpdateAction::UpdateTokenManager { rest };
        if !needs_wizard && pool_behind {
            let piece = format_piece(olo_kit::words::tr("Token Manager"), pool_from.as_deref(), target_for_host);
            match check.pool_update {
                PoolUpdate::Running => {
                    let summary = olo_kit::tr!("Updating {}…", piece);
                    return Some(HostUpdateBanner { components: None, detail: summary.clone(), summary, button_label: None, action: None, tone: UpdateTone::Info, held_by: Vec::new() });
                }
                PoolUpdate::Failed(why) => {
                    let why = why.trim_end_matches('.');
                    return Some(HostUpdateBanner {
                        components: None,
                        summary: olo_kit::tr!("Update failed: {} ({})", piece, why),
                        detail: olo_kit::tr!("{} failed: {}. Press Update to try again.", piece, why),
                        button_label: Some(olo_kit::words::tr("Update").to_owned()),
                        action: Some(update_pool(false)),
                        tone: UpdateTone::Warning,
                        held_by,
                    });
                }
                PoolUpdate::NotAsked | PoolUpdate::Done | PoolUpdate::StillBehind => {}
            }
        }
        let only_screens = !needs_wizard && !pool_behind && screens_behind && !skills_only_behind;
        // Only Agent Screens behind and held by running screens: offer View Screens, never reload.
        let auto_held = host_pieces.is_none_or(|hp| matches!(hp.screens.sync, PieceSyncState::Held { .. }));
        if only_screens && !held_by.is_empty() && auto_held {
            let names = crate::screens_tab::held_screens_summary(&held_by, check.screen_details, check.project, |_| None);
            let summary = olo_kit::tr!("Update waiting for running screens to stop ({}): {}", names, joined);
            let detail = if host_pieces.is_some_and(|pieces| pieces.can_update_running_screens) {
                olo_kit::words::tr("Agent Screens updates by itself when the screens have stopped. You can update it now on the Agent Screens page.").to_owned()
            } else {
                olo_kit::words::tr("Agent Screens updates by itself when the screens have stopped.").to_owned()
            };
            return Some(HostUpdateBanner {
                components: None,
                summary,
                detail,
                button_label: Some(olo_kit::words::tr("View Screens").to_owned()),
                action: Some(UpdateAction::ShowScreensTab),
                tone: UpdateTone::Warning,
                held_by,
            });
        }
        // Only Agent Screens updating in background.
        if only_screens && screens_updating {
            let summary = olo_kit::tr!("Updating {}…", joined);
            return Some(HostUpdateBanner {
                components: None,
                summary: summary.clone(),
                detail: summary,
                button_label: Some(olo_kit::words::tr("View Screens").to_owned()),
                action: Some(UpdateAction::ShowScreensTab),
                tone: UpdateTone::Info,
                held_by: Vec::new(),
            });
        }
        // Only Agent Screens failed.
        if only_screens && let Some(why) = failed_reason.as_deref() {
            let summary = olo_kit::tr!("Update failed: {} ({})", joined, why);
            let can_confirm = !held_by.is_empty() && host_pieces.is_some_and(|pieces| pieces.can_update_running_screens);
            let (detail, label, action) = if can_confirm {
                (summary.clone(), "View Screens", UpdateAction::ShowScreensTab)
            } else {
                (olo_kit::tr!("{} failed: {}. Press Update to try again.", joined, why), "Update", UpdateAction::RetryHostSync)
            };
            return Some(HostUpdateBanner { components: None, summary, detail, button_label: Some(olo_kit::words::tr(label).to_owned()), action: Some(action), tone: UpdateTone::Warning, held_by });
        }

        // (Not screens being updated now, which would be tried again as soon as they failed.)
        let rest = !screens_updating && (skills_only_behind || screens_behind && held_by.is_empty());
        let mut detail = olo_kit::tr!("Update this host: {}", joined);
        let mut summary = detail.clone();
        if let Some(why) = failed_reason {
            // (Said first where the button tries it again.)
            if needs_wizard || !pool_behind || rest {
                let piece = format_piece(olo_kit::words::tr("Agent Screens"), screens_from.as_deref(), screens_target.or(target_for_host));
                summary = olo_kit::tr!("Update failed: {} ({})", piece, why);
            }
            detail.push(' ');
            detail.push_str(&olo_kit::tr!("Last update failed: {}.", why.trim_end_matches('.')));
        } else if !held_by.is_empty() {
            detail.push(' ');
            let names = crate::screens_tab::held_screens_summary(&held_by, check.screen_details, check.project, |_| None);
            detail.push_str(&olo_kit::tr!("Agent Screens waits for running screens to stop: {}.", names));
        }
        let (action, button_label) = if needs_wizard {
            (UpdateAction::OpenSetupWizard, olo_kit::words::tr("Update…").to_owned())
        } else if pool_behind {
            (update_pool(rest), olo_kit::words::tr("Update").to_owned())
        } else if screens_behind {
            (UpdateAction::UpdateAgentScreens, olo_kit::words::tr("Update").to_owned())
        } else {
            (UpdateAction::RetryHostSync, olo_kit::words::tr("Update").to_owned())
        };
        let tone = if warn { UpdateTone::Warning } else { UpdateTone::Ready };
        let failed = host_pieces.is_some_and(|hp| {
            (pool_behind && matches!(hp.pool.sync, PieceSyncState::Failed { .. })) || matches!(hp.skills.sync, PieceSyncState::Failed { .. })
        });
        let components = (!warn && !failed).then(|| names.join(", "));
        return Some(HostUpdateBanner { summary, components, detail, button_label: Some(button_label), action: Some(action), tone, held_by });
    }

    // Host matches this app: if the Olo desktop's `Heard` file reports a newer Olo release Y > X,
    // tell the person to update this computer first (opens About Olo's Software Update).
    if let Some(newer_y) = check.desktop_newer.map(str::trim).filter(|s| !s.is_empty()) {
        let summary = olo_kit::tr!("Olo {} is available: update this computer first", newer_y);
        let detail = olo_kit::tr!("Open About Olo’s Software Update to update this computer to Olo {} before updating hosts.", newer_y);
        return Some(HostUpdateBanner {
            components: None,
            summary,
            detail,
            button_label: Some(olo_kit::words::tr("Software Update…").to_owned()),
            action: Some(UpdateAction::OpenAboutOlo),
            tone: UpdateTone::Info,
            held_by: Vec::new(),
        });
    }

    None
}

fn format_piece(label: &str, from: Option<&str>, to: Option<&str>) -> String {
    match (from.filter(|s| !s.is_empty()), to.filter(|s| !s.is_empty())) {
        (Some(f), Some(t)) if f != t => format!("{label} {f} \u{2192} {t}"),
        (None, Some(t)) => format!("{label} \u{2192} {t}"),
        (Some(f), None) => format!("{label} ({f})"),
        _ => label.to_owned(),
    }
}

/// Path of the Olo session's `Heard` file (`$XDG_RUNTIME_DIR/olo/upgrade-releases-$WAYLAND_DISPLAY.json`).
pub fn desktop_heard_path() -> PathBuf {
    olo_xdg::state_runtime_dir().join(format!("upgrade-releases-{}.json", olo_xdg::display_name()))
}

/// Read the session's `Heard` JSON at `path` and return the newer tag `Y` when `newer == true`
/// and `Y` is strictly newer than `app_release` (when `app_release` is known). Returns `None`
/// when the file does not exist (standalone desktop) or reports nothing newer.
pub fn read_heard_newer_at(path: &Path, app_release: Option<&str>) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    let v: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    if v["newer"].as_bool() != Some(true) {
        return None;
    }
    let tag = v["tag"].as_str().map(str::trim).filter(|s| !s.is_empty())?;
    if let Some(current) = app_release.map(str::trim).filter(|s| !s.is_empty())
        && compare_release_tags(tag, current) != std::cmp::Ordering::Greater
    {
        return None;
    }
    Some(tag.to_owned())
}

/// Start watching the Olo session's `Heard` file with zero polling (inotify via `olo_kit::watch`).
/// On standalone desktops (or when the Olo runtime directory does not exist), returns `None` and
/// installs no watcher.
pub fn start_heard_watch(standalone: bool, app_release: Option<String>, messenger: olo_kit::Messenger<Msg>) -> Option<olo_kit::watch::Watch> {
    if standalone || cfg!(test) {
        return None;
    }
    let dir = olo_xdg::state_runtime_dir();
    if !dir.is_dir() {
        return None;
    }
    let path = desktop_heard_path();
    let file_name = path.file_name()?.to_owned();
    let initial_exists = path.is_file();
    let initial = if initial_exists { read_heard_newer_at(&path, app_release.as_deref()) } else { None };
    if initial_exists || initial.is_some() {
        messenger.send(Msg::DesktopHeard { exists: initial_exists, newer: initial });
    }
    olo_kit::watch::watch([dir], move |changed| {
        if changed.iter().any(|p| p.file_name() == Some(file_name.as_os_str())) {
            let exists = path.is_file();
            let next = if exists { read_heard_newer_at(&path, app_release.as_deref()) } else { None };
            messenger.send(Msg::DesktopHeard { exists, newer: next });
        }
    })
}

/// Launch About Olo's Software Update (`olo-preferences about`), never installing directly.
pub fn open_software_update() -> Result<(), String> {
    let program = olo_xdg::find_program("olo-preferences").unwrap_or_else(|| PathBuf::from("olo-preferences"));
    std::process::Command::new(program)
        .arg("about")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("Could not open Software Update: {e}"))
}

/// Where the main-window Update bar is placed.
pub(crate) enum UpdateBarSlot {
    /// Full-width strip directly under the menu bar (takes `h` points of height).
    Under(Element, f32),
    /// Compact strip inside the menu bar's right side on short tiles (takes 0 points of height).
    Line { line: Element, x: f32, width: f32 },
}

/// Human-readable release name for this app binary (`v2026.12.10.3`), or `None` in dev builds.
/// In debug builds only, `OLO_ARMADA_TEST_APP_RELEASE` may supply a release tag for headless
/// test/picture rigs so the older-app-vs-newer-host bar can be exercised without a release build.
pub(crate) fn current_app_release() -> Option<String> {
    #[cfg(debug_assertions)]
    if let Ok(raw) = std::env::var("OLO_ARMADA_TEST_APP_RELEASE") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return format_release_name(Some(trimmed), None);
        }
    }
    format_release_name(
        olo_armada_proto::release::build_release_tag(),
        olo_armada_proto::release::build_release_version(),
    )
}

impl ArmadaApp {
    /// Human-readable release name for this app binary (`v2026.12.10.3`), or `None` in dev builds.
    pub(crate) fn app_release_display(&self) -> Option<String> {
        current_app_release()
    }

    /// Compute the current Update bar banner for the connected host, if any.
    pub(crate) fn host_update_banner(&self) -> Option<HostUpdateBanner> {
        static APPIMAGE: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| cfg!(target_os = "linux") && std::env::var_os("APPIMAGE").is_some_and(|file| !file.is_empty()));
        let app_release = self.app_release_display();
        let pool_stands = self.pool_pane.known();
        let screens_helper = self.screens_update_helper_state();
        let screen_details = self.screens_for_hold();
        let mut live_held = self.running_screen_names_for_hold();
        let modern = self.status.as_ref().and_then(|status| status.host_pieces.as_ref()).is_some_and(|pieces| pieces.can_update_running_screens);
        if !modern && !self.screens_pane.held_by().is_empty() {
            live_held = self.screens_pane.held_by().to_vec();
        }
        compute_host_update(&UpdateCheck {
            connected: self.conn.is_some(),
            status: self.status.as_ref(),
            daemon_behind: self.daemon_behind,
            person_on_command_line: self.person_on_command_line,
            pool_stands,
            pool_carried: olo_pool_ui::remote::carried(),
            pool_updates_here: self.pool_updates_here(),
            matching_helper: self.matching_screen_helper(),
            pool_update: self.pool_pane.update(),
            screens_helper,
            screens_desktop_managed: self.desktop_manages_screens(),
            screens_held_live: &live_held,
            screen_details: &screen_details,
            project: self.active_tree.as_deref(),
            app_release: app_release.as_deref(),
            appimage: self.standalone && *APPIMAGE,
            has_heard_file: !self.standalone && self.desktop_heard_exists,
            desktop_newer: self.desktop_heard_newer.as_deref(),
        })
    }

    /// Build the top-level Update bar for a window of `width` × `height`, placing it under the
    /// menu bar in normal windows and inside the menu bar's right side on short tiles (when
    /// `menu_bar_free` is true and horizontal room allows). It ends `inset` from the window's
    /// right, where the controls under it do.
    pub(crate) fn build_update_bar(&self, width: f32, height: f32, titles_end: f32, inset: f32, menu_bar_free: bool, cx: &mut Cx<Self>) -> Option<UpdateBarSlot> {
        let banner = self.host_update_banner()?;
        if height < settings_notice::ROW_UNDER && menu_bar_free {
            let right = width - inset;
            let room = right - titles_end - m::SPACING;
            let button = banner.button_label.as_ref().zip(banner.action);
            let fixed = DOT_WIDTH + button.map_or(0.0, |(label, _)| m::TIGHT + olo_kit::widgets::button_width_of(label.clone(), true));
            // Reserve the action first. A failed or waiting update needs its words
            // even if that means a row below the menus.
            let words = std::iter::once(banner.summary.as_str()).chain(banner.components.as_deref()).find(|label| {
                let text = style::text_width((*label).to_owned(), style::SMALL_SIZE, style::ui_font(olo_kit::FontWeight::NORMAL));
                fixed + m::TIGHT + f32::from(text).ceil() <= room.floor()
            });
            if words.is_some() || (banner.components.is_some() && button.is_some() && fixed <= room.floor()) {
                let width = if words.is_some() { room } else { fixed };
                let line = self.render_update_bar_line(&banner, words, cx);
                return Some(UpdateBarSlot::Line { line, x: right - width, width });
            }
        }
        let strip = self.render_update_bar_strip(&banner, inset, cx);
        Some(UpdateBarSlot::Under(strip, UPDATE_BAR_HEIGHT))
    }

    fn offered_update(&self, action: UpdateAction) -> Msg {
        Msg::OfferedUpdate(self.conn.as_ref().map(std::sync::Arc::downgrade).unwrap_or_default(), action)
    }

    fn render_update_bar_strip(&self, banner: &HostUpdateBanner, inset: f32, cx: &mut Cx<Self>) -> Element {
        let p = theme::palette();
        let accent = match banner.tone {
            UpdateTone::Warning => WARNING_AMBER,
            UpdateTone::Ready | UpdateTone::Info => p.keyboard_navigation,
        };
        let bar_bg = if p.is_dark() { olo_theme::mix(p.panel_background, p.document_background, 0.25) } else { olo_theme::mix(p.panel_background, p.document_background, 0.35) };
        let border = olo_theme::mix(p.panel_background, p.panel_text, if p.is_dark() { 0.16 } else { 0.14 });
        let dot = canvas(move |g, b| {
            let cy = b.top() + b.size.height / 2.0;
            let r = Bounds::new(point(b.left(), cy - px(4.0)), Size::new(px(8.0), px(8.0)));
            g.paint_quad(fill(r, style::c(accent)).corner_radii(px(4.0)));
        })
        .w(px(8.0))
        .h(px(m::LABEL_ROW))
        .flex_shrink_0();

        let btn = banner
            .button_label
            .as_ref()
            .zip(banner.action)
            .map(|(label, action)| self.notice_target(Button::new(label.clone()).small().beside(style::PLAIN_SIZE).tip(banner.detail.clone()).on_click(cx.msg(self.offered_update(action)))));

        div()
            .relative()
            .w_full()
            .flex_shrink_0()
            .h(px(UPDATE_BAR_HEIGHT))
            .bg(style::c(bar_bg))
            // Crisp 3 pt semantic left edge + 1 pt bottom hairline matching BeOS chrome.
            .child(
                canvas(move |g, b| {
                    let s = style::snap(g, b);
                    style::fill_rect(g, Bounds::new(s.origin, Size::new(px(3.0), s.size.height)), style::c(accent));
                    style::fill_rect(g, Bounds::new(point(s.left(), s.bottom() - px(1.0)), Size::new(s.size.width, px(1.0))), style::c(border));
                })
                .absolute()
                .inset_0(),
            )
            .child(
                div()
                    .size_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(m::TIGHT))
                    .pl(px(m::WINDOW_INSET))
                    .pr(px(inset))
                    .child(dot)
                    .child(
                        div()
                            .relative()
                            .flex_1()
                            .min_w_0()
                            .child(StringView::new(banner.summary.clone()).small(true).beside(style::PLAIN_SIZE).cut_words(true).height(m::SMALL_BUTTON_HEIGHT))
                            .child(olo_kit::widgets::control("update-bar-words", 0.0, 0.0, |_, _, _| {}).fills().tip(banner.detail.clone())),
                    )
                    .children(btn),
            )
            .into_element()
            .agent("Alert", banner.summary.clone())
            .agent_value(banner.detail.clone())
    }

    fn render_update_bar_line(&self, banner: &HostUpdateBanner, words: Option<&str>, cx: &mut Cx<Self>) -> Element {
        let p = theme::palette();
        let accent = match banner.tone {
            UpdateTone::Warning => WARNING_AMBER,
            UpdateTone::Ready | UpdateTone::Info => p.keyboard_navigation,
        };
        let dot = canvas(move |g, b| {
            let cy = b.top() + b.size.height / 2.0;
            let r = Bounds::new(point(b.left(), cy - px(DOT_WIDTH / 2.0)), Size::new(px(DOT_WIDTH), px(DOT_WIDTH)));
            g.paint_quad(fill(r, style::c(accent)).corner_radii(px(DOT_WIDTH / 2.0)));
        })
        .w(px(DOT_WIDTH))
        .h(px(olo_kit::menu::BAR_HEIGHT))
        .flex_shrink_0();

        let btn = banner.button_label.as_ref().zip(banner.action).map(|(label, action)| {
            div().flex_shrink_0().child(self.notice_target(Button::new(label.clone()).small().beside(style::PLAIN_SIZE).tip(banner.detail.clone()).on_click(cx.msg(self.offered_update(action)))))
        });

        div()
            .size_full()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(m::TIGHT))
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .flex_row()
                    .gap(px(m::TIGHT))
                    .items_center()
                    .child(dot)
                    // Equal heights keep the notice and its button on the menu baseline at fractional scales.
                    .children(words.map(|label| StringView::new(label.to_owned()).small(true).beside(style::PLAIN_SIZE).height(m::SMALL_BUTTON_HEIGHT)))
                    .child(olo_kit::widgets::control("update-bar-line-words", 0.0, 0.0, |_, _, _| {}).fills().tip(banner.detail.clone())),
            )
            .children(btn)
            .into_element()
            .agent("Alert", banner.summary.clone())
            .agent_value(banner.detail.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use olo_armada_proto::{HostPieceInfo, HostPiecesStatus};

    fn status_with(release: Option<&str>, hp: Option<HostPiecesStatus>) -> DaemonStatus {
        let mut st: DaemonStatus = serde_json::from_value(serde_json::json!({
            "version": "0.1.0",
            "protocol_version": olo_armada_proto::PROTOCOL_VERSION,
            "pid": 1,
            "user": "dana",
            "home": "/home/dana",
            "uptime_secs": 10,
            "trees": 1,
            "live_agents": 0,
            "connected_users": 1,
        }))
        .unwrap();
        st.is_release = release.is_some();
        st.release_tag = release.map(str::to_owned);
        st.host_pieces = hp;
        st
    }

    fn current_pieces(rel: &str) -> HostPiecesStatus {
        HostPiecesStatus {
            daemon_release: Some(rel.into()),
            daemon_release_version: None,
            is_release: true,
            screens: HostPieceInfo { name: "Agent Screens".into(), installed: true, release: Some(rel.into()), version: None, target_release: Some(rel.into()), sync: PieceSyncState::Current },
            screens_isolate: true,
            pool: HostPieceInfo { name: "Token Manager".into(), installed: true, release: Some(rel.into()), version: None, target_release: Some(rel.into()), sync: PieceSyncState::Current },
            helper: HostPieceInfo { name: "Helper".into(), installed: true, release: Some(rel.into()), version: None, target_release: Some(rel.into()), sync: PieceSyncState::Current },
            skills: HostPieceInfo { name: "Skills".into(), installed: true, release: Some(rel.into()), version: None, target_release: Some(rel.into()), sync: PieceSyncState::Current },
            pending_updates: Vec::new(),
            ..Default::default()
        }
    }

    #[test]
    fn issue209_current_host_pool_supersedes_stale_provider_status() {
        let rel = "v2026.12.10.3";
        let status = status_with(Some(rel), Some(current_pieces(rel)));
        let old = olo_pool_ui::remote::PoolStands { installed: true, running: true, link: Some("old".into()), speaks: true, release: Some("v2026.12.07".into()), ..Default::default() };
        let banner = compute_host_update(&UpdateCheck { connected: true, status: Some(&status), app_release: Some(rel), pool_stands: Some(&old), pool_carried: true, ..Default::default() });
        assert!(banner.is_none(), "the old provider snapshot put Token Manager back in the update bar: {banner:?}");
        let dev = compute_host_update(&UpdateCheck { connected: true, status: Some(&status), daemon_behind: true, pool_stands: Some(&old), pool_carried: true, ..Default::default() }).unwrap();
        assert!(!dev.summary.contains("Token Manager"), "a dev app also saw the old provider probe: {}", dev.summary);
    }

    #[test]
    fn a_stale_daemon_report_cannot_offer_an_inapplicable_pool_update() {
        let _lint = olo_kit::lint::Lint::new();
        let release = "v2026.12.10.3";
        let mut pieces = current_pieces(release);
        pieces.pool.release = Some("v2026.12.07".into());
        pieces.pool.sync = PieceSyncState::Pending { reason: "behind".into() };
        let status = status_with(Some(release), Some(pieces));
        for (answer, offer) in [
            ("link old\nversion olo-pool-host 2\nstatus {\"accounts\":[]}\n", true),
            ("link old\nversion olo-pool-host 2\nstopped\n", false),
            ("none\n", false),
            ("version olo-pool-host 2\nstatus {\"accounts\":[]}\n", false),
            ("link future\nversion olo-pool-host 99\nstatus {\"accounts\":[]}\n", false),
            ("link current\nversion olo-pool-host 3\nrelease v2026.12.10.3\nstatus {\"accounts\":[]}\n", false),
        ] {
            let pool = olo_pool_ui::remote::read_probe(answer);
            let banner = compute_host_update(&UpdateCheck {
                connected: true,
                status: Some(&status),
                app_release: Some(release),
                pool_stands: Some(&pool),
                pool_carried: true,
                pool_updates_here: true,
                ..Default::default()
            });
            assert_eq!(banner.map(|b| b.action), offer.then_some(Some(UpdateAction::UpdateTokenManager { rest: false })), "{answer}");
        }
    }

    #[test]
    fn issue209_current_dev_daemon_offers_a_pool_only_update() {
        let _lint = olo_kit::lint::Lint::new();
        let mut pieces = current_pieces("v2026.12.10.3");
        pieces.is_release = false;
        pieces.daemon_release = None;
        pieces.pool.release = None;
        let status = status_with(None, Some(pieces));
        let pool = PoolStands { installed: true, running: true, link: Some("old".into()), speaks: true, current: false, ..Default::default() };
        let different = olo_pool_ui::remote::PoolStands { release: Some("v2026.12.07".into()), ..pool.clone() };
        for app_release in [None, Some("v2026.12.11")] {
            let check = |probe| compute_host_update(&UpdateCheck { connected: true, status: Some(&status), app_release, pool_stands: Some(probe), pool_carried: true, ..Default::default() });
            let banner = check(&pool).expect("an old unversioned Token Manager is an available update");
            assert!(banner.summary.contains(olo_kit::words::tr("Token Manager")), "{}", banner.summary);
            assert!(check(&different).is_none_or(|banner| !banner.summary.contains(olo_kit::words::tr("Token Manager"))), "the provider probe is for another installation");
        }
    }

    #[test]
    fn issue209_current_dev_daemon_offers_an_old_tagged_pool() {
        let _lint = olo_kit::lint::Lint::new();
        let mut pieces = current_pieces("v2026.12.10.3");
        pieces.is_release = false;
        pieces.daemon_release = None;
        let status = status_with(None, Some(pieces));
        let pool = PoolStands { installed: true, running: true, link: Some("old".into()), speaks: true, current: false, release: Some("v2026.12.10.3".into()), ..Default::default() };
        let old = olo_pool_ui::remote::PoolStands { release: Some("v2026.12.07".into()), ..pool.clone() };
        let check = |probe| compute_host_update(&UpdateCheck { connected: true, status: Some(&status), pool_stands: Some(probe), pool_carried: true, ..Default::default() });
        let banner = check(&pool).expect("the tagged pool is older than this dev build");
        assert!(banner.summary.contains(olo_kit::words::tr("Token Manager")), "{}", banner.summary);
        assert!(check(&old).is_none(), "the provider probe is for another installed release");
    }

    #[test]
    fn issue209_banner_reports_a_failed_install_while_screens_run() {
        let _lint = olo_kit::lint::Lint::new();
        let rel = "v2026.12.10.3";
        let mut pieces = current_pieces(rel);
        pieces.can_update_running_screens = true;
        pieces.screens.release = Some("v2026.12.07".into());
        pieces.screens.sync = PieceSyncState::Failed { reason: "private fixture could not download".into() };
        let status = status_with(Some(rel), Some(pieces));
        let banner = compute_host_update(&UpdateCheck { connected: true, status: Some(&status), app_release: Some(rel), screens_held_live: &["qa".into()], ..Default::default() })
            .expect("a failed install should stay visible");
        assert!(banner.detail.contains("private fixture could not download"), "{}", banner.detail);
        assert_ne!(banner.detail, olo_kit::words::tr("Agent Screens updates by itself when the screens have stopped."));
        assert_ne!(banner.detail, olo_kit::words::tr("Agent Screens updates by itself when the screens have stopped. You can update it now on the Agent Screens page."));
        assert!(matches!(banner.action, Some(UpdateAction::ShowScreensTab)));
        let mixed = compute_host_update(&UpdateCheck { connected: true, status: Some(&status), app_release: Some("v2026.12.11"), screens_held_live: &["qa".into()], ..Default::default() })
            .expect("the failed install and daemon update are both pending");
        assert!(mixed.summary.contains("private fixture could not download"), "{}", mixed.summary);
        assert!(matches!(mixed.action, Some(UpdateAction::OpenSetupWizard)));
    }

    #[test]
    fn the_update_line_and_the_agent_heading_align_with_their_neighbors_at_each_scale() {
        use crate::projects::test_host::{ask, drawn_sized, project};
        let _lint = olo_kit::lint::Lint::new();
        let window = crate::tree_rows::sidebar_with_a_host();
        let summary = ask(&window, |app, cx| {
            app.daemon_behind = true;
            app.trees = vec![project("t", "Cedar Market", 1)];
            app.active_tree = Some("t".into());
            app.agents = vec![crate::tree_rows::agent("lead", olo_armada_proto::AgentState::Idle)];
            app.selected_agent = Some("lead".into());
            app.tab = crate::MainTab::Agent;
            cx.invalidate();
            app.host_update_banner().unwrap().summary
        });
        let heading = [("Cedar Market", "lead"), ("lead", "Auto Approve off"), ("lead", "Agent")];
        let beside = [("Go", summary.as_str()), ("Go", "Update…"), ("Cedar Market", "lead")];
        let below = [(summary.as_str(), "Update…")];
        let mut offsets = Vec::new();
        for (width, height, neighbors) in [(1060., 680., heading.as_slice()), (694., 403., beside.as_slice()), (346., 230., below.as_slice())] {
            drawn_sized(&window, width, height, |_| true);
            for scale in [1.0, 1.25, 1.5, 1.75, 2.0] {
                window.with(move |cx| cx.set_headless_scale(scale));
                olo_kit::lint::until_drawn(&window, "the updated scale", move |_, cx| cx.scale_factor() == scale);
                let lines = olo_kit::lint::drawn(&window, olo_kit::review::drawn_lines);
                let baseline = |name: &str| {
                    // The small Agent button shares its name with a menu in the bar.
                    lines
                        .iter()
                        .filter(|(text, _, size)| text == name && (name != "Agent" || *size == style::DETAIL_SIZE))
                        .map(|(_, y, _)| (*y * scale).round() as i32)
                        .min()
                        .unwrap_or_else(|| panic!("missing {name} at {width}, {scale}× in {lines:?}"))
                };
                for &(left, right) in neighbors {
                    if baseline(left) != baseline(right) {
                        offsets.push((width, scale, left, right, baseline(left), baseline(right)));
                    }
                }
            }
        }
        assert!(offsets.is_empty(), "uneven baselines in device pixels: {offsets:?}");
        window.close();
    }

    #[test]
    fn a_short_window_keeps_the_update_action_and_explains_a_failure_or_wait() {
        use crate::projects::test_host::{ask, drawn_sized};
        let _lint = olo_kit::lint::Lint::new();
        let window = crate::tree_rows::sidebar_with_a_host();
        let (summary, left) = ask(&window, |app, cx| {
            app.daemon_behind = true;
            let left = settings_notice::titles_end(&app.menus(cx)) + m::SPACING;
            cx.invalidate();
            (app.host_update_banner().unwrap().summary, left)
        });
        let bar = olo_kit::menu::BAR_HEIGHT;
        // (Beside the agents' list the bar ends at the page's 16 points, and folded at 12.)
        for (room, inset, expected) in [(520.0, m::WINDOW_INSET, Some(summary.as_str())), (170.0, m::SPACING, Some("Daemon")), (100.0, m::SPACING, None)] {
            let width = (left + room + inset).ceil();
            let (nodes, _) = drawn_sized(&window, width, 357.0, |nodes| nodes.iter().any(|n| n.role == "Alert"));
            let alert = nodes.iter().find(|n| n.role == "Alert" && n.name.as_deref() == Some(&summary)).unwrap();
            assert!(alert.y < bar && alert.x >= left.floor(), "{alert:?}");
            let action = nodes.iter().find(|n| n.role == "Button" && n.name.as_deref() == Some("Update…") && n.y < bar).expect("Update in the menu bar");
            assert!(action.x + action.width <= width && !action.offscreen);
            let words = nodes.iter().find(|n| n.role == "Label" && n.y < bar && n.x >= alert.x);
            assert_eq!(words.and_then(|n| n.name.as_deref()), expected, "{room} pt for the update");
        }
        for sync in [PieceSyncState::Failed { reason: "offline".into() }, PieceSyncState::Held { screens: vec!["qa".into()] }] {
            let summary = ask(&window, move |app, cx| {
                let mut pieces = current_pieces("v2026.12.10");
                pieces.screens.sync = sync;
                app.status = Some(status_with(None, Some(pieces)));
                app.daemon_behind = false;
                cx.invalidate();
                app.host_update_banner().unwrap().summary
            });
            let (nodes, _) = drawn_sized(&window, (left + 190.0).ceil(), 357.0, |nodes| nodes.iter().any(|n| n.role == "Alert"));
            let alert = nodes.iter().find(|n| n.role == "Alert" && n.name.as_deref() == Some(&summary)).unwrap();
            assert!(alert.y >= bar && nodes.iter().any(|n| n.role == "Label" && n.name.as_deref() == Some(&summary)), "{alert:?}");
        }
        window.close();
    }

    /// Update… and Start Fresh… end where the control under them ends: beside the agents'
    /// list, with it folded away, and with it alone in the window. (Both stood 4 points left
    /// of an agent's Agent menu and of Show Agents.)
    #[test]
    fn the_bars_buttons_end_over_the_controls_under_them() {
        use crate::MainTab;
        use crate::projects::test_host::{ask, drawn_sized};
        let _lint = olo_kit::lint::Lint::new();
        let window = crate::tree_rows::with_both_notices();
        ask(&window, |app, cx| {
            app.active_tree = Some("site".into());
            cx.invalidate();
        });
        let right = |nodes: &[olo_kit_base::commands::UiNode], name: &str| {
            let n = nodes.iter().find(|n| !n.offscreen && matches!(n.role.as_str(), "Button" | "ComboBox") && n.name.as_deref() == Some(name));
            n.map(|n| n.x + n.width).unwrap_or_else(|| panic!("no {name}: {:?}", nodes.iter().filter(|n| n.role == "Button").map(|n| &n.name).collect::<Vec<_>>()))
        };
        for (tab, width, height, bars, under) in [
            (MainTab::Pins, 1060.0, 680.0, &["Update…"][..], "Send"),
            (MainTab::Board, 640.0, 400.0, &["Update…", "Start Fresh…"][..], "Show Agents"),
            (MainTab::Pins, 420.0, 680.0, &["Update…"][..], "Show Agents"),
        ] {
            ask(&window, move |app, cx| {
                app.tab = tab;
                cx.invalidate();
            });
            let (nodes, _) = drawn_sized(&window, width, height, |nodes| nodes.iter().any(|n| n.name.as_deref() == Some(under)));
            for bar in bars {
                assert!((right(&nodes, bar) - right(&nodes, under)).abs() < 0.5, "{width}×{height}: {bar} ends at {}, {under} at {}", right(&nodes, bar), right(&nodes, under));
            }
        }
        // (The agents' list in the page's place.)
        ask(&window, |app, cx| {
            app.side_pane.show_pane();
            cx.invalidate();
        });
        let nodes = olo_kit::lint::nodes(&window);
        assert!((right(&nodes, "Update…") - right(&nodes, "Switch project")).abs() < 0.5, "Update… ends at {}, the list's controls at {}", right(&nodes, "Update…"), right(&nodes, "Switch project"));
        window.close();
    }

    #[test]
    fn update_bar_shown_hidden_and_routed_for_every_boundary() {
        let st_cur = status_with(Some("v2026.12.10.3"), Some(current_pieces("v2026.12.10.3")));

        // 1. Disconnected: always hidden.
        assert!(compute_host_update(&UpdateCheck { connected: false, daemon_behind: true, ..Default::default() }).is_none());

        // 2. Everything current, no desktop Heard: hidden.
        assert!(compute_host_update(&UpdateCheck { connected: true, status: Some(&st_cur), app_release: Some("v2026.12.10.3"), ..Default::default() }).is_none());

        // 3. Daemon behind: opens Set Up Again… with from → to.
        let st_old = status_with(Some("v2026.12.07"), None);
        let b = compute_host_update(&UpdateCheck { connected: true, status: Some(&st_old), daemon_behind: true, app_release: Some("v2026.12.10.3"), ..Default::default() }).unwrap();
        assert_eq!(b.action, Some(UpdateAction::OpenSetupWizard));
        assert_eq!(b.button_label.as_deref(), Some("Update…"));
        assert!(b.summary.contains("Daemon v2026.12.07 → v2026.12.10.3"), "{}", b.summary);

        // 4. Only Agent Screens behind (stale isolation or older tag): routes directly to Agent Screens update.
        let mut hp_screens = current_pieces("v2026.12.10.3");
        hp_screens.screens.release = Some("v2026.12.07".into());
        hp_screens.screens.sync = PieceSyncState::Pending { reason: "behind".into() };
        hp_screens.screens_isolate = false;
        let st_sc = status_with(Some("v2026.12.10.3"), Some(hp_screens));
        let b = compute_host_update(&UpdateCheck { connected: true, status: Some(&st_sc), app_release: Some("v2026.12.10.3"), ..Default::default() }).unwrap();
        assert_eq!(b.action, Some(UpdateAction::UpdateAgentScreens));
        assert_eq!(b.button_label.as_deref(), Some("Update"));
        assert!(b.summary.contains("Agent Screens v2026.12.07 → v2026.12.10.3"), "{}", b.summary);

        // A different installer finished first. Retrying would downgrade its release.
        let mut newer = current_pieces("v2026.12.10.3");
        newer.screens.release = None;
        newer.screens.version = Some("2026.12.11-12345678".into());
        newer.screens.sync = PieceSyncState::Failed { reason: "another release".into() };
        let st = status_with(Some("v2026.12.10.3"), Some(newer));
        assert!(compute_host_update(&UpdateCheck { connected: true, status: Some(&st), ..Default::default() }).is_none());

        // 5. Only Agent Screens held by running screens: names holding screens, offers View Screens (never reloads).
        let mut hp_held = current_pieces("v2026.12.10.3");
        hp_held.screens.release = Some("v2026.12.07".into());
        hp_held.screens.sync = PieceSyncState::Held { screens: vec!["qa@r1".into()] };
        let st_held = status_with(Some("v2026.12.10.3"), Some(hp_held));
        let b = compute_host_update(&UpdateCheck { connected: true, status: Some(&st_held), app_release: Some("v2026.12.10.3"), ..Default::default() }).unwrap();
        assert_eq!(b.action, Some(UpdateAction::ShowScreensTab));
        assert_eq!(b.button_label.as_deref(), Some("View Screens"));
        assert!(!b.summary.contains("qa@r1"), "{}", b.summary);

        // 6. Token Manager + Agent Screens both behind, with no Token Manager to put there:
        //    lists both from → to, opens Set Up Again….
        let mut hp_both = current_pieces("v2026.12.10.3");
        hp_both.screens.release = Some("v2026.12.07".into());
        hp_both.screens.sync = PieceSyncState::Pending { reason: "behind".into() };
        hp_both.pool.release = Some("v2026.12.07".into());
        hp_both.pool.sync = PieceSyncState::Pending { reason: "behind".into() };
        let st_both = status_with(Some("v2026.12.10.3"), Some(hp_both));
        let b = compute_host_update(&UpdateCheck { connected: true, status: Some(&st_both), app_release: Some("v2026.12.10.3"), ..Default::default() }).unwrap();
        assert_eq!(b.action, Some(UpdateAction::OpenSetupWizard));
        assert!(b.summary.contains("Agent Screens v2026.12.07 → v2026.12.10.3"), "{}", b.summary);
        assert!(b.summary.contains("Token Manager v2026.12.07 → v2026.12.10.3"), "{}", b.summary);

        // An older daemon saw no helper during login. A matching one
        // has since answered. Let the user recheck it without setup.
        let mut missing = current_pieces("v2026.12.10.3");
        missing.helper.sync = PieceSyncState::NeedsHelper;
        let old = status_with(Some("v2026.12.10.3"), Some(missing));
        let mut check = UpdateCheck { connected: true, status: Some(&old), app_release: Some("v2026.12.10.3"), ..Default::default() };
        assert_eq!(compute_host_update(&check).unwrap().action, Some(UpdateAction::OpenSetupWizard));
        check.matching_helper = true;
        assert_eq!(compute_host_update(&check).unwrap().action, Some(UpdateAction::RetryHostSync));

        // 7. Host current + desktop Heard reports newer Y > X: opens Software Update, never installs.
        let b = compute_host_update(&UpdateCheck {
            connected: true,
            status: Some(&st_cur),
            app_release: Some("v2026.12.10.3"),
            has_heard_file: true,
            desktop_newer: Some("v2026.12.11"),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(b.action, Some(UpdateAction::OpenAboutOlo));
        assert_eq!(b.summary, "Olo v2026.12.11 is available: update this computer first");
        assert_eq!(b.button_label.as_deref(), Some("Software Update…"));

        // 8. Older daemon without `host_pieces`, but helper reports stale screens (no screens-state): still offers update.
        let st_legacy = status_with(None, None);
        let b = compute_host_update(&UpdateCheck {
            connected: true,
            status: Some(&st_legacy),
            screens_helper: Some((Some("2026.12.07-9951366e"), false)),
            app_release: Some("v2026.12.10.3"),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(b.action, Some(UpdateAction::UpdateAgentScreens));
        assert!(b.summary.contains("Agent Screens v2026.12.07 → v2026.12.10.3"), "{}", b.summary);
        assert!(!b.summary.contains("9951366e"), "must never show raw commit hashes: {}", b.summary);
    }

    /// Token Manager behind on a host whose daemon is current is updated from the bar, with
    /// its progress and what stopped it said there. Set Up Again… is left for what needs it:
    /// the daemon, the helper, a Token Manager this app can't put there, or one still behind
    /// after an update. (Fault: every one of them opened Set Up Again…, which asks for an
    /// administrator on a host with its own account for agents.)
    #[test]
    fn token_manager_updates_from_the_bar_where_only_it_needs_this_app() {
        let _lint = olo_kit::lint::Lint::new();
        let (old, new) = ("v2026.12.07", "v2026.12.10.3");
        let behind = || {
            let mut pieces = current_pieces(new);
            pieces.pool.release = Some(old.into());
            pieces.pool.sync = PieceSyncState::Pending { reason: "behind".into() };
            pieces
        };
        let offered = |pieces: HostPiecesStatus, daemon: &str, here: bool, update: PoolUpdate<'_>| {
            let status = status_with(Some(daemon), Some(pieces));
            compute_host_update(&UpdateCheck { connected: true, status: Some(&status), app_release: Some(new), pool_carried: true, pool_updates_here: here, pool_update: update, ..Default::default() })
        };
        let alone = Some(UpdateAction::UpdateTokenManager { rest: false });
        let piece = format!("{} {old} → {new}", olo_kit::words::tr("Token Manager"));

        let bar = offered(behind(), new, true, PoolUpdate::NotAsked).unwrap();
        assert_eq!((bar.action, bar.button_label.as_deref(), bar.tone), (alone, Some(olo_kit::words::tr("Update")), UpdateTone::Ready));
        assert_eq!(bar.summary, olo_kit::tr!("Update this host: {}", piece));

        let bar = offered(behind(), new, true, PoolUpdate::Running).unwrap();
        assert_eq!((bar.action, bar.button_label, bar.summary), (None, None, olo_kit::tr!("Updating {}…", piece)), "pressed again while it runs");

        let bar = offered(behind(), new, true, PoolUpdate::Failed("The disk is full.")).unwrap();
        assert_eq!((bar.action, bar.tone, bar.summary), (alone, UpdateTone::Warning, olo_kit::tr!("Update failed: {} ({})", piece, "The disk is full")));
        assert!(!bar.detail.contains(".."), "{}", bar.detail);

        assert_eq!(offered(behind(), new, true, PoolUpdate::Done), None, "offered again until the daemon looks");

        for (why, bar) in [
            ("this app carries none", offered(behind(), new, false, PoolUpdate::NotAsked)),
            ("still behind after an update", offered(behind(), new, true, PoolUpdate::StillBehind)),
            ("the daemon is behind too", offered(behind(), old, true, PoolUpdate::NotAsked)),
            ("the daemon is behind and the pool is being updated", offered(behind(), old, true, PoolUpdate::Running)),
            ("the helper is missing too", offered(HostPiecesStatus { helper: HostPieceInfo { sync: PieceSyncState::NeedsHelper, ..Default::default() }, ..behind() }, new, true, PoolUpdate::NotAsked)),
        ] {
            assert_eq!(bar.unwrap().action, Some(UpdateAction::OpenSetupWizard), "{why}");
        }

        // (What the daemon updates by itself and the bar names is tried again with it, but not
        // screens it is updating or waiting for, which don't hold Token Manager's update.)
        let screens = |sync| {
            let mut pieces = behind();
            (pieces.screens.release, pieces.screens.sync) = (Some(old.into()), sync);
            pieces
        };
        let skills = HostPiecesStatus { skills: HostPieceInfo { sync: PieceSyncState::Pending { reason: "behind".into() }, ..Default::default() }, ..behind() };
        let both = HostPiecesStatus { skills: skills.skills.clone(), ..screens(PieceSyncState::Updating) };
        for (pieces, rest) in [
            (skills, true),
            (both, false),
            (screens(PieceSyncState::Failed { reason: "no network".into() }), true),
            (screens(PieceSyncState::Updating), false),
            (screens(PieceSyncState::Held { screens: vec!["qa@r1".into()] }), false),
        ] {
            let bar = offered(pieces.clone(), new, true, PoolUpdate::NotAsked).unwrap();
            assert_eq!(bar.action, Some(UpdateAction::UpdateTokenManager { rest }), "{}", bar.summary);
            let bar = offered(pieces, new, true, PoolUpdate::Failed("The disk is full.")).unwrap();
            assert_eq!(bar.action, alone, "names Token Manager alone, and tries more again");
        }

        // (Screens that failed and run now aren't tried again, so the bar names what is updated.)
        let status = status_with(Some(new), Some(screens(PieceSyncState::Failed { reason: "no network".into() })));
        let held = ["qa@r1".to_owned()];
        let bar = compute_host_update(&UpdateCheck {
            connected: true,
            status: Some(&status),
            app_release: Some(new),
            pool_carried: true,
            pool_updates_here: true,
            screens_held_live: &held,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(bar.action, alone);
        assert!(bar.summary.contains(&piece) && bar.detail.contains("no network"), "{} / {}", bar.summary, bar.detail);
    }

    /// Where only the pool's own word says it is behind (a dev build, a daemon that tells of
    /// no pieces), the Update bar still says an install's progress, what stopped it, and to
    /// set the host up where it couldn't be asked since. (Fault: the install took that word
    /// away as it ended, and the bar with it.)
    #[test]
    fn the_update_bar_stays_after_an_install_where_only_the_pool_says_it_is_behind() {
        use crate::providers::PoolPane;
        let _lint = olo_kit::lint::Lint::new();
        let status = status_with(None, None);
        let bar = |pane: &PoolPane| {
            compute_host_update(&UpdateCheck {
                connected: true,
                status: Some(&status),
                pool_stands: pane.known(),
                pool_carried: true,
                pool_updates_here: true,
                pool_update: pane.update(),
                ..Default::default()
            })
            .map(|bar| bar.action)
        };
        let stands = |current| Ok(PoolStands { installed: true, running: true, link: Some("linked".into()), current, speaks: true, ..Default::default() });
        let update = Some(Some(UpdateAction::UpdateTokenManager { rest: false }));
        let mut pane = PoolPane::default();
        pane.answered(stands(false));
        assert_eq!(bar(&pane), update);
        pane.begin(1, "Updating…".into());
        pane.answered(stands(false));
        pane.stands = None;
        assert_eq!(bar(&pane), Some(None), "its progress, the pool being asked again and again by Refresh");
        pane.ended(Err("The disk is full.".into()));
        assert_eq!(bar(&pane), update, "what stopped it");
        pane.answered(Err("no answer".into()));
        assert_eq!(bar(&pane), update, "what stopped it, the pool not answering since");
        pane.begin(2, "Updating…".into());
        pane.ended(Ok(()));
        assert_eq!(bar(&pane), Some(None), "until the pool says how it stands");
        pane.answered(Err("no answer".into()));
        assert_eq!(bar(&pane), Some(Some(UpdateAction::OpenSetupWizard)));
        pane.answered(stands(true));
        assert_eq!(bar(&pane), None);
        pane.answered(stands(false));
        assert_eq!(bar(&pane), update, "an older one put back later stays hidden");
    }

    #[test]
    fn update_bar_never_offers_downgrade_and_compares_screens_to_daemon() {
        let st_newer = status_with(Some("v2026.12.11"), Some(current_pieces("v2026.12.11")));
        let pool_newer = PoolStands { installed: true, current: false, speaks: true, release: Some("v2026.12.11".into()), ..Default::default() };

        // 1. App older than host (v2026.12.10.3 vs host v2026.12.11) with NO Heard file:
        //    says so once, offers NO button (never downgrades daemon or pool).
        let b = compute_host_update(&UpdateCheck {
            connected: true,
            status: Some(&st_newer),
            daemon_behind: true,
            pool_stands: Some(&pool_newer),
            pool_carried: true,
            app_release: Some("v2026.12.10.3"),
            has_heard_file: false,
            desktop_newer: None,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(b.summary, "This host runs Olo v2026.12.11, newer than this app (v2026.12.10.3)");
        assert_eq!(b.action, None);
        assert_eq!(b.button_label, None);

        let standalone = compute_host_update(&UpdateCheck { connected: true, status: Some(&st_newer), app_release: Some("v2026.12.10.3"), appimage: true, ..Default::default() }).unwrap();
        assert_eq!(standalone.summary, b.summary);
        assert!(standalone.action.is_none() && standalone.button_label.is_none());
        assert!(standalone.detail.contains("AppImage") && standalone.detail.contains("GitHub Releases"), "{}", standalone.detail);
        assert!(!b.detail.contains("AppImage"));

        // 2. App older than host WITH a Heard file: offers Software Update…, still never Update….
        let b = compute_host_update(&UpdateCheck {
            connected: true,
            status: Some(&st_newer),
            daemon_behind: true,
            pool_stands: Some(&pool_newer),
            pool_carried: true,
            app_release: Some("v2026.12.10.3"),
            has_heard_file: true,
            desktop_newer: Some("v2026.12.11"),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(b.summary, "This host runs Olo v2026.12.11, newer than this app (v2026.12.10.3)");
        assert_eq!(b.action, Some(UpdateAction::OpenAboutOlo));
        assert_eq!(b.button_label.as_deref(), Some("Software Update…"));

        // 3. Same release as host even if pool/daemon build hash differs: hidden.
        let st_same = status_with(Some("v2026.12.10.3"), Some(current_pieces("v2026.12.10.3")));
        let pool_same = PoolStands { installed: true, current: false, speaks: true, release: Some("v2026.12.10.3".into()), ..Default::default() };
        assert!(
            compute_host_update(&UpdateCheck {
                connected: true,
                status: Some(&st_same),
                daemon_behind: true,
                pool_stands: Some(&pool_same),
                pool_carried: true,
                app_release: Some("v2026.12.10.3"),
                ..Default::default()
            })
            .is_none()
        );

        // 4. Agent Screens compared to the host's daemon, not app_release:
        //    - Host daemon at v2026.12.10.3, Agent Screens at v2026.12.11 (newer than daemon) -> NOT behind.
        let mut hp_sc_newer = current_pieces("v2026.12.10.3");
        hp_sc_newer.screens.release = Some("v2026.12.11".into());
        hp_sc_newer.screens.sync = PieceSyncState::Current;
        let st_sc_newer = status_with(Some("v2026.12.10.3"), Some(hp_sc_newer));
        assert!(
            compute_host_update(&UpdateCheck {
                connected: true,
                status: Some(&st_sc_newer),
                app_release: Some("v2026.12.10.3"),
                ..Default::default()
            })
            .is_none()
        );

        //    - Host daemon is a dev build (no release tag), Agent Screens at v2026.12.10.3 (Current),
        //      app is v2026.12.11: daemon has no release tag so Agent Screens is NOT compared to app_release!
        let mut hp_dev_daemon = current_pieces("v2026.12.10.3");
        hp_dev_daemon.is_release = false;
        hp_dev_daemon.daemon_release = None;
        let st_dev_daemon = status_with(None, Some(hp_dev_daemon));
        assert!(
            compute_host_update(&UpdateCheck {
                connected: true,
                status: Some(&st_dev_daemon),
                daemon_behind: false,
                app_release: Some("v2026.12.11"),
                ..Default::default()
            })
            .is_none(),
            "Agent Screens must compare against the host daemon's release, not app_release"
        );

        // 5. Dev builds (either side lacks release name): keep build-hash rule for daemon and pool.
        let pool_dev = PoolStands { installed: true, running: true, link: Some("previous".into()), current: false, speaks: true, release: Some("v2026.12.11".into()), ..Default::default() };
        let b = compute_host_update(&UpdateCheck {
            connected: true,
            status: Some(&st_newer),
            daemon_behind: true,
            pool_stands: Some(&pool_dev),
            pool_carried: true,
            app_release: None,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(b.action, Some(UpdateAction::OpenSetupWizard));
        assert!(b.summary.contains("Daemon") && b.summary.contains("Token Manager"), "{}", b.summary);
    }

    #[test]
    fn desktop_heard_reader_respects_newer_flag_and_tag_order() {
        let dir = crate::test_dir::TestDir::new("heard-read");
        let path = dir.join("upgrade-releases-wayland-0.json");
        assert_eq!(read_heard_newer_at(&path, Some("v2026.12.10.3")), None);

        std::fs::write(&path, r#"{"at":1,"tag":"v2026.12.10.3","newer":false}"#).unwrap();
        assert_eq!(read_heard_newer_at(&path, Some("v2026.12.10.3")), None);

        std::fs::write(&path, r#"{"at":1,"tag":"v2026.12.10.3","newer":true}"#).unwrap();
        assert_eq!(read_heard_newer_at(&path, Some("v2026.12.10.3")), None);

        std::fs::write(&path, r#"{"at":1,"tag":"v2026.12.11","newer":true}"#).unwrap();
        assert_eq!(read_heard_newer_at(&path, Some("v2026.12.10.3")).as_deref(), Some("v2026.12.11"));
    }
}

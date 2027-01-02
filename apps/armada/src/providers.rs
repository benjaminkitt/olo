//! Providers shows which agent programs the host account can run and where each signs in.
//! A person can review an install or customize a program from its row. The release service
//! keeps Olo's skills current. Older hosts retain their manual skill controls.
//!
//! - **Token Manager** is the host's own pool (Olo's `olo-pool-host`, the one Olo Rex
//!   Client puts on its hosts): how it stands, the one button that mends it (Install,
//!   Update, Start), its accounts as it says them, and Open Token Manager…, which opens
//!   the Token Manager app's own window of that host (`olo_pool_ui::remote`: accounts
//!   added by signing in, Sync from Desktop…, Activity, Service).
//!
//! The host stores launch defaults. The daemon reports what the programs and the
//! pool say (`armada-core`'s `agy_auth` and `pool`), and the pool's program is asked how
//! it is installed over the connection's shell ([`crate::transport::HostShell`]).

use olo_pool_ui::remote::{self, PoolStands};

use super::*;
use crate::program_dialog::{Page, ProgramDialog};
use crate::update_bar::PoolUpdate;
use olo_armada_proto::HostPiecesStatus;
use olo_armada_proto::programs::{Action as ProgramAction, Status as ProgramStatus, Step};

fn action_label(s: &ProgramStatus) -> &'static str {
    if s.operation.as_ref().is_some_and(|op| op.step.active()) {
        return "Stop";
    }
    if s.custom || s.target.installed.is_some() || s.detected.is_some() {
        return "Customize…";
    }
    if s.operation.as_ref().is_some_and(|op| matches!(op.step, Step::Failed | Step::Stopped)) { "Try Again…" } else { "Install…" }
}

fn can_press(s: &ProgramStatus) -> bool {
    matches!(action_label(s), "Customize…" | "Stop") || s.checked && (s.issue.is_none() || s.operation.as_ref().is_some_and(|op| op.step == Step::Failed))
}

fn step_label(step: Step) -> &'static str {
    match step {
        Step::Checking => "Checking…",
        Step::Download => "Downloading…",
        Step::Install => "Installing…",
        Step::Verify => "Checking the version…",
        Step::Skills => "Updating Olo’s skills…",
        Step::Done => "Ready",
        Step::Stopped => "Stopped",
        Step::Failed => "Installation failed",
    }
}

fn quota_explanation(program: &ProviderConfigInfo) -> Option<String> {
    use olo_armada_proto::QuotaIssue::*;
    let name = program.cli.display_name();
    let number = |[a, b, c]: [u32; 3]| format!("{a}.{b}.{c}");
    Some(match program.quota_issue? {
        Off => olo_kit::tr!("Armada can’t check quota for {} yet.", name),
        Version => olo_kit::tr!("Armada couldn’t identify the Antigravity version, so quota checks are off.").to_owned(),
        Older { version } => olo_kit::tr!("Quota checks need Antigravity 1.5.30 or later. This host has {}.", number(version)),
        Output { version } => olo_kit::tr!("Armada can’t read the usage output from Antigravity {} yet.", number(version)),
        Timeout => olo_kit::tr!("Antigravity took more than 30 seconds on both quota checks.").to_owned(),
        Unavailable => olo_kit::tr!("Armada couldn’t tell how much quota {} has left.", name),
    })
}

/// The four harnesses, in the order the table shows them.
pub(crate) const PROGRAMS: [CliKind; 4] = [CliKind::Claude, CliKind::Codex, CliKind::Antigravity, CliKind::Pi];

/// Keep the title and enough of each value to identify its column
/// when a divider takes space from the columns that follow it.
pub(super) fn provider_column_limits(columns: &mut [Column]) {
    for column in columns {
        let mut title = column.clone();
        title.width = 0.;
        column.min_width = title.fits_title().width.max(72.).min(column.width);
    }
}

/// The width of the programs' box from which its table is wide (every column but the
/// skills', and the reasons beside the controls).
const WIDE: f32 = 620.0;

/// How the host's pool stands, for the tab: what its program said when asked, and what
/// is being done to it.
#[derive(Default)]
pub(crate) struct PoolPane {
    pub(super) program_menu: olo_kit::widgets::menu_field::Opener,
    pub(super) mode_menu: olo_kit::widgets::menu_field::Opener,
    /// What the probe said (none: not asked yet, or being asked).
    pub stands: Option<Result<PoolStands, String>>,
    /// "Installing…", while it is.
    pub doing: Option<String>,
    /// What the last install said, when it failed.
    pub failed: Option<String>,
    /// Match the reply to the original install even after switching hosts.
    pub install: Option<u64>,
    /// Try Again repeats the same operation, even after switching hosts.
    pub change: Option<PoolChange>,
    /// What an install that ended well left there, until the daemon has looked since.
    pub left: Option<PoolLeft>,
    /// How it stood before the last install, until it says how it stands since.
    pub before: Option<PoolStands>,
    /// The number of the pool's program's latest asking: an answer to an earlier one is
    /// passed over (`Asked`).
    pub probe: Option<u64>,
}

/// What an install that ended well left on the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PoolLeft {
    /// The pool there is being asked how it stands. `told`: the daemon has said another thing
    /// of it meanwhile, which may be newer than the answer.
    Asking { told: bool },
    /// It is this app's.
    Current,
    /// It is still behind, or couldn't be asked.
    Behind,
}

/// Olo's skills being put in for a program, or what stopped that: of the host connected to,
/// made anew at each connection, as the pool's pane is.
#[derive(Default)]
pub(crate) struct SkillsPane {
    /// The host asked, and the program whose Install Skills it is answering.
    pub doing: Option<(String, CliKind)>,
    /// The program whose skills couldn't be installed, and why, in words.
    pub failed: Option<(CliKind, String)>,
}

/// How a program's skills stand, in its row's Skills column (nothing where its daemon doesn't
/// say, or says what this build doesn't know).
fn skills_said(stand: Option<SkillsStand>) -> &'static str {
    match stand {
        Some(SkillsStand::Current) => "Up to date",
        Some(SkillsStand::Older) => "Out of date",
        Some(SkillsStand::NotInstalled) => "Not installed",
        Some(SkillsStand::Own) => "Your own",
        Some(SkillsStand::Unknown) | None => "",
    }
}

/// Why Install Skills failed, ended as the tab's other sentences are: a daemon's reason, as
/// an error's, has no stop of its own. (A daemon older than skills is never asked: it says
/// no stand, and the button stays off.)
fn skills_refusal(why: String) -> String {
    if why.trim_end().ends_with(['.', '…', '!', '?']) {
        why
    } else {
        format!("{}.", why.trim_end())
    }
}

/// Whether this computer's pool is the Token Manager app's (an Olo desktop): then a host
/// that is this computer has that pool, managed in that app.
#[cfg(not(test))]
fn desktop_pool(_host: &HostEntry) -> bool {
    olo_xdg::find_program("olo-pool").is_some()
}

/// Under test, `host`'s pool is the desktop's unless its test gave it answers for its
/// commands ([`crate::transport::test_roads::shell_answers`]): what a test sees doesn't
/// follow the PATH of the computer it runs on.
#[cfg(test)]
fn desktop_pool(host: &HostEntry) -> bool {
    !crate::transport::test_roads::answers_shell(host)
}

fn open_desktop_pool(mut program: std::process::Command) -> std::io::Result<u32> {
    program.stdin(std::process::Stdio::null()).spawn().map(olo_xdg::reap_child)
}

/// What an answer of the pool's program is to: the `n`th asking of it, with a listing of
/// its host, which reads what the daemon says of the pool too, or alone; or none, told
/// by the pool's own window. An answer to an asking made again since is passed over: the
/// one coming is newer. (Retry pressed while the connection's answer was on its way: that
/// answer was taken, so Retry's own, the same, was no change, and Retry's listing was lost.)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Asked {
    /// With a listing (at the connection, and by Refresh): what it answers is no reason to
    /// list the host again. (Every connection listed its host twice, the second time when
    /// the pool's first answer came.)
    WithListing(u64),
    /// Alone (Retry, after an install): an answer that changed lists the host again.
    Alone(u64),
    /// Told by the pool's own window: one that changed lists the host again.
    Told,
}

impl PoolPane {
    /// An install asked for here, as the Update bar tells of it.
    pub(crate) fn update(&self) -> PoolUpdate<'_> {
        match (&self.failed, self.left) {
            _ if self.doing.is_some() => PoolUpdate::Running,
            (Some(why), _) => PoolUpdate::Failed(why),
            (None, None) => PoolUpdate::NotAsked,
            (None, Some(PoolLeft::Asking { .. })) => PoolUpdate::Running,
            (None, Some(PoolLeft::Current)) => PoolUpdate::Done,
            (None, Some(PoolLeft::Behind)) => PoolUpdate::StillBehind,
        }
    }

    /// How it stands, as last known: while an install runs and until the pool answers after
    /// it, as before. (Fault: where the pool's own word was all that said it was behind, the
    /// Update bar went away with the install's progress, and with what stopped it.)
    pub(crate) fn known(&self) -> Option<&PoolStands> {
        self.stands.as_ref().and_then(|stood| stood.as_ref().ok()).or(self.before.as_ref())
    }

    /// The `number`th install starts, over what was known of the pool.
    pub(crate) fn begin(&mut self, number: u64, doing: String) {
        self.before = self.known().cloned();
        (self.doing, self.install, self.failed, self.left) = (Some(doing), Some(number), None, None);
    }

    /// The install ended, and how the pool stands isn't known until it is asked again.
    pub(crate) fn ended(&mut self, done: Result<(), String>) {
        self.before = self.known().cloned();
        (self.doing, self.install, self.stands, self.probe) = (None, None, None, None);
        self.left = done.is_ok().then_some(PoolLeft::Asking { told: false });
        self.failed = done.err();
    }

    /// Both a probe and the open Token Manager window can report a change.
    /// Only the probe confirms what an operation left on the host.
    fn observed(&mut self, stood: Result<PoolStands, String>) {
        // If the host changed, replace Try Again with the action that now applies.
        if self.failed.is_some()
            && let (Some(change), Ok(s)) = (self.change, &stood)
        {
            let release = crate::update_bar::current_app_release();
            let can_retry = match change {
                PoolChange::Install => !s.installed,
                PoolChange::Start => s.link.is_some() && !s.running && !s.newer_than(release.as_deref()),
                PoolChange::Update => s.link.is_some() && s.running && s.behind_for(true, release.as_deref()),
            };
            if !can_retry {
                self.failed = None;
            }
        }
        self.stands = Some(stood);
    }

    /// The pool's program answered how it stands, to its latest asking.
    pub(crate) fn answered(&mut self, stood: Result<PoolStands, String>) {
        let release = crate::update_bar::current_app_release();
        let behind = stood.as_ref().map(|s| s.behind_for(true, release.as_deref()));
        self.left = match (self.left, behind) {
            (Some(PoolLeft::Asking { told: true }), Ok(false)) => None,
            (Some(_), Ok(false)) => Some(PoolLeft::Current),
            (Some(PoolLeft::Asking { .. }), _) => Some(PoolLeft::Behind),
            // (An older one put back since, by something else.)
            (Some(PoolLeft::Current), Ok(true)) => None,
            (left, _) => left,
        };
        if stood.is_ok() && self.doing.is_none() {
            self.before = None;
        }
        self.observed(stood);
    }

    /// The daemon told how its host's pieces stand: where it says another thing of the pool
    /// than before, its word is newer than an install that ended well. (One that left the pool
    /// behind stays said until the pool itself answers otherwise.)
    pub(crate) fn daemon_told(&mut self, before: Option<&HostPiecesStatus>, now: &HostPiecesStatus) {
        if before.is_none_or(|before| before.pool != now.pool) {
            self.left = match self.left {
                Some(PoolLeft::Asking { .. }) => Some(PoolLeft::Asking { told: true }),
                Some(PoolLeft::Current) => None,
                left => left,
            };
        }
    }

    pub(super) fn probe_host(&mut self, host: &HostEntry, conn: &Arc<ArmadaConn>, asked: fn(u64) -> Asked, cx: &mut Cx<ArmadaApp>) {
        let host_id = host.id.clone();
        if host.is_local() && desktop_pool(host) {
            return;
        }
        let number = PROBES.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        self.probe = Some(number);
        let asked = asked(number);
        let (shell, messenger) = (conn.shell(), cx.messenger());
        crate::transport::shell_runtime().spawn(async move {
            let stood = remote::probe(&shell).await;
            messenger.send(Msg::PoolStood(host_id, stood, asked));
        });
    }
}

/// The askings of the pool's program (`Asked`) and its installs, numbered.
static PROBES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

impl ArmadaApp {
    fn active_host(&self) -> Option<&HostEntry> {
        self.config.active_host_id.as_deref().and_then(|id| self.config.hosts.iter().find(|h| h.id == id))
    }

    /// The host's pool is this computer's own Token Manager app's.
    /// The pool's button, as the tab names it (and the faults' sentences, which name it).
    pub(crate) fn pool_button(&self) -> &'static str {
        if self.pool_is_the_desktops() { "Open Token Manager" } else { "Open Token Manager…" }
    }

    fn pool_is_the_desktops(&self) -> bool {
        self.active_host().is_some_and(|host| host.is_local() && desktop_pool(host))
    }

    /// This app can put its own Token Manager on the host, over the one there: it carries one,
    /// and the host's isn't the desktop app's.
    pub(crate) fn pool_updates_here(&self) -> bool {
        remote::carried() && !self.pool_is_the_desktops()
    }

    /// The pool's program on the host asked how it stands (nothing where the pool is the
    /// desktop app's, or no host is connected), `asked` with a listing of the host or alone
    /// (`Asked::WithListing` or `Asked::Alone`, given its number).
    pub(crate) fn probe_pool(&mut self, asked: fn(u64) -> Asked, cx: &mut Cx<Self>) {
        if let (Some(conn), Some(host)) = (&self.conn, &self.connected_host) {
            self.pool_pane.probe_host(host, conn, asked, cx);
        }
    }

    pub(crate) fn providers_message(&mut self, msg: ProvidersMsg, cx: &mut Cx<Self>) {
        match msg {
            ProvidersMsg::Context(row, at) => {
                let index = self.program_list.app_row(row);
                let Some(&cli) = PROGRAMS.get(index) else { return };
                self.program_list.select_row(index);
                self.select_account_program(Some(cli));
                let Some(p) = self.program(cli) else { return };
                let Some(s) = &p.program else { return };
                let busy = s.operation.as_ref().is_some_and(|op| op.step.active());
                let mut menu = olo_kit::menu::Menu::new("Agent Programs");
                if !s.custom && s.detected.is_none() {
                    menu = menu.item("Install…", "install").enabled(!busy && can_press(s));
                }
                menu = menu.item("Customize…", "edit").enabled(!busy);
                if p.cli_available {
                    if cli != CliKind::Pi {
                        menu = menu.item("Sign In…", "login").enabled(!busy && !self.uses_account_page(cli));
                    }
                    menu = menu.item("Reinstall…", "replace").enabled(!busy && s.owned && s.version.is_some());
                }
                menu = menu.item("Stop Installing", "stop").enabled(busy);
                let view = cx.view_ref();
                olo_kit::menu::context_menu(cx, menu, at, move |item, wcx| {
                    let page = match item {
                        "stop" => {
                            view.send(wcx, Msg::Providers(ProvidersMsg::Stop(cli)));
                            return;
                        }
                        "login" => {
                            view.send(wcx, Msg::OpenProviderLoginDialog(cli));
                            return;
                        }
                        "replace" => Page::Reinstall,
                        "edit" => Page::Customize,
                        "install" => Page::Install,
                        _ => return,
                    };
                    view.send(wcx, Msg::Providers(ProvidersMsg::Program(cli, Some(page))));
                });
                cx.invalidate();
            }
            ProvidersMsg::Stop(cli) => {
                if self.program(cli).and_then(|p| p.program.as_ref()).is_some_and(|s| action_label(s) == "Stop") {
                    self.providers_message(ProvidersMsg::Program(cli, None), cx);
                }
            }
            ProvidersMsg::OpenProgram(cli) => {
                if self.program(cli).and_then(|p| p.program.as_ref()).and_then(|s| s.operation.as_ref()).is_none_or(|op| !op.step.active()) {
                    self.providers_message(ProvidersMsg::Program(cli, None), cx)
                }
            }
            ProvidersMsg::Program(cli, page) => {
                let Some(conn) = self.conn.clone().filter(|_| !self.leaving_host()) else { return };
                if let Some(index) = PROGRAMS.iter().position(|c| *c == cli) {
                    self.program_list.select_row(index);
                    self.program_list.focus(cx);
                    self.select_account_program(Some(cli));
                    cx.invalidate();
                }
                let Some(s) = self.program(cli).and_then(|p| p.program.clone()) else { return };
                let (page, action) = if let Some(op) = s.operation.as_ref().filter(|op| op.step.active()) {
                    if page.is_some() {
                        return;
                    }
                    (None, ProgramAction::Stop(op.id.clone()))
                } else {
                    if page != Some(Page::Customize) && !can_press(&s) {
                        return;
                    }
                    let page = page.unwrap_or_else(|| if action_label(&s) == "Customize…" { Page::Customize } else { Page::Install });
                    (Some(page), ProgramAction::Read)
                };
                let from = Arc::downgrade(&conn);
                cx.work(move || crate::program_dialog::send(&conn, s.target, action), move |r| Msg::Providers(ProvidersMsg::Reviewed(from, page, r)));
            }
            ProvidersMsg::Reviewed(from, page, reply) => {
                if !self.still_connected_by(&from) {
                    return;
                }
                match reply {
                    Ok(edit) => {
                        let Some(page) = page else { return };
                        let status = &edit.status;
                        if self.program(status.target.cli).and_then(|p| p.program.as_ref()).is_none_or(|p| p.target != status.target) {
                            return;
                        }
                        if page != Page::Customize && (status.issue.is_some() || (page == Page::Reinstall && !status.owned)) {
                            self.toast = Some((status.issue.clone().unwrap_or_else(|| olo_kit::words::tr("Refresh the program list.").into()), true));
                        } else if let Some(conn) = from.upgrade() {
                            if let Some((_, old)) = self.program_editor.take() {
                                old.close();
                            }
                            self.program_editor = Some((from, ProgramDialog::open(conn, self.active_host_label(), page, edit)));
                        }
                    }
                    Err(why) => self.toast = Some((why, true)),
                }
                cx.invalidate();
            }
            ProvidersMsg::SelectProgram => {
                self.select_account_program(self.selected_program());
                cx.invalidate();
            }
            ProvidersMsg::ChangePool(change) => self.install_pool(change, cx),
            ProvidersMsg::Retry => {
                if self.pool_pane.failed.is_some()
                    && let Some(change) = self.pool_pane.change
                {
                    self.install_pool(change, cx);
                } else {
                    self.pool_pane.stands = None;
                    self.probe_pool(Asked::Alone, cx);
                    cx.invalidate();
                }
            }
            ProvidersMsg::InstallSkills(cli) => {
                // (As its button: the program on the host, its skills missing or older, none
                // being put. `--open install-skills-…` presses it as the app starts, and writes
                // nothing where the button would be grey.)
                let pressable = self.skills_pane.doing.is_none() && self.program(cli).is_some_and(|c| c.cli_available && matches!(c.skills, Some(SkillsStand::NotInstalled | SkillsStand::Older)));
                let (true, Some(conn), Some(host_id)) = (pressable, self.conn.clone(), self.connected_host_id.clone()) else { return };
                self.skills_pane = SkillsPane { doing: Some((host_id.clone(), cli)), failed: None };
                cx.work(
                    move || {
                        let done = match conn.call_reply(Request::ProviderSkillsInstall { cli }) {
                            Ok(reply) if reply.ok => Ok(match reply.data {
                                Some(ResponseData::Providers(list)) => list,
                                _ => Vec::new(),
                            }),
                            Ok(reply) => Err(skills_refusal(reply.error.unwrap_or_else(|| olo_kit::words::tr("the daemon didn’t say why").into()))),
                            Err(trouble) => Err(skills_refusal(trouble)),
                        };
                        (host_id, cli, done)
                    },
                    |(host_id, cli, done)| Msg::SkillsInstalled(host_id, cli, done),
                );
                cx.invalidate();
            }
            ProvidersMsg::Manage => {
                if self.pool_is_the_desktops() {
                    // (This computer's own pool has its own app: brought forward. Never by a
                    // test, which runs nothing on the computer it runs on.)
                    #[cfg(not(test))]
                    let app = olo_xdg::find_program("olo-pool");
                    #[cfg(test)]
                    let app = crate::transport::test_roads::program("the Token Manager app");
                    if let Some(app) = app
                        && let Err(e) = open_desktop_pool(std::process::Command::new(app))
                    {
                        self.toast = Some((olo_kit::tr!("Token Manager couldn’t be opened: {}", e), true));
                        cx.invalidate();
                    }
                    return;
                }
                let (Some(conn), Some(host_id)) = (self.conn.clone(), self.connected_host_id.clone()) else { return };
                let messenger = std::sync::Mutex::new(cx.messenger());
                let told = host_id.clone();
                remote::open(
                    conn.shell(),
                    &host_id,
                    self.active_host_label(),
                    std::sync::Arc::new(move |stood| {
                        messenger.lock().unwrap_or_else(|e| e.into_inner()).send(Msg::PoolStood(told.clone(), stood, Asked::Told));
                    }),
                    |task| {
                        crate::transport::shell_runtime().spawn(task);
                    },
                );
            }
        }
    }

    /// Update the existing installation without starting a stopped service.
    pub(crate) fn update_pool(&mut self, cx: &mut Cx<Self>) {
        self.install_pool(PoolChange::Update, cx);
    }

    /// Only an explicit Install may put a missing service on the host.
    fn install_pool(&mut self, change: PoolChange, cx: &mut Cx<Self>) {
        let (Some(conn), Some(host_id)) = (self.conn.clone(), self.connected_host_id.clone()) else { return };
        if self.pool_pane.doing.is_some() || self.pool_is_the_desktops() {
            return;
        }
        if matches!(change, PoolChange::Install) && !matches!(&self.pool_pane.stands, Some(Ok(s)) if !s.installed) {
            self.probe_pool(Asked::Alone, cx);
            return;
        }
        let number = PROBES.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        let app_release = crate::update_bar::current_app_release();
        let label = match change {
            PoolChange::Install => "Installing…",
            PoolChange::Start => "Starting…",
            PoolChange::Update => "Updating…",
        };
        self.pool_pane.begin(number, olo_kit::words::tr(label).into());
        self.pool_pane.change = Some(change);
        let (shell, messenger) = (conn.shell(), cx.messenger());
        crate::transport::shell_runtime().spawn(async move {
            let done = match change {
                PoolChange::Install => remote::install_missing(&shell).await,
                PoolChange::Start => remote::start_existing(&shell, app_release.as_deref()).await,
                PoolChange::Update => remote::update_existing(&shell, app_release.as_deref()).await,
            };
            messenger.send(Msg::PoolInstalled(host_id, number, done));
        });
        cx.invalidate();
    }

    /// The pool's program said how it stands (`host_id`: of which host; another's, asked
    /// before the host was changed, is nothing), to what was `asked`.
    pub(crate) fn pool_stood(&mut self, host_id: String, stood: Result<PoolStands, String>, asked: Asked, cx: &mut Cx<Self>) {
        if self.connected_host_id.as_deref() != Some(host_id.as_str()) {
            if let Some(pool) = self.connections.parked_pool(&host_id)
                && let Asked::WithListing(n) | Asked::Alone(n) = asked
                && pool.probe == Some(n)
            {
                // (Asked alone, its host is listed again by the answer: asked anew once in front.)
                if matches!(asked, Asked::Alone(_)) {
                    (pool.probe, pool.stands) = (None, None);
                } else {
                    pool.answered(stood);
                }
            }
            return;
        }
        // (To an asking made again since: the answer coming is newer.)
        if let Asked::WithListing(number) | Asked::Alone(number) = asked
            && self.pool_pane.probe != Some(number)
        {
            return;
        }
        let changed = self.pool_pane.stands.as_ref() != Some(&stood);
        if asked == Asked::Told {
            self.pool_pane.observed(stood);
        } else {
            self.pool_pane.answered(stood);
        }
        // (What the daemon says of the pool is asked again where it changed: accounts
        // added in the pool's own window, the pool installed or turned off. Not where it
        // was asked with a listing, which read that already.)
        if changed && !matches!(asked, Asked::WithListing(_)) {
            self.refresh_live(cx);
        }
        cx.invalidate();
    }

    pub(crate) fn pool_installed(&mut self, host_id: String, number: u64, done: Result<(), String>, cx: &mut Cx<Self>) {
        let shown = self.connected_host_id.as_deref() == Some(host_id.as_str());
        let Some(pool) = (if shown { Some(&mut self.pool_pane) } else { self.connections.parked_pool(&host_id) }).filter(|pool| pool.install == Some(number)) else { return };
        // (Another host in front: this one's pool is asked how it stands once it is back.)
        pool.ended(done);
        if shown {
            self.probe_pool(Asked::Alone, cx);
            cx.invalidate();
        }
    }

    /// Install Skills answered by host `host_id`: its button free again where that host asked
    /// it; and, where that is the host connected to, the programs as they now stand, or why
    /// not. (Another's, asked before the host was changed, says nothing of this one's.)
    pub(crate) fn skills_installed(&mut self, host_id: String, cli: CliKind, done: Result<Vec<ProviderConfigInfo>, String>, cx: &mut Cx<Self>) {
        if self.skills_pane.doing.as_ref().is_some_and(|(asked, _)| *asked == host_id) {
            self.skills_pane.doing = None;
        }
        if self.connected_host_id.as_deref() == Some(host_id.as_str()) {
            match done {
                Ok(list) if !list.is_empty() => self.providers = list,
                Ok(_) => {}
                Err(why) => self.skills_pane.failed = Some((cli, why)),
            }
        }
        cx.invalidate();
    }

    /// What the skills' row says of program `cli`'s, beside its button: what Olo does with
    /// them, and how a person keeps their own. Nothing where the row above has said why
    /// nothing can be done (the program isn't on the host).
    fn skills_hint(&self, cli: CliKind) -> Option<String> {
        let p = self.program(cli)?;
        if !p.cli_available {
            return None;
        }
        let said = match p.skills {
            None => {
                return Some(olo_kit::tr!(
                    "This host’s Olo Agent Armada is older: update it with {} to install skills from here.",
                    olo_kit::words::menu_path(&["Armada", "Set Up This Host Again…"])
                ));
            }
            Some(SkillsStand::NotInstalled) => "Olo installs its skills for agents at each agent’s start, or now.",
            Some(SkillsStand::Older) => "Olo updates its skills for agents at each agent’s start, or now.",
            Some(SkillsStand::Current) => "Olo keeps its skills up to date at each agent’s start. To keep one as your own, delete the “Kept up to date by Olo” line in its SKILL.md.",
            Some(SkillsStand::Own) => "Your own skills are left alone. Delete them to have Olo’s at the next agent’s start.",
            Some(SkillsStand::Unknown) => return None,
        };
        Some(olo_kit::words::tr(said).to_owned())
    }

    fn program(&self, cli: CliKind) -> Option<&ProviderConfigInfo> {
        self.providers.iter().find(|p| p.cli == cli)
    }

    /// The pool's accounts that serve `cli`'s provider.
    pub(super) fn pool_accounts_for(&self, cli: CliKind) -> usize {
        let provider = match cli {
            CliKind::Claude => "claude",
            CliKind::Codex => "codex",
            _ => return 0,
        };
        self.pool.accounts.iter().filter(|a| a.provider == provider).count()
    }

    /// What a program's row says: what it signs in with, as whom, and how that stands.
    fn program_row(&self, cli: CliKind) -> (String, String, StatusMark, String) {
        let mut row = self.program_row_as_it_stands(cli);
        // (A mode change that didn't start is the row's status where nothing else is
        // wrong with it. Another fault keeps its own mark and word.)
        if matches!(row.2, StatusMark::Healthy | StatusMark::Off) && self.checking_mode(cli) {
            row.2 = StatusMark::Busy;
            row.3 = olo_kit::words::tr("Checking change…").into();
        } else if self.mode_unchanged_at(cli, row.2) {
            row.2 = StatusMark::Warning;
            row.3 = olo_kit::words::tr("Mode unchanged").into();
        }
        row
    }

    fn mode_unchanged_at(&self, cli: CliKind, mark: StatusMark) -> bool {
        matches!(mark, StatusMark::Healthy | StatusMark::Off) && self.mode_failure(cli).is_some()
    }

    /// Whether `cli`'s row in the table reads “Mode unchanged”: its account page's short
    /// form says the same in its heading.
    pub(super) fn reads_mode_unchanged(&self, cli: CliKind) -> bool {
        self.mode_unchanged_at(cli, self.program_row_as_it_stands(cli).2)
    }

    fn program_row_as_it_stands(&self, cli: CliKind) -> (String, String, StatusMark, String) {
        let Some(p) = self.program(cli) else { return ("—".into(), String::new(), StatusMark::Off, olo_kit::words::tr("Not asked yet").into()) };
        // (A fault is said on its row, as the tab's badge counts it: `badges`. A mode
        // change that didn't start is no sign-in fault: `program_row` says it.)
        let at_fault = self.provider_faults().iter().any(|f| f.of == crate::badges::FaultOf::Program(cli) && f.kind != crate::badges::FaultKind::ModeUnchanged);
        if let Some(status) = &p.program {
            if let Some(op) = status.operation.as_ref().filter(|op| op.step.active() || !p.cli_available && op.step != Step::Done) {
                return (String::new(), String::new(), if op.step.active() { StatusMark::Busy } else { StatusMark::Warning }, olo_kit::words::tr(step_label(op.step)).into());
            }
            if !status.checked && !status.custom {
                return (String::new(), String::new(), StatusMark::Busy, olo_kit::words::tr("Checking…").into());
            }
            if status.issue.is_some() {
                return (String::new(), String::new(), StatusMark::Warning, olo_kit::words::tr("Needs attention").into());
            }
        }
        if !p.cli_available {
            let mark = if at_fault { StatusMark::Warning } else { StatusMark::Off };
            return ("—".into(), String::new(), mark, olo_kit::words::tr("Not installed").into());
        }
        if self.uses_account_page(cli) {
            use olo_armada_proto::provider_accounts::Phase;
            let Some(row) = self.account_program(cli) else {
                return (String::new(), String::new(), StatusMark::Off, self.accounts_pending().into());
            };
            let name = row.accounts.iter().find(|a| a.active).map(provider_accounts::label).unwrap_or_default();
            let mark = match row.phase {
                _ if row.fault => StatusMark::Warning,
                Phase::Ready => StatusMark::Healthy,
                Phase::Blocked => StatusMark::Off,
                _ => StatusMark::Busy,
            };
            let mode = row.mode.map(|m| olo_kit::words::tr(provider_accounts::mode_name(m))).unwrap_or_default();
            return (mode.into(), name.into(), mark, provider_accounts::phase(row));
        }
        if p.use_token_pool {
            let n = self.pool_accounts_for(cli);
            let accounts = match n {
                0 => olo_kit::words::tr("No account").into(),
                n => olo_kit::words::count(n as u64, "1 account", "{n} accounts"),
            };
            let pool = olo_kit::words::tr("Token Manager").into();
            return match (at_fault, n) {
                (true, 0) => (pool, accounts, StatusMark::Warning, olo_kit::words::tr("Add an account to Token Manager").into()),
                (true, _) => (pool, accounts, StatusMark::Warning, olo_kit::words::tr("Its accounts are paused").into()),
                _ => (pool, accounts, StatusMark::Healthy, olo_kit::words::tr("Ready").into()),
            };
        }
        if cli == CliKind::Pi {
            let (mark, status) = if p.pi_needs_check() {
                (StatusMark::Off, olo_armada_proto::programs::PI_CHECK)
            } else if p.direct_signed_in {
                (StatusMark::Healthy, "Ready")
            } else if at_fault {
                (StatusMark::Warning, "Sign in needed")
            } else {
                (StatusMark::Off, "Not signed in")
            };
            return (olo_kit::words::tr("Its endpoint settings").into(), String::new(), mark, olo_kit::words::tr(status).into());
        }
        match (p.direct_signed_in, &p.direct_email) {
            (true, Some(email)) => (olo_kit::words::tr("Its own sign-in").into(), email.clone(), StatusMark::Healthy, olo_kit::words::tr("Ready").into()),
            (true, None) => (olo_kit::words::tr("Its own sign-in").into(), olo_kit::words::tr("Signed in").into(), StatusMark::Healthy, olo_kit::words::tr("Ready").into()),
            // (Not signed in and run by no agent: so, plainly, and no fault.)
            (false, _) if at_fault => (olo_kit::words::tr("Its own sign-in").into(), olo_kit::words::tr("Not signed in").into(), StatusMark::Warning, olo_kit::words::tr("Sign in needed").into()),
            (false, _) => (olo_kit::words::tr("Its own sign-in").into(), String::new(), StatusMark::Off, olo_kit::words::tr("Not signed in").into()),
        }
    }

    pub(super) fn provider_actions(&self, menu: Menu) -> Menu {
        let selected = self.selected_program();
        let chosen = selected.and_then(|cli| self.program(cli));
        let managed = selected.filter(|&cli| self.uses_account_page(cli));
        let status = chosen.and_then(|p| p.program.as_ref());
        let mut programs = Menu::new("Program").open_with("Program…", "providers.program");
        for cli in PROGRAMS {
            programs = programs.item(cli.display_name(), format!("providers.program.{}", cli.as_str())).checked(selected == Some(cli));
        }
        let mut menu = menu.submenu(programs).separator();
        let busy = status.is_some_and(|s| action_label(s) == "Stop");
        let ready = chosen.is_some_and(|p| p.cli_available) && !busy;
        if self.providers.iter().any(|p| p.program.is_some()) {
            let action = match status.filter(|_| !busy).map_or("Install…", action_label) {
                "Try Again…" => "Try Installing Again…",
                label => label,
            };
            menu = menu
                .item(action, "providers.install")
                .enabled(!busy && status.is_some_and(can_press) && self.conn.is_some())
                .item("Reinstall…", "providers.reinstall")
                .enabled(ready && status.is_some_and(|s| s.owned && s.version.is_some()))
                .item("Stop Installing", "providers.stop")
                .enabled(busy)
                .separator();
        }
        let mut modes = Menu::new("Sign-In Mode").open_with("Sign-In Mode…", "providers.mode");
        if let Some(cli) = selected.filter(|&cli| cli != CliKind::Pi && self.account_capable()) {
            modes = self.account_modes(modes, cli);
        } else {
            let pool = chosen.is_some_and(|p| p.use_token_pool);
            let enabled = ready && chosen.is_some_and(|p| p.supports_pool);
            modes = modes.item("Token Manager", "providers.pool").checked(pool).enabled(enabled).item("Its Own Sign-In", "providers.direct").checked(!pool && chosen.is_some()).enabled(enabled);
        }
        menu = menu.submenu(modes).item("Sign In…", "providers.login").enabled(ready && managed.is_none() && selected.is_some_and(|cli| cli != CliKind::Pi));
        menu = self.account_rows(menu.separator(), managed).separator();
        let stand = chosen.and_then(|p| p.skills);
        menu = menu
            .item(if stand == Some(SkillsStand::Older) { "Update Skills" } else { "Install Skills" }, "providers.skills")
            .enabled(ready && self.skills_pane.doing.is_none() && matches!(stand, Some(SkillsStand::Older | SkillsStand::NotInstalled)));
        if managed.is_none() {
            let (label, command) = match self.pool_line().2 {
                Some("Install") => ("Install Token Manager", "providers.pool_install"),
                Some("Update") => ("Update Token Manager", "providers.pool_update"),
                Some("Start") => ("Start Token Manager", "providers.pool_start"),
                _ => return menu,
            };
            menu = menu.item(label, command).enabled(self.conn.is_some());
        }
        menu
    }

    pub(super) fn provider_command(&mut self, id: &str, cx: &mut Cx<Self>) -> bool {
        if let Some(name) = id.strip_prefix("providers.program.") {
            let Some(i) = PROGRAMS.iter().position(|c| c.as_str() == name) else { return false };
            self.program_list.select_row(i);
            self.providers_message(ProvidersMsg::SelectProgram, cx);
            return true;
        }
        let selected = self.selected_program();
        let change = match id {
            "providers.pool_install" => Some(PoolChange::Install),
            "providers.pool_update" => Some(PoolChange::Update),
            "providers.pool_start" => Some(PoolChange::Start),
            _ => None,
        };
        if let Some(change) = change {
            self.providers_message(ProvidersMsg::ChangePool(change), cx);
            return true;
        }
        let Some(cli) = selected else { return false };
        match id {
            "providers.install" => self.providers_message(ProvidersMsg::OpenProgram(cli), cx),
            "providers.reinstall" => self.providers_message(ProvidersMsg::Program(cli, Some(Page::Reinstall)), cx),
            "providers.stop" => self.providers_message(ProvidersMsg::Stop(cli), cx),
            "providers.pool" | "providers.direct" => self.message(Msg::SetProviderPool(cli, id == "providers.pool"), cx),
            "providers.login" => self.message(Msg::OpenProviderLoginDialog(cli), cx),
            "providers.skills" => self.providers_message(ProvidersMsg::InstallSkills(cli), cx),
            _ => return self.account_command(cli, id, cx),
        }
        true
    }

    pub(super) fn refresh_provider_list(&mut self, cx: &mut Cx<Self>) {
        self.pool_pane.stands = None;
        self.probe_pool(Asked::WithListing, cx);
        self.refresh_live(cx);
    }

    fn selected_program(&self) -> Option<CliKind> {
        self.program_list.selected_row().and_then(|row| PROGRAMS.get(row).copied())
    }

    /// How the pool stands, said in a line; whether that is a fault; and the button that
    /// mends it, if one does.
    fn pool_line(&self) -> (String, bool, Option<&'static str>) {
        if let Some(doing) = &self.pool_pane.doing {
            return (doing.clone(), false, None);
        }
        if let Some(why) = &self.pool_pane.failed {
            return (why.clone(), true, Some("Try Again"));
        }
        // (Its accounts are counted on its heading, and said under it where there are
        // none: said here too, "no accounts yet" stood three times in the tab.)
        let serving = if self.pool.listen_addr.is_empty() { String::new() } else { format!(" · {}", olo_kit::tr!("serving on {}", self.pool.listen_addr)) };
        if self.pool_is_the_desktops() {
            return (format!("{}{serving}", olo_kit::words::tr("This computer’s Token Manager")), false, None);
        }
        let release = crate::update_bar::current_app_release();
        match &self.pool_pane.stands {
            None => (olo_kit::words::tr("Asking the host…").into(), false, None),
            Some(Err(why)) => (olo_kit::tr!("The host couldn’t be asked: {}", why), true, Some("Try Again")),
            Some(Ok(s)) if !s.installed => (olo_kit::words::tr("Not installed. Agents on this host use each program’s own sign-in.").into(), false, remote::carried().then_some("Install")),
            Some(Ok(s)) if (!s.speaks || !s.running) && s.newer_than(release.as_deref()) => {
                (olo_kit::words::tr("Token Manager on this host is newer. Update Olo on this computer.").into(), true, None)
            }
            Some(Ok(s)) if s.link.is_none() && (!s.running || s.behind_for(true, release.as_deref())) => {
                (olo_kit::words::tr("This version of Olo can’t manage Token Manager on this host.").into(), true, None)
            }
            Some(Ok(s)) if !s.running => (olo_kit::words::tr("Installed, but its service isn’t running.").into(), true, Some("Start")),
            Some(Ok(s)) if !s.speaks => {
                (olo_kit::words::tr("This version of Olo can’t manage Token Manager on this host.").into(), true, s.behind_for(remote::carried(), release.as_deref()).then_some("Update"))
            }
            Some(Ok(s)) if s.behind_for(remote::carried(), release.as_deref()) => {
                (format!("{}{serving} · {}", olo_kit::words::tr("Running"), olo_kit::words::tr("an update came with this Olo")), false, Some("Update"))
            }
            Some(Ok(s)) if s.off => (olo_kit::words::tr("Turned off. Every program uses its own sign-in.").into(), false, None),
            Some(Ok(_)) => (format!("{}{serving}", olo_kit::words::tr("Running")), false, None),
        }
    }

    pub(crate) fn build_providers_tab(&mut self, cx: &mut Cx<Self>, avail_w: f32, avail_h: f32) -> Element {
        let p = theme::palette();
        // (`avail_w` is the tab view's own width less the window's insets; its panel's
        // inset is narrower than that by 16 points, measured. Folded, no panel is round the
        // page, which has the whole of it, as the Pins tab counts: taken off there too, the
        // page counted 16 points less than it had at 346 × 230, wrapped its faults too
        // narrow and judged it must scroll where it fitted, 2026-12-09.)
        let inner_w = avail_w - if self.tabs_folded { 0.0 } else { crate::PAGE_INSETS };
        // (The selected program's fault, and the selected account's, said on the tab with
        // what mends each, under its table: in the badge's tip alone, a person on a touch
        // screen or who never rests on a tab was told nothing, and the row said "Not
        // installed" and no more. Their room is the page's, counted before what fits is
        // chosen: in a quarter of the screen, two lines more ran the pool's well over the
        // foot.)
        let faults = self.provider_faults();
        // (A mode change that didn't start has a line of its own, below.)
        let fault_said = |of: crate::badges::FaultOf| faults.iter().find(|f| f.of == of && f.kind != crate::badges::FaultKind::ModeUnchanged).map(|f| f.said.clone());
        let selected = self.selected_program();
        let managed = selected.filter(|&cli| self.uses_account_page(cli));
        let quota = selected.and_then(|cli| self.program(cli)).and_then(quota_explanation);
        let program_fault = selected.and_then(|cli| fault_said(crate::badges::FaultOf::Program(cli)));
        // (A mode change that didn't start, and when: under the program's other fault,
        // which doesn't hide it. A program with an account page says it there: on a
        // wrapped line under that page's heading, or in the heading's row of its short
        // form.)
        let mode_fault = selected.filter(|_| managed.is_none()).and_then(|cli| {
            let at = provider_accounts::time(self.mode_failure(cli)?.at);
            Some((format!("{} {at}", self.mode_unchanged(cli)?), at))
        });
        let account = self.pool_account_list.selected_row().and_then(|row| self.pool.accounts.get(row)).map(|a| a.id.clone());
        let account_fault = account.and_then(|id| fault_said(crate::badges::FaultOf::Account(id)));
        let modern = self.providers.iter().any(|p| p.program.is_some());
        let details = selected.and_then(|cli| self.program(cli)).and_then(|p| p.program.as_ref());
        let running = details.and_then(|s| s.operation.as_ref()).filter(|op| op.step.active());
        let skills_fault = if modern {
            details.and_then(|s| s.operation.as_ref().filter(|_| s.version.is_none()).and_then(|op| op.issue.as_ref()).or(s.issue.as_ref())).map(|e| olo_kit::tr!("{} · {}", self.active_host_label(), olo_kit::words::of_said(e)))
        } else {
            selected.and_then(|cli| self.skills_pane.failed.as_ref().filter(|(of, _)| *of == cli)).map(|(_, why)| olo_kit::tr!("Its skills couldn’t be installed: {}", why))
        };
        let fault_room = |said: &Option<String>, width: f32| said.as_deref().map_or(0.0, |said| said_height(said, width));
        // (And the pool's line where it stands over its buttons, a row of its own: a page
        // narrower than they and it, one box under the other. Not counted, the foot ran 7
        // points under the page in a quarter of the screen.)
        let (line, fault, mend) = self.pool_line();
        let failed = self.pool_pane.failed.is_some();
        let ring = if failed && self.page_default() { olo_kit::widgets::DEFAULT_RING } else { 0. };
        // Width is measured on one line. A multiline reply shows its
        // final reason, with the full diagnostic in the tip and label.
        let summary = (failed && line.contains(['\n', '\r'])).then(|| format!("… {}", install_reason(&line)));
        let shown = summary.as_deref().unwrap_or(&line);
        let (buttons_w, inline_w) = if failed {
            let buttons = olo_kit::widgets::button_width("Try Again", false) + olo_kit::widgets::button_width(self.pool_button(), false) + 2. * (m::SPACING + ring);
            let text = f32::from(style::text_width(shown.to_owned(), style::SMALL_SIZE, style::ui_font(FontWeight::NORMAL))).ceil();
            (buttons, buttons + text + 1.)
        } else {
            (0., 0.)
        };
        let line_room = if failed && (inner_w < 480. || inner_w < inline_w) {
            said_height(shown, inner_w).min((2. * style::SMALL_SIZE * style::LINE_HEIGHT).ceil() + m::TIGHT)
        } else if inner_w < 480. {
            said_height(&line, inner_w)
        } else {
            0.
        };
        // (And the skills' row under the program's controls: its button, and beside it how
        // they stand and what Olo does with them, a paragraph where a language's sentence is
        // longer than the row; where the table can't be wide, the stand alone in its two
        // words, as no column says it there and the button's grey needs its reason.)
        let doing = self.skills_pane.doing.as_ref().map(|(_, cli)| *cli);
        let (stand, on_host) = selected.and_then(|cli| self.program(cli)).map_or((None, false), |c| (c.skills, c.cli_available));
        let skills_label = if doing.is_some() && doing == selected {
            "Installing…"
        } else if stand == Some(SkillsStand::Older) {
            "Update Skills"
        } else {
            "Install Skills"
        };
        let link_w = olo_kit::widgets::button_width("Skills…", false) + m::SPACING;
        let skills_said_w = |row_w: f32| row_w - olo_kit::widgets::button_width(skills_label, false) - m::SPACING - if row_w >= WIDE { link_w } else { 0.0 };
        let setup_hint = (!modern && selected.and_then(|cli| self.program(cli)).is_some()).then(|| olo_kit::words::tr("Install the release host service to set up agent programs.").to_string());
        let skills_hint = selected.and_then(|cli| self.skills_hint(cli)).or_else(|| setup_hint.clone());
        let skills_short = Some(skills_said(stand)).filter(|said| on_host && !said.is_empty()).map(|said| olo_kit::tr!("Skills: {}", olo_kit::words::tr(said)));
        // (The programs' box's skills' row and faults, `width` across: each counted at the
        // width it is drawn at, the programs' column's where the boxes are side by side.
        // Counted at the page's there, the skills' words were one line and drawn as two in a
        // third of the screen's height, and the fault's sentence ran 10 points under the
        // tab's foot, 2026-12-09.)
        let skills_room = |width: f32| match &skills_hint {
            _ if modern && running.is_none() => 0.,
            Some(hint) if width >= WIDE => (said_height(hint, skills_said_w(width)) - m::TIGHT).max(m::CONTROL_HEIGHT) + m::TIGHT,
            _ => m::CONTROL_HEIGHT + m::TIGHT,
        };
        let mode_said = mode_fault.as_ref().map(|(said, _)| said.clone());
        let faults_under = |width: f32| fault_room(&program_fault, width) + fault_room(&mode_said, width) + fault_room(&skills_fault, width) + fault_room(&quota, width);
        let page_h = avail_h;
        let free = page_h - faults_under(inner_w) - fault_room(&account_fault, inner_w) - skills_room(inner_w);
        let avail_h = free - line_room;
        // (A tile too short for both tables keeps the programs': the pool has its own window.)
        let short = avail_h < 330.0;
        // (One too short for the two boxes one under the other has them side by side
        // where it is wide, and otherwise gives up the foot (Refresh is in the Armada
        // menu) and, a third of the screen high, the pool's box too: the programs are
        // what the tab is for, and the pool has its window, in the same menu.)
        let squat = avail_h < 300.0;
        let back = self.back_in_page();
        let head_room = if back { m::CONTROL_HEIGHT } else { m::LABEL_ROW } + m::TIGHT;
        let controls_room = m::TIGHT + 2.0 + m::CONTROL_HEIGHT;
        let row_height = if modern { m::CONTROL_HEIGHT + 4. } else { m::LIST_ROW };
        let least_programs = head_room + olo_kit::widgets::list_height(2, row_height, true) + controls_room;
        // (Side by side only where the programs' column holds that and its faults, the
        // skills' row folded beside Sign In… if need be; where it can't, the pool's box gives
        // way and the programs have the page's width, as in a short tile where the boxes are
        // one under the other. The faults' sentences are what a person must read: they stay.)
        let column_w = inner_w - GUTTER - ((inner_w - GUTTER) * 0.4).floor();
        let beside = managed.is_none() && squat && inner_w >= 760.0 && page_h - faults_under(column_w) >= least_programs;
        // Keep Try Again wherever it was available. In a short tile,
        // move the error above it only if two program rows still fit.
        let room_before_error = if failed && inner_w >= 480. { free } else { avail_h };
        let programs_only = !beside && (room_before_error < 200.0 || (squat && inner_w >= 760.0));
        let pool_controls = m::SPACING + m::LABEL_ROW + m::TIGHT + m::CONTROL_HEIGHT;
        let keep_inline = failed && inner_w >= 480. && avail_h < least_programs + pool_controls;
        let pool_w = if beside { ((inner_w - GUTTER) * 0.4).floor() } else { inner_w };
        let programs_w = if beside { inner_w - GUTTER - pool_w } else { inner_w };
        // Keep two whole programs above the controls and warnings. Give up the
        // heading first, unless it holds the way back, then the column titles.
        let room = page_h - faults_under(programs_w) - controls_room - if running.is_some() { m::TIGHT + 16. } else { 0. };
        let (headed, titled) = Self::table_headings(room - 2. * (row_height - m::LIST_ROW), back);
        let list_room = room - if headed { head_room } else { 0.0 };
        // At the minimum window size a second warning can leave only the
        // selected row. If even that would run under the foot, scroll the page.
        let least_rows = if list_room >= olo_kit::widgets::list_height(2, row_height, false) { 2 } else { 1 };
        let scrolls = managed.is_none() && squat && !beside && list_room < olo_kit::widgets::list_height(1, row_height, false);
        let programs_w = if scrolls { programs_w - olo_kit::widgets::SCROLL_BAR - m::STACK } else { programs_w };
        // (What a table has across for its columns: the well's own edges, and its scroll
        // bar's place.)
        let in_box = 4.0 + olo_kit::widgets::SCROLL_BAR;
        let table_w = programs_w - in_box;
        let pool_table_w = pool_w - in_box;
        let wide = programs_w >= WIDE;

        // ---- Agent Programs ----
        // (Skills, the column given up first, whole, as the table narrows: the row's own line
        // under the controls says them for the program selected.)
        // (Signs In With as wide as the longest it says in the person's language, from the
        // Account column's room: at 150 points German's "Seine Endpunkt-Einstellungen" was
        // cut beside an Account column half empty.)
        let said_w = ["Its own sign-in", "Its endpoint settings", "Token Manager", "Account Pool"]
            .iter()
            .map(|w| f32::from(style::text_width(SharedString::from(olo_kit::words::tr(w)), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL))) + 2.0 * m::CELL_INSET + 1.0)
            .fold(0.0, f32::max)
            .ceil();
        let (sign_w, sign_narrow_w) = (said_w.max(150.0), said_w.max(130.0));
        let action_w = ["Customize…", "Install…", "Try Again…", "Stop"].iter().map(|s| olo_kit::widgets::button_width(s, false) + 8.).fold(96., f32::max);
        let rows = PROGRAMS.map(|cli| self.program_row(cli));
        let text_w = |words: &str| f32::from(style::text_width(words.to_owned(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL))).ceil();
        let program_w = PROGRAMS.iter().map(|cli| text_w(self.program(*cli).map_or_else(|| cli.display_name(), |p| p.display_name.as_str())) + 2. * m::CELL_INSET).fold(85., f32::max).min(130.);
        // Allow for the status dot and the gap on either side. Where
        // the action no longer fits, the row still opens the program.
        let status_w = rows.iter().map(|row| text_w(&row.3) + m::CELL_INSET + 17.).fold(72., f32::max).min((table_w - program_w).max(72.));
        let action_column = modern && table_w >= program_w + status_w + action_w;
        let named: Vec<(&'static str, f32)> = if modern {
            let left = table_w - if action_column { action_w } else { 0. };
            let status = status_w.max(180.);
            let mut cols = if left >= 230. + status + sign_w {
                vec![("Program", 140.), ("Signs In With", sign_w), ("Account", left - 140. - status - sign_w), ("Status", status)]
            } else if left >= 130. + status_w.max(140.) + sign_narrow_w {
                vec![("Program", 130.), ("Signs In With", sign_narrow_w), ("Status", left - 130. - sign_narrow_w)]
            } else {
                let program = (left * 0.48).clamp(program_w, 130.).min((left - status_w).max(program_w));
                vec![("Program", program), ("Status", (left - program).max(72.))]
            };
            if action_column {
                cols.push(("Action", action_w));
            }
            cols
        } else if table_w >= 530.0 + sign_w {
            vec![("Program", 140.0), ("Signs In With", sign_w), ("Account", (table_w - 430.0 - sign_w).max(90.0)), ("Skills", 110.0), ("Status", 180.0)]
        } else if table_w >= 410.0 + sign_w {
            vec![("Program", 140.0), ("Signs In With", sign_w), ("Account", (table_w - 320.0 - sign_w).max(90.0)), ("Status", 180.0)]
        } else if table_w >= 270.0 + sign_narrow_w {
            vec![("Program", 130.0), ("Signs In With", sign_narrow_w), ("Status", (table_w - 130.0 - sign_narrow_w).max(120.0))]
        } else {
            vec![("Program", 120.0), ("Status", (table_w - 120.0).max(120.0))]
        };
        let titles: Vec<&'static str> = named.iter().map(|(title, _)| *title).collect();
        // (Account has the rest where it's shown, else Status.)
        let status_col = titles.len() - 1 - usize::from(action_column);
        let (rest, least) = titles.iter().position(|t| *t == "Account").map_or((status_col, if modern { 72. } else { 120.0 }), |i| (i, 90.0));
        let mut cols = crate::fit_titles(named.iter().map(|&(title, width)| Column::new(title, width)).collect(), rest, least);
        provider_column_limits(&mut cols);
        let n_cols = cols.len();
        cols[status_col].min_width = cols[status_col].min_width.max(status_w.min(cols[status_col].width));
        if action_column {
            cols[n_cols - 1].min_width = cols[n_cols - 1].width;
        }
        // (Sorted by any of its columns, the person's sort kept: Ben, 2026-12-10, "sorting
        // doesn't work in the providers tab table list either". A status by how much it wants
        // the person, a fault first; skills too.)
        self.sorted(cx, "armada-programs", &self.program_list, &titles, PROGRAMS.len(), |row, title| {
            let cli = PROGRAMS[row];
            let (with, account, mark, _) = &rows[row];
            match title {
                "Program" => sort_text(self.program(cli).map_or_else(|| cli.display_name().to_owned(), |p| p.display_name.clone())),
                "Signs In With" => sort_text(with),
                "Account" => sort_text(account),
                // (Skills by what they ask of the person: older ones to update, then none to
                // install, then Olo's kept up to date, then their own.)
                "Action" => sort_text(self.program(cli).and_then(|p| p.program.as_ref()).map(|s| olo_kit::words::tr(action_label(s)).to_string()).unwrap_or_default()),
                "Skills" => match self.program(cli).filter(|p| p.cli_available).and_then(|p| p.skills) {
                    Some(SkillsStand::Older) => SortKey::Rank(0),
                    Some(SkillsStand::NotInstalled) => SortKey::Rank(1),
                    Some(SkillsStand::Current) => SortKey::Rank(2),
                    Some(SkillsStand::Own) => SortKey::Rank(3),
                    Some(SkillsStand::Unknown) | None => SortKey::None,
                },
                _ => mark.sort_key(),
            }
        });
        // Without a header, each row names its columns in the agent tree.
        let programs = ColumnListView::new(cx, "armada-programs", &self.program_list, cols, PROGRAMS.len(), move |this: &Self, cell: &mut Cell, g: &mut Painter| {
            let row = this.program_list.app_row(cell.row);
            let Some(&cli) = PROGRAMS.get(row) else { return };
            let p = theme::palette();
            let (with, account, mark, status) = &rows[row];
            let mark = *mark;
            if !titled {
                cell.say(olo_kit::words::tr(named[cell.column].0));
            }
            let quiet = if cell.selected { cell.text_color } else { style::secondary_text(&p) };
            if action_column && cell.column == n_cols - 1 {
                if let Some(s) = this.program(cli).and_then(|p| p.program.as_ref()) {
                    cell.say(olo_kit::tr!("{} · {} · {}", cli.display_name(), this.active_host_label(), olo_kit::words::tr(action_label(s))));
                }
                return;
            }
            match cell.column {
                0 => cell.text(g, this.program(cli).map_or_else(|| cli.display_name().to_owned(), |p| p.display_name.clone())),
                c if c == status_col => {
                    let row_bg = if cell.selected { p.list_selected_background } else { p.document_background };
                    let dot_x = cell.bounds.left() + px(m::CELL_INSET + 4.0);
                    paint_status_mark(g, point(dot_x, cell.bounds.center().y), 7.5, mark, row_bg);
                    let ink = if mark == StatusMark::Warning {
                        warning_ink_on(row_bg, &p)
                    } else if mark == StatusMark::Off {
                        quiet
                    } else {
                        cell.text_color
                    };
                    let left = dot_x + px(8.0);
                    style::label_fit(
                        g,
                        left,
                        cell.bounds.center().y,
                        style::Align::Left,
                        status.clone(),
                        style::PLAIN_SIZE,
                        style::ui_font(FontWeight::NORMAL),
                        ink,
                        (cell.bounds.right() - left - px(4.0)).max(px(0.0)),
                    );
                    cell.say(status.clone());
                }
                1 => cell.text_with(g, with.clone(), style::ui_font(FontWeight::NORMAL), cell.text_color),
                2 => cell.text_with(g, account.clone(), style::ui_font(FontWeight::NORMAL), quiet),
                // (A program not on the host has no skills to speak of, as it signs in with
                // nothing: its folder's stand is the others' that read it.)
                3 => match this.program(cli) {
                    Some(p) if !p.cli_available => cell.text_with(g, "—", style::ui_font(FontWeight::NORMAL), quiet),
                    p => cell.text_with(g, olo_kit::words::tr(skills_said(p.and_then(|p| p.skills))), style::ui_font(FontWeight::NORMAL), quiet),
                },
                _ => {}
            }
        })
        .on_select(cx.msg(Msg::Providers(ProvidersMsg::SelectProgram)))
        .on_open({
            let list = self.program_list.clone();
            cx.msg_with(move |row: &usize| {
                PROGRAMS
                    .get(list.app_row(*row))
                    .map_or(Msg::Providers(ProvidersMsg::SelectProgram), |cli| if modern { Msg::Providers(ProvidersMsg::OpenProgram(*cli)) } else { Msg::OpenProviderLoginDialog(*cli) })
            })
        });
        let mut programs = sorts(programs, cx, "armada-programs", &self.program_list, &titles).fit_columns();
        if modern {
            programs = programs.row_height(row_height).on_context(cx.msg_with(|(row, at): &(usize, olo_kit::Point<olo_kit::Pixels>)| Msg::Providers(ProvidersMsg::Context(*row, *at))));
        }
        if action_column {
            for (index, cli) in PROGRAMS.into_iter().enumerate() {
                let Some(s) = self.program(cli).and_then(|p| p.program.as_ref()) else { continue };
                let Some(row) = self.program_list.shown_row(index) else { continue };
                let label = action_label(s);
                let tip = if cli == CliKind::Antigravity && s.detected.is_some() {
                    olo_kit::words::tr("Antigravity updates itself.").to_string()
                } else {
                    olo_kit::tr!("{} · {} · {}", cli.display_name(), self.active_host_label(), olo_kit::words::tr(label))
                };
                let button = Button::new(label)
                    .small()
                    .beside(style::PLAIN_SIZE)
                    .id(format!("program-{}", cli.as_str()))
                    .tip(tip)
                    .enabled(self.conn.is_some() && can_press(s))
                    .on_click(cx.msg(Msg::Providers(ProvidersMsg::Program(cli, None))));
                programs = programs.over_cell(row, n_cols - 1, div().size_full().flex().items_center().justify_center().child(button));
            }
        }

        // (The selected program's controls: the same two for every program.)
        let chosen = selected.and_then(|cli| self.program(cli).cloned());
        let can_choose = chosen.as_ref().is_some_and(|c| c.cli_available && c.supports_pool);
        let can_sign_in = chosen.as_ref().is_some_and(|c| c.cli_available && matches!(c.cli, CliKind::Claude | CliKind::Codex | CliKind::Antigravity));
        let with_idx = usize::from(!chosen.as_ref().is_some_and(|c| c.use_token_pool));
        let with_label = chosen.as_ref().map_or_else(|| olo_kit::words::tr("Signs in with:").to_owned(), |c| olo_kit::tr!("{} signs in with:", c.display_name));
        let pi = selected == Some(CliKind::Pi);
        let direct = if pi { "Its endpoint settings" } else { "Its own sign-in" };
        let mut with_field =
            MenuField::new("armada-program-signs-in-with", vec![SharedString::from("Token Manager"), SharedString::from(direct)], with_idx).opener(&self.pool_pane.mode_menu).enabled(can_choose);
        // Keep Pi's full method visible. Give up the label first, then its
        // disabled Sign In button. The field keeps its accessible name.
        let (show_label, show_sign_in) = if pi {
            let room = programs_w - with_field.natural_width() - olo_kit::widgets::button_width("Sign In…", false) - m::SPACING;
            (room >= olo_kit::widgets::divider_for(&[&with_label]), room >= 0.)
        } else {
            (programs_w >= 400., true)
        };
        with_field = if show_label { with_field.label(with_label) } else { with_field.name(with_label) };
        if let Some(cli) = selected {
            with_field = with_field.on_change(cx.msg_with(move |i: &usize| Msg::SetProviderPool(cli, *i == 0)));
        }
        let modes = selected.filter(|cli| *cli != CliKind::Pi && self.account_capable());
        if let Some(cli) = modes {
            with_field = self.account_mode_field(cli, programs_w, cx);
        }
        let why_not: Option<&str> = match &chosen {
            None => Some("Select a program."),
            Some(c) if !c.cli_available => Some("Install the program on the host first."),
            Some(c) if c.cli == CliKind::Pi => c.pi_help().or(Some("Pi uses the endpoints its own settings name.")),
            Some(c) if !c.supports_pool && modes.is_none() => Some("Token Manager serves Claude Code and Codex."),
            Some(c) if c.supports_pool && !c.use_token_pool && !self.pool.running => Some("Token Manager isn’t ready on this host."),
            Some(c) if c.supports_pool && !c.use_token_pool && self.pool_accounts_for(c.cli) == 0 => Some("Token Manager has no account to serve it with yet."),
            _ => None,
        };
        // (Said once: the fault's sentence says what mends it.)
        let why_not = why_not.filter(|_| program_fault.is_none() && mode_fault.is_none() && running.is_none() && (!modern || skills_fault.is_none()));
        let mut controls = div().flex().flex_row().items_center().gap(px(m::SPACING)).w_full().child(with_field);
        if wide && let Some(why) = why_not {
            controls = controls.child(div().flex_1().min_w_0().child(StringView::new(why).small(true).beside(style::PLAIN_SIZE).dim(true).cut_words(true).height(m::LABEL_ROW)));
        } else if pi {
            controls = controls.justify_between();
        } else {
            controls = controls.child(div().flex_1());
        }
        // (Install Skills, under them in a row of its own with its words; where that row would
        // leave the programs' list less than its two rows, folded into this one beside Sign
        // In…, its words given way as the Skills column has. Its tip says how they stand and
        // what Olo does with them in every layout: where the row is folded or narrow, the grey
        // button's reason is said whole nowhere else. Never in a page that scrolls: there the
        // fold saves no room, and the sign-in pop-up beside it was cut to "It…" at 346 points
        // in German, 2026-12-09.)
        let fold = squat && !scrolls && (!beside || page_h - faults_under(programs_w) - skills_room(programs_w) < least_programs);
        let can_install = doing.is_none() && on_host && matches!(stand, Some(SkillsStand::NotInstalled | SkillsStand::Older));
        let install_tip = [skills_short.clone(), skills_hint.clone(), setup_hint.filter(|s| Some(s) != skills_hint.as_ref())].into_iter().flatten().collect::<Vec<_>>().join("\n");
        let install = Button::new(skills_label).enabled(can_install);
        let install = match why_not {
            _ if !install_tip.is_empty() => install.tip(install_tip),
            Some(why) => install.tip(why),
            None => install,
        };
        let install = match selected {
            Some(cli) if can_install => install.on_click(cx.msg(Msg::Providers(ProvidersMsg::InstallSkills(cli)))),
            _ => install,
        };
        // (That row's height as it is drawn below, for the account page's room: the busy
        // mark's, or its buttons', or its words' where they wrap.)
        let skills_row_h = if modern {
            BUSY_MARK
        } else {
            match if wide { &skills_hint } else { &skills_short } {
                Some(line) => (said_height(line, skills_said_w(programs_w)) - m::TIGHT).max(m::CONTROL_HEIGHT),
                None => m::CONTROL_HEIGHT,
            }
        };
        let skills_row = if modern {
            running.map(|op| {
                let step = match op.step {
                    Step::Checking => 0.1,
                    Step::Download => 0.25,
                    Step::Install => 0.5,
                    Step::Verify => 0.75,
                    _ => 0.9,
                };
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .gap(px(m::SPACING))
                    .items_center()
                    .child(olo_kit::widgets::busy_of(BUSY_MARK))
                    .child(div().flex_1().min_w_0().child(olo_kit::widgets::StatusBar::new(step).color(style::neutral_bar(&p))))
            })
        } else if fold {
            controls = controls.child(install);
            None
        } else {
            let row = div().flex().flex_row().items_center().gap(px(m::SPACING)).w_full();
            let said = match if wide { skills_hint } else { skills_short } {
                Some(line) if said_height(&line, skills_said_w(programs_w)) > style::SMALL_SIZE * style::LINE_HEIGHT + m::TIGHT + 1.0 => {
                    div().flex_1().min_w_0().child(StringView::new(line).small(true).dim(true).wrap(true))
                }
                Some(line) => div().flex_1().min_w_0().child(StringView::new(line).small(true).beside(style::PLAIN_SIZE).dim(true).cut_words(true).height(m::LABEL_ROW)),
                None => div().flex_1(),
            };
            let row = row.child(said);
            let row = if wide { row.child(Button::new("Skills…").on_click(cx.msg(Msg::Integrations(crate::integrations_tab::Action::View(true))))) } else { row };
            Some(row.child(install))
        };
        if let Some(cli) = managed {
            let mut section = div().w_full().flex_shrink_0().flex().flex_col().gap(px(m::TIGHT));
            let mut title = div().flex().flex_row().items_center().gap(px(m::TIGHT)).w_full();
            if back {
                title = title.child(ArrowButton::back("Show Agents").on_click(cx.msg(Msg::ShowSidebar)));
            }
            // (Tall or short, all of the page by one answer: the height its tall form
            // needs under this section, heading and table.)
            let section_h = if back { m::CONTROL_HEIGHT } else { m::LABEL_ROW } + m::TIGHT + olo_kit::widgets::list_height(PROGRAMS.len(), row_height, true);
            let tall_from = self.account_page_tall_from(cli, inner_w, section_h);
            let mut skills_fault = skills_fault;
            let mut failed = skills_fault.take_if(|_| details.is_some_and(|s| s.version.is_none() && s.operation.as_ref().is_some_and(|op| op.step == Step::Failed)));
            let extra = fault_room(&failed, inner_w).min((2. * style::SMALL_SIZE * style::LINE_HEIGHT).ceil() + m::TIGHT);
            let tall = page_h >= tall_from + extra;
            if !tall {
                // A one-row table can show Claude while the controls still belong to Codex.
                let names = PROGRAMS.iter().map(|c| SharedString::from(c.display_name())).collect::<Vec<_>>();
                let selected = PROGRAMS.iter().position(|&c| c == cli).unwrap_or_default();
                let menu = MenuField::new("account-program", names, selected)
                    .opener(&self.pool_pane.program_menu)
                    .on_change(cx.msg_with(|i: &usize| provider_accounts::event(provider_accounts::Event::Program(*i))));
                // Keep one account row above its footer. Where another
                // line would cost that row, use the space beside Program.
                let least = 3. * m::CONTROL_HEIGHT + m::LABEL_ROW + 4. * m::TIGHT + olo_kit::widgets::list_height(1, m::LIST_ROW, false);
                if page_h < least + extra
                    && let Some(error) = failed.take()
                {
                    let menu = menu.name("Program:");
                    let room = inner_w - menu.natural_width() - m::TIGHT - if back { m::CONTROL_HEIGHT + m::TIGHT } else { 0. };
                    let line = install_error(error, room, 1, warning_ink_on(p.panel_background, &p), "program-install-error");
                    title = title.child(menu).child(div().flex_1().min_w_0().child(line));
                } else {
                    let menu = if inner_w >= 460. {
                        let mode = olo_kit::tr!("{} signs in with:", cli.display_name());
                        menu.label("Program:").divider(olo_kit::widgets::divider_for(&[&mode]))
                    } else {
                        menu.name("Program:")
                    };
                    title = title.child(menu);
                }
                section = section.child(title);
            } else {
                let count = olo_kit::words::count(PROGRAMS.len() as u64, "1 program", "{n} programs");
                section = section.child(title.child(div().flex_1().min_w_0().child(Self::table_heading("Agent Programs", count))));
                let height = olo_kit::widgets::list_height(PROGRAMS.len(), row_height, true);
                section = section.child(div().h(px(height)).w_full().child(programs));
            }
            let page_h = if let Some(error) = failed {
                let line = install_error(error, inner_w, 2, warning_ink_on(p.panel_background, &p), "program-install-error");
                section = section.child(line);
                page_h - extra
            } else {
                page_h
            };
            // (The section's other rows, where the page has their height over what its tall
            // form needs: each a plain `StringView`, a control's height, under a gap.)
            let lines = [&skills_fault, &quota].into_iter().flatten().count() as f32;
            let more = skills_row.as_ref().map_or(0., |_| skills_row_h + m::TIGHT) + lines * (m::CONTROL_HEIGHT + m::TIGHT);
            if page_h >= 420. && page_h >= tall_from + more {
                if let Some(skills) = skills_row { section = section.child(skills); }
                for line in [skills_fault, quota].into_iter().flatten() {
                    section = section.child(StringView::new(line).small(true).color(warning_ink_on(p.panel_background, &p)).cut_words(true));
                }
            }
            return self.account_page(cli, section.into_element(), inner_w, page_h, tall, cx);
        }

        if show_sign_in {
            let mut sign_in = Button::new("Sign In…").enabled(can_sign_in);
            if let Some(help) = chosen.as_ref().and_then(|c| c.pi_help()) {
                sign_in = sign_in.tip(olo_kit::words::tr(help));
            }
            controls = controls.child(match selected {
                Some(cli) => sign_in.on_click(cx.msg(Msg::OpenProviderLoginDialog(cli))),
                None => sign_in,
            });
        }

        // (Its list is as tall as its programs; in a tile too short for that it has the
        // room there is, two rows at the least, and scrolls.)
        // (Each part under a heading as the window's other tabs have them, a bold name
        // with its count at the right over a well: group boxes here made three kinds of
        // heading in one window. The way back to the agents is in the first.)
        // Count a missing program separately from a missing sign-in.
        let program_faults: Vec<crate::badges::Fault> = faults.iter().filter(|f| matches!(f.of, crate::badges::FaultOf::Program(_))).cloned().collect();
        let programs_said = crate::badges::faults_counted(&program_faults, true).unwrap_or_else(|| olo_kit::words::count(PROGRAMS.len() as u64, "1 program", "{n} programs"));
        let mut programs_head = div().flex().flex_row().items_center().gap(px(m::TIGHT)).w_full().flex_shrink_0();
        if self.back_in_page() {
            programs_head = programs_head.child(ArrowButton::back("Show Agents").on_click(cx.msg(Msg::ShowSidebar)));
        }
        programs_head = programs_head.child(div().flex_1().min_w_0().child(Self::table_heading("Agent Programs", programs_said)));
        let mut programs_box = div().flex().flex_col().gap(px(m::TIGHT)).w_full().min_w_0().children(headed.then_some(programs_head));
        let programs = if titled { programs } else { programs.no_header() };
        programs_box = if scrolls {
            programs_box.flex_shrink_0().child(div().h(px(olo_kit::widgets::list_height(1, row_height, false))).w_full().flex_shrink_0().child(programs))
        } else if squat {
            programs_box.flex_1().min_h_0().child(div().flex_1().min_h(px(olo_kit::widgets::list_height(least_rows, row_height, titled))).w_full().child(programs))
        } else {
            programs_box.flex_shrink_0().child(div().h(px(olo_kit::widgets::list_height(PROGRAMS.len(), row_height, true))).w_full().flex_shrink_0().child(programs))
        };
        let list = self.program_list.clone();
        let context = cx.msg_with(|(row, at): &(usize, olo_kit::Point<olo_kit::Pixels>)| Msg::Providers(ProvidersMsg::Context(*row, *at)));
        let mut programs_box = programs_box.child(div().w_full().pt(px(2.0)).flex_shrink_0().child(controls)).on_window_key_down(move |e: &olo_kit::KeyDownEvent, wcx: &mut olo_kit::WindowCx| {
            if modern
                && list.is_focused(wcx)
                && (e.keystroke.key == "menu" || e.keystroke.key == "f10" && e.keystroke.modifiers.shift)
                && let Some(row) = list.selected_row().and_then(|r| list.shown_row(r))
            {
                wcx.stop_propagation();
                context(&(row, list.row_bounds(row).center()), wcx);
            }
        });
        if let Some(skills_row) = skills_row {
            programs_box = programs_box.child(div().w_full().flex_shrink_0().child(skills_row));
        }
        let warning_line = |said: String| StringView::new(said).small(true).color(warning_ink_on(p.panel_background, &p)).wrap(true);
        if let Some(said) = program_fault {
            programs_box = programs_box.child(div().w_full().flex_shrink_0().child(warning_line(said)));
        }
        if let Some((said, at)) = &mode_fault {
            let line = provider_accounts::mode_line(said, at, warning_ink_on(p.panel_background, &p), &p);
            programs_box = programs_box.child(div().w_full().flex_shrink_0().child(line));
        }
        for said in [skills_fault, quota].into_iter().flatten() {
            programs_box = programs_box.child(div().w_full().flex_shrink_0().child(warning_line(said)));
        }

        // ---- Token Manager ----
        let stacked = (pool_w < 480. && (beside || !squat || failed)) || (pool_w < inline_w && (beside || !keep_inline));
        let ink = style::c(olo_theme::readable(p.failure, p.panel_background, 4.5));
        let status = if failed {
            let (width, rows) = if stacked { (pool_w, 2) } else { (pool_w - buttons_w, 1) };
            install_error(line, width, rows, ink, "pool-install-error")
        } else {
            let view = StringView::new(line).small(true);
            let view = if fault { view.color(ink) } else { view.dim(true) };
            if stacked { view.wrap(true).into_element() } else { view.cut_words(true).beside(style::PLAIN_SIZE).height(m::LABEL_ROW).into_element() }
        };
        let mut pool_head = div().flex().flex_row().items_center().gap(px(m::SPACING)).w_full();
        let mut pool_said = None;
        if stacked {
            pool_head = pool_head.justify_end();
            pool_said = Some(status);
        } else {
            pool_head = pool_head.child(div().flex_1().min_w_0().child(status));
        }
        if let Some(label) = mend {
            let action = match label {
                "Install" => ProvidersMsg::ChangePool(PoolChange::Install),
                "Update" => ProvidersMsg::ChangePool(PoolChange::Update),
                "Start" => ProvidersMsg::ChangePool(PoolChange::Start),
                _ => ProvidersMsg::Retry,
            };
            pool_head = pool_head.child(Button::new(label).default(self.page_default()).on_click(cx.msg(Msg::Providers(action))));
        }
        pool_head = pool_head.child(Button::new(self.pool_button()).enabled(self.conn.is_some() && self.pool_pane.doing.is_none()).on_click(cx.msg(Msg::Providers(ProvidersMsg::Manage))));

        let pool_title = if self.pool_is_the_desktops() {
            olo_kit::tr!("Token Manager").to_owned()
        } else if let Some(host) = self.connection_name().in_sentence() {
            olo_kit::tr!("Token Manager on {}", host)
        } else {
            olo_kit::tr!("This computer’s Token Manager").to_owned()
        };
        let pool_count = olo_kit::words::count(self.pool.accounts.len() as u64, "1 account", "{n} accounts");
        let mut pool_box = div().flex().flex_col().gap(px(m::TIGHT)).w_full().min_w_0().child(Self::table_heading(pool_title, pool_count)).children(pool_said).child(pool_head);
        if !short {
            let mut acc_cols: Vec<Column> = if wide {
                let cols = vec![
                    Column::new("Account", (pool_table_w - 480.0).max(130.0)),
                    Column::new("Provider", 80.0),
                    Column::new("Status", 110.0),
                    Column::new("Quota Left", 150.0),
                    Column::new("Req/hr", 60.0).right(),
                    Column::new("Today", 80.0).right(),
                ];
                crate::fit_titles(cols, 0, 130.0)
            } else {
                crate::fit_titles(vec![Column::new("Account", (pool_table_w - 190.0).max(80.0)), Column::new("Status", 90.0), Column::new("Quota Left", 100.0)], 0, 80.0)
            };
            provider_column_limits(&mut acc_cols);
            let acc_titles: &[&'static str] = if wide { &["Account", "Provider", "Status", "Quota Left", "Req/hr", "Today"] } else { &["Account", "Status", "Quota Left"] };
            // (Sorted as the programs are: a status by how much it wants the person, quota and
            // counts as numbers, an account with none last.)
            self.sorted(cx, "armada-pool-accounts", &self.pool_account_list, acc_titles, self.pool.accounts.len(), |row, title| {
                let acc = &self.pool.accounts[row];
                match title {
                    "Account" => sort_text(&acc.label),
                    "Provider" => sort_text(&acc.provider),
                    "Status" => account_status(&acc.status).0.sort_key(),
                    "Quota Left" => acc.quota_remaining_pct.map_or(SortKey::None, |q| SortKey::Number(f64::from(q))),
                    "Req/hr" => SortKey::Number(acc.requests_hour as f64),
                    _ => SortKey::Number(acc.tokens_today as f64),
                }
            });
            let accounts = ColumnListView::new(cx, "armada-pool-accounts", &self.pool_account_list, acc_cols, self.pool.accounts.len(), move |this: &Self, cell: &mut Cell, g: &mut Painter| {
                let Some(acc) = this.pool.accounts.get(this.pool_account_list.app_row(cell.row)) else { return };
                let p = theme::palette();
                let row_bg = if cell.selected { p.list_selected_background } else { p.document_background };
                let quiet = if cell.selected { cell.text_color } else { style::secondary_text(&p) };
                let (status_col, quota_col) = if wide { (2, 3) } else { (1, 2) };
                match cell.column {
                    0 => match &acc.email {
                        Some(email) if wide && email != &acc.label => cell.text(g, format!("{} · {email}", acc.label)),
                        _ => cell.text(g, acc.label.clone()),
                    },
                    c if c == status_col => {
                        let (mark, said) = account_status(&acc.status);
                        let dot_x = cell.bounds.left() + px(m::CELL_INSET + 4.0);
                        paint_status_mark(g, point(dot_x, cell.bounds.center().y), 7.5, mark, row_bg);
                        let ink = match mark {
                            StatusMark::Warning => warning_ink_on(row_bg, &p),
                            StatusMark::Error if !cell.selected => style::c(olo_theme::readable(p.failure, row_bg, 4.5)),
                            StatusMark::Off => quiet,
                            _ => cell.text_color,
                        };
                        let left = dot_x + px(8.0);
                        style::label_fit(
                            g,
                            left,
                            cell.bounds.center().y,
                            style::Align::Left,
                            said,
                            style::PLAIN_SIZE,
                            style::ui_font(FontWeight::NORMAL),
                            ink,
                            (cell.bounds.right() - left - px(4.0)).max(px(0.0)),
                        );
                        cell.say(said);
                    }
                    c if c == quota_col => {
                        let Some(pct) = acc.quota_remaining_pct.map(|q| q.clamp(0.0, 100.0)) else {
                            cell.text_with(g, "—", style::ui_font(FontWeight::NORMAL), quiet);
                            return;
                        };
                        let low = pct <= 25.0;
                        let said = format!("{pct:.0}%");
                        let ink = if low { warning_ink_on(row_bg, &p) } else { cell.text_color };
                        let num_right = cell.bounds.right() - px(m::CELL_INSET);
                        let num = style::label(g, num_right, cell.bounds.center().y, style::Align::Right, said.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL), ink);
                        let (bar_left, bar_right) = (cell.bounds.left() + px(m::CELL_INSET), num.left() - px(6.0));
                        if bar_right - bar_left > px(18.0) {
                            let bar = Bounds::from_corners(point(bar_left, cell.bounds.center().y - px(4.0)), point(bar_right, cell.bounds.center().y + px(4.0)));
                            level_bar(g, bar, pct / 100.0, Some(if low { style::c(WARNING_AMBER) } else { style::neutral_bar(&p) }), &p);
                        }
                        cell.say(said);
                    }
                    1 => cell.text_with(g, acc.provider.clone(), style::ui_font(FontWeight::NORMAL), quiet),
                    4 => cell.text(g, acc.requests_hour.to_string()),
                    5 => cell.text(g, format_tokens(acc.tokens_today)),
                    _ => {}
                }
            })
            .empty_text(if !wide {
                "No accounts yet."
            } else if self.pool_is_the_desktops() {
                "No accounts yet. Open Token Manager to add one."
            } else {
                "No accounts yet. Choose Open Token Manager… to sign in to one."
            });
            let accounts = sorts(accounts, cx, "armada-pool-accounts", &self.pool_account_list, acc_titles).fit_columns();
            // (No accounts: said as the window's empty lists are, not as a grey line in
            // a table of nothing. Its icon, words and title by the well's own height, the
            // boxes one under the other (the pool's table is only there): the room left
            // under the programs' box, its heading, list and controls, the pool's heading
            // and line, and the foot, with the sections' gaps. Guessed as the page less 250
            // points, it lost its icon in a well 288 points tall, half the smallest
            // screen's width, once the page's height was counted true, 2026-12-09.)
            let well_h = avail_h
                - (if self.back_in_page() { m::CONTROL_HEIGHT } else { m::LABEL_ROW }
                    + m::TIGHT
                    + olo_kit::widgets::list_height(PROGRAMS.len(), row_height, true)
                    + m::TIGHT
                    + 2.0
                    + m::CONTROL_HEIGHT)
                - (m::LABEL_ROW + m::TIGHT + m::CONTROL_HEIGHT + ring + m::TIGHT)
                - m::CONTROL_HEIGHT
                - 2.0 * m::SECTION;
            let listed: Element = if self.pool.accounts.is_empty() {
                let (title, detail) = (
                    "No accounts yet",
                    if self.pool_is_the_desktops() {
                        "Open Token Manager to sign in to a Claude or ChatGPT account. The programs set to use Token Manager share it."
                    } else {
                        "Choose Open Token Manager… to sign in to a Claude or ChatGPT account. The programs set to use Token Manager share it."
                    },
                );
                // (Its icon where its words, 128 points with it, have 24 over them at a
                // third of the well; its words without it where they have 10; else its
                // title alone.)
                if well_h >= 100.0 {
                    crate::armada_empty_well("token-pool", title, detail, well_h < 200.0)
                } else {
                    armada_empty_well_for("token-pool", title, detail, 0.0)
                }
            } else {
                accounts.into_element()
            };
            pool_box = pool_box.flex_1().min_h_0().child(div().mt(px(ring)).flex_1().min_h(px(olo_kit::widgets::list_height(2, m::LIST_ROW, true))).w_full().flex().flex_col().child(listed));
            // (The selected account's fault, said under its table as a program's is.)
            if let Some(said) = account_fault {
                pool_box = pool_box.child(div().w_full().flex_shrink_0().child(warning_line(said)));
            }
        }

        let checked = self.last_updated.map(|at| olo_kit::tr!("Updated {}", crate::hhmm(at)));
        let mut footer = div().flex().flex_row().items_center().justify_end().gap(px(m::SPACING)).w_full().flex_shrink_0();
        if let Some(checked) = checked {
            footer = footer.child(StringView::new(checked).small(true).beside(style::PLAIN_SIZE).dim(true).height(m::LABEL_ROW));
        }
        footer = footer.child(Button::new("Refresh").on_click(cx.listener(|this, _, cx| {
            this.refresh_provider_list(cx);
        })));

        if beside {
            // (Side by side: the programs and their controls; the pool's line and its
            // window's button, the foot under them.)
            let right = div().w(px(pool_w)).flex_shrink_0().h_full().flex().flex_col().gap(px(m::SPACING)).child(pool_box.flex_shrink_0()).child(div().flex_1().min_h_0()).child(footer);
            return div().flex().flex_row().gap(px(GUTTER)).size_full().child(div().flex_1().min_w_0().h_full().flex().flex_col().child(programs_box)).child(right).into_element();
        }
        if scrolls {
            // (The programs alone, and no foot: as in any page this short.)
            let scrolled = olo_kit::widgets::ScrollView::new(&self.providers_scroll).border(false).auto_hide(true).child(div().w_full().flex().flex_col().pr(px(m::STACK)).child(programs_box));
            return div().size_full().child(scrolled).into_element();
        }
        let mut page = div().flex().flex_col().gap(px(if squat { m::SPACING } else { m::SECTION })).size_full();
        page = page.child(programs_box);
        if !programs_only {
            page = page.child(if short { pool_box.flex_shrink_0() } else { pool_box });
        }
        if !squat {
            page = page.child(footer);
        }
        page.into_element()
    }
}

fn install_reason(text: &str) -> &str {
    text.trim_end().rsplit(['\n', '\r']).next().unwrap_or_default().trim_start()
}

/// When a host sends more than fits, keep the final lines with the reason.
/// The tip and the accessible label still carry the complete diagnostic.
fn install_error(text: String, width: f32, rows: usize, ink: Hsla, id: &'static str) -> Element {
    let view = |s: String| StringView::new(s).small(true).color(ink);
    let fit = |line: StringView| if rows == 1 { line.cut_words(true).beside(style::PLAIN_SIZE).height(m::LABEL_ROW) } else { line.lines(rows) };
    let full = view(text.clone());
    if !text.contains(['\n', '\r']) && full.lines_at(width) <= rows {
        return fit(full).into_element();
    }
    let reason = install_reason(&text);
    let font = style::ui_font(FontWeight::NORMAL);
    let room = width - f32::from(style::text_width("… ", style::SMALL_SIZE, font.clone())).ceil() - 1.;
    let mut wrapper = olo_kit::text_system().line_wrapper(font, px(style::SMALL_SIZE));
    let (previous, last) = wrapper.wrap_line(&[olo_kit::LineFragment::text(reason)], px(room.max(1.))).fold((0, 0), |(_, last), b| (last, b.ix));
    let start = if rows == 1 { last } else { previous };
    let last = fit(view(format!("… {}", reason[start..].trim_start()))).unlabelled();
    let label = div().w_full().agent("Label", text.clone()).agent_clickable(false).child(last);
    olo_kit::tip::on(label.into_element(), id, text)
}

/// The busy mark of a program's skills row, across and high.
const BUSY_MARK: f32 = 16.;

/// How tall a fault's sentence is on the tab, `width` across: its lines as they wrap in
/// the small font, and the gap above it (its box's).
pub(super) fn said_height(said: &str, width: f32) -> f32 {
    let mut wrapper = olo_kit::text_system().line_wrapper(style::ui_font(FontWeight::NORMAL), px(style::SMALL_SIZE));
    let lines = 1 + wrapper.wrap_line(&[olo_kit::LineFragment::text(said)], px(width.max(1.0))).count();
    (lines as f32 * style::SMALL_SIZE * style::LINE_HEIGHT).ceil() + m::TIGHT
}

#[derive(Clone, Copy)]
pub(crate) enum PoolChange {
    Install,
    Update,
    Start,
}

/// What the Providers tab's own controls say.
#[derive(Clone)]
pub(crate) enum ProvidersMsg {
    OpenProgram(CliKind),
    Stop(CliKind),
    Program(CliKind, Option<Page>),
    Context(usize, olo_kit::Point<olo_kit::Pixels>),
    Reviewed(std::sync::Weak<ArmadaConn>, Option<Page>, Result<Box<olo_armada_proto::programs::Editor>, String>),
    SelectProgram,
    ChangePool(PoolChange),
    /// Retry the operation that failed or ask the host again.
    Retry,
    /// The pool's own window of the host opened.
    Manage,
    /// Olo's skills put where this program reads them on the host (Install Skills).
    InstallSkills(CliKind),
}

/// A pool account's state as its row shows it: its mark, and its words in the person's
/// language.
fn account_status(status: &str) -> (StatusMark, &'static str) {
    match status {
        "healthy" => (StatusMark::Healthy, olo_kit::words::tr("Ready")),
        "paused" => (StatusMark::Off, olo_kit::words::tr("Paused")),
        "limited" => (StatusMark::Warning, olo_kit::words::tr("Out of quota")),
        "signed out" => (StatusMark::Error, olo_kit::words::tr("Signed out")),
        _ => (StatusMark::Off, "—"),
    }
}

/// The Providers tab in the tiles where its page is shortest or narrowest, and at the
/// window's least size, in the states that take its height: a program at fault (its
/// sentence under the list, the skills' words beside Install Skills), each program at its
/// worst (not signed in, its Install Skills refused in a daemon's longest words, an account
/// at fault), and nothing at fault with a long account name. (Tiled on the layout lint's
/// default screen, a third of its height, the fault's sentence ran 10 points under the
/// tab's foot, 2026-12-09: its height and the skills' were counted at the page's width,
/// and drawn in the programs' column, and the window told the page 18 points more than it
/// had. At 614 × 230, the window's least height, the skills' refusal ran 3 points under
/// it the same day: nothing was left to give way.)
#[cfg(test)]
mod tests {
    use super::*;
    use olo_armada_proto::{AgentState, AgentView, PoolAccountInfo};

    #[test]
    fn opening_token_manager_reaps_the_child_when_it_closes() {
        // A private copy of the test exits in place of Token Manager.
        let test = "providers::tests::opening_token_manager_reaps_the_child_when_it_closes";
        let invocation = crate::test_invocation::Invocation { marker: "OLO_ARMADA_TEST_POOL_CHILD", test, args: &["--exact", test] };
        if invocation.is_child() {
            return;
        }
        let dir = crate::test_dir::TestDir::new("pool-child");
        let mut program = std::process::Command::new(std::env::current_exe().unwrap());
        invocation.prepare(program.env_clear()).env("HOME", dir.as_path()).env("TMPDIR", dir.as_path()).stdout(std::process::Stdio::null());
        let pid = open_desktop_pool(program).unwrap();
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            // WNOWAIT leaves the child for the launcher's own waiter.
            let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
            // SAFETY: wait for this test's child only, with writable storage for its status.
            if unsafe { libc::waitid(libc::P_PID, pid, info.as_mut_ptr(), libc::WEXITED | libc::WNOWAIT | libc::WNOHANG) } < 0 {
                assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::ECHILD));
                return;
            }
            if std::time::Instant::now() >= until {
                // SAFETY: reap the test child on failure if the launcher left it behind.
                let status = unsafe { libc::waitpid(pid as libc::pid_t, std::ptr::null_mut(), libc::WNOHANG) };
                assert_ne!(status, 0, "the test child did not exit");
                assert_ne!(status, pid as libc::pid_t, "Armada left Token Manager unreaped");
                assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::ECHILD));
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// What the tab is shown with.
    #[derive(Clone)]
    struct Shown {
        providers: Vec<ProviderConfigInfo>,
        agents: Vec<AgentView>,
        pool: PoolStatus,
        /// The program whose Install Skills was refused, chosen, and the daemon's words.
        skills_refused: Option<(CliKind, &'static str)>,
    }

    fn program(cli: CliKind, signed_in: bool, email: Option<&str>, skills: SkillsStand) -> ProviderConfigInfo {
        serde_json::from_value(serde_json::json!({
            "cli": cli, "display_name": cli.display_name(), "supports_pool": matches!(cli, CliKind::Claude | CliKind::Codex), "use_token_pool": false,
            "cli_available": true, "direct_signed_in": signed_in, "direct_email": email, "skills": skills,
        }))
        .unwrap()
    }

    fn agent(handle: &str, cli: CliKind) -> AgentView {
        serde_json::from_value(serde_json::json!({ "agent_id": handle, "handle": handle, "tree_id": "t", "cli": cli, "cwd": "/var/tmp", "state": AgentState::Idle, "updated_at": 0 })).unwrap()
    }

    fn account(id: &str, label: &str, status: &str) -> PoolAccountInfo {
        serde_json::from_value(serde_json::json!({ "id": id, "provider": "claude", "label": label, "enabled": true, "priority": 0, "status": status, "requests_hour": 3, "tokens_today": 41_000 })).unwrap()
    }

    /// The window on its Providers tab, its first fault's row chosen as the tab opens.
    fn on_providers(shown: Shown, cx: &mut Cx<ArmadaApp>) -> ArmadaApp {
        let config = ClientConfig { hosts: Vec::new(), active_host_id: None, ..Default::default() };
        let mut app = ArmadaApp::with_config(None, config, cx);
        app.connecting = true;
        app.tab = MainTab::TokenPool;
        app.providers = shown.providers;
        app.agents = shown.agents;
        app.pool = shown.pool;
        if let Some((cli, why)) = shown.skills_refused {
            app.skills_pane.failed = Some((cli, skills_refusal(why.into())));
        }
        app.show_first_fault(cx);
        // (The program whose Install Skills was pressed is the one chosen.)
        if let Some(row) = shown.skills_refused.and_then(|(cli, _)| PROGRAMS.iter().position(|c| *c == cli)) {
            app.program_list.select_row(row);
        }
        if app.program_list.state().single().is_none() && app.pool_account_list.state().single().is_none() {
            app.program_list.state_mut().select(0);
        }
        app
    }

    /// What of the Providers page, as the window drew it `h` tall, ends under the page's
    /// foot: its words and controls (its lists' rows scroll in their wells, and what a
    /// scroll view has out of view is said where it shows, or not at all). The lint
    /// measures a thing against the box it starts in, so a line that starts under the page
    /// is seen by neither of its checks: this one is the page's own. The foot as `body`
    /// lays it: over the status line (none under 270 points), the room under the tabs, and
    /// the tab view's inset, or, folded, the foot it keeps over the status line or, with
    /// none, the window's inset.
    fn under_the_foot(nodes: &[olo_kit_base::commands::UiNode], h: f32) -> Vec<String> {
        let folded = nodes.iter().any(|n| n.role == "ComboBox" && n.name.as_deref() == Some("Section"));
        let status = if h >= 270.0 { 22.0 } else { 0.0 };
        let edge = if h < TIGHT_WINDOW_H { 4.0 } else { m::SPACING };
        let inset = if !folded { m::WINDOW_INSET } else if status > 0.0 { m::SECTION - m::SPACING } else { m::WINDOW_INSET - edge };
        let foot = h - status - edge - inset;
        // (The page: right of the agents' column where it is shown, over the status line.)
        let left = nodes.iter().find(|n| n.role == "Splitter").map_or(0.0, |s| s.x + s.width);
        nodes
            .iter()
            .filter(|n| !n.offscreen && n.x >= left && n.y < h - status && !matches!(n.role.as_str(), "Window" | "Row" | "ColumnHeader" | "ScrollBar") && !n.name.as_deref().is_some_and(|s| s.starts_with("Scroll ")))
            .filter(|n| n.y + n.height > foot + 0.5)
            .map(|n| format!("{} {:?} ends at {:.1}, under the page's foot at {foot:.1}", n.role, n.name.as_deref().unwrap_or(""), n.y + n.height))
            .collect()
    }

    /// At this width the sidebar first fits beside Providers. Check the page on
    /// both sides of the change, including its least width beside the sidebar.
    fn beside_sidebar(lint: &mut olo_kit::lint::Lint, shown: &Shown) -> f32 {
        let width = crate::SIDEBAR_MIN + crate::REST_MIN;
        let mut beside = |w| {
            let one = shown.clone();
            lint.trees(&WindowOptions::new("Olo Agent Armada", w, crate::MIN_HEIGHT), move |cx| on_providers(one.clone(), cx))[0].1.iter().any(|n| n.role == "Splitter")
        };
        assert!(!beside(width - 2.) && beside(width));
        width
    }

    #[test]
    fn providers_offer_only_actions_that_match_the_host_program() {
        let mut lint = olo_kit::lint::Lint::new();
        let newer = "Token Manager on this host is newer. Update Olo on this computer.";
        for (answer, status, action) in [
            ("link old\nversion olo-pool-host 2\nstopped\n", "Installed, but its service isn’t running.", Some("Start")),
            ("none\n", "Not installed. Agents on this host use each program’s own sign-in.", remote::carried().then_some("Install")),
            ("version olo-pool-host 3\nstopped\n", "This version of Olo can’t manage Token Manager on this host.", None),
            ("link next\nversion olo-pool-host 99\nstopped\n", newer, None),
            ("link next\nversion olo-pool-host 3\nstatus {\"version\":99,\"accounts\":[]}\n", newer, None),
            ("link old\nversion olo-pool-host 2\nstatus {\"accounts\":[]}\n", "This version of Olo can’t manage Token Manager on this host.", remote::carried().then_some("Update")),
        ] {
            let trees = lint.trees(&WindowOptions::new("Olo Agent Armada", 1280., 800.), move |cx| {
                let shown = Shown { providers: vec![program(CliKind::Pi, true, None, SkillsStand::Current)], agents: vec![], pool: PoolStatus::default(), skills_refused: None };
                let mut app = on_providers(shown, cx);
                app.program_list.select_row(3);
                app.pool_pane.answered(Ok(remote::read_probe(answer)));
                app
            });
            let nodes = &trees[0].1;
            assert!(nodes.iter().any(|n| n.name.as_deref() == Some(olo_kit::words::tr(status))), "{answer}");
            for label in ["Install", "Start", "Update"] {
                let shown = nodes.iter().any(|n| n.role == "Button" && n.name.as_deref() == Some(olo_kit::words::tr(label)));
                assert_eq!(shown, action == Some(label), "{label} on {answer}");
            }
        }
    }

    #[test]
    fn providers_show_the_install_error_and_keep_try_again_in_reach() {
        use crate::projects::test_host::{ask, drawn_sized};
        use olo_kit::lint;

        let _lint = lint::Lint::new();
        let reason = "cat: write error: No space left on device";
        let message = olo_kit::tr!("Token Manager couldn’t be put there: {}", reason);
        let error = message.clone();
        let window = open_window(WindowOptions::new("Olo Agent Armada", 1254., 752.), move |cx| {
            let shown = Shown { providers: vec![program(CliKind::Pi, true, None, SkillsStand::Current)], agents: vec![], pool: PoolStatus::default(), skills_refused: None };
            let mut app = on_providers(shown, cx);
            app.program_list.select_row(3);
            app.pool_pane.change = Some(PoolChange::Install);
            app.pool_pane.ended(Err(error));
            app
        });
        let retry = olo_kit::words::tr("Try Again");
        for (width, height) in [(1254., 752.), (530., 357.), (618., 356.), (346., 700.), (1254., 223.)] {
            let (nodes, _) = drawn_sized(&window, width, height, move |nodes| nodes.iter().any(|n| n.name.as_deref() == Some(retry)));
            let label = nodes.iter().find(|n| n.role == "Label" && n.name.as_deref() == Some(&message)).expect("the full installation error");
            let button = nodes.iter().find(|n| n.role == "Button" && n.name.as_deref() == Some(retry)).unwrap();
            assert!(!label.offscreen && !label.clickable && !button.offscreen && button.enabled && button.clickable && button.y + button.height <= height);
            // The label already exposed the whole message when the drawing stopped at “write…”.
            let cut = lint::drawn(&window, move |cx| cx.cut_texts().iter().any(|(_, text)| text.contains(reason)));
            assert!(!cut, "the host's reason is cut at {width} × {height}");
            if width == 530. || width == 618. {
                assert!(label.y + label.height <= button.y, "the message needs the row above Try Again");
            }
        }
        let long = format!("{}\nNo space left on device", "A host diagnostic. ".repeat(20));
        let failure = long.clone();
        ask(&window, move |app, cx| {
            app.pool_pane.ended(Err(failure));
            cx.invalidate();
        });
        let (nodes, _) = drawn_sized(&window, 530., 357., |nodes| nodes.iter().any(|n| n.name.as_deref().is_some_and(|s| s.contains("A host diagnostic"))));
        assert!(nodes.iter().any(|n| n.name.as_deref() == Some(&long) && !n.clickable && !n.offscreen));
        assert!(lint::drawn(&window, olo_kit::review::drawn_text).iter().any(|t| t.label.ends_with("No space left on device")));
        window.close();
    }

    #[test]
    fn providers_replace_a_failed_update_when_token_manager_reports_a_stop() {
        let mut lint = olo_kit::lint::Lint::new();
        for (answer, button) in [("status {\"accounts\":[]}", "Try Again"), ("stopped", "Start")] {
            let trees = lint.trees(&WindowOptions::new("Olo Agent Armada", 1280., 800.), move |cx| {
                let shown = Shown { providers: vec![program(CliKind::Pi, true, None, SkillsStand::Current)], agents: vec![], pool: PoolStatus::default(), skills_refused: None };
                let mut app = on_providers(shown, cx);
                app.program_list.select_row(3);
                app.connected_host_id = Some("box".into());
                app.pool_pane.change = Some(PoolChange::Update);
                app.pool_pane.ended(Err("The connection closed.".into()));
                let report = remote::read_probe(&format!("link old\nversion olo-pool-host 2\n{answer}\n"));
                app.message(Msg::PoolStood("box".into(), Ok(report), Asked::Told), cx);
                app
            });
            for label in ["Try Again", "Start"] {
                let shown = trees[0].1.iter().any(|n| n.role == "Button" && n.name.as_deref() == Some(olo_kit::words::tr(label)));
                assert_eq!(shown, label == button, "{label} after {answer}");
            }
        }
    }

    #[test]
    fn providers_recheck_update_and_start_without_installing_a_missing_service() {
        use crate::heard_while_listed::{host, local, window_of};
        use crate::projects::test_host::ask;
        use std::sync::atomic::{AtomicBool, Ordering};

        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("providers-change");
        let sock = dir.join("host.sock");
        let _host = host(&sock, true, vec![], vec![], vec![]);
        let reply = Arc::new(std::sync::Mutex::new("link old\nversion olo-pool-host 2\nstatus {\"accounts\":[]}\n"));
        let changed = Arc::new(AtomicBool::new(false));
        let (answer, wrote) = (reply.clone(), changed.clone());
        crate::transport::test_roads::shell_answers(&sock, move |command| {
            if command.contains("olo-pool-host") {
                if command.contains("--version") && command.contains("ctl") {
                    return (true, (*answer.lock().unwrap()).into());
                }
                wrote.store(true, Ordering::Relaxed);
            }
            (false, String::new())
        });
        let window = window_of(vec![local("box", &sock)]);
        olo_kit::lint::until_drawn(&window, "the old running service", |app, _| app.pool_pane.known().is_some_and(|s| s.running));
        for (command, next, status) in [
            ("providers.pool_update", "link old\nversion olo-pool-host 2\nstopped\n", "Installed, but its service isn’t running."),
            ("providers.pool_start", "none\n", "Not installed. Agents on this host use each program’s own sign-in."),
            ("providers.pool_install", "link next\nversion olo-pool-host 99\nstopped\n", "Token Manager on this host is newer. Update Olo on this computer."),
        ] {
            // The host changes after the offer appears and before the person chooses it.
            *reply.lock().unwrap() = next;
            ask(&window, move |app, cx| {
                app.tab = MainTab::TokenPool;
                app.program_list.select_row(3);
                assert!(app.provider_command(command, cx));
            });
            olo_kit::lint::until_drawn(&window, status, move |app, _| app.pool_pane.doing.is_none() && app.pool_pane.stands == Some(Ok(remote::read_probe(next))));
            let nodes = olo_kit::lint::nodes(&window);
            assert!(nodes.iter().any(|n| n.name.as_deref() == Some(olo_kit::words::tr(status))), "{command} kept offering Try Again");
            assert!(!changed.load(Ordering::Relaxed), "{command} tried to change the host");
        }
        window.close();
    }

    #[test]
    fn pi_host_shows_what_to_check_without_offering_armada_sign_in() {
        let mut lint = olo_kit::lint::Lint::new();
        let host = agent("lead", CliKind::Pi);
        let mut private = agent("worker", CliKind::Pi);
        private.env_names.push("OPENAI_API_KEY".into());
        let mut folder = agent("other", CliKind::Pi);
        folder.env_names.push("PI_CODING_AGENT_DIR".into());
        let seeded = AgentView { pi_default_folder: true, ..folder.clone() };
        let mut with_key = seeded.clone();
        with_key.env_names.push("OPENAI_API_KEY".into());
        for (signed, detail, agents, status) in [
            (false, None, vec![], "Not signed in"),
            (true, Some("Direct host endpoint configuration"), vec![host.clone()], "Check Pi settings"),
            (false, Some("Check Pi settings"), vec![host.clone()], "Check Pi settings"),
            (false, None, vec![seeded], "Sign in needed"),
            (false, None, vec![with_key], "Not signed in"),
            (false, None, vec![private.clone(), folder], "Not signed in"),
            (false, None, vec![private, host.clone()], "Sign in needed"),
            (true, Some("Pi credentials configured"), vec![host], "Ready"),
        ] {
            let mut pi = program(CliKind::Pi, signed, None, SkillsStand::Current);
            pi.direct_detail = detail.map(str::to_owned);
            let shown = Shown {
                providers: vec![pi],
                agents,
                pool: PoolStatus::default(),
                skills_refused: None,
            };
            let trees = lint.trees(&WindowOptions::new("Olo Agent Armada", 1160., 720.), move |cx| {
                let app = on_providers(shown.clone(), cx);
                app.program_list.select_row(3);
                assert_eq!(app.provider_faults().len(), usize::from(status == "Sign in needed"), "{status}");
                app
            });
            let nodes = &trees[0].1;
            let row = nodes.iter().filter(|n| n.role == "Row").filter_map(|n| n.name.as_deref()).find(|s| s.contains("Pi")).unwrap();
            assert!(row.contains(status), "{row}");
            let mode = nodes.iter().find(|n| n.role == "ComboBox" && n.name.as_deref() == Some("Pi signs in with")).expect("Pi's sign-in method");
            assert!(row.contains("Its endpoint settings"), "{row}");
            assert_eq!((mode.value.as_deref(), mode.enabled), (Some("Its endpoint settings"), false));
            assert!(!nodes.iter().any(|n| n.name.as_deref() == Some("Sign In…") && n.enabled));
            if status == "Check Pi settings" {
                assert!(nodes.iter().any(|n| n.name.as_deref().is_some_and(|s| s.contains("auth.json"))));
            } else if !signed {
                assert!(nodes.iter().any(|n| n.name.as_deref().is_some_and(|s| s.contains("/login"))));
            }
        }
    }

    #[test]
    fn providers_keeps_two_rows_and_the_sign_in_warning_under_both_notices() {
        use crate::projects::test_host::{ask, drawn_sized};
        let _lint = olo_kit::lint::Lint::new();
        let window = crate::tree_rows::with_both_notices();
        ask(&window, |app, cx| {
            app.tab = MainTab::TokenPool;
            app.providers = PROGRAMS.map(|cli| program(cli, cli != CliKind::Claude, None, SkillsStand::Current)).to_vec();
            app.agents = vec![agent("b-plan", CliKind::Claude), agent("b-tests", CliKind::Claude)];
            app.program_list.select_row(0);
            cx.invalidate();
        });
        for (height, heading, titles) in [(crate::MIN_HEIGHT, false, true), (223.0, true, true), (230.0, true, true), (250.0, true, true), (280.0, true, true)] {
            let (nodes, _) = drawn_sized(&window, 1254.0, height, |nodes| nodes.iter().any(|n| n.role == "Button" && n.name.as_deref() == Some("Sign In…")));
            let rows = ask(&window, |app, _| f32::from(app.program_list.rows_bounds().size.height));
            assert!(rows >= 2.0 * m::LIST_ROW, "at {height} pt the programs have {rows} pt for rows");
            let warning = nodes.iter().find(|n| n.role == "Label" && n.name.as_deref().is_some_and(|s| s.contains("b-plan"))).expect("sign-in warning");
            assert!(!warning.offscreen && warning.y + warning.height <= height - m::WINDOW_INSET - 4.0, "{height}: {warning:?}");
            assert_eq!(nodes.iter().any(|n| n.name.as_deref() == Some("Agent Programs")), heading, "{height}");
            assert_eq!(nodes.iter().any(|n| n.role == "ColumnHeader" && n.name.as_deref() == Some("Program")), titles, "{height}");
            if !titles {
                let row = nodes.iter().find(|n| n.role == "Row" && n.name.as_deref().is_some_and(|s| s.contains("Claude Code"))).expect("Claude Code row");
                for title in ["Program", "Signs In With", "Account", "Skills", "Status"] {
                    assert!(row.name.as_deref().unwrap().contains(title), "{title} missing from {row:?}");
                }
            }
        }
        window.close();
    }

    #[test]
    fn providers_explains_an_unknown_quota_reply_for_the_selected_program() {
        use crate::projects::test_host::{ask, drawn_sized};
        let _lint = olo_kit::lint::Lint::new();
        let window = crate::tree_rows::with_both_notices();
        ask(&window, |app, cx| {
            app.tab = MainTab::TokenPool;
            app.providers = PROGRAMS.map(|cli| program(cli, true, None, SkillsStand::Current)).to_vec();
            let mut agy = serde_json::to_value(&app.providers[2]).unwrap();
            agy["quota_issue"] = serde_json::json!({"reason":"output","version":[1,5,31]});
            app.providers[2] = serde_json::from_value(agy).unwrap();
            app.program_list.select_row(2);
            cx.invalidate();
        });
        let (nodes, _) = drawn_sized(&window, 1254.0, crate::MIN_HEIGHT, |nodes| nodes.iter().any(|n| n.role == "Row"));
        let line = nodes.iter().find(|n| n.role == "Label" && n.name.as_deref().is_some_and(|s| s.contains("Antigravity 1.5.31"))).expect("missing quota explanation");
        assert!(!line.offscreen && line.y + line.height <= crate::MIN_HEIGHT);
        window.close();
    }

    #[test]
    fn ui_lint_the_providers_tab_fits_every_tile() {
        let mut lint = olo_kit::lint::Lint::new();
        let users = vec![agent("b-plan", CliKind::Claude), agent("b-tests", CliKind::Claude), agent("cx", CliKind::Codex)];
        let others = |skills: SkillsStand| {
            vec![
                program(CliKind::Codex, true, Some("dana@example.com"), skills),
                program(CliKind::Antigravity, false, None, skills),
                program(CliKind::Pi, false, None, skills),
            ]
        };
        // (Every program used and none signed in, Codex set to the pool, which has no ChatGPT
        // account (its longest sentence: two lines at 614 points, and with the refusal's two
        // the page scrolls), every one's skills older, an account of the pool signed out;
        // `cli`'s Install Skills refused in the words a daemon with a state folder of its own
        // says, the longest a daemon has.)
        let worst = |cli: CliKind| Shown {
            providers: [CliKind::Claude, CliKind::Codex, CliKind::Antigravity, CliKind::Pi]
                .map(|c| ProviderConfigInfo { use_token_pool: c == CliKind::Codex, ..program(c, false, None, SkillsStand::Older) })
                .to_vec(),
            agents: [users.clone(), vec![agent("ag", CliKind::Antigravity), agent("pi-1", CliKind::Pi)]].concat(),
            pool: PoolStatus { running: true, accounts: vec![account("a1", "Work", "signed out"), account("a2", "Weekend", "healthy")], ..Default::default() },
            skills_refused: Some((
                cli,
                "this daemon keeps a state folder of its own (a test’s, a live case’s or a developer’s), so it writes no skills into the home it runs in: the account’s own daemon does",
            )),
        };
        let mut installing = worst(CliKind::Pi);
        for p in &mut installing.providers {
            let missing = p.cli == CliKind::Pi;
            p.cli_available = !missing;
            p.program = Some(serde_json::from_value(serde_json::json!({
                "target":{"host":"workshop","user":"dana","revision":1,"recipe":1,"cli":p.cli},
                "checked":true,"custom":false,"owned":false,
                "version":(!missing).then_some("1.2.3"),
                "detected":(!missing).then_some("/home/dana/bin/agent"),
                "operation":missing.then_some(serde_json::json!({"id":"pi","step":"verify"})),
            })).unwrap());
        }
        let states = [
            ("checking Pi after installation", installing),
            // (The lint's seed: Claude Code used and not signed in, its skills up to date, whose
            // words are the longest beside Install Skills. Counted at the page's width and drawn
            // in the programs' column, its fault's sentence ran past the page in a third.)
            ("a program at fault", Shown {
                providers: [vec![program(CliKind::Claude, false, None, SkillsStand::Current)], others(SkillsStand::Older)].concat(),
                agents: users.clone(),
                pool: PoolStatus::default(),
                skills_refused: None,
            }),
            // (Each program at its worst: the most sentences at once. The skills' refusal ran
            // under the page's foot in a third of the smallest screen, seen by the foot's check
            // alone, and at the window's least height.)
            ("Claude Code at its worst", worst(CliKind::Claude)),
            ("Codex at its worst", worst(CliKind::Codex)),
            ("Antigravity at its worst", worst(CliKind::Antigravity)),
            ("Pi at its worst", worst(CliKind::Pi)),
            // (Nothing at fault: the programs' count, "4 programs", at the heading's right, and a
            // long name in the list.)
            ("a long account name", Shown {
                providers: [vec![program(CliKind::Claude, true, Some("dana.longname-of-the-billing-team@subsidiary.example-holdings.com"), SkillsStand::Own)], others(SkillsStand::Current)].concat(),
                agents: users.clone(),
                pool: PoolStatus::default(),
                skills_refused: None,
            }),
        ];
        // (The window's content in each tile, as app_server's tiling gives it at 2× on the
        // smallest screen, 1280 × 800 points, and on the layout lint's own, 1512 × 982, to
        // the even point under it, so it is whole device pixels at 1.5× as a real window is:
        // a third of the height, a quarter and a third of the width, where the page is
        // shortest or narrowest. The halves have more of both.)
        // And the window's least size, and its least height where the tabs aren't folded and
        // the page has its back arrow's row: the narrowest width they unfold at there with the
        // state's counts, as the app decides it (548 points in most of these states). It was
        // 614: since found-3 the tabs are measured with their counts, so a fixed width could
        // be a folded page, or wider than the narrowest, unseen (with the lint's counts they
        // fold at 614 and unfold at 632, 2026-12-09).
        let tiles: &[(f32, f32)] = &[(1254.0, 223.0), (1254.0, 226.0), (1486.0, 286.0), (618.0, 356.0), (734.0, 448.0), (406.0, 752.0), (484.0, 934.0), (crate::MIN_WIDTH, crate::MIN_HEIGHT)];
        let mut found = Vec::new();
        let mut under = Vec::new();
        for (what, shown) in states {
            let unfolded = (beside_sidebar(&mut lint, &shown), crate::MIN_HEIGHT);
            for &(w, h) in tiles.iter().chain([&(unfolded.0 - 2., unfolded.1), &unfolded]) {
                let options = WindowOptions::new("Olo Agent Armada", w, h);
                let (one, two) = (shown.clone(), shown.clone());
                // (The Providers tab's own, as it opens: the window's other tabs, clicked by
                // the lint, are other tests'. The window is the person's size, not its
                // content's, so its room and empty space at the foot are its own; what runs
                // out of its box or pane still counts.)
                found.extend(
                    lint.window(&options, move |cx| on_providers(one.clone(), cx))
                        .into_iter()
                        .filter(|f| !f.text.contains(" tab: ") && !(f.kind == "fit" && (f.text.contains("above its bottom") || f.text.contains("empty at the bottom"))))
                        .map(|f| olo_kit::lint::Found { text: format!("{what}, {w} × {h}: {}", f.text), ..f }),
                );
                let trees = lint.trees(&options, move |cx| on_providers(two.clone(), cx));
                under.extend(under_the_foot(&trees[0].1, h).into_iter().map(|said| format!("{what}, {w} × {h}: {said}")));
                // (The tables' columns are sized to the width they have: a bar across one hides
                // its rows, and the list a row tall, its one.)
                let nodes = &trees[0].1;
                let left = nodes.iter().find(|n| n.role == "Splitter").map_or(0.0, |s| s.x + s.width);
                if nodes.iter().any(|n| !n.offscreen && n.x >= left && n.role == "Button" && n.name.as_deref() == Some(olo_kit::words::tr("Scroll Left"))) {
                    under.push(format!("{what}, {w} × {h}: a table with a bar across its rows"));
                }
                // (And the page scrolls only where it must: at the window's least size, Claude
                // Code at its worst, the lint's own state there, is whole without it. Counting
                // the folded page 16 points narrower than it is, its faults' sentences were
                // wrapped too narrow and it scrolled there for nothing, its Update Skills in a
                // row of its own.)
                let page_bar = nodes.iter().any(|n| n.role == "ScrollBar" && (n.x + n.width - (w - m::SPACING)).abs() < 1.0);
                if (w, h) == (crate::MIN_WIDTH, crate::MIN_HEIGHT) && what == "Claude Code at its worst" && page_bar {
                    under.push(format!("{what}, {w} × {h}: the page scrolls, though it fits"));
                }
            }
        }
        // (Both said, whichever fails: the lint's findings and the page's own.)
        if !under.is_empty() {
            eprintln!("the Providers tab, its page:\n{}", under.join("\n"));
        }
        olo_kit::lint::assert_clean("the Providers tab", &found);
        assert!(under.is_empty(), "the Providers tab: {} found in its page (above)", under.len());
    }
}

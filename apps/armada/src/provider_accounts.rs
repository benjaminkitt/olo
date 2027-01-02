//! Providers asks only a host that advertises this account directory.
//! The host supplies the next deadline. A push during a read supersedes it.
use super::*;
use olo_armada_proto::provider_accounts::*;
use olo_kit::words::tr;
use std::{sync::{Mutex, Weak}, time::{Duration, Instant}};

#[derive(Default)]
struct Login {
    ticket: Option<(HostEntry, Weak<ArmadaConn>, String)>,
    version: Option<u8>,
}

pub(super) struct Pane {
    programs: Vec<Program>,
    selected: Option<(CliKind, String)>,
    list: ListModel,
    loading: bool,
    again: bool,
    failed: bool,
    sending: bool,
    checking_mode: Option<CliKind>,
    mode_refusal: Option<(CliKind, olo_kit::TimerId)>,
    refresh_due: bool,
    timer: Option<olo_kit::TimerId>,
    login: Arc<Mutex<Login>>,
    sign_ins: Vec<crate::private_login::LoginWindow>,
}

impl Default for Pane {
    fn default() -> Self {
        Self {
            programs: Vec::new(),
            selected: None,
            list: ListModel::new(false),
            loading: false,
            again: false,
            failed: false,
            sending: false,
            checking_mode: None,
            mode_refusal: None,
            refresh_due: false,
            timer: None,
            login: Default::default(),
            sign_ins: Vec::new(),
        }
    }
}

#[derive(Clone)]
pub(super) enum Event {
    Program(usize),
    Select(CliKind),
    Details(CliKind),
    Add(CliKind),
    Request(u64, Command),
    Clear(u64, Command, Mode),
    Listed(u64, Instant, Option<Snapshot>),
    Answer(u64, Result<Option<Preview>, Refused>),
    Refresh,
}

/// Why the host refused a command: in a sentence of the app's, or for
/// a cause the app words with the program's name.
#[derive(Clone)]
pub(super) enum Refused {
    Said(&'static str),
    Mode(CliKind, ModeCause),
}

/// Whether the line that a tall page has for a failed mode change says why the program waits.
fn mode_told(p: &Program) -> bool {
    p.mode_failure.is_some() && matches!(p.reason, Some(Reason::ModeChange))
}

/// A mode change that changed nothing, and why.
pub(super) fn mode_unchanged(cli: CliKind, cause: &ModeCause) -> String {
    format!("{} {}", tr("The sign-in mode didn’t change."), mode_cause(cli, cause))
}

/// Why a mode change changed nothing, by itself: for beside the words “Mode unchanged”.
fn mode_cause(cli: CliKind, cause: &ModeCause) -> String {
    let name = cli.display_name();
    let number = |[a, b, c]: [u32; 3]| format!("{a}.{b}.{c}");
    match *cause {
        ModeCause::Version => olo_kit::tr!("Armada couldn’t read the {0} version on this host.", name),
        ModeCause::Older { needs, has } => olo_kit::tr!("{0} needs {1} {2} or later. This host has {3}.", tr(mode_name(Mode::AccountPool)), name, number(needs), number(has)),
        ModeCause::Missing => olo_kit::tr!("Armada couldn’t find {0} on this host.", name),
        ModeCause::TokenManager => tr("Token Manager isn’t ready on this host.").into(),
        ModeCause::Busy => tr("Another change was in progress.").into(),
        ModeCause::Unfinished => tr("See Activity and the daemon’s log on the host, then choose Retry.").into(),
        ModeCause::Other => tr("Preview the change again.").into(),
    }
}

pub(super) fn event(e: Event) -> Msg {
    Msg::Accounts(Box::new(e))
}

pub(super) fn mode_name(mode: Mode) -> &'static str {
    match mode {
        Mode::AccountPool => "Account Pool",
        Mode::TokenPool => "Token Manager",
        Mode::Direct => "Its own sign-in",
    }
}

pub(super) fn label(a: &Account) -> &str {
    a.label.as_deref().filter(|s| !s.trim().is_empty()).unwrap_or(&a.id)
}

/// The heading over a program's accounts. (Every catalog has “{} accounts” as a number of
/// them, which reads wrong with a name in it.)
pub(super) fn accounts_of(cli: CliKind) -> &'static str {
    tr(match cli {
        CliKind::Claude => "Claude Code accounts",
        CliKind::Codex => "Codex accounts",
        CliKind::Antigravity => "Antigravity accounts",
        CliKind::Pi | CliKind::Command => "Accounts",
    })
}

pub(super) fn phase(p: &Program) -> String {
    // (A change at fault goes on only when somebody asks. The step it stopped at would read as
    // if it were still under way.)
    if p.fault && matches!(p.phase, Phase::Pausing | Phase::Stopping | Phase::Syncing | Phase::Switching | Phase::Starting) {
        return tr(if matches!(p.reason, Some(Reason::ModeChange)) { "Mode change stopped" } else { "Account change stopped" }).into();
    }
    match p.phase {
        Phase::Ready => tr("Ready").into(),
        Phase::SigningIn => tr("Signing in").into(),
        Phase::Pausing => olo_kit::tr!("{} of {} paused", p.counts.paused, p.counts.runs),
        Phase::Stopping => tr("Stopping").into(),
        Phase::Syncing => tr("Saving sign-in").into(),
        Phase::Switching if matches!(p.reason, Some(Reason::ModeChange)) => tr("Changing sign-in mode").into(),
        Phase::Switching => tr("Changing account").into(),
        Phase::Starting => tr("Starting fresh sessions").into(),
        Phase::Blocked => tr(match p.reason {
            Some(Reason::NoAccount) => "No accounts yet",
            Some(Reason::WaitingForQuota) => "No account ready",
            Some(Reason::SaveFailed) => "Couldn’t save sign-in",
            Some(Reason::Repair) => "Transcript needs repair",
            _ => "Couldn’t verify accounts",
        }).into(),
    }
}

/// A change of the account that stopped, with why and what to do about it.
fn stuck_line(p: &Program) -> Option<String> {
    Some(format!("{} · {}", phase(p), olo_kit::words::of_said(p.stuck.as_deref()?)))
}

/// A change that stopped or didn't start, as a paragraph that wraps: `said` in `ink`, and the
/// time `at` that it ends with in the secondary ink. (Empty where it has none.)
pub(super) fn mode_line(said: &str, at: &str, ink: Hsla, p: &olo_theme::Palette) -> olo_kit::Element {
    let font = style::ui_font(FontWeight::NORMAL);
    let run = |len, color| olo_kit::TextRun { len, font: font.clone(), color, background_color: None, underline: None, strikethrough: None, size: None };
    let mut runs = vec![run(said.len() - at.len(), ink)];
    if !at.is_empty() {
        runs.push(run(at.len(), style::secondary_text(p)));
    }
    div().w_full().line_height(olo_kit::relative(style::LINE_HEIGHT)).text_size(px(style::SMALL_SIZE)).child(olo_kit::styled_text(said.to_owned(), runs))
}

pub(super) fn time(ms: i64) -> String {
    olo_kit::when::date_and_time(ms.div_euclid(1000), chrono::Utc::now().timestamp(), olo_kit::when::twenty_four_hour())
}

fn read(conn: Arc<ArmadaConn>) -> Option<Snapshot> {
    let reply = conn.call(Request::ProviderAccounts(Command::List { revision: REVISION })).ok()?;
    let ResponseData::ProviderAccounts(s) = reply else { return None };
    let mut seen = HashSet::new();
    if s.revision != REVISION || s.programs.iter().any(|p| p.cli == CliKind::Pi || !seen.insert(p.cli)) {
        return None;
    }
    Some(s)
}

pub(super) fn sign_in_ended(conn: Arc<ArmadaConn>, program: CliKind) -> bool {
    read(conn)
        .is_some_and(|s| s.programs.iter().any(|p| p.cli == program && p.mode == Some(Mode::AccountPool) && !matches!(p.phase, Phase::SigningIn) && p.actions.iter().any(|a| matches!(a, Action::Add))))
}

fn execute(conn: Arc<ArmadaConn>, command: &Command) -> Result<Option<Preview>, Refused> {
    let unknown = Refused::Said("Couldn’t verify the account change. Refresh Providers and try again.");
    let Ok(reply) = conn.call_reply(Request::ProviderAccounts(command.clone())) else { return Err(unknown) };
    if !reply.ok {
        // A mode preview stopped for a cause the host names.
        if let Command::Mode { cli, .. } = command
            && let Some(cause) = reply.error_code.as_deref().and_then(ModeCause::from_refusal_code)
        {
            return Err(Refused::Mode(*cli, cause));
        }
        return Err(match reply.error_code.as_deref() {
            Some("busy") => Refused::Said("Another change is in progress. Check Providers before trying again."),
            Some("incomplete") => Refused::Said("Check the required sign-ins and resolve any conflicts before continuing."),
            Some("denied") => Refused::Said("Only a verified operator can manage accounts."),
            _ => unknown,
        });
    }
    match reply.data {
        Some(ResponseData::ProviderPreview(p)) if p.revision == REVISION && !p.operation.is_empty() => {
            let matches = match (command, p.action) {
                (Command::Mode { cli, target, .. }, Action::Mode) => p.cli == *cli && p.target == Some(*target),
                (Command::Change { cli, account, .. }, Action::Change) => p.cli == *cli && p.next_account.as_ref() == Some(account),
                (Command::StopNow { cli, .. }, Action::StopNow) => p.cli == *cli && p.missing > 0 && p.missing == p.waiting.len(),
                _ => false,
            };
            if matches { Ok(Some(p)) } else { Err(unknown) }
        }
        Some(ResponseData::Ok) if matches!(command, Command::ClearPin { .. } | Command::Retry { .. } | Command::Confirm { .. }) => Ok(None),
        _ => Err(unknown),
    }
}

impl ArmadaApp {
    pub(super) fn account_capable(&self) -> bool {
        self.status.as_ref().and_then(|s| s.account_pool_revision) == Some(REVISION)
    }

    pub(super) fn account_program(&self, cli: CliKind) -> Option<&Program> {
        self.accounts.programs.iter().find(|p| p.cli == cli)
    }

    pub(super) fn checking_mode(&self, cli: CliKind) -> bool {
        self.accounts.checking_mode == Some(cli)
    }

    // A preview can wait for the program to report its version. Until the host answers,
    // keep the previous refusal out of this program's row, page and badge.
    pub(super) fn mode_failure(&self, cli: CliKind) -> Option<&ModeFailure> {
        if self.checking_mode(cli) {
            return None;
        }
        self.account_program(cli)?.mode_failure.as_ref()
    }

    fn mode_said(&self, cli: CliKind) -> Option<(String, String)> {
        let failure = self.mode_failure(cli)?;
        let at = time(failure.at);
        Some((format!("{} {at}", mode_unchanged(cli, &failure.cause)), at))
    }

    /// What `cli`'s tall page says in paragraphs under its heading, each with the time it ends
    /// with: an account change that stopped, and a mode change that didn't start.
    fn paragraphs(&self, cli: CliKind) -> Vec<(String, String)> {
        let stuck = self.account_program(cli).and_then(stuck_line).map(|said| (said, String::new()));
        stuck.into_iter().chain(self.mode_said(cli)).collect()
    }

    /// `cli`'s mode change that didn't start, as its fault's sentence
    /// under the Providers table, the program's name first.
    pub(super) fn mode_unchanged(&self, cli: CliKind) -> Option<String> {
        let failure = self.mode_failure(cli)?;
        Some(format!("{} · {}", cli.display_name(), mode_unchanged(cli, &failure.cause)))
    }

    pub(super) fn forget_accounts(&mut self, cx: &mut Cx<Self>) {
        if let Some(timer) = self.accounts.timer.take() { cx.cancel(timer); }
        let login = self.accounts.login.clone();
        *login.lock().unwrap() = Login::default();
        let sign_ins = std::mem::take(&mut self.accounts.sign_ins);
        self.accounts = Pane { login, sign_ins, ..Default::default() };
    }

    pub(super) fn account_ticket(&mut self, conn: &Arc<ArmadaConn>, ticket: &str) {
        self.accounts.login.lock().unwrap().ticket = self.connected_host.clone().filter(|_| !ticket.is_empty()).map(|host| (host, Arc::downgrade(conn), ticket.into()));
    }

    pub(super) fn note_accounts_refresh_due(&mut self) {
        self.accounts.refresh_due = true;
    }

    pub(super) fn flush_accounts_refresh(&mut self, cx: &mut Cx<Self>) {
        if !self.helm.active && std::mem::take(&mut self.accounts.refresh_due) {
            self.list_accounts(cx);
        }
    }

    pub(super) fn list_accounts(&mut self, cx: &mut Cx<Self>) {
        if !self.account_capable() {
            if self.accounts_loaded() || self.accounts.failed { self.forget_accounts(cx); }
            return;
        }
        let Some(conn) = self.conn.clone() else { return };
        self.accounts.refresh_due = false;
        if self.accounts.loading {
            self.accounts.again = true;
            return;
        }
        if let Some(timer) = self.accounts.timer.take() { cx.cancel(timer); }
        self.accounts.loading = true;
        let visit = self.connect_generation;
        cx.work(move || (Instant::now(), read(conn)), move |(at, answer)| event(Event::Listed(visit, at, answer)));
    }

    fn show_accounts(&mut self, at: Instant, answer: Option<Snapshot>, cx: &mut Cx<Self>) {
        self.accounts.loading = false;
        if std::mem::take(&mut self.accounts.again) {
            self.list_accounts(cx);
            return;
        }
        self.accounts.login.lock().unwrap().version = answer.as_ref().and_then(|s| s.login_version);
        self.accounts.failed = answer.as_ref().is_none_or(|s| s.programs.is_empty());
        self.accounts.programs = answer.map(|s| s.programs).unwrap_or_default();
        if let Some(next) = self.accounts.programs.iter().filter_map(|p| p.refresh_after_ms)
            .filter(|&ms| ms > 0).filter_map(|ms| at.checked_add(Duration::from_millis(ms))).min()
        {
            if self.helm.active {
                self.accounts.refresh_due = true;
            } else {
                let wait = next.saturating_duration_since(Instant::now());
                self.accounts.timer = Some(cx.after_do(wait, |app: &mut Self, cx| {
                    app.accounts.timer = None;
                    if app.helm.active {
                        app.accounts.refresh_due = true;
                    } else {
                        app.list_accounts(cx);
                    }
                }));
            }
        }
        if let Some((cli, id)) = &self.accounts.selected {
            let index = self.account_program(*cli).and_then(|p| p.accounts.iter().position(|a| a.id == *id));
            if let Some(i) = index {
                self.accounts.list.select_row(i);
            } else {
                self.accounts.selected = None;
                self.accounts.list.state_mut().selected.clear();
            }
        }
    }

    pub(super) fn account_event(&mut self, e: Event, cx: &mut Cx<Self>) {
        if !self.account_capable() { return }
        let visit = self.connect_generation;
        let repeat = if let Event::Clear(_, _, target) = &e { Some(*target) } else { None };
        match e {
            Event::Clear(n, ..) | Event::Listed(n, ..) | Event::Request(n, ..) | Event::Answer(n, ..) if n != visit => return,
            Event::Refresh => self.list_accounts(cx),
            Event::Listed(_, at, snapshot) => {
                let old_faults = self.provider_faults();
                self.show_accounts(at, snapshot, cx);
                if self.helm.active || (self.tab != MainTab::TokenPool && self.provider_faults() == old_faults) {
                    return;
                }
            }
            Event::Program(i) => {
                let Some(&cli) = crate::providers::PROGRAMS.get(i) else { return };
                self.program_list.select_row(i);
                self.select_account_program(Some(cli));
            }
            Event::Select(cli) => {
                self.accounts.selected = self.accounts.list.selected_row().and_then(|i| self.account_program(cli)?.accounts.get(i).map(|a| (cli, a.id.clone())));
            }
            Event::Details(cli) => {
                if let Some(row) = self.account_program(cli) {
                    let _ = crate::account_dialog::details(row, self.picked_account(row));
                }
            }
            Event::Add(cli) => {
                let Some(p) = self.account_program(cli) else { return };
                if !p.actions.iter().any(|a| matches!(a, Action::Add)) || matches!(p.phase, Phase::SigningIn) { return }
                let Some(conn) = &self.conn else { return };
                let Some(host) = self.connected_host.clone() else { return };
                let user = conn.user().clone();
                let login = Arc::downgrade(&self.accounts.login);
                crate::private_login::open(&mut self.accounts.sign_ins, cli, self.config.terminal.clone(), host, user, move |host, user| {
                    let state = login.upgrade()?;
                    let state = state.lock().unwrap();
                    let (current, conn, ticket) = state.ticket.as_ref()?;
                    let conn = conn.upgrade()?;
                    (conn.user() == user && current == host).then(|| (conn, ticket.clone(), state.version))
                });
            }
            Event::Request(_, command) | Event::Clear(_, command, _) => {
                if self.accounts.sending { return }
                let Some(conn) = self.conn.clone() else { return };
                self.accounts.sending = true;
                self.accounts.checking_mode = match &command {
                    Command::Mode { cli, .. } => Some(*cli),
                    Command::ClearPin { cli, .. } if repeat.is_some() => Some(*cli),
                    _ => None,
                };
                // A later message may already have replaced this refusal.
                if let (Some(cli), Some((timer, _))) = (self.accounts.checking_mode, self.toast_timer)
                    && self.accounts.mode_refusal == Some((cli, timer))
                {
                    cx.cancel(timer);
                    self.toast_timer = None;
                    self.toast = None;
                    self.accounts.mode_refusal = None;
                }
                cx.work(move || {
                    let answer = execute(conn.clone(), &command)?;
                    if let (Command::ClearPin { cli, .. }, Some(target)) = (command, repeat) {
                        return execute(conn, &Command::Mode { revision: REVISION, cli, target });
                    }
                    Ok(answer)
                }, move |result| event(Event::Answer(visit, result)));
            }
            Event::Answer(_, result) => {
                self.accounts.sending = false;
                let checked = self.accounts.checking_mode.take();
                match result {
                    Ok(Some(preview)) => {
                        let label = self.account_program(preview.cli).and_then(|p| p.accounts.iter().find(|a| Some(&a.id) == preview.next_account.as_ref())).map(|a| label(a).to_owned());
                        let lacks = crate::badges::pool_provider(preview.cli).filter(|_| self.pool.running && self.pool_accounts_for(preview.cli) == 0).map(|(_, kind)| kind);
                        crate::account_dialog::review(preview, label, lacks, visit, cx.messenger());
                    }
                    Ok(None) => self.list_accounts(cx),
                    Err(why) => {
                        let said = match why {
                            Refused::Said(why) => tr(why).into(),
                            Refused::Mode(cli, cause) => mode_unchanged(cli, &cause),
                        };
                        self.say(said, true, cx);
                        self.accounts.mode_refusal = checked.zip(self.toast_timer.map(|(timer, _)| timer));
                        self.list_accounts(cx);
                    }
                }
            }
        }
        cx.invalidate();
    }

    /// A test's click on the account list's row `row` of `cli`'s page.
    #[cfg(test)]
    pub(super) fn pick_account(&mut self, cli: CliKind, row: usize, cx: &mut Cx<Self>) {
        self.accounts.list.select_row(row);
        self.account_event(Event::Select(cli), cx);
    }

    fn picked_account<'a>(&self, p: &'a Program) -> Option<&'a Account> {
        let (cli, id) = self.accounts.selected.as_ref()?;
        p.accounts.iter().find(|a| p.cli == *cli && a.id == *id)
    }
}

pub(super) fn eligibility(a: &Account) -> &'static str {
    tr(match a.eligibility {
        Eligibility::Active => "Active",
        Eligibility::Disabled => "Disabled",
        Eligibility::Rejected => "Sign in again",
        Eligibility::Limited => "Limited",
        Eligibility::Check => "Needs check",
        Eligibility::Ready => "Standby",
    })
}

pub(super) fn percentage(value: f64) -> String {
    let rounded = format!("{value:.2}");
    // Show which side of a threshold the host saw, even if rounding would hide it.
    for (cutoff, at) in [(0., "0.00"), (1., "1.00"), (5., "5.00")] {
        if value > cutoff && rounded == at {
            return format!(">{cutoff}%");
        }
    }
    format!("{}%", rounded.trim_end_matches('0').trim_end_matches('.'))
}

pub(super) fn reading(a: &Account) -> &'static str {
    tr(match a.reading {
        Reading::Unavailable => "Quota unavailable",
        Reading::Conflict => "Conflicting readings",
        Reading::LastSession => "Last session",
        Reading::Current => "Current",
    })
}

pub(super) fn why(p: &Program) -> Option<String> {
    if let Some(said) = &p.stuck {
        return Some(olo_kit::words::of_said(said).to_string());
    }
    if !p.fault && !p.waiting.is_empty() {
        if p.waiting.len() > 2 {
            return Some(olo_kit::words::count(p.waiting.len() as u64, "1 handoff is missing", "{n} handoffs are missing"));
        }
        let names = p.waiting.iter().map(|w| format!("{}/{}", w.tree, w.handle)).collect::<Vec<_>>().join(", ");
        return Some(olo_kit::tr!("Waiting for {}", names));
    }
    if !p.fault && let Some(at) = p.wake {
        return Some(match p.accounts.iter().find(|a| Some(&a.id) == p.next_account.as_ref()) {
            Some(a) => olo_kit::tr!("Next check for {} at {}", label(a), time(at)),
            None => olo_kit::tr!("Next check at {}", time(at)),
        });
    }
    Some(match p.reason? {
        Reason::NoAccount => tr("Add an account to sign in on this host.").into(),
        Reason::ModeChange => match &p.mode_failure {
            Some(failure) => mode_cause(p.cli, &failure.cause),
            None => tr("Close other clients to let the change finish.").into(),
        },
        Reason::WaitingForQuota => tr("Armada will resume work when quota returns.").into(),
        // (Nobody can save what the last run left. A new sign-in takes its place.)
        Reason::SaveFailed if p.accounts.iter().any(|a| a.active && matches!(a.eligibility, Eligibility::Rejected)) => tr("Sign in to the active account again to let the change finish.").into(),
        Reason::SaveFailed => tr("The original files are still on this host. Retry the save.").into(),
        Reason::Unverified => tr("Refresh Providers to check the active account.").into(),
        Reason::Repair => tr("Check Activity for the transcript to restore.").into(),
        Reason::Ownership(reason) => account_hold_action(&olo_armada_proto::AccountHold { reason, programs: vec![p.cli], repair: None }).into(),
    })
}

impl ArmadaApp {
    fn modes(&self, cli: CliKind) -> (Option<Mode>, Vec<Mode>, bool) {
        let row = self.account_program(cli);
        let mode = row.and_then(|r| r.mode);
        let choices = match (cli, mode) {
            (_, None) => vec![],
            (CliKind::Antigravity, _) => vec![Mode::Direct, Mode::AccountPool],
            (_, Some(Mode::AccountPool)) => vec![Mode::TokenPool, Mode::AccountPool],
            _ => vec![Mode::TokenPool, Mode::Direct, Mode::AccountPool],
        };
        let enabled =
            row.is_some_and(|p| p.actions.iter().any(|a| matches!(a, Action::Mode))) && self.providers.iter().any(|c| c.cli == cli && c.cli_available) && !self.accounts.sending && mode.is_some();
        (mode, choices, enabled)
    }

    fn mode_message(visit: u64, cli: CliKind, mode: Option<Mode>, target: Mode) -> Msg {
        if target == Mode::AccountPool || mode == Some(Mode::AccountPool) {
            event(Event::Request(visit, Command::Mode { revision: REVISION, cli, target }))
        } else {
            Msg::SetProviderPool(cli, target == Mode::TokenPool)
        }
    }

    fn mode_id(cli: CliKind, choice: Mode) -> String {
        let key = match choice {
            Mode::AccountPool => "accounts",
            Mode::Direct => "direct",
            Mode::TokenPool => "pool",
        };
        format!("providers.mode.{}.{key}", cli.as_str())
    }

    pub(super) fn account_modes(&self, mut menu: Menu, cli: CliKind) -> Menu {
        let (mode, choices, enabled) = self.modes(cli);
        for choice in choices {
            menu = menu.item(if choice == Mode::Direct { "Its Own Sign-In" } else { mode_name(choice) }, Self::mode_id(cli, choice)).checked(mode == Some(choice)).enabled(enabled);
        }
        menu
    }

    fn account_choice(&self, row: &Program, id: &str) -> Option<Command> {
        let cli = row.cli;
        if self.accounts.sending {
            return None;
        }
        let revision = REVISION;
        match id {
            "providers.stop_now" if row.actions.iter().any(|a| matches!(a, Action::StopNow)) => Some(Command::StopNow { revision, cli }),
            "providers.retry" if row.actions.iter().any(|a| matches!(a, Action::Retry)) => {
                row.change_id.clone().filter(|id| !id.is_empty()).map(|operation| Command::Retry { revision, cli, operation })
            }
            "providers.change" if row.actions.iter().any(|a| matches!(a, Action::Change)) => self
                .picked_account(row)
                .filter(|a| !a.active && !a.disabled && matches!(a.eligibility, Eligibility::Ready | Eligibility::Check))
                .map(|a| Command::Change { revision, cli, account: a.id.clone() }),
            _ => None,
        }
    }

    pub(super) fn account_rows(&self, menu: Menu, managed: Option<CliKind>) -> Menu {
        let row = managed.and_then(|cli| self.account_program(cli));
        let add = row.is_some_and(|p| p.actions.iter().any(|a| matches!(a, Action::Add)) && !matches!(p.phase, Phase::SigningIn))
            && !self.accounts.sending
            && self.accounts.login.lock().unwrap().ticket.is_some();
        let can = |id| row.is_some_and(|p| self.account_choice(p, id).is_some());
        menu.item("Add Account…", "providers.add")
            .enabled(add)
            .item("Account Details…", "providers.details")
            .enabled(row.is_some())
            .item("Change Account…", "providers.change")
            .enabled(can("providers.change"))
            .item("Stop Agents and Jobs…", "providers.stop_now")
            .enabled(can("providers.stop_now"))
            .item("Retry Account Change", "providers.retry")
            .enabled(can("providers.retry"))
    }

    pub(super) fn account_command(&mut self, cli: CliKind, id: &str, cx: &mut Cx<Self>) -> bool {
        if id.starts_with("providers.mode.") {
            let (mode, choices, enabled) = self.modes(cli);
            if enabled && let Some(target) = choices.into_iter().find(|c| Self::mode_id(cli, *c) == id) {
                self.message(Self::mode_message(self.connect_generation, cli, mode, target), cx);
            }
            return true;
        }
        if !self.uses_account_page(cli) {
            return false;
        }
        let e = match id {
            "providers.add" => Event::Add(cli),
            "providers.details" => Event::Details(cli),
            _ => {
                let Some(cmd) = self.account_program(cli).and_then(|p| self.account_choice(p, id)) else { return false };
                Event::Request(self.connect_generation, cmd)
            }
        };
        self.account_event(e, cx);
        true
    }

    pub(super) fn account_mode_field(&self, cli: CliKind, width: f32, cx: &Cx<Self>) -> MenuField {
        let (mode, choices, enabled) = self.modes(cli);
        let selected = choices.iter().position(|&m| Some(m) == mode).unwrap_or(0);
        let mut options = choices.iter().map(|&m| SharedString::from(mode_name(m))).collect::<Vec<_>>();
        if choices.is_empty() {
            options.push(SharedString::from(if self.accounts.failed { "Unavailable" } else { "Checking…" }));
        }
        let visit = self.connect_generation;
        let mut field = MenuField::new("armada-program-signs-in-with", options, selected)
            .opener(&self.pool_pane.mode_menu)
            .enabled(enabled)
            .on_change(cx.msg_with(move |i: &usize| choices.get(*i).map_or_else(|| event(Event::Refresh), |&target| Self::mode_message(visit, cli, mode, target))));
        let title = olo_kit::tr!("{} signs in with:", cli.display_name());
        field = if width >= 460. { field.label(title) } else { field.name(title) };
        field
    }

    /// The least height `cli`'s account page is drawn tall in, `width` across under a
    /// programs' section `section` high: the sum of what the tall form draws, with one whole
    /// row in its list. Under it the page is short, all of it: the Providers tab draws the
    /// Program menu for the table by the same answer.
    pub(super) fn account_page_tall_from(&self, cli: CliKind, width: f32, section: f32) -> f32 {
        let row = self.account_program(cli);
        let under = |part: f32| m::SPACING + part;
        let reason = row.filter(|p| p.stuck.is_none() && !mode_told(p)).and_then(why).is_some();
        // (The heading's row is as tall as what is beside its words: the count is a plain
        // `StringView`, a control's height, and a reason is set to a label's.)
        let counted = !reason && row.is_some_and(|p| !p.accounts.is_empty());
        let mut sum = section + under(m::CONTROL_HEIGHT) + under(if counted { m::CONTROL_HEIGHT } else { m::LABEL_ROW });
        // (Under 430 points the reason has a line of its own.)
        if reason && width < 430. {
            sum += under(m::CONTROL_HEIGHT);
        }
        for (said, _) in self.paragraphs(cli) {
            sum += under(crate::providers::said_height(&said, width) - m::TIGHT);
        }
        // (The summary of the account chosen is counted with none chosen too, so choosing
        // one never changes the page's form.)
        sum + under(olo_kit::widgets::list_height(1, m::LIST_ROW, true)) + under(m::CONTROL_HEIGHT) + under(m::CONTROL_HEIGHT)
    }

    /// `cli`'s account page under `programs`, `tall` or short as [`Self::account_page_tall_from`]
    /// says of `height`.
    pub(super) fn account_page(&self, cli: CliKind, programs: Element, width: f32, height: f32, tall: bool, cx: &mut Cx<Self>) -> Element {
        let row = self.account_program(cli);
        // (A change that stopped or didn't start is said in a paragraph of its own under the
        // heading, whole. The page lays the rest out in the height that leaves.)
        let mut paragraphs = self.paragraphs(cli);
        let page_h = height;
        let height = height - paragraphs.iter().map(|(said, _)| crate::providers::said_height(said, width) - m::TIGHT + m::SPACING).sum::<f32>();
        let mut top = div().w_full().flex().flex_row().items_center().gap(px(m::SPACING)).flex_shrink_0();
        let field = self.account_mode_field(cli, width, cx);
        let add = row.is_some_and(|p| p.actions.iter().any(|a| matches!(a, Action::Add)));
        let add_width = olo_kit::widgets::button_width("Add Account…", false);
        let beside = field.natural_width() + add_width + m::SPACING <= width;
        let add_button = || {
            Button::new("Add Account…")
                .enabled(!self.accounts.sending && self.accounts.login.lock().unwrap().ticket.is_some() && !row.is_some_and(|p| matches!(p.phase, Phase::SigningIn)))
                .on_click(cx.msg(event(Event::Add(cli))))
        };
        top = top.child(field).child(div().flex_1().min_w_0());
        if add && beside {
            top = top.child(add_button());
        }
        let short = !tall;
        // (A short page says it in its heading's row, or right under it.)
        if short {
            paragraphs.clear();
        }
        let mut page = div().size_full().flex().flex_col().gap(px(if short { m::TIGHT } else { m::SPACING })).child(programs).child(top);
        let Some(row) = row else {
            let line = if self.accounts.failed { "Couldn’t load accounts." } else { "Checking accounts…" };
            return page.child(StringView::new(line)).child(button_row().child(Button::new("Refresh").enabled(!self.accounts.loading).on_click(cx.msg(event(Event::Refresh))))).into_element();
        };
        let visit = self.connect_generation;
        let selected = self.picked_account(row);
        let empty = matches!(row.reason, Some(Reason::NoAccount)) && row.accounts.is_empty() && height >= 530.;
        // (The short page's heading says the failed change where the program's row in the
        // table reads “Mode unchanged”: those words, then the cause alone. A fault of the
        // page's own keeps the heading, and the failed change comes back with the room.)
        let unchanged = row.mode_failure.as_ref().filter(|_| short && !self.accounts.sending && self.reads_mode_unchanged(cli)).map(|f| mode_cause(cli, &f.cause));
        let status = if self.accounts.sending {
            tr("Checking change…").into()
        } else if unchanged.is_some() {
            tr("Mode unchanged").into()
        } else if !short && (matches!(row.phase, Phase::Ready) || row.fault || empty) {
            accounts_of(cli).into()
        } else {
            phase(row)
        };
        let mut progress = StringView::new(status.clone()).bold(true).height(m::LABEL_ROW);
        let fault = row.fault || unchanged.is_some();
        if short && fault {
            let p = theme::palette();
            progress = progress.color(warning_ink_on(p.panel_background, &p));
        }
        let mut heading = div().w_full().flex_shrink_0().flex().flex_row().gap(px(m::SPACING)).items_center().child(progress);
        let told = !paragraphs.is_empty() && (row.stuck.is_some() || mode_told(row));
        let info = if empty || told { None } else { unchanged.or_else(|| why(row)) };
        // (A short page has a fault's reason after the heading's words where it fits there
        // whole. Elsewhere it is a paragraph under them, or what to do next would be cut off.
        // The list keeps a row. The least window has no room for both, so the reason is cut
        // there, and its tip and Details have it whole.)
        let controls = 3. * m::CONTROL_HEIGHT + m::LABEL_ROW + 4. * m::TIGHT;
        let one = olo_kit::widgets::list_height(1, m::LIST_ROW, false);
        let under = info.as_ref().filter(|_| short && fault).and_then(|said| {
            let wide = |words: &str, size, weight| f32::from(style::text_width(words.to_owned(), size, style::ui_font(weight))).ceil();
            let after = width - wide(&status, style::PLAIN_SIZE, FontWeight::BOLD) - m::SPACING;
            let high = crate::providers::said_height(said, width);
            (wide(said, style::SMALL_SIZE, FontWeight::NORMAL) > after && page_h - controls - one >= high).then_some(high)
        });
        if let Some(text) = info.as_ref().filter(|_| under.is_none() && (width >= 430. || short)) {
            heading = heading.child(div().flex_1().min_w_0().child(StringView::new(text.clone()).small(true).beside(style::PLAIN_SIZE).height(m::LABEL_ROW).dim(true).cut_words(true)));
        } else if info.is_none() && !row.accounts.is_empty() {
            // The short page budgets one label row for the heading and count.
            let count = StringView::new(olo_kit::words::count(row.accounts.len() as u64, "1 account", "{n} accounts")).dim(true);
            heading = heading.child(div().flex_1()).child(if short { count.height(m::LABEL_ROW) } else { count });
        }
        page = page.child(heading);
        if under.is_some() && let Some(text) = &info {
            page = page.child(div().w_full().flex_shrink_0().child(StringView::new(text.clone()).small(true).dim(true).wrap(true)));
        }
        if width < 430. && !short && let Some(text) = info { page = page.child(StringView::new(text).small(true).dim(true).cut_words(true)); }
        for (said, at) in &paragraphs {
            let p = theme::palette();
            page = page.child(div().w_full().flex_shrink_0().child(mode_line(said, at, warning_ink_on(p.panel_background, &p), &p)));
        }
        let room = width - 4. - olo_kit::widgets::SCROLL_BAR;
        if empty {
            let well = armada_empty_well("token-pool", "No accounts yet", "Add an account to sign in on this host.", page_h < 560.);
            page = page.child(div().w_full().flex_1().min_h_0().child(well));
        } else if !row.accounts.is_empty() {
            let status = if room >= 430. { 144. } else { 107. };
            let extra = if room >= 555. { 170. } else { 0. };
            let quota = if room >= 300. { 100. } else { 0. };
            let mut cols = vec![Column::new("Account", (room - status - extra - quota).max(72.)).no_sort(), Column::new("Status", status).no_sort()];
            if quota > 0. {
                cols.push(Column::new("Remaining", quota).no_sort().right());
            }
            if extra > 0. {
                cols.push(Column::new("Quota", extra).no_sort());
            }
            crate::providers::provider_column_limits(&mut cols);
            cols[1].min_width = cols[1].min_width.max(107.);
            let list = ColumnListView::new(cx, "provider-accounts", &self.accounts.list, cols, row.accounts.len(), move |this: &Self, cell: &mut Cell, g: &mut Painter| {
                let Some(a) = this.account_program(cli).and_then(|p| p.accounts.get(cell.row)) else { return };
                let lowest = a.windows.iter().map(|w| w.remaining).min_by(f64::total_cmp);
                match cell.column {
                    0 => cell.text(g, label(a).to_owned()),
                    1 => cell.text(g, eligibility(a)),
                    2 => {
                        let text = lowest.map_or_else(|| tr("Unknown").to_owned(), percentage);
                        if !cell.selected && lowest.is_some_and(|v| v <= 5.) {
                            let p = theme::palette();
                            cell.text_with(g, text, style::ui_font(FontWeight::NORMAL), warning_ink_on(p.document_background, &p));
                        } else {
                            cell.text(g, text);
                        }
                    }
                    _ => cell.text(g, reading(a)),
                }
            })
            .fit_columns()
            .on_select(cx.msg(event(Event::Select(cli))))
            .on_open(cx.msg(event(Event::Details(cli))));
            let list = if short { list.no_header() } else { list };
            let well = div().w_full().flex_1().min_h_0();
            // Leave the extra space outside the list when only one full row fits. (Only a
            // short page is that low.)
            page = if page_h - under.unwrap_or(0.) < controls + olo_kit::widgets::list_height(2, m::LIST_ROW, false) {
                page.child(well.flex().flex_col().justify_center().child(div().w_full().h(px(one)).child(list)))
            } else {
                page.child(well.child(list))
            };
        } else {
            page = page.child(div().flex_1().min_h_0());
        }
        if let Some(a) = selected.filter(|_| !short) {
            page = page.child(StringView::new(crate::account_dialog::summary(a)).small(true).dim(true).cut_words(true));
        }
        let mut footer = div().flex_shrink_0().w_full().flex().flex_row().gap(px(m::SPACING)).items_center();
        if add && !beside { footer = footer.child(add_button()); }
        let details = Button::new("Details…").on_click(cx.msg(event(Event::Details(cli))));
        let mut room = width - if add && !beside { add_width + m::SPACING } else { 0. };
        let mut actions = Vec::new();
        for (title, id) in [("Stop Now…", "providers.stop_now"), ("Retry", "providers.retry"), ("Change Account…", "providers.change")] {
            if !self.accounts.sending
                && row.actions.iter().any(|a| matches!((a, id), (Action::StopNow, "providers.stop_now") | (Action::Retry, "providers.retry") | (Action::Change, "providers.change")))
            {
                actions.push((title, self.account_choice(row, id)));
            }
        }
        for (name, _) in &actions { room -= olo_kit::widgets::button_width(name, false) + m::SPACING; }
        let detail_w = olo_kit::widgets::button_width("Details…", false);
        if room >= detail_w && !empty { footer = footer.child(details); }
        footer = footer.child(div().flex_1().min_w_0());
        for (name, command) in actions {
            let mut button = Button::new(name).enabled(command.is_some());
            if let Some(command) = command {
                button = button.on_click(cx.msg(event(Event::Request(visit, command))));
            }
            footer = footer.child(button);
        }
        if room >= detail_w + m::SPACING + olo_kit::widgets::button_width("Refresh", false) {
            footer = footer.child(Button::new("Refresh").on_click(cx.msg(event(Event::Refresh))));
        }
        page.child(footer).into_element()
    }
}

impl ArmadaApp {
    pub(super) fn select_account_program(&mut self, program: Option<CliKind>) {
        if self.accounts.selected.as_ref().is_some_and(|(cli, _)| Some(*cli) != program) {
            self.accounts.selected = None;
            self.accounts.list.state_mut().selected.clear();
        }
    }

    pub(super) fn accounts_loaded(&self) -> bool {
        self.accounts.loading || !self.accounts.programs.is_empty()
    }

    pub(super) fn accounts_pending(&self) -> &'static str {
        tr(if self.accounts.failed { "Unavailable" } else { "Checking…" })
    }

    pub(super) fn uses_account_page(&self, cli: CliKind) -> bool {
        cli != CliKind::Pi && self.account_capable()
            && !matches!(self.account_program(cli).and_then(|p| p.mode), Some(Mode::Direct | Mode::TokenPool))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ready() -> Program {
        Program {
            cli: CliKind::Claude,
            mode: Some(Mode::AccountPool),
            phase: Phase::Ready,
            generation: Some(1),
            change_id: None,
            counts: Counts { projects: 0, runs: 0, jobs: 0, pending: 0, paused: 0, missing: 0, stopped: 0, saved: 0 },
            waiting: Vec::new(),
            refresh_after_ms: Some(500),
            next_account: None,
            wake: None,
            expected_reset: None,
            reason: None,
            fault: false,
            mode_failure: None,
            stuck: None,
            actions: Vec::new(),
            accounts: Vec::new(),
        }
    }

    #[test]
    fn repeated_add_account_before_a_host_update_opens_one_sign_in_window() {
        use crate::projects::test_host::{WAIT, ask};
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("add-account-once");
        let user = UserIdentity { handle: "dana".into(), email: String::new(), display_name: String::new(), auth_level: AuthLevel::LocalPeer { uid: 0 } };
        let conn = Arc::new(ArmadaConn::LocalUnix { sock_path: dir.join("unused.sock"), user, next_id: Arc::default(), wait: crate::transport::ANSWER_WAIT });
        let config = ClientConfig { hosts: Vec::new(), active_host_id: None, ..Default::default() };
        let window = open_window(WindowOptions::new("Providers", 800., 600.), move |cx| ArmadaApp::with_config(None, config, cx));
        ask(&window, move |app, cx| {
            let mut status = crate::projects::test_host::status(true);
            status.account_pool_revision = Some(REVISION);
            app.status = Some(status);
            app.connected_host = Some(serde_json::from_value(serde_json::json!({"id":"one","label":"One","address":"local"})).unwrap());
            app.account_ticket(&conn, "fixture");
            app.conn = Some(conn);
            let mut program = ready();
            program.actions.push(Action::Add);
            app.accounts.programs = vec![program];
            app.account_event(Event::Add(CliKind::Claude), cx);
            app.account_event(Event::Add(CliKind::Claude), cx);
        });
        let title = olo_kit::tr!("Add {} Account", CliKind::Claude.display_name()).to_string();
        let opened = olo_kit::ask_windows(WAIT, move |cx| (cx.window_title().as_ref() == title.as_str()).then(|| cx.close_window()));
        window.close();
        assert_eq!(opened.len(), 1, "Add Account stacked another dialog over the first");
    }

    #[test]
    fn accounts_refresh_due_in_helm_runs_on_leaving_helm() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("accounts-helm-refresh");
        let sock = dir.join("unused.sock");
        let user = olo_armada_proto::UserIdentity { handle: "dana".into(), email: String::new(), display_name: String::new(), auth_level: olo_armada_proto::AuthLevel::LocalPeer { uid: 0 } };
        let conn = Arc::new(ArmadaConn::LocalUnix { sock_path: sock, user, next_id: Arc::default(), wait: crate::transport::ANSWER_WAIT });
        let config = ClientConfig { hosts: Vec::new(), active_host_id: None, ..Default::default() };
        let window = open_window(WindowOptions::new("Accounts Helm", 800., 600.), move |cx| ArmadaApp::with_config(None, config, cx));
        let (tx, rx) = std::sync::mpsc::channel();
        window.update(move |app, cx| {
            app.conn = Some(conn);
            let mut st = crate::projects::test_host::status(true);
            st.account_pool_revision = Some(1);
            app.status = Some(st);
            app.helm.active = true;
            let prog = ready();
            app.show_accounts(Instant::now(), Some(Snapshot { revision: 1, programs: vec![prog], login_version: None }), cx);
            // Leaving Helm must run the missed refresh (`accounts.loading` becomes true).
            app.switch_helm(false, cx);
            let _ = tx.send(app.accounts.loading);
        });
        let loading = rx.recv_timeout(crate::projects::test_host::WAIT).unwrap();
        window.close();
        assert!(loading, "leaving Helm after a refresh_after_ms snapshot arrived in Helm must refresh accounts");
    }
}

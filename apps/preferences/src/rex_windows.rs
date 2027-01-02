//! The windows of a host that were Olo Rex Client's own, here: a far
//! host's account made ready for agents, its agent settings against this
//! computer's, the person's repositories (and the form that adds or
//! changes one), a host being added and set up, and an account moved to
//! another host.
//!
//! They moved on 2026-12-02 (Ben: "all the host management etc for olo
//! rex client should have moved under preferences too everything should
//! be in there"). The app still holds what each is of and does the work;
//! it says where each stands over its manage socket, each a page of its
//! own (`rex_live`), drawn by the crate both programs build with
//! (`olo_rex_panels`), and what a button asks goes back to the app. What
//! is a window's own stays here: which rows are chosen, what is typed
//! into a form, where a busy bar's block is.
//!
//! One of each at a time, as the app holds one of each: opened for
//! another host, the window is of that one. A window's page is asked of
//! the app for as long as it is open (`rex_live::window_open`), and
//! closing it lets go of what it was of (a move not yet agreed to is
//! given up, a host being set up is left as it stands). With no app
//! running, a window says so; the app coming back fills it.

use std::rc::Rc;

use olo_kit::{
    Child, Cx, Element, InteractiveElement as _, KeyDownEvent, ParentElement as _, ScrollHandle, Styled as _, View, WindowHandle, WindowOptions, div, point, px, style, theme,
    widgets::{self, ListModel, StringView, TextField, TextFieldEvent},
    words,
};
use olo_rex_manage::Page;
use olo_rex_panels::{
    account_panel::{self, AccountAction, AccountDo},
    carry::CarryAsk,
    carry_panel::{self, CarryDo, ChangeRow, RememberedRow},
    move_panel::{self, MoveDo},
    moving,
    records::{HostBackupRestorePage, RestoreTarget},
    repos_panel::{self, RepoRow, ReposAsk, ReposDo},
    setup,
    setup_panel::{self, SetupAsk, SetupDo},
};
use olo_sync::Mutex;

use crate::rex_live::{self, CarryTarget, Of};
use olo_kit::WindowId;

/// A restored account can outlive its Preferences window. In that case
/// leave it independent even if another panel has the keyboard.
pub(super) fn open_over<V: View>(parent: Option<WindowId>, options: WindowOptions, build: impl FnOnce(&mut Cx<V>) -> V + Send + 'static) -> WindowHandle<V> {
    match parent {
        Some(id) => olo_kit::open_window_over(id, options, build),
        None => olo_kit::open_window(options.no_parent(), build),
    }
}

/// One window of its kind: the one open, if one is.
struct Slot<V: View>(Mutex<Option<WindowHandle<V>>>);

impl<V: View> Slot<V>
where
    V::Message: Send,
{
    const fn new() -> Self {
        Slot(Mutex::new(None))
    }

    /// The window raised and told `again` where it is open; opened where
    /// it isn't.
    fn open(&self, parent: Option<WindowId>, options: impl FnOnce() -> WindowOptions, build: impl FnOnce(&mut Cx<V>) -> V + Send + 'static, again: impl FnOnce() -> V::Message) -> WindowId {
        let mut slot = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(open) = slot.as_ref().filter(|w| w.is_open()) {
            open.messenger().send(again());
            olo_kit::raise(Some(open));
            return open.id();
        }
        let window = open_over(parent, options(), build);
        let id = window.id();
        *slot = Some(window);
        id
    }

    fn tell(&self, message: impl FnOnce() -> V::Message) {
        if let Some(open) = self.0.lock().unwrap_or_else(|e| e.into_inner()).as_ref().filter(|w| w.is_open()) {
            open.messenger().send(message());
        }
    }
}

static ACCOUNT: Slot<AccountWindow> = Slot::new();
static CARRY: Slot<CarryWindow> = Slot::new();
static REPOS: Slot<ReposWindow> = Slot::new();
static REPO_FORM: Slot<RepoForm> = Slot::new();
static ADD_HOST: Slot<AddHostWindow> = Slot::new();
static SAVE_HOST: Slot<AddHostWindow> = Slot::new();
static MOVE: Slot<MoveWindow> = Slot::new();
static BACKUP_RESTORE: Slot<BackupRestoreWindow> = Slot::new();

/// What a window shows changed (`rex_live`).
pub fn redraw() {
    ACCOUNT.tell(|| AccountMsg::Changed);
    CARRY.tell(|| CarryMsg::Changed);
    REPOS.tell(|| ReposMsg::Changed);
    ADD_HOST.tell(|| AddHostMsg::Changed);
    MOVE.tell(|| MoveMsg::Changed);
    BACKUP_RESTORE.tell(|| BackupRestoreMsg::Changed);
}

/// Olo Rex Client went. A move is the app's to show again when it is
/// back (one it was in the middle of comes up by itself): its window
/// closes. The others stay and say the app isn't running.
pub fn app_gone() {
    MOVE.tell(|| MoveMsg::Gone);
}

const OTHER_RELEASE: &str = "Olo Rex Client and Preferences are of different releases. Quit both and open them again.";

fn problem(page: Page) -> Option<String> {
    match rex_live::said(page) {
        Some(rex_live::Said::Problem(title, _)) if title == "not understood" => Some(words::tr(OTHER_RELEASE).into()),
        Some(rex_live::Said::Problem(title, why)) => Some(why.unwrap_or(title)),
        _ => None,
    }
}

/// Why a window has no page to draw: the app hasn't answered yet, isn't
/// running, or is of another build than this window. `needs`: what the
/// app does for this window, said where none runs.
fn no_page(other: bool, page: Page, needs: &'static str) -> Element {
    let p = theme::palette();
    let why = if other || rex_live::from_before(page) {
        OTHER_RELEASE
    } else if !rex_live::there() && !rex_live::opens() {
        rex_live::REOPEN
    } else if !rex_live::there() {
        needs
    } else if page == Page::BackupRestore && rex_live::restore_needs_host() {
        return div().size_full().bg(style::c(p.panel_background)).child(
            widgets::EmptyState::new("Choose a Host").icon("diskbackup").detail("The host or its connection changed. Choose the host again.").action("Show All Hosts", |_, cx| {
                cx.request_close();
                crate::prefs().handle_args(&["rex".into(), "--tab".into(), "Hosts".into()]);
            }),
        );
    } else {
        "Asking Olo Rex Client…"
    };
    div().w_full().bg(style::c(p.panel_background)).p(px(olo_kit::metrics::WINDOW_INSET)).child(StringView::new(words::tr(why)).dim(true).wrap(true))
}

/// A busy bar's timer, begun with a wait and ended with it (ten times a
/// second: a block's step along its bar; nothing at any other time).
fn bar<V: View>(waited_for: bool, tick: &mut Option<olo_kit::TimerId>, phase: &mut f32, cx: &mut Cx<V>, step: fn() -> V::Message) {
    match (waited_for, *tick) {
        (true, None) => {
            *phase = 0.0;
            *tick = Some(cx.every(std::time::Duration::from_millis(100), step));
        }
        (false, Some(timer)) => {
            cx.cancel(timer);
            *tick = None;
        }
        _ => {}
    }
}

// ---- A host's account

pub enum AccountMsg {
    Changed,
    Do(AccountDo, u64),
}

pub struct AccountWindow;

fn account_title() -> String {
    match rex_live::account() {
        Of::Said(page) => olo_kit::tr!("Account on “{}”", page.shown.name).into(),
        _ => words::tr("Account").into(),
    }
}

pub(crate) fn account_options() -> WindowOptions {
    WindowOptions { fixed: true, ..WindowOptions::new(account_title(), account_panel::ACCOUNT_WIDTH, 120.0).dialog() }
}

/// The account of the far host `key`, made ready for agents.
pub fn open_account(parent: Option<WindowId>, key: &str) {
    rex_live::window_open_once(Page::Account, || ACCOUNT.0.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|w| w.is_open()));
    rex_live::show_account(key);
    ACCOUNT.open(parent, account_options, |cx| AccountWindow::new(cx), || AccountMsg::Changed);
}

impl AccountWindow {
    fn new(cx: &mut Cx<Self>) -> Self {
        cx.send(AccountMsg::Changed);
        AccountWindow
    }

    /// The window of the host `key`'s account, for the layout lint.
    #[cfg(test)]
    pub(crate) fn of(key: &str, cx: &mut Cx<Self>) -> Self {
        rex_live::window_open(Page::Account);
        rex_live::show_account(key);
        Self::new(cx)
    }
}

impl View for AccountWindow {
    type Message = AccountMsg;

    fn save_state(&mut self, _: &mut Cx<Self>) -> Option<String> {
        serde_json::to_string(&rex_live::saved_account()?).ok()
    }

    fn window_closing(&mut self, _: &mut Cx<Self>) {
        rex_live::window_closed(Page::Account);
    }

    fn message(&mut self, message: AccountMsg, cx: &mut Cx<Self>) {
        match message {
            AccountMsg::Changed => cx.set_window_title(account_title()),
            // (Windows of this pane's own: opened here.)
            AccountMsg::Do(AccountDo::Repos, _) => {
                open_repos(Some(cx.window_id()));
            }
            AccountMsg::Do(AccountDo::OnHost { host, host_instance_id, action: AccountAction::Carry }, epoch) => {
                if rex_live::showing_account(&host, host_instance_id, epoch) {
                    open_carry(Some(cx.window_id()), &host);
                }
            }
            AccountMsg::Do(AccountDo::OnHost { host, host_instance_id, action: AccountAction::Host }, epoch) => {
                if rex_live::showing_account(&host, host_instance_id, epoch) {
                    crate::prefs().handle_args(&["rex".to_owned(), "--tab".to_owned(), olo_rex_manage::host_tab(&host, None)]);
                }
            }
            AccountMsg::Do(what, epoch) => rex_live::account_do(&what, epoch),
        }
        cx.invalidate();
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let (epoch, account) = rex_live::displayed_account();
        if rex_live::otalk()
            && matches!(&account, Of::Nothing)
            && let Some(rex_live::Said::Problem(title, _)) = rex_live::said(Page::Account)
        {
            let p = theme::palette();
            return div().w_full().bg(style::c(p.panel_background)).p(px(olo_kit::metrics::WINDOW_INSET)).child(StringView::new(title).color(style::c(p.failure)).wrap(true));
        }
        match account {
            Of::Said(page) => div().w_full().bg(style::c(theme::palette().panel_background)).child(account_panel::render_account_panel(
                &page.stands,
                &page.shown,
                problem(Page::Account),
                cx.msg_with(move |what: &AccountDo| AccountMsg::Do(what.clone(), epoch)),
            )),
            said => no_page(matches!(said, Of::Other), Page::Account, "Olo Rex Client isn’t running. It asks the host how its account stands: open it, and this fills in."),
        }
    }
}

#[cfg(test)]
#[test]
fn an_otalk_account_resumes_only_in_its_own_profile_and_only_while_open() {
    use olo_kit::lint;
    use olo_rex_manage::Profile;
    let name = "rex_windows::an_otalk_account_resumes_only_in_its_own_profile_and_only_while_open";
    let dir = tempfile::Builder::new().prefix("account-handoff-").tempdir_in("/var/tmp").unwrap();
    if lint::own_program_with(name, |child| {
        child.env_clear().env("OLO_PREFS_DEMO_REX", "plain").env("OLO_HEADLESS", "1");
        if let Some(lib) = std::env::var_os("LD_LIBRARY_PATH") {
            child.env("LD_LIBRARY_PATH", lib);
        }
        for key in ["HOME", "TMPDIR", "XDG_CONFIG_HOME", "XDG_RUNTIME_DIR", "XDG_STATE_HOME", "XDG_DATA_HOME"] {
            child.env(key, dir.path());
        }
        child.env("OLO_REX_MANAGE_SOCK", dir.path().join("no-client"));
    })
    .is_some()
    {
        return;
    }
    let _lint = lint::Lint::new();
    let profile = Profile::Otalk(71);
    rex_live::set_profile(profile);
    let mut prefs = crate::lint::fresh_prefs();
    let window = olo_kit::open_window(account_options(), |cx| AccountWindow::of("work:lab", cx));
    let state = lint::drawn(&window, |cx| cx.update_main_view(|v: &mut AccountWindow, cx| v.save_state(cx)).unwrap().unwrap());
    let saved = prefs.save_state(&[state]).unwrap();
    assert_eq!(crate::restored_windows(&saved, profile).unwrap().1.as_deref(), Some("work:lab"));
    for other in [Profile::Desktop, Profile::Otalk(72)] {
        assert!(crate::restored_windows(&saved, other).unwrap().1.is_none());
    }
    window.close();
    let closed = prefs.save_state(&[]).unwrap();
    assert!(crate::restored_windows(&closed, profile).is_none());
}

// ---- A host's agent settings

pub enum CarryMsg {
    Changed,
    Retry(u64),
    ChangesChosen,
    RememberedChosen,
    Do(CarryTarget, CarryDo),
}

pub struct CarryWindow {
    host: Option<CarryTarget>,
    changes_list: ListModel,
    changes_rows: Rc<Vec<ChangeRow>>,
    remembered_list: ListModel,
    remembered_rows: Rc<Vec<RememberedRow>>,
    here_scroll: ScrollHandle,
    there_scroll: ScrollHandle,
    /// The made-up page's rows chosen as it opens have been (the
    /// pictures': once, not at each drawing).
    made_up_chosen: bool,
}

fn carry_title() -> String {
    match rex_live::carry() {
        Of::Said(shown) => olo_kit::tr!("Agent Settings on “{}”", shown.name).into(),
        _ => words::tr("Agent Settings").into(),
    }
}

pub(crate) fn carry_options() -> WindowOptions {
    WindowOptions { fixed: true, ..WindowOptions::new(carry_title(), carry_panel::CARRY_WIDTH, 120.0).dialog() }
}

/// This computer's agent settings against the far host `key`'s.
pub fn open_carry(parent: Option<WindowId>, key: &str) {
    rex_live::window_open_once(Page::Carry, || CARRY.0.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|w| w.is_open()));
    rex_live::show_carry(key);
    CARRY.open(parent, carry_options, |cx| CarryWindow::new(cx), || CarryMsg::Changed);
}

impl olo_rex_panels::Holds for CarryWindow {
    fn carry_changes_rows(&self) -> &[ChangeRow] {
        &self.changes_rows
    }

    fn carry_rem_rows(&self) -> &[RememberedRow] {
        &self.remembered_rows
    }
}

impl CarryWindow {
    fn new(cx: &mut Cx<Self>) -> Self {
        let (changes_list, remembered_list) = (ListModel::new(true), ListModel::new(true));
        if matches!(rex_live::carry(), Of::Said(shown) if shown.tab == 1) {
            remembered_list.focus(cx);
        } else {
            changes_list.focus(cx);
        }
        cx.send(CarryMsg::Changed);
        CarryWindow {
            host: None,
            changes_list,
            changes_rows: Rc::default(),
            remembered_list,
            remembered_rows: Rc::default(),
            here_scroll: ScrollHandle::new(),
            there_scroll: ScrollHandle::new(),
            made_up_chosen: false,
        }
    }

    #[cfg(test)]
    pub(crate) fn of(key: &str, cx: &mut Cx<Self>) -> Self {
        rex_live::window_open(Page::Carry);
        rex_live::show_carry(key);
        Self::new(cx)
    }

    /// The ids of the rows chosen in the list of differences.
    fn chosen_changes(&self) -> Vec<String> {
        self.changes_list.state().selected.iter().filter_map(|&i| self.changes_rows.get(i).map(|r| r.id.clone())).collect()
    }
}

impl View for CarryWindow {
    type Message = CarryMsg;

    fn window_closing(&mut self, _: &mut Cx<Self>) {
        rex_live::window_closed(Page::Carry);
    }

    fn message(&mut self, message: CarryMsg, cx: &mut Cx<Self>) {
        match message {
            CarryMsg::Changed => cx.set_window_title(carry_title()),
            CarryMsg::Retry(id) => {
                rex_live::retry_carry(id);
                cx.set_window_title(carry_title());
            }
            CarryMsg::ChangesChosen => {
                self.here_scroll.set_offset(cx, point(px(0.0), px(0.0)));
                self.there_scroll.set_offset(cx, point(px(0.0), px(0.0)));
            }
            CarryMsg::RememberedChosen => {}
            CarryMsg::Do(host, _) if !rex_live::carry_selected(&host) => {}
            CarryMsg::Do(host, what) => match what {
                CarryDo::Tab(i) => {
                    rex_live::carry_ask(&host, CarryAsk::Tab(i));
                    if i == 0 {
                        self.changes_list.focus(cx);
                    } else {
                        self.remembered_list.focus(cx);
                    }
                }
                CarryDo::Check => rex_live::carry_ask(&host, CarryAsk::Check),
                CarryDo::SelectAll => {
                    let len = self.changes_rows.len();
                    self.changes_list.state_mut().select_all(len);
                    self.changes_list.focus(cx);
                }
                // (Which rows a choice is for is this window's to say.)
                CarryDo::SetChoice(choice) => rex_live::carry_ask(&host, CarryAsk::SetChoice { ids: self.chosen_changes(), choice }),
                CarryDo::SetRemember(remember) => rex_live::carry_ask(&host, CarryAsk::SetRemember { ids: self.chosen_changes(), remember }),
                CarryDo::SetPreviewResult(result) => rex_live::carry_ask(&host, CarryAsk::SetPreviewResult(result)),
                CarryDo::Apply => rex_live::carry_ask(&host, CarryAsk::Apply),
                CarryDo::Close => cx.request_close(),
                CarryDo::ForgetSelected => {
                    let ids: Vec<String> = self.remembered_list.state().selected.iter().filter_map(|&i| self.remembered_rows.get(i).map(|r| r.id.clone())).collect();
                    if !ids.is_empty() {
                        rex_live::carry_ask(&host, CarryAsk::Forget { items: Some(ids) });
                    }
                }
                CarryDo::ForgetAll => rex_live::carry_ask(&host, CarryAsk::Forget { items: None }),
            },
        }
        cx.invalidate();
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let (epoch, page, refused) = rex_live::displayed_carry();
        let notice = refused.map(|r| {
            let applying = matches!(&page, Of::Said(p) if p.applying);
            let label = match r.why {
                Some(why) => format!("{}\n{why}", r.title),
                None => r.title,
            };
            let id = r.id;
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(olo_kit::metrics::SPACING))
                .bg(style::c(theme::palette().panel_background))
                .px(px(olo_kit::metrics::WINDOW_INSET))
                .pt(px(olo_kit::metrics::WINDOW_INSET))
                .pb(px(if matches!(page, Of::Said(_)) { 0.0 } else { olo_kit::metrics::WINDOW_INSET }))
                .child(div().flex_1().min_w_0().child(StringView::new(label).wrap(true)))
                .child(widgets::Button::new("Try Again").id("carry-retry").enabled(!applying).on_click(cx.msg_with(move |_| CarryMsg::Retry(id))))
        });
        let shown = match page {
            Of::Said(shown) => shown,
            said => {
                return notice.unwrap_or_else(|| {
                    no_page(matches!(said, Of::Other), Page::Carry, "Olo Rex Client isn’t running. It compares the host’s agent settings with this computer’s: open it, and this fills in.")
                });
            }
        };
        let host = CarryTarget { key: shown.key.clone(), host_instance_id: shown.host_instance_id, epoch };
        if self.host.as_ref().is_some_and(|previous| previous != &host) {
            for list in [&self.changes_list, &self.remembered_list] {
                let mut state = list.state_mut();
                state.selected.clear();
                state.anchor = None;
                state.cursor = None;
            }
        }
        self.host = Some(host.clone());
        self.changes_rows = Rc::new(carry_panel::change_rows(&shown));
        self.remembered_rows = Rc::new(carry_panel::remembered_rows(&shown));
        // (The rows chosen: those still there; the first of the
        // differences where none is. A made-up page's own, once.)
        if let Some(chosen) = shown.demo_selection.clone().filter(|_| !std::mem::replace(&mut self.made_up_chosen, true)) {
            let (list, len) = if shown.tab == 0 { (&self.changes_list, self.changes_rows.len()) } else { (&self.remembered_list, self.remembered_rows.len()) };
            let mut st = list.state_mut();
            st.selected = chosen.into_iter().filter(|&i| i < len).collect();
            st.anchor = st.selected.iter().next().copied();
            st.cursor = st.anchor;
        }
        {
            let len = self.changes_rows.len();
            let mut st = self.changes_list.state_mut();
            st.selected.retain(|&i| i < len);
            if st.selected.is_empty() && len > 0 {
                st.select(0);
            }
        }
        {
            let len = self.remembered_rows.len();
            self.remembered_list.state_mut().selected.retain(|&i| i < len);
        }
        let (changes_list, changes_rows) = (self.changes_list.clone(), self.changes_rows.clone());
        let (remembered_list, remembered_rows) = (self.remembered_list.clone(), self.remembered_rows.clone());
        let (here_scroll, there_scroll) = (self.here_scroll.clone(), self.there_scroll.clone());
        div()
            .w_full()
            .bg(style::c(theme::palette().panel_background))
            .on_key_down(cx.listener(|_, e: &KeyDownEvent, cx| {
                // (What is being applied isn't left by a key.)
                if e.keystroke.key == "escape" && !matches!(rex_live::carry(), Of::Said(shown) if shown.applying) {
                    cx.stop_propagation();
                    cx.request_close();
                }
            }))
            .flex()
            .flex_col()
            .children(notice)
            .child(carry_panel::render_carry_panel(
                cx,
                &shown,
                &changes_list,
                &changes_rows,
                &remembered_list,
                &remembered_rows,
                &here_scroll,
                &there_scroll,
                cx.msg_with(|_: &()| CarryMsg::ChangesChosen),
                cx.msg_with(|_: &()| CarryMsg::RememberedChosen),
                cx.msg_with(move |what: &CarryDo| CarryMsg::Do(host.clone(), what.clone())),
            ))
    }
}

// ---- The person's repositories

pub enum ReposMsg {
    Changed,
    Chosen,
    Do { what: ReposDo, host: String, host_instance_id: u64, epoch: u64 },
}

pub struct ReposWindow {
    list: ListModel,
    rows: Rc<Vec<RepoRow>>,
}

pub(crate) fn repos_options() -> WindowOptions {
    WindowOptions { fixed: true, ..WindowOptions::new("Repositories", repos_panel::WIDTH, 120.0).dialog() }
}

/// The person's repositories. How each stands is said of the host whose
/// account is open, where one is.
pub fn open_repos(parent: Option<WindowId>) -> WindowId {
    let open = || REPOS.0.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|w| w.is_open());
    if !open() {
        // (It reads a host's account too, while one is shown.)
        rex_live::window_open(Page::Repos);
        rex_live::window_open(Page::Account);
    }
    REPOS.open(parent, repos_options, |cx| ReposWindow::new(cx), || ReposMsg::Changed)
}

/// A link to the form may need to open Repositories behind it. Leave
/// the keyboard with the form if Repositories is already open.
pub(super) fn open_repo_link(parent: Option<WindowId>, which: Option<usize>) {
    let existing = REPOS.0.lock().unwrap_or_else(|e| e.into_inner()).as_ref().filter(|w| w.is_open()).map(|w| w.id());
    open_repo_form(existing.unwrap_or_else(|| open_repos(parent)), which);
}

/// The form for a new repository (`which`: none) or for the one at that
/// place in the list, over the repositories' window.
pub fn open_repo_form(parent: WindowId, which: Option<usize>) {
    repos_panel::edit(which);
    REPO_FORM.open(Some(parent), repo_form_options, |cx| RepoForm::new(cx), || RepoFormMsg::Again);
}

impl olo_rex_panels::Holds for ReposWindow {
    fn repos_rows(&self) -> &[RepoRow] {
        &self.rows
    }
}

impl ReposWindow {
    fn new(cx: &mut Cx<Self>) -> Self {
        let list = ListModel::new(false);
        list.focus(cx);
        ReposWindow { list, rows: Rc::default() }
    }

    #[cfg(test)]
    pub(crate) fn made_up(cx: &mut Cx<Self>) -> Self {
        rex_live::window_open(Page::Repos);
        rex_live::window_open(Page::Account);
        Self::new(cx)
    }
}

impl View for ReposWindow {
    type Message = ReposMsg;

    fn window_closing(&mut self, _: &mut Cx<Self>) {
        rex_live::window_closed(Page::Repos);
        rex_live::window_closed(Page::Account);
    }

    fn message(&mut self, message: ReposMsg, cx: &mut Cx<Self>) {
        match message {
            ReposMsg::Changed => {}
            ReposMsg::Chosen => rex_live::forget(Page::Repos),
            ReposMsg::Do { what: ReposDo::Add, .. } => open_repo_form(cx.window_id(), None),
            ReposMsg::Do { what: ReposDo::Edit(i), .. } => open_repo_form(cx.window_id(), Some(i)),
            ReposMsg::Do { what: ReposDo::Remove(i), epoch, .. } => {
                if let Of::Said(page) = rex_live::repos() {
                    let mut repos = page.repos;
                    if i < repos.len() {
                        repos.remove(i);
                        rex_live::repos_ask(&ReposAsk::Set(repos), epoch);
                    }
                }
            }
            ReposMsg::Do { what: ReposDo::Clone, host, host_instance_id, epoch } => rex_live::repos_ask(&ReposAsk::CloneOn { host, host_instance_id }, epoch),
        }
        cx.invalidate();
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let page = match rex_live::repos() {
            Of::Said(page) => page,
            said => return no_page(matches!(said, Of::Other), Page::Repos, "Olo Rex Client isn’t running. It keeps your repositories and clones them on a host: open it, and this fills in."),
        };
        // (How each stands is said of the host whose account is shown.)
        let (epoch, account) = rex_live::displayed_account();
        let account = match account {
            Of::Said(account) => Some(account),
            _ => None,
        };
        let stands = account.as_ref().map(|account| &account.stands);
        let shown = account.as_ref().map(|account| account.shown.clone()).unwrap_or_default();
        let reached = stands.filter(|h| h.conn == olo_rex_panels::records::HostConnState::Connected && h.ssh);
        let item = olo_rex_panels::account::Item::Repos;
        let cloning = shown.doing(item).map(|doing| repos_panel::Cloning(doing.of.clone()));
        // (What a run couldn't clone: which, and what the host said.)
        let why = shown.failed(item);
        let failed = shown.failed_repo.as_deref().zip(why);
        self.rows = Rc::new(repos_panel::rows(&page.repos, stands, cloning.as_ref(), failed));
        let failed_line = why.map(|why| match &shown.failed_repo {
            Some(name) => olo_kit::tr!("{} couldn’t be cloned: {}", name, why).to_string(),
            None => why.to_owned(),
        });
        let chosen = self.list.state().single().filter(|i| *i < self.rows.len());
        let left: Vec<olo_rex_client::repos::There> =
            reached.filter(|h| account_panel::left(h, &shown).contains(&item)).and_then(|h| h.repos_there.clone()).map_or(Vec::new(), |there| there.into_iter().filter(|t| t.to_do()).collect());
        let (to_clone, set_up_only) = (left.len(), !left.is_empty() && left.iter().all(|t| matches!(t, olo_rex_client::repos::There::Cloned { .. })));
        let (rows, list) = (self.rows.clone(), self.list.clone());
        div().w_full().bg(style::c(theme::palette().panel_background)).child(repos_panel::render_panel(
            cx,
            &list,
            &rows,
            chosen,
            reached.map(|h| h.name.as_str()),
            to_clone,
            set_up_only,
            failed_line,
            problem(Page::Repos),
            cx.msg_with(|_: &()| ReposMsg::Chosen),
            cx.msg_with(move |what: &ReposDo| ReposMsg::Do { what: what.clone(), host: shown.key.clone(), host_instance_id: shown.host_instance_id, epoch }),
        ))
    }
}

pub enum RepoFormMsg {
    /// Asked for again while open: of the repository now being changed.
    Again,
    /// Done (true), or cancelled.
    Done(bool),
    Answered(u64, Option<String>),
}

pub struct RepoForm {
    fields: [Child<TextField>; 3],
    saving: Option<u64>,
    problem: Option<String>,
}

pub(crate) fn repo_form_options() -> WindowOptions {
    WindowOptions::alert(if repos_panel::editing().is_some() { "Edit Repository" } else { "Add Repository" }, repos_panel::FORM_WIDTH, 120.0)
}

/// The folder as the list writes it, "~/…".
fn place(repo: &olo_rex_client::repos::Repo) -> String {
    format!("~/{}", repo.place())
}

impl RepoForm {
    fn new(cx: &mut Cx<Self>) -> Self {
        let was = Self::was();
        let address = widgets::text_field(cx, |f| f.name("Address").hint("git@github.com:you/project.git").with_text(was.url.clone()));
        // (Each hint what an empty field comes to: where it goes by its
        // name, and no command.)
        let folder = widgets::text_field(cx, |f| {
            f.name("Folder")
                .hint(if was.url.is_empty() { "~/src/project".to_owned() } else { place(&olo_rex_client::repos::Repo { folder: String::new(), ..was.clone() }) })
                .with_text(if was.folder.is_empty() { String::new() } else { place(&was) })
        });
        let setup = widgets::text_field(cx, |f| f.name("Set up with").hint("Nothing").with_text(was.setup.clone()));
        address.focus(cx);
        for field in [&address, &folder, &setup] {
            cx.subscribe(field, |w: &mut Self, e: &TextFieldEvent, cx| match e {
                TextFieldEvent::Entered => cx.send(RepoFormMsg::Done(true)),
                TextFieldEvent::Changed => {
                    // (The folder an empty field comes to, as its hint.)
                    w.problem = None;
                    let typed = repos_panel::typed(cx, &w.fields);
                    let hint = if typed.url.is_empty() || typed.wrong().is_some() { "~/src/project".to_owned() } else { place(&olo_rex_client::repos::Repo { folder: String::new(), ..typed }) };
                    w.fields[1].update(cx, |f, cx| f.set_hint(hint, cx));
                    cx.invalidate();
                }
                _ => {}
            });
        }
        RepoForm { fields: [address, folder, setup], saving: None, problem: None }
    }

    fn saving(&mut self, id: Option<u64>, cx: &mut Cx<Self>) {
        self.saving = id;
        for field in &self.fields {
            field.update(cx, |field, cx| field.set_enabled(id.is_none(), cx));
        }
    }

    /// The form for a new repository, or for the one at a place in the
    /// made-up list, for the layout lint.
    #[cfg(test)]
    pub(crate) fn made_up(which: Option<usize>, cx: &mut Cx<Self>) -> Self {
        rex_live::window_open(Page::Repos);
        repos_panel::edit(which);
        Self::new(cx)
    }

    /// The repository the form is of, as it is kept (a new one: empty).
    fn was() -> olo_rex_client::repos::Repo {
        match (repos_panel::editing(), rex_live::repos()) {
            (Some(i), Of::Said(page)) => page.repos.get(i).cloned().unwrap_or_default(),
            _ => Default::default(),
        }
    }

    /// The person's repositories but the one the form is changing: what
    /// a folder typed here mustn't be another's.
    fn others() -> Vec<olo_rex_client::repos::Repo> {
        let Of::Said(page) = rex_live::repos() else { return Vec::new() };
        let editing = repos_panel::editing();
        page.repos.into_iter().enumerate().filter(|(i, _)| Some(*i) != editing).map(|(_, repo)| repo).collect()
    }
}

impl View for RepoForm {
    type Message = RepoFormMsg;

    fn message(&mut self, message: RepoFormMsg, cx: &mut Cx<Self>) {
        match message {
            RepoFormMsg::Again => {
                self.saving(None, cx);
                self.problem = None;
                let was = Self::was();
                let folder_hint = if was.url.is_empty() { "~/src/project".to_owned() } else { place(&olo_rex_client::repos::Repo { folder: String::new(), ..was.clone() }) };
                for (field, text) in self.fields.iter().zip([was.url.clone(), if was.folder.is_empty() { String::new() } else { place(&was) }, was.setup.clone()]) {
                    field.update(cx, |f, cx| f.set_text(text, cx));
                }
                self.fields[1].update(cx, |f, cx| f.set_hint(folder_hint, cx));
                cx.set_window_title(words::tr(if repos_panel::editing().is_some() { "Edit Repository" } else { "Add Repository" }));
            }
            RepoFormMsg::Answered(id, problem) => {
                if self.saving != Some(id) {
                    return;
                }
                self.saving(None, cx);
                self.problem = problem;
                if self.problem.is_none() {
                    cx.request_close();
                }
            }
            RepoFormMsg::Done(false) => cx.request_close(),
            RepoFormMsg::Done(true) if self.saving.is_some() => return,
            RepoFormMsg::Done(true) => {
                // (Kept, in its place or at the list's end, where nothing
                // is wrong with it; the app asks the host again how they
                // stand.)
                let repo = repos_panel::typed(cx, &self.fields);
                if repos_panel::wrong(&repo, &Self::others()).is_some() {
                    return;
                }
                let Of::Said(page) = rex_live::repos() else {
                    self.problem = Some(rex_live::disconnected());
                    cx.invalidate();
                    return;
                };
                let mut repos = page.repos;
                match repos_panel::editing().filter(|i| *i < repos.len()) {
                    Some(i) => repos[i] = repo,
                    None => repos.push(repo),
                }
                self.problem = None;
                match rex_live::save_repo(repos, cx.messenger()) {
                    Ok(Some(id)) => self.saving(Some(id), cx),
                    Ok(None) => cx.request_close(),
                    Err(why) => self.problem = Some(why),
                }
            }
        }
        cx.invalidate();
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let others = Self::others();
        div()
            .w_full()
            .on_key_down(cx.listener(|_, e: &KeyDownEvent, cx| {
                if e.keystroke.key == "escape" {
                    cx.stop_propagation();
                    cx.send(RepoFormMsg::Done(false));
                }
            }))
            .child(repos_panel::render_form(cx, &self.fields, &others, repos_panel::editing().is_none(), self.problem.clone(), cx.msg_with(|done: &bool| RepoFormMsg::Done(*done))))
    }
}

// ---- A host added, and set up

pub enum AddHostMsg {
    Changed,
    Tick,
    /// The form: Add (true), or Cancel.
    Done(bool),
    Mode(usize),
    SetUp(bool),
    Do(SetupDo),
    Key(usize),
}

pub struct AddHostWindow {
    name: Child<TextField>,
    address: Child<TextField>,
    steps_scroll: ScrollHandle,
    /// How Rex runs on the host, and whether to set it up.
    mode: olo_rex_client::ServerMode,
    set_up: bool,
    saved_only: bool,
    /// A host was given to the app to add as it is (no setting up): the
    /// window closes once the app has taken it.
    added: bool,
    phase: f32,
    tick: Option<olo_kit::TimerId>,
}

pub(crate) fn add_host_options() -> WindowOptions {
    WindowOptions::alert("Add Host", olo_rex_panels::parts::ADD_HOST_WIDTH, 120.0)
}

/// Add Host: a host's address and the name it goes by, and its setting
/// up to run Rex where it is reached over SSH.
pub fn open_add_host(parent: Option<WindowId>) {
    rex_live::window_open_once(Page::Setup, || ADD_HOST.0.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|w| w.is_open()));
    ADD_HOST.open(
        parent,
        add_host_options,
        |cx| {
            let mut window = AddHostWindow::new(cx);
            // OTalk keeps Save without connecting as the initial action.
            // Selecting SSH setup only reveals the server mode choices.
            if rex_live::otalk() {
                window.saved_only = true;
                window.set_up = false;
            }
            window
        },
        || AddHostMsg::Changed,
    );
}

/// OTalk has its own connection manager. Saving a host here needs
/// only the desktop settings, even if the native client is also open.
pub(crate) fn open_saved_host(parent: Option<WindowId>) {
    if rex_live::otalk() {
        return open_add_host(parent);
    }
    SAVE_HOST.open(parent, add_host_options, |cx| AddHostWindow { saved_only: true, set_up: false, ..AddHostWindow::new(cx) }, || AddHostMsg::Changed);
}

impl AddHostWindow {
    fn new(cx: &mut Cx<Self>) -> Self {
        // (The address first: it is what a host must have, and what is
        // typed. Each with the name agents know it by.)
        let address = widgets::text_field(cx, |f| f.name("Address").hint("ssh://you@host or host.ts.net"));
        let name = widgets::text_field(cx, |f| f.name("Name"));
        address.focus(cx);
        cx.subscribe(&address, |w: &mut Self, e: &TextFieldEvent, cx| match e {
            TextFieldEvent::Entered => cx.send(AddHostMsg::Done(true)),
            TextFieldEvent::Changed => {
                // (The name it will go by with none given, shown in the
                // empty Name field as the address is typed.)
                let typed = w.address.read(cx).text().to_owned();
                w.name.update(cx, |f, cx| f.set_hint(setup::host_name_from(&typed), cx));
                cx.invalidate();
            }
            _ => {}
        });
        cx.subscribe(&name, |_: &mut Self, e: &TextFieldEvent, cx| {
            if matches!(e, TextFieldEvent::Entered) {
                cx.send(AddHostMsg::Done(true));
            }
        });
        // (Told as a change is: a stage that waits moves its bar.)
        cx.send(AddHostMsg::Changed);
        AddHostWindow { name, address, steps_scroll: ScrollHandle::new(), mode: Default::default(), set_up: true, saved_only: false, added: false, phase: 0.0, tick: None }
    }

    #[cfg(test)]
    pub(crate) fn made_up(cx: &mut Cx<Self>) -> Self {
        rex_live::window_open(Page::Setup);
        Self::new(cx)
    }

    /// What the address typed is.
    fn kind(&self, cx: &Cx<Self>) -> setup::Address {
        let address = self.address.read(cx).text();
        if self.saved_only { crate::rex::saved_address(address) } else { setup::address(address) }
    }

    fn disconnected(&self, cx: &Cx<Self>) -> bool {
        self.saved_only && !(self.set_up && matches!(self.kind(cx), setup::Address::Ssh(_)))
    }
}

impl View for AddHostWindow {
    type Message = AddHostMsg;

    fn window_closing(&mut self, _: &mut Cx<Self>) {
        // (The app lets the host being set up go: work that changes
        // nothing there is ended, a step being carried out is let finish.)
        if !self.saved_only || rex_live::otalk() {
            rex_live::window_closed(Page::Setup);
        }
    }

    fn message(&mut self, message: AddHostMsg, cx: &mut Cx<Self>) {
        if self.disconnected(cx) {
            match message {
                AddHostMsg::SetUp(true) if rex_live::otalk() && rex_live::there() && matches!(self.kind(cx), setup::Address::Ssh(_)) => {
                    self.set_up = true;
                }
                AddHostMsg::Changed if rex_live::otalk() && matches!(rex_live::setup(), Of::Said(_)) => {
                    self.set_up = true;
                    self.saved_only = false;
                    cx.send(AddHostMsg::Changed);
                }
                AddHostMsg::Done(false) => cx.request_close(),
                AddHostMsg::Done(true) if !self.added => {
                    let address = self.address.read(cx).text().to_owned();
                    let name = self.name.read(cx).text().to_owned();
                    crate::prefs().edit_as("", words::tr("Add Host"), |settings| self.added = crate::rex::save_host(&mut settings.rex.hosts, &name, &address));
                    if self.added {
                        cx.request_close();
                    }
                }
                _ => {}
            }
            cx.invalidate();
            return;
        }
        match message {
            AddHostMsg::Changed => {
                let stage = match rex_live::setup() {
                    Of::Said(setup) => Some(setup.stage.clone()),
                    _ => None,
                };
                bar(matches!(stage, Some(setup::Stage::Looking | setup::Stage::Root { .. })), &mut self.tick, &mut self.phase, cx, || AddHostMsg::Tick);
                // (Set up and added: the window has done what it was for.
                // And one added as it is, once the app has taken it:
                // refused, the form stays and says why.)
                if stage == Some(setup::Stage::Done) {
                    rex_live::setup_ask(&SetupAsk::Do(SetupDo::Back));
                    cx.request_close();
                } else if self.added {
                    match rex_live::said(Page::Setup) {
                        Some(rex_live::Said::Problem(..)) => self.added = false,
                        _ if rex_live::taken(Page::Setup) => cx.request_close(),
                        _ => {}
                    }
                }
            }
            // (A turn there and back in two seconds.)
            AddHostMsg::Tick => self.phase += 0.05,
            AddHostMsg::Done(false) => cx.request_close(),
            AddHostMsg::Done(true) => {
                let kind = self.kind(cx);
                if matches!(kind, setup::Address::Ssh(_) | setup::Address::Other) && !self.added {
                    let text = |field: &Child<TextField>| field.read(cx).text().trim().to_owned();
                    let over_ssh = matches!(kind, setup::Address::Ssh(_));
                    self.steps_scroll = ScrollHandle::new();
                    rex_live::setup_ask(&SetupAsk::Begin { name: text(&self.name), address: text(&self.address), mode: self.mode, set_up: self.set_up && over_ssh });
                    // (One set up first stays, and shows how it goes.)
                    self.added = !(over_ssh && self.set_up);
                }
            }
            AddHostMsg::Mode(i) => self.mode = olo_rex_client::ServerMode::ALL.get(i).copied().unwrap_or_default(),
            AddHostMsg::SetUp(on) => self.set_up = on,
            AddHostMsg::Do(what) => rex_live::setup_ask(&SetupAsk::Do(what)),
            AddHostMsg::Key(i) => rex_live::setup_ask(&SetupAsk::Key(i)),
        }
        cx.invalidate();
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let disconnected = self.disconnected(cx);
        let said = if disconnected { Of::Nothing } else { rex_live::setup() };
        if !disconnected && (matches!(said, Of::Other) || rex_live::from_before(Page::Setup) || !rex_live::there()) {
            return no_page(matches!(said, Of::Other), Page::Setup, "Olo Rex Client isn’t running. It adds the host, sets it up and connects to it: open it, then add the host here.");
        }
        // (It fills its window: an alert shorter than the window's least
        // height has its stripe to the window's foot, not to its own.)
        let page = match &said {
            Of::Said(setup) => {
                let passwords = setup.passwords_target().cloned();
                let ask = cx.listener(move |view, what: &SetupDo, cx| {
                    if matches!(what, SetupDo::OpenPasswords) {
                        if !view.disconnected(cx)
                            && let Some(target) = &passwords
                            && matches!(rex_live::setup(), Of::Said(current) if current.passwords_target() == Some(target))
                        {
                            let _ = olo_xdg::spawn_detached("olo-passwords");
                        }
                    } else {
                        view.message(AddHostMsg::Do(*what), cx);
                    }
                });
                setup_panel::render_setup_panel(setup, self.phase, &self.steps_scroll, ask, cx.msg_with(|i: &usize| AddHostMsg::Key(*i)))
            }
            _ => {
                let form = setup_panel::render_add_host_panel(
                    cx,
                    &self.name,
                    &self.address,
                    &self.kind(cx),
                    (!disconnected).then_some(self.mode),
                    disconnected && rex_live::otalk() && rex_live::there() && !rex_live::from_before(Page::Setup),
                    self.set_up,
                    cx.msg_with(|i: &usize| AddHostMsg::Mode(*i)),
                    cx.msg_with(|on: &bool| AddHostMsg::SetUp(*on)),
                    cx.msg_with(|add: &bool| AddHostMsg::Done(*add)),
                );
                // (Why the app wouldn't add it, under the form.)
                let response = if disconnected { None } else { rex_live::said(Page::Setup) };
                match response {
                    Some(rex_live::Said::Problem(title, why)) => div().w_full().flex().flex_col().child(form).child(
                        div().w_full().px(px(olo_kit::metrics::WINDOW_INSET)).pb(px(olo_kit::metrics::WINDOW_INSET)).child(
                            StringView::new(match why {
                                Some(why) => format!("{title}: {why}"),
                                None => title,
                            })
                            .size(style::SMALL_SIZE)
                            .color(crate::form::problem_ink())
                            .wrap(true),
                        ),
                    ),
                    _ => form,
                }
            }
        };
        div()
            .w_full()
            .flex_1()
            .flex()
            .flex_col()
            .on_key_down(cx.listener(|v: &mut Self, e: &KeyDownEvent, cx| {
                if e.keystroke.key == "escape" {
                    cx.stop_propagation();
                    if v.disconnected(cx) {
                        cx.send(AddHostMsg::Done(false));
                        return;
                    }
                    // (A step being carried out isn't left by a key.)
                    match rex_live::setup() {
                        Of::Said(setup) if matches!(setup.stage, setup::Stage::Working { .. }) => {}
                        Of::Said(_) => cx.send(AddHostMsg::Do(SetupDo::Back)),
                        _ => cx.send(AddHostMsg::Done(false)),
                    }
                }
            }))
            .child(div().w_full().flex_1().flex().flex_row().child(page))
    }
}

// ---- An account moved to another host

pub enum MoveMsg {
    Changed,
    Gone,
    Tick,
    Do(MoveDo),
}

pub struct MoveWindow {
    /// The app has said a move since the window opened: one that then
    /// is no more (given up, closed) closes the window.
    seen: bool,
    phase: f32,
    tick: Option<olo_kit::TimerId>,
}

pub(crate) fn move_options() -> WindowOptions {
    WindowOptions::alert("Move Account", move_panel::MOVE_WIDTH, 120.0)
}

/// The move of the account on the far host `key` to another host, begun
/// where none is under way; no host: the move under way.
pub fn open_move(parent: Option<WindowId>, key: Option<&str>) {
    rex_live::window_open_once(Page::Move, || MOVE.0.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|w| w.is_open()));
    rex_live::show_move(key);
    MOVE.open(parent, move_options, |cx| MoveWindow::new(cx), || MoveMsg::Changed);
}

impl MoveWindow {
    fn new(cx: &mut Cx<Self>) -> Self {
        cx.send(MoveMsg::Changed);
        MoveWindow { seen: false, phase: 0.0, tick: None }
    }

    #[cfg(test)]
    pub(crate) fn made_up(cx: &mut Cx<Self>) -> Self {
        rex_live::window_open(Page::Move);
        Self::new(cx)
    }
}

impl View for MoveWindow {
    type Message = MoveMsg;

    fn window_closing(&mut self, _: &mut Cx<Self>) {
        // (A move that hasn't stopped the old host ends with its window;
        // one copying or switching goes on, and the app shows it again
        // when it needs the person.)
        rex_live::window_closed(Page::Move);
    }

    fn message(&mut self, message: MoveMsg, cx: &mut Cx<Self>) {
        match message {
            MoveMsg::Changed => {
                let stage = match rex_live::moving() {
                    Of::Said(mv) => Some(mv.stage.clone()),
                    _ => None,
                };
                // (Its busy bar moves while both hosts are looked at, and
                // while nothing measured is shown: a copy's bar moves by
                // its own status, twice a second, for hours.)
                let waited_for = match &stage {
                    Some(moving::Stage::Looking { .. } | moving::Stage::GoingBack) => true,
                    Some(moving::Stage::Copying { status }) => status["total_bytes"].as_u64().unwrap_or(0) == 0,
                    _ => false,
                };
                bar(waited_for, &mut self.tick, &mut self.phase, cx, || MoveMsg::Tick);
                match stage {
                    Some(_) => self.seen = true,
                    // (Given up, or closed: nothing more to show. One
                    // that couldn't be begun is said under the window's
                    // line, which stays.)
                    None if self.seen => {
                        cx.request_close();
                        return;
                    }
                    None => {}
                }
            }
            MoveMsg::Gone => {
                cx.request_close();
                return;
            }
            MoveMsg::Tick => self.phase += 0.05,
            // Rex checks the current move before opening Add Host in its profile.
            MoveMsg::Do(MoveDo::AddHost) if rex_live::demo_move_needs_host() => {
                let owner = crate::prefs().window_of(crate::Panel::Rex).map(|w| w.id());
                open_add_host(owner);
            }
            MoveMsg::Do(what) => rex_live::move_do(&what),
        }
        cx.invalidate();
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        match rex_live::moving() {
            Of::Said(mv) => div().w_full().flex_1().flex().flex_col().child(move_panel::render_move_panel(&mv, self.phase, cx.msg_with(|what: &MoveDo| MoveMsg::Do(what.clone())))),
            said => match rex_live::said(Page::Move) {
                // (It couldn't be begun: why.)
                Some(rex_live::Said::Problem(title, why)) if !matches!(said, Of::Other) => {
                    let p = theme::palette();
                    div()
                        .w_full()
                        .bg(style::c(p.panel_background))
                        .p(px(olo_kit::metrics::WINDOW_INSET))
                        .flex()
                        .flex_col()
                        .gap(px(olo_kit::metrics::TIGHT))
                        .child(StringView::new(title).bold(true))
                        .children(why.map(|why| StringView::new(why).dim(true).wrap(true)))
                }
                _ => no_page(matches!(said, Of::Other), Page::Move, "Olo Rex Client isn’t running. It moves the account: open it, then begin the move again."),
            },
        }
    }
}

// ---- A far host's Restore window (reusing `olo_diskbackup_ui::restore`)

#[derive(Clone, PartialEq, Eq)]
pub struct RestoreSelection {
    epoch: u64,
    target: RestoreTarget,
}

pub enum BackupRestoreMsg {
    Changed,
    SelectFile,
    Do(RestoreSelection, olo_diskbackup_ui::restore::RestoreUiAct),
    ConfirmReplace(RestoreSelection, Option<usize>),
}

pub struct BackupRestoreWindow {
    snap_list: ListModel,
    file_list: ListModel,
    dest_field: Child<TextField>,
    last_page: Option<RestoreSelection>,
    prompted_confirm: Option<RestoreSelection>,
}

fn backup_restore_title() -> String {
    match rex_live::backup_restore() {
        Of::Said(page) => olo_kit::tr!("Restore Files on “{}”", page.host_name),
        _ => words::tr("Restore Files").into(),
    }
}

pub(crate) fn backup_restore_options() -> WindowOptions {
    olo_diskbackup_ui::restore::options(backup_restore_title())
}

/// Open (or raise) the Host Restore window for far host `key`.
pub fn open_backup_restore(parent: Option<WindowId>, key: &str) {
    rex_live::window_open_once(Page::BackupRestore, || BACKUP_RESTORE.0.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|w| w.is_open()));
    rex_live::show_backup_restore(key);
    BACKUP_RESTORE.open(parent, backup_restore_options, |cx| BackupRestoreWindow::new(cx), || BackupRestoreMsg::Changed);
}

impl BackupRestoreWindow {
    fn new(cx: &mut Cx<Self>) -> Self {
        let dest_field = olo_kit::widgets::text_field(cx, |f| f.name("Restore destination").hint("~/restored or /tmp/restore"));
        cx.subscribe(&dest_field, |_: &mut Self, e: &TextFieldEvent, cx| {
            if matches!(e, TextFieldEvent::Changed) {
                cx.invalidate();
            }
        });
        cx.send(BackupRestoreMsg::Changed);
        BackupRestoreWindow { snap_list: ListModel::new(false), file_list: ListModel::new(true), dest_field, last_page: None, prompted_confirm: None }
    }

    #[cfg(test)]
    pub(crate) fn of(key: &str, cx: &mut Cx<Self>) -> Self {
        rex_live::window_open(Page::BackupRestore);
        rex_live::show_backup_restore(key);
        Self::new(cx)
    }

    // Rex may send another page between a change message and the next draw.
    fn selection(&mut self, epoch: u64, page: &HostBackupRestorePage, cx: &mut Cx<Self>) -> RestoreSelection {
        let target = page.target();
        if let Some(last) = &self.last_page {
            let changed_host = last.epoch != epoch || last.target.host != target.host || last.target.host_instance_id != target.host_instance_id;
            if changed_host {
                let mut state = self.snap_list.state_mut();
                state.selected.clear();
                state.anchor = None;
                state.cursor = None;
                self.dest_field.update(cx, |field, cx| field.set_text("", cx));
            }
            if changed_host || last.target.snapshot != target.snapshot || last.target.dir != target.dir {
                let mut state = self.file_list.state_mut();
                state.selected.clear();
                state.anchor = None;
                state.cursor = None;
            }
        }
        let selected = RestoreSelection { epoch, target };
        self.last_page = Some(selected.clone());
        selected
    }

    fn selected_names(&self, page: &HostBackupRestorePage) -> Vec<String> {
        let mut names = Vec::new();
        for &i in &self.file_list.state().selected {
            if let Some(e) = page.entries.get(i) {
                names.push(e.name.clone());
            }
        }
        names
    }
}

impl View for BackupRestoreWindow {
    type Message = BackupRestoreMsg;

    fn window_closing(&mut self, _: &mut Cx<Self>) {
        rex_live::window_closed(Page::BackupRestore);
    }

    fn message(&mut self, msg: BackupRestoreMsg, cx: &mut Cx<Self>) {
        use olo_diskbackup_ui::restore::RestoreUiAct;
        use olo_rex_panels::records::BackupRestoreDo;
        match msg {
            BackupRestoreMsg::Changed => {
                cx.set_window_title(backup_restore_title());
                let (epoch, page) = rex_live::displayed_restore();
                if let Of::Said(page) = page {
                    let target = self.selection(epoch, &page, cx);
                    if let Some(sel) = &page.selected_snapshot
                        && let Some(idx) = page.snapshots.iter().position(|s| &s.id == sel)
                        && self.snap_list.state().single() != Some(idx)
                    {
                        self.snap_list.state_mut().select(idx);
                    }
                    if let Some(confirm) = &page.confirm_replace
                        && self.prompted_confirm.is_none()
                        && rex_live::restore_pending(epoch, &target.target)
                    {
                        let body = if confirm.existing.len() == 1 {
                            olo_kit::tr!("“{}” is already on {}. Replace it, or keep both?", confirm.existing[0], page.host_name)
                        } else {
                            olo_kit::tr!("{} of these are already on {}. Replace them, or keep both?", confirm.existing.len(), page.host_name)
                        };
                        let asked = target.clone();
                        let on_choice = cx.msg_with(move |choice: &Option<usize>| BackupRestoreMsg::ConfirmReplace(asked.clone(), *choice));
                        if olo_kit::widgets::open_alert(cx, "Restore", "diskbackup", &body, &["Cancel", "Keep Both", "Replace"], on_choice).is_some() {
                            self.prompted_confirm = Some(target);
                        }
                    }
                }
            }
            BackupRestoreMsg::SelectFile => {}
            BackupRestoreMsg::Do(selection, action) => {
                let (epoch, Of::Said(page)) = rex_live::displayed_restore() else { return };
                if selection.epoch != epoch || page.target() != selection.target {
                    return;
                }
                let request = match action {
                    RestoreUiAct::SelectSnapshot(i) => {
                        let Some(snap) = page.snapshots.get(i) else { return };
                        self.file_list.state_mut().selected.clear();
                        BackupRestoreDo::SelectSnapshot { id: snap.id.clone() }
                    }
                    RestoreUiAct::OpenDir(i) => {
                        let Some(entry) = page.entries.get(i).filter(|e| e.is_dir) else { return };
                        let base = page.dir.trim_end_matches('/');
                        self.file_list.state_mut().selected.clear();
                        BackupRestoreDo::ListDir { path: format!("{base}/{}", entry.name) }
                    }
                    RestoreUiAct::Up => {
                        self.file_list.state_mut().selected.clear();
                        BackupRestoreDo::Up
                    }
                    RestoreUiAct::RestoreHere => {
                        let names = self.selected_names(&page);
                        if names.is_empty() {
                            return;
                        }
                        BackupRestoreDo::RestoreHere { names }
                    }
                    RestoreUiAct::RestoreTo => {
                        let names = self.selected_names(&page);
                        let dest_dir = self.dest_field.read(cx).text().trim().to_owned();
                        if names.is_empty() || dest_dir.is_empty() {
                            return;
                        }
                        BackupRestoreDo::RestoreTo { names, dest_dir }
                    }
                    RestoreUiAct::Stop => BackupRestoreDo::Stop,
                };
                rex_live::backup_restore_do(epoch, &selection.target, &request);
            }
            BackupRestoreMsg::ConfirmReplace(selection, choice) => {
                if self.prompted_confirm.as_ref() != Some(&selection) {
                    return;
                }
                self.prompted_confirm = None;
                let answer = match choice {
                    Some(1) => BackupRestoreDo::ConfirmRestore { keep_both: true },
                    Some(2) => BackupRestoreDo::ConfirmRestore { keep_both: false },
                    _ => BackupRestoreDo::CancelConfirm,
                };
                if !rex_live::backup_restore_do(selection.epoch, &selection.target, &answer) {
                    // Another question arrived while the alert was open.
                    cx.send(BackupRestoreMsg::Changed);
                }
            }
        }
        cx.invalidate();
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        use olo_diskbackup_ui::restore::{RestoreSnapshot, RestoreUiAct, render_restore};
        let (epoch, page) = rex_live::displayed_restore();
        match page {
            Of::Said(page) => {
                let target = self.selection(epoch, &page, cx);
                let snapshots: Rc<Vec<RestoreSnapshot>> = Rc::new(page.snapshots.iter().map(|s| RestoreSnapshot { id: s.id.clone(), time: s.time, files: s.files, new_bytes: s.new_bytes }).collect());
                let entries = Rc::new(page.entries.clone());
                let can_up = !page.dir.is_empty() && page.dir != "/" && std::path::Path::new(&page.dir).parent().is_some();
                let status = if let Some(why) = problem(Page::BackupRestore) {
                    (why, true)
                } else if page.loading && page.status.0.is_empty() {
                    (words::tr("Loading…").into(), false)
                } else {
                    page.status.clone()
                };
                render_restore(
                    cx,
                    &self.snap_list,
                    &self.file_list,
                    snapshots,
                    entries,
                    &page.dir,
                    &page.home,
                    can_up,
                    &status,
                    page.restoring,
                    Some(&self.dest_field),
                    cx.msg_with(|_: &()| BackupRestoreMsg::SelectFile),
                    cx.msg_with(move |act: &RestoreUiAct| BackupRestoreMsg::Do(target.clone(), act.clone())),
                )
            }
            said => no_page(matches!(said, Of::Other), Page::BackupRestore, "Olo Rex Client isn’t running. Open it to browse and restore backups on this host."),
        }
    }
}

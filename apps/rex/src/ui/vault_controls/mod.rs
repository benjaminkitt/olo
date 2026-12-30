//! Private entry lists and grant controls for an installed app. A model
//! has no script callbacks or persisted view state. Only the terminal's
//! native sidebar can open the service that knows about Rex hosts.

mod approval;
mod commands;
mod editor;
mod layout;
mod render;
mod rows;
mod sharing;
mod tasks;
mod window;

use super::*;
use crate::vault::{self, Action, Client, Delivery, Failure, SourceState, Status};
use layout::Tool;
use olo_kit::{
    ClickEvent, Cx,
    due::Due,
    tr,
    widgets::{Column, ColumnListView, ListModel, text_field},
    words,
};
use olo_secret_vault::{Change, Grant, NewItem, Scope, Secret, Source, Update};
use rows::{Key, Row, now};
use sharing::Choice;
use tokio::task::JoinHandle;
use zeroize::Zeroizing;

pub use layout::{Layout, VaultSection};
pub use rows::lifetime;
pub use window::ReviewOrigin;
pub(in crate::ui) use window::configure;

#[derive(Clone)]
enum Approval {
    Local { access: olo_kit::app_access::RememberedAccess, epoch: u64 },
    Rex(Arc<std::sync::atomic::AtomicBool>),
}

impl Approval {
    fn current(&self) -> bool {
        match self {
            Self::Local { access, epoch } => access.epoch("model:vault") == *epoch,
            Self::Rex(current) => current.load(std::sync::atomic::Ordering::Acquire),
        }
    }
}

pub(super) struct OpenReview;

/// The verified desktop host supplies the permission store before Rex
/// starts its shared vault. No app control can choose this store.
pub fn set_rex_access(access: olo_kit::app_access::RememberedAccess) {
    vault::set_rex_access(access);
}

pub fn rex_access_changed() {
    vault::rex_access_changed();
}

pub struct Surface {
    pane: Child<Vault>,
}

impl Surface {
    /// The host obtains the installation path and ID after the native
    /// permission check. The app cannot provide either through its model.
    pub fn local(layout: Layout, root: PathBuf, app: String, access: olo_kit::app_access::RememberedAccess, cx: &mut WindowCx) -> Option<Self> {
        if layout.rex || !root.is_absolute() || app.is_empty() || olo_xdg::screen().is_some() {
            return None;
        }
        let approval = Approval::Local { epoch: access.epoch("model:vault"), access: access.clone() };
        let pane = cx.new_view(move |cx| Vault::new(layout, vault::open_local(root, app, access), Some(approval), cx));
        Some(Self { pane })
    }

    /// The app host opens its native permission review. There is no
    /// model event or script callback for this command.
    pub fn on_review<W: View>(&self, cx: &mut Cx<W>, review: impl Fn(&mut W, &mut Cx<W>) + 'static) {
        cx.subscribe(&self.pane, move |owner, _: &OpenReview, cx| review(owner, cx));
    }

    pub fn element(&self) -> Element {
        self.pane.element()
    }

    pub fn configure(&self, layout: &Layout, cx: &mut WindowCx) {
        self.pane.update(cx, |v, cx| {
            if v.layout != *layout && layout.rex == v.layout.rex {
                // A layer may rearrange the vault while the person is
                // typing. Only retire a task that lost its own controls.
                let removed = |tool: Tool| !layout.tools.contains(&tool);
                let lost_page = v.layout.pages.contains(&v.page) && !layout.pages.contains(&v.page)
                    || match v.page {
                        Page::Access => removed(Tool::Access),
                        Page::History => removed(Tool::History),
                        Page::Hosts => removed(Tool::Hosts),
                        _ => false,
                    };
                let changed = lost_page
                    || v.editing.as_ref().is_some_and(|editing| removed(editing.action))
                    || v.question.as_ref().is_some_and(|q| match &q.request {
                        Action::Change(Change::Delete(_)) => removed(Tool::Delete),
                        Action::Change(Change::Revoke { .. } | Change::RevokeGrants(_)) => removed(Tool::Revoke),
                        _ => false,
                    })
                    || v.dialog.as_ref().is_some_and(|d| match d.page {
                        Page::Target => {
                            removed(Tool::Share) || layout.minutes != v.layout.minutes || layout.always != v.layout.always || layout.custom != v.layout.custom || layout.all_hosts != v.layout.all_hosts
                        }
                        Page::Passwords => removed(Tool::Passwords),
                        _ => false,
                    });
                let removed_search = v.layout.sections.contains(&VaultSection::Search) && !layout.sections.contains(&VaultSection::Search);
                let source_changed = layout.source != v.layout.source;
                menu::put_away(cx);
                v.layout = layout.clone();
                if changed {
                    v.cancel();
                    if lost_page {
                        v.go(Page::Entries, cx);
                    }
                } else if let Some(editing) = &v.editing {
                    editing.allow_copies(layout.tools.contains(&Tool::New));
                } else if let Some(dialog) = &v.dialog {
                    dialog.configure(layout, removed_search);
                }
                if removed_search {
                    // A compact layout with no search field must show the whole list.
                    let focused = v.query.is_focused(cx);
                    if let Some(saved) = v.saved.as_mut() {
                        saved.query = Zeroizing::default();
                    }
                    v.query.update(cx, |field, cx| field.clear_secret(cx));
                    if focused {
                        v.list.focus(cx);
                    }
                    v.rebuild(cx);
                } else if source_changed {
                    v.rebuild(cx);
                } else {
                    cx.invalidate();
                }
            }
        });
    }

    pub fn access_changed(&self, cx: &mut WindowCx) {
        self.pane.update(cx, |v, cx| {
            v.client.access_changed();
            if !v.permitted() {
                v.dismiss(cx);
            }
        });
    }

    pub fn dismiss(&self, cx: &mut WindowCx) {
        self.pane.update(cx, |v, cx| v.dismiss(cx));
    }
}

pub(super) struct Return;

pub(super) fn permitted() -> bool {
    crate::alternate::profile().is_some() && !crate::alternate::personal() && !crate::server::demo_mode() && olo_xdg::screen().is_none()
}

/// The first four pages are available for app navigation. Picking a
/// destination or a Passwords field always takes place in a private dialog.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Page {
    Entries,
    Access,
    Hosts,
    History,
    Passwords,
    Target,
}

impl Page {
    const MIN_TAB_HEIGHT: f32 = 260.;

    /// Both the protected list and its inert preview measure the entire
    /// page, including the space on either side of the tabs.
    pub fn tabs_fit(width: f32, height: f32, strip: f32) -> bool {
        height >= Self::MIN_TAB_HEIGHT && strip <= (width - 2. * m::SPACING).max(130.)
    }

    pub fn named(name: &str) -> Option<Self> {
        Some(match name {
            "entries" => Self::Entries,
            "access" => Self::Access,
            "hosts" => Self::Hosts,
            "history" => Self::History,
            _ => return None,
        })
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::Entries => "Entries",
            Self::Access => "Access",
            Self::Hosts => "Host Sync",
            Self::History => "History",
            Self::Passwords => "Add from Passwords",
            Self::Target => "Share Secrets",
        }
    }

    fn search(self) -> &'static str {
        match self {
            Self::Entries => "Search entries",
            Self::Access => "Search access",
            Self::Hosts => "Search hosts",
            Self::History => "Search history",
            Self::Passwords | Self::Target => "Search",
        }
    }
}

fn language_and_clock() -> (&'static str, bool) {
    (words::current().code, olo_kit::when::twenty_four_hour())
}

enum Event {
    Changed(Arc<Status>),
    Rows(u64, (Vec<Row>, Option<u64>)),
    Finished(u64, Result<(), Failure>),
    EditorClosed(u64),
    DialogClosed(u64, Option<Failure>),
    Answer(u64, Result<bool, Failure>),
}

struct Question {
    token: u64,
    revision: u64,
    request: Action,
    window: WindowHandle<approval::Review>,
}

#[derive(Default)]
struct Draft {
    id: Option<String>,
    name: String,
    value: Zeroizing<String>,
    // A rejected paste leaves the old text in the field. Save must
    // still stop at this entry if the person goes to another draft.
    name_rejected: bool,
    value_rejected: bool,
}

// Keep the list model, including its scroll position, off screen until
// the worker has returned the up-to-date rows for this filter.
struct SavedEntries {
    list: ListModel,
    keys: Vec<Key>,
    query: Zeroizing<String>,
}

struct Vault {
    _private: agent::PrivateView,
    layout: Layout,
    client: Client,
    approval: Option<Approval>,
    status: Arc<Status>,
    listening: JoinHandle<()>,
    job: Option<JoinHandle<()>>,
    token: u64,
    question: Option<Question>,
    info: Option<WindowHandle<widgets::alert::Alert>>,
    dialog: Option<tasks::Dialog>,
    parent: Option<tasks::Parent>,
    saved: Option<SavedEntries>,
    selected_only: bool,
    pending_page: Option<Page>,
    page: Page,
    entries: Vec<String>,
    picker: Option<vault::PickerId>,
    lifetime: Option<Choice>,
    lifetime_menu: widgets::menu_field::Opener,
    estimate: Due,
    rows: Vec<Row>,
    list: ListModel,
    locale: (&'static str, bool),
    query: Child<TextField>,
    duration: Child<TextField>,
    unit: usize,
    editing: Option<editor::Editing>,
    error: Option<Failure>,
    bounds: (f32, f32),
    expiry: Due,
    generation: u64,
    filter: Option<Arc<std::sync::atomic::AtomicBool>>,
    closed: bool,
}

impl Drop for Vault {
    fn drop(&mut self) {
        if let Some(pending) = self.filter.take() {
            pending.store(true, std::sync::atomic::Ordering::Release);
        }
        self.listening.abort();
        self.cancel();
    }
}

impl Vault {
    fn permitted(&self) -> bool {
        !self.closed && self.approval.as_ref().is_none_or(Approval::current) && self.parent.as_ref().is_none_or(tasks::Parent::active)
    }

    fn new(layout: Layout, client: Client, approval: Option<Approval>, cx: &mut Cx<Self>) -> Self {
        let private = agent::private_view(cx);
        let mut watch = client.subscribe();
        let send = cx.messenger();
        let listening = client.runtime().spawn(async move {
            loop {
                let current = Arc::new(watch.borrow_and_update().clone());
                send.send(Event::Changed(current));
                if watch.changed().await.is_err() {
                    break;
                }
            }
        });
        let query = text_field(cx, |f| f.name(Page::Entries.search()).hint(Page::Entries.search()).max_len(256).private_input());
        cx.subscribe(&query, |v, event: &TextFieldEvent, cx| {
            if matches!(event, TextFieldEvent::Changed) {
                v.rebuild(cx);
            } else if matches!(event, TextFieldEvent::Entered) {
                v.list.focus(cx);
            }
        });
        let duration = text_field(cx, |field| field.name("Number").no_controls().private_input().keeps_enter());
        cx.subscribe(&duration, |v, event: &TextFieldEvent, cx| {
            if v.page == Page::Target && v.lifetime == Some(Choice::Custom) {
                match event {
                    TextFieldEvent::Entered => v.invoke(Tool::Accept, cx),
                    TextFieldEvent::Changed => {
                        v.error = None;
                        cx.invalidate();
                    }
                    _ => {}
                }
            }
        });
        let list = ListModel::new(true);
        let ready = list.clone();
        cx.after_flush(move |cx| ready.focus(cx));
        Self {
            _private: private,
            layout,
            client,
            approval,
            status: Arc::new(Status { busy: true, ..Default::default() }),
            listening,
            job: None,
            token: 0,
            question: None,
            info: None,
            parent: None,
            dialog: None,
            saved: None,
            selected_only: false,
            pending_page: None,
            page: Page::Entries,
            entries: vec![],
            picker: None,
            lifetime: None,
            lifetime_menu: widgets::menu_field::Opener::new(),
            estimate: Due::default(),
            rows: vec![],
            list,
            locale: language_and_clock(),
            query,
            duration,
            unit: 0,
            editing: None,
            error: None,
            bounds: (0., 0.),
            expiry: Due::default(),
            generation: 0,
            filter: None,
            closed: false,
        }
    }

    fn dismiss(&mut self, cx: &mut Cx<Self>) {
        if std::mem::replace(&mut self.closed, true) {
            return;
        }
        if let Some(pending) = self.filter.take() {
            pending.store(true, std::sync::atomic::Ordering::Release);
        }
        self.listening.abort();
        self.cancel();
        self.page = Page::Entries;
        self.query.update(cx, |f, cx| f.clear_secret(cx));
        self.duration.update(cx, |f, cx| f.clear_secret(cx));
        self.status = Arc::default();
        self.saved = None;
        self.rows.clear();
        self.entries.clear();
        menu::put_away(cx);
        cx.invalidate();
    }

    fn reset(&mut self, cx: &mut Cx<Self>) {
        self.cancel();
        self.saved = None;
        self.entries.clear();
        self.selected_only = false;
        self.page = Page::Entries;
        self.go(Page::Entries, cx);
    }

    fn can_navigate(&self) -> bool {
        self.permitted() && !self.status.locked && self.parent.is_none() && self.dialog.is_none() && self.question.is_none() && self.editing.is_none() && self.job.is_none()
    }

    fn navigate(&mut self, index: usize, cx: &mut Cx<Self>) {
        if self.can_navigate()
            && !agent::invoking()
            && let Some(&page) = self.layout.pages.get(index)
            && self.page != page
        {
            if self.page == Page::Entries && self.filter.is_some() {
                // Wait for the current search before recording which
                // entries are still selected for the Access filter.
                self.pending_page = Some(page);
            } else {
                self.go(page, cx);
            }
        }
    }

    fn search_label(&self, cx: &mut Cx<Self>) {
        let title = self.page.search();
        self.query.update(cx, |q, cx| {
            q.set_name(title, cx);
            q.set_hint(title, cx);
        });
    }

    fn go(&mut self, page: Page, cx: &mut Cx<Self>) {
        self.switch_page(page, false, cx);
    }

    fn switch_page(&mut self, page: Page, selected: bool, cx: &mut Cx<Self>) {
        self.pending_page = None;
        menu::put_away(cx);
        if self.page == Page::Entries && page != Page::Entries && self.saved.is_none() {
            self.entries = self.item_ids();
            self.list.let_go();
            self.saved = Some(SavedEntries { list: self.list.clone(), keys: self.rows.drain(..).map(|r| r.key).collect(), query: Zeroizing::new(self.query.read(cx).text().to_owned()) });
        }
        self.selected_only = page == Page::Access && selected && !self.entries.is_empty();
        self.error = None;
        self.page = page;
        self.search_label(cx);
        self.query.update(cx, |q, cx| {
            q.clear_secret(cx);
            if page == Page::Entries
                && let Some(saved) = &self.saved
            {
                q.set_text(saved.query.as_str(), cx);
            }
        });
        self.list = ListModel::new(true);
        self.rows.clear();
        self.rebuild(cx);
        let list = self.list.clone();
        cx.after_flush(move |cx| list.focus(cx));
    }

    fn cancel(&mut self) {
        if let Some(info) = self.info.take() {
            info.close();
        }
        self.pending_page = None;
        self.dialog = None;
        self.editing = None;
        if let Some(id) = self.picker.take() {
            self.client.dismiss_passwords(id);
        }
        self.token = self.token.wrapping_add(1);
        if let Some(question) = self.question.take() {
            question.window.close();
        }
        if let Some(job) = self.job.take() {
            job.abort();
        }
    }

    fn submit(&mut self, revision: u64, action: Action, cx: &mut Cx<Self>) {
        let unlock = self.status.error == Some(Failure::Keyring) && matches!(&action, Action::Refresh);
        if self.status.locked && !unlock || self.job.is_some() || !self.permitted() {
            return;
        }
        self.token = self.token.wrapping_add(1);
        let token = self.token;
        let send = cx.messenger();
        let job = self.client.submit(revision, action);
        self.job = Some(self.client.runtime().spawn(async move {
            send.send(Event::Finished(token, job.finished().await));
        }));
        self.error = None;
        cx.invalidate();
    }
}

impl View for Vault {
    type Message = Event;

    fn message(&mut self, message: Event, cx: &mut Cx<Self>) {
        if !self.permitted() {
            self.dismiss(cx);
            if self.parent.is_some() {
                cx.request_close();
            }
            return;
        }
        match message {
            Event::Changed(mut status) => {
                Arc::make_mut(&mut status).restrict_picker(self.picker.as_ref());
                // A watch channel may combine a quick lock and unlock.
                // Clear drafts even if we only saw the unlocked result.
                let crossed_lock = self.status.lock_epoch != status.lock_epoch;
                let picker_closed = self.page == Page::Passwords && self.job.is_none() && self.status.passwords.is_some() && status.passwords.is_none();
                let changed = self.status.revision != status.revision || self.status.ready && !status.ready;
                if changed || self.status.busy != status.busy || self.status.source != status.source || self.status.link_allowed != status.link_allowed {
                    menu::put_away(cx);
                }
                self.status = status;
                if crossed_lock || self.status.locked {
                    if self.parent.is_some() {
                        return self.finish_dialog(None, cx);
                    }
                    self.reset(cx);
                } else if picker_closed {
                    // The service retired the old choices on source or
                    // permission change. Opening Passwords gets fresh ones.
                    self.picker = None;
                    return self.finish_dialog(Some(Failure::Vault(olo_secret_vault::Error::Conflict)), cx);
                } else if changed && self.job.is_none() && (self.question.is_some() || self.page == Page::Target) {
                    // A Passwords update or a grant expiring also
                    // invalidates an open review, even on the same host.
                    let reason = if self.question.is_some() { Failure::Vault(olo_secret_vault::Error::Conflict) } else { Failure::Target };
                    if self.parent.is_some() {
                        return self.finish_dialog(Some(reason), cx);
                    }
                    self.reset(cx);
                    self.error = Some(reason);
                } else {
                    self.rebuild(cx);
                }
            }
            Event::Rows(generation, (rows, expires)) if self.generation == generation => self.show_rows(rows, expires, cx),
            Event::EditorClosed(token) if self.token == token => {
                self.editing = None;
                self.list.focus(cx);
            }
            Event::DialogClosed(token, error) if self.token == token => {
                self.dialog = None;
                self.error = error;
                self.list.focus(cx);
            }
            Event::Answer(token, answer) => {
                let Some(question) = self.question.take_if(|q| q.token == token) else { return };
                match answer {
                    Ok(true) if question.revision == self.status.revision && cx.is_window_shown() => self.submit(question.revision, question.request, cx),
                    Err(error) => self.error = Some(error),
                    _ => {}
                }
            }
            Event::Finished(token, answer) if token == self.token => {
                self.job = None;
                match answer {
                    Err(Failure::ReviewExpired) if self.page == Page::Target => self.error = Some(Failure::ReviewExpired),
                    Ok(()) if self.page == Page::Passwords && self.entries.is_empty() => self.rebuild(cx),
                    Ok(()) | Err(Failure::Vault(olo_secret_vault::Error::Cancelled)) if self.parent.is_some() => return self.finish_dialog(None, cx),
                    Ok(()) | Err(Failure::Vault(olo_secret_vault::Error::Cancelled)) => self.rebuild(cx),
                    Err(error) => {
                        // Import consumes the selected Passwords fields even
                        // if saving fails. Reopen the picker for a fresh set.
                        if self.parent.is_some() {
                            return self.finish_dialog(Some(error), cx);
                        }
                        self.error = Some(error);
                    }
                }
            }
            _ => return,
        }
        cx.invalidate();
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        self.render(cx)
    }

    fn window_closing(&mut self, cx: &mut Cx<Self>) {
        self.dismiss(cx);
    }
}

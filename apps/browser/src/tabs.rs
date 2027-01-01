//! The window schedules one deadline across all its hidden tabs. The
//! engine owns the document and makes the final decision about edits.

use crate::{
    next_id,
    profile::Profile,
    session::{Record, clean_title},
};
use olo_browser_engine::{Action, Identity, PageState};
use olo_kit::words::tr;
use std::{
    collections::VecDeque,
    io,
    time::{Duration, Instant},
};
use url::Url;

const THROTTLE: Duration = Duration::from_secs(5);
const DISCARD: Duration = Duration::from_secs(1200);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Life {
    Active,
    Throttled,
    Sleeping,
    Discarded,
}

impl Life {
    pub fn label(self) -> &'static str {
        match self {
            Self::Active => tr("Active"),
            Self::Throttled => tr("Throttled"),
            Self::Sleeping => tr("Sleeping"),
            Self::Discarded => tr("Discarded"),
        }
    }
}

/// A release event can only clear its own reason. The next request
/// checks the document again, even if it still has the same address.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Blocker {
    Busy,
    NoReply,
    Worker,
    Transfer,
}

impl Blocker {
    fn label(self) -> &'static str {
        match self {
            Self::Busy => tr("Page is busy"),
            Self::NoReply => tr("Page did not respond"),
            Self::Worker => tr("Running a worker"),
            Self::Transfer => tr("Transferring data"),
        }
    }

    pub fn pending(reasons: u32) -> Option<Self> {
        if reasons & (1 << 19) != 0 {
            Some(Self::Worker)
        } else if reasons & (1 << 20) != 0 {
            Some(Self::Transfer)
        } else {
            None
        }
    }
}

pub enum PageError {
    Stopped,
    Gpu,
    MemoryLimit,
    Failed(String),
}

/// What an engine run gave for a tab that one of its pages asked for.
/// Only that run knows the token.
#[derive(Clone, Copy)]
pub struct Related {
    pub run: u64,
    pub token: u64,
}

pub struct Tab {
    pub record: Record,
    pub id: Identity,
    pub view: u64,
    pub surface: u64,
    pub state: PageState,
    pub icon: Option<std::sync::Arc<crate::favicon::Favicon>>,
    pub capture: crate::capture::Capture,
    pub inspector: Option<crate::inspector::Handle>,
    pub player: Option<crate::player::Handle>,
    pub related: Option<Related>,
    /// The offer of a view that already existed when Hub sent it.
    pub adopting_view: Option<u64>,
    pub open_request: u64,
    pub return_to: Option<u64>,
    pub pending_url: Option<String>,
    pub verification: Option<olo_browser_engine::Verification>,
    pub committed: String,
    pub requested: bool,
    /// The engine run this tab's view is on, while `requested`.
    pub run: u64,
    pub life: Life,
    pub hidden: Option<Instant>,
    pub error: Option<PageError>,
    pub visible_frame: bool,
    /// Toggling About hides the surface but keeps the last presentation path.
    pub last_frame: Option<olo_kit::ExternalMemory>,
    pub generation: u64,
    pub awaiting: VecDeque<(u64, Instant)>,
    pub hung: bool,
    pub agent_work: bool,
    pub auth: bool,
    pub login: crate::passwords::LoginState,
    pub blocked: Option<Blocker>,
    pub transition: Option<u64>,
    pub draft: bool,
}

impl Tab {
    pub fn new(profile: u64, window: u64, record: Record) -> Self {
        let id = Identity { profile, window, tab: record.tab, generation: next_id() };
        let life = if record.address().is_some() { Life::Discarded } else { Life::Active };
        Self {
            record,
            id,
            view: 0,
            surface: next_id(),
            state: PageState::default(),
            icon: None,
            capture: Default::default(),
            inspector: None,
            player: None,
            related: None,
            adopting_view: None,
            open_request: 0,
            return_to: None,
            pending_url: None,
            verification: None,
            committed: String::new(),
            requested: false,
            run: 0,
            life,
            hidden: None,
            error: None,
            visible_frame: false,
            last_frame: None,
            generation: 0,
            awaiting: VecDeque::new(),
            hung: false,
            agent_work: false,
            auth: false,
            login: Default::default(),
            blocked: None,
            transition: None,
            draft: false,
        }
    }

    pub fn open(&mut self, profile: &std::sync::Arc<Profile>, viewport: olo_browser_engine::Viewport, hz: f64, recheck: bool) {
        if self.requested || self.url().is_empty() || !crate::preferences::ready() || profile.light_sites.hosts().is_none() {
            return;
        }
        if self.url().len() > olo_browser_engine::MAX_ADDRESS {
            self.forget_related(profile);
            self.error = Some(PageError::Failed(std::io::Error::from(std::io::ErrorKind::InvalidInput).to_string()));
            return;
        }
        let url = self.url().to_owned();
        let check = self.verification.take();
        let grant = profile.watch.reserve(self.id, viewport, recheck);
        if matches!(grant, Ok(false)) {
            return;
        }
        let entries = self.record.entries.iter().map(|e| crate::HistoryEntry { url: Some(e.url.as_str().to_owned()), x: e.x, y: e.y }).collect();
        let passwords = !profile.private && !profile.agent && *crate::passwords::AVAILABLE;
        let settings = crate::preferences::options();
        let (reading, at, related, visible) = (self.record.reading.flags(), self.record.at, self.related, self.hidden.is_none());
        // A token means something only to the engine run that gave it.
        let open = move |run| Action::Open {
            url,
            passwords,
            accounts: settings.accounts,
            save_logins: settings.save_logins,
            reading,
            at,
            entries,
            hz,
            viewport,
            related: related.filter(|r| r.run == run).map(|r| r.token),
            visible,
        };
        let result = grant.and_then(|_| profile.open(check, self.id, open));
        match result {
            Ok((run, request)) => {
                self.open_request = request;
                self.requested = true;
                self.run = run;
                self.last_frame = None;
                if related.is_none_or(|related| related.run != run) {
                    self.adopting_view = None;
                }
                self.related = None;
                self.life = Life::Active;
                self.state.loading = true;
            }
            Err(error) => {
                self.forget_related(profile);
                self.error = Some(PageError::Failed(error.to_string()));
            }
        }
    }

    pub fn blank(profile: u64, window: u64) -> Self {
        Self::new(profile, window, Record::blank(next_id()))
    }

    pub fn start_page(&self) -> bool {
        !self.requested && self.pending_url.is_none() && self.record.address().is_none() && self.error.is_none()
    }

    fn has_committed_document(&self) -> bool {
        !self.committed.is_empty()
    }

    pub fn can_go_back(&self) -> bool {
        self.state.back && self.has_committed_document()
    }

    pub fn can_go_forward(&self) -> bool {
        self.state.forward && self.has_committed_document()
    }

    pub fn can_reload_live(&self) -> bool {
        self.requested && self.error.is_none() && self.has_committed_document() && (!self.failed_document() || self.committed.starts_with("file:") || self.failed_site().is_some())
    }

    pub fn can_reload(&self) -> bool {
        self.reload_command(false).is_some()
    }

    /// The engine identifies its own error document. Page titles and
    /// response bodies can contain the same words as a failed load.
    pub fn failed_document(&self) -> bool {
        self.state.error_document && self.state.certificate_error.is_none() && self.error.is_none() && !self.committed.is_empty() && self.committed == self.state.url
    }

    pub fn failed_html_file(&self) -> bool {
        self.failed_document() && crate::session::page_of(&self.committed).is_some()
    }

    fn failed_site(&self) -> Option<Url> {
        if !self.committed.starts_with("https://") && !self.committed.starts_with("http://") {
            return None;
        }
        crate::session::address(&self.committed)
    }

    pub fn failure_heading(&self) -> String {
        if self.state.missing_local_file
            && self.failed_html_file()
            && let Some(name) = crate::ui::filename(self.url())
        {
            return olo_kit::tr!("“{}” could not be found", name);
        }
        if let Some(site) = self.failed_site() {
            return olo_kit::tr!("Can’t reach {}", &site[url::Position::BeforeHost..url::Position::AfterPort]);
        }
        tr("Browser could not open the page.").into()
    }

    pub fn shows_failure(&self) -> bool {
        self.hung || self.error.is_some() || self.failed_document()
    }

    pub fn reload_command(&self, bypass: bool) -> Option<Action> {
        // The engine never reads a local file for its own error page. The
        // file can be there now, so ask for it as the address field does.
        let failed_file = self.state.error_document && self.committed.starts_with("file:");
        if self.can_reload_live() && !failed_file {
            Some(Action::Reload { bypass })
        } else if failed_file || self.error.is_some() || (!self.requested && self.related.is_none() && !self.state.loading) {
            let url = crate::session::reopen(self.url())?;
            Some(Action::Navigate { url: url.into() })
        } else {
            None
        }
    }

    pub fn sync_inspector_reload(&mut self) {
        let enabled = self.can_reload_live();
        if let Some(inspector) = &mut self.inspector {
            inspector.set_reload_enabled(enabled);
        }
    }

    pub fn label(&self) -> String {
        if self.state.certificate_error.is_some() {
            return tr("Certificate error").into();
        }
        if self.start_page() {
            return tr("Start Page").into();
        }
        if self.failed_document() && !self.failed_html_file() {
            return self.failure_heading();
        }
        if self.url().starts_with("file:")
            && (self.record.title.is_empty() || self.record.title == self.url() || self.failed_html_file())
            && let Some(name) = crate::ui::filename(self.url())
        {
            return name;
        }
        if !self.record.title.is_empty() {
            return clean_title(&self.record.title);
        }
        Url::parse(self.url()).ok().and_then(|u| u.host_str().map(String::from)).unwrap_or_else(|| tr("Loading…").into())
    }

    pub fn url(&self) -> &str {
        // The old document can still take input or ask a question while
        // the next site loads. Keep its address until the new page commits.
        if !self.committed.is_empty() {
            return &self.committed;
        }
        self.pending_url.as_deref().or_else(|| self.record.address()).unwrap_or_default()
    }

    pub fn origin(&self) -> String {
        if self.state.error_document || self.state.certificate_error.is_some() {
            return String::new();
        }
        Url::parse(&self.committed).ok().filter(|u| matches!(u.scheme(), "https" | "http")).map(|u| u.origin().ascii_serialization()).filter(|origin| origin.len() <= 270).unwrap_or_default()
    }

    pub fn restart_input_deadline(&mut self) {
        let now = Instant::now();
        for (_, sent) in &mut self.awaiting {
            *sent = now;
        }
    }

    pub fn post(&self, profile: &Profile, request: u64, action: Action) -> io::Result<()> {
        if !self.requested {
            return Err(io::ErrorKind::NotConnected.into());
        }
        profile.send(self.run, Some(self.id), self.view, request, action)
    }

    pub fn activity(&self) -> &'static str {
        match self.error {
            Some(PageError::MemoryLimit) => tr("Out of memory"),
            Some(_) => tr("Stopped"),
            None => self.life.label(),
        }
    }

    pub fn status(&self) -> Option<String> {
        if self.error.is_some() {
            return Some(self.activity().to_owned());
        }
        self.protect().map(|reason| format!("{} · {reason}", self.activity()))
    }

    pub fn protect(&self) -> Option<&'static str> {
        if self.life == Life::Discarded {
            None
        } else if self.error.is_some() {
            Some(self.activity())
        } else if self.hidden.is_none() {
            Some(tr("Visible"))
        } else if self.record.keep_awake {
            Some(tr("Keep Awake"))
        } else if let Some(share) = &self.capture.display {
            Some(share.label())
        } else if self.state.camera || self.state.microphone {
            Some(tr("Capturing media"))
        } else if self.player.is_some() {
            Some(tr("Picture in Picture"))
        } else if self.state.playing {
            Some(tr("Playing audio"))
        } else if self.state.location {
            Some(tr("Using location"))
        } else if self.auth {
            Some(tr("Waiting for approval"))
        } else if self.inspector.is_some() {
            Some(tr("Web Inspector"))
        } else if self.agent_work {
            Some(tr("Agent is working"))
        } else if self.draft {
            Some(tr("Unsaved changes"))
        } else if self.state.loading || self.view == 0 {
            Some(tr("Loading…"))
        } else if self.record.address().is_none() && self.committed.starts_with("file:") {
            Some(tr("On this computer"))
        } else if self.record.address().is_none() {
            Some(tr("Cannot restore this page"))
        } else {
            self.blocked.map(Blocker::label)
        }
    }

    pub fn deadline(&self) -> Option<Instant> {
        let hidden = self.hidden?;
        if !self.requested || self.error.is_some() || self.transition.is_some() || self.protect().is_some() {
            return None;
        }
        Some(
            hidden
                + match self.life {
                    Life::Active => THROTTLE,
                    Life::Throttled => Duration::from_secs(60 * crate::preferences::options().sleep.minutes()),
                    Life::Sleeping if crate::preferences::options().release_sleepers => DISCARD,
                    Life::Sleeping | Life::Discarded => return None,
                },
        )
    }

    pub fn advance(&mut self, profile: &Profile, now: Instant) {
        if self.deadline().is_none_or(|at| at > now) {
            return;
        }
        match self.life {
            Life::Active => self.life = Life::Throttled,
            Life::Throttled => self.change_life(profile, false),
            Life::Sleeping => self.change_life(profile, true),
            Life::Discarded => {}
        }
    }

    pub fn change_life(&mut self, profile: &Profile, discard: bool) {
        if self.transition.is_some() || self.protect().is_some() {
            return;
        }
        let request = next_id();
        if self.post(profile, request, Action::Lifecycle { discard }).is_ok() {
            self.transition = Some(request);
        } else {
            self.blocked = Some(Blocker::NoReply);
        }
    }

    pub fn visibility(&mut self, profile: &Profile, visible: bool) {
        // Selecting this tab shows Reload. Keep its failed view hidden.
        let visible = visible && !matches!(self.error, Some(PageError::Gpu));
        if !visible {
            self.verification = None;
        }
        if self.hidden.is_none() == visible {
            return;
        }
        if !visible && self.capture.display.as_ref().is_some_and(|share| share.window.is_none()) {
            self.stop_display(profile);
        }
        self.hidden = (!visible).then(Instant::now);
        self.visible_frame = false;
        if visible {
            self.blocked = None;
            self.transition = None;
            if self.life != Life::Discarded {
                self.life = Life::Active;
            }
        }
        if self.requested {
            let _ = self.post(profile, next_id(), Action::Visibility { visible });
        }
    }

    pub fn forget_related(&mut self, profile: &Profile) {
        self.adopting_view = None;
        if let Some(Related { run, token }) = self.related.take() {
            let _ = profile.send(run, None, 0, next_id(), Action::ForgetRelated { token });
        }
    }

    pub fn retire(&mut self, profile: &Profile) {
        self.inspector.take();
        self.forget_related(profile);
        if self.requested {
            let _ = self.post(profile, next_id(), Action::Destroy);
        }
        self.reset();
    }

    /// True while this tab's view is on engine run `run`.
    pub fn on(&self, run: u64) -> bool {
        self.requested && self.run == run
    }

    /// Engine run `run` has gone. A tab whose view was on it keeps its
    /// address and shows `error`. True when this tab was one of them.
    /// A tab on another run is left as it is: a window can open a page
    /// on the next run before it hears that the last one went.
    pub fn lost(&mut self, run: u64, error: &str) -> bool {
        if !self.on(run) {
            return false;
        }
        let address = self.url().to_owned();
        self.reset();
        self.pending_url = Some(address);
        self.error = Some(PageError::Failed(error.to_owned()));
        true
    }

    // Forgets the view. Nothing is sent to its engine.
    fn reset(&mut self) {
        self.inspector.take();
        self.id.generation = next_id();
        self.surface = next_id();
        self.requested = false;
        self.open_request = 0;
        self.last_frame = None;
        self.run = 0;
        self.icon = None;
        self.view = 0;
        self.visible_frame = false;
        self.transition = None;
        self.awaiting.clear();
        self.hung = false;
        self.state = PageState::default();
        self.adopting_view = None;
        self.player.take();
        self.capture = Default::default();
        self.committed.clear();
        self.pending_url = None;
        self.auth = false;
        self.login = Default::default();
        self.generation = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reload_leaves_an_unrequested_first_navigation_pending() {
        let address = "http://127.0.0.1:12345/light-only";
        let commands = [(Some(Related { run: 3, token: 7 }), false), (None, true)].map(|(related, loading)| {
            let mut tab = Tab::blank(1, 1);
            tab.pending_url = Some(address.into());
            tab.related = related;
            tab.state.loading = loading;

            let can_reload = tab.can_reload();
            let reloads = [false, true].map(|bypass| tab.reload_command(bypass).is_some());
            assert_eq!(tab.url(), address);
            assert_eq!(tab.related.map(|related| (related.run, related.token)), related.map(|related| (related.run, related.token)));
            (can_reload, reloads)
        });
        assert_eq!(commands, [(false, [false; 2]); 2], "both a related token and a first load keep Reload waiting for Open");
    }

    #[test]
    fn inspector_reload_requires_a_live_committed_document() {
        let mut tab = Tab::blank(1, 1);
        tab.pending_url = Some("http://127.0.0.1:12345/light-only".into());
        tab.requested = true;
        tab.view = 7;
        assert!(!tab.can_reload_live());

        tab.error = Some(PageError::Failed("load failed".into()));
        assert!(tab.can_reload());
        assert!(!tab.can_reload_live(), "a first-load failure offers reopen, not a reload of the view");

        tab.error = None;
        tab.committed = tab.url().to_owned();
        assert!(tab.can_reload_live());
        tab.state.crashed = true;
        tab.error = Some(PageError::MemoryLimit);
        assert!(!tab.can_reload_live(), "a crashed view cannot take an Inspector reload");
        tab.error = None;
        tab.requested = false;
        assert!(!tab.can_reload_live());
    }

    #[test]
    fn history_controls_require_a_commit_and_a_destination() {
        let mut tab = Tab::blank(1, 1);
        tab.requested = true;
        tab.state.back = true;
        tab.state.forward = true;
        assert!(!tab.can_go_back(), "the certificate warning must offer Close Tab before the first commit");
        assert!(!tab.can_go_forward());

        tab.committed = "http://127.0.0.1:12345/light-only".into();
        assert!(tab.can_go_back());
        assert!(tab.can_go_forward());
        tab.state.back = false;
        tab.state.forward = false;
        assert!(!tab.can_go_back());
        assert!(!tab.can_go_forward());
    }

    #[test]
    fn reload_is_enabled_only_when_it_can_send_a_command() {
        let mut tab = Tab::blank(1, 1);
        let matches_command = |tab: &Tab, enabled| {
            assert_eq!(tab.can_reload(), enabled);
            assert_eq!(tab.reload_command(false).is_some(), enabled);
        };
        matches_command(&tab, false);
        tab.pending_url = Some("http://127.0.0.1:12345/light-only".into());
        matches_command(&tab, true);
        tab.requested = true;
        matches_command(&tab, false);
        tab.committed = tab.url().to_owned();
        matches_command(&tab, true);
        tab.error = Some(PageError::Stopped);
        matches_command(&tab, true);
        tab.committed = "about:settings".into();
        matches_command(&tab, false);
        // The engine stopped while the tab showed a local page.
        tab.committed = "file:///srv/notes.html?q=1#south".into();
        matches_command(&tab, true);
        assert!(matches!(tab.reload_command(false), Some(Action::Navigate { url }) if url == "file:///srv/notes.html?q=1#south"));
        // The file was missing, and the engine shows its error page.
        tab.error = None;
        tab.requested = true;
        tab.state.error_document = true;
        assert!(matches!(tab.reload_command(true), Some(Action::Navigate { url }) if url == "file:///srv/notes.html?q=1#south"));
        tab.committed = "file:///srv/notes.html?q=1".into();
        assert!(matches!(tab.reload_command(false), Some(Action::Navigate { url }) if url == "file:///srv/notes.html?q=1"));
        tab.committed = "http://127.0.0.1:12345/light-only".into();
        assert!(matches!(tab.reload_command(true), Some(Action::Reload { bypass: true })));
    }

    #[test]
    fn reload_leaves_the_initial_open_and_its_address_in_place() {
        let first = "http://127.0.0.1:12345/light-only";
        let second = "http://127.0.0.1:12345/other";
        let mut opening = Tab::blank(1, 1);
        opening.pending_url = Some(first.into());
        opening.requested = true;
        opening.run = 7;
        let mut other = Tab::blank(1, 1);
        other.pending_url = Some(second.into());

        // Verification holds the first Open before the Hub creates a view.
        // The Hub can then announce a view before it commits that address.
        for view in [0, 19] {
            opening.view = view;
            assert!(!opening.can_reload());
            assert!(!opening.has_committed_document());
            for bypass in [false, true] {
                assert!(opening.reload_command(bypass).is_none(), "reload must wait for the initial document, even after the view is announced");
            }
            assert_eq!(opening.pending_url.as_deref(), Some(first));
            assert_eq!(opening.url(), first);
            assert_eq!(other.url(), second);
        }
        opening.committed = first.into();
        opening.pending_url = Some("http://127.0.0.1:12345/later".into());
        assert!(opening.can_reload() && opening.has_committed_document());
        for bypass in [false, true] {
            assert!(matches!(opening.reload_command(bypass), Some(Action::Reload { bypass: actual }) if actual == bypass));
        }

        opening.reset();
        opening.pending_url = Some(first.into());
        opening.error = Some(PageError::Stopped);
        assert!(matches!(opening.reload_command(false), Some(Action::Navigate { url }) if url == first));
        opening.error = Some(PageError::Failed("load failed".into()));
        assert!(matches!(opening.reload_command(true), Some(Action::Navigate { url }) if url == first));
        other.pending_url = None;
        other.record.entries.push(crate::session::Entry { url: crate::session::SavedUrl::new(second).unwrap(), x: 0, y: 0 });
        other.life = Life::Discarded;
        assert!(matches!(other.reload_command(false), Some(Action::Navigate { url }) if url == second));
    }

    /// A window opened a page on the next engine run before it heard that the last one went.
    #[test]
    fn an_engine_runs_end_takes_the_tabs_on_that_run_and_no_others() {
        let page = |run: u64, address: &str| {
            let mut tab = Tab::blank(1, 1);
            tab.committed = address.into();
            (tab.requested, tab.run, tab.view) = (true, run, 5);
            tab
        };
        let mut old = page(7, "http://one.test/");
        let mut new = page(8, "http://two.test/");
        let mut start = Tab::blank(1, 1);
        let (old_id, new_id) = (old.id, new.id);

        // The old run's tab keeps its address and says why its page went. It has forgotten
        // its view, so a late word from the old run finds no tab.
        assert!(old.lost(7, "gone"));
        assert!(!old.requested && old.view == 0 && old.id != old_id);
        assert_eq!(old.url(), "http://one.test/");
        assert!(matches!(&old.error, Some(PageError::Failed(reason)) if reason == "gone"));
        // The page on the next run and the tab with no page are as they were.
        assert!(!new.lost(7, "gone"), "a page lost its view to the end of an engine run that was not its own");
        assert!(new.requested && new.view == 5 && new.id == new_id && new.error.is_none());
        assert!(!start.lost(7, "gone") && start.error.is_none());
        // The next run's own end takes its page.
        assert!(new.lost(8, "gone again") && !new.requested);
    }
}

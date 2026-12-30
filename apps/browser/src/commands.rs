use crate::{
    AppEvent, Browser, Msg, Open, Panel, app, next_id,
    prompt::Question,
    session::{self, Edit, Record, SavedUrl},
    tabs::{Life, Tab},
};
use olo_browser_engine::Action;
use olo_kit::{
    Cx, KeyDownEvent, Menu,
    file_panel::{self, FilePanel, PanelResult},
    menu, point, px,
    settings::light_sites::Unsaved,
    style,
    widgets::{StripAction, open_alert},
    words::tr,
};
use std::{path::PathBuf, time::Instant};

pub struct Suggestion {
    pub kind: &'static str,
    pub history: Option<SavedUrl>,
    pub label: String,
    pub url: String,
    pub command: String,
}

impl Browser {
    fn darkening_host(&self) -> Option<String> {
        if !self.tab().requested || !self.showing_page() || !crate::preferences::options().auto_dark.unwrap_or(true) {
            return None;
        }
        url::Url::parse(&self.tab().origin()).ok()?.host_str().map(String::from)
    }

    /// The page, the check mark and the list stay as they were, so the
    /// window says why. The alert names no site: it can be read from an
    /// Agent Screen too, and the person has the page in front of them.
    pub fn site_unsaved(&mut self, why: Unsaved, cx: &mut Cx<Self>) {
        if self.site_alert.as_ref().is_some_and(|alert| alert.is_open(cx)) {
            return;
        }
        let reason = match why {
            Unsaved::Busy => tr("Preferences or another copy of Browser is still changing the site list. The site stays as it was. Try again in a moment."),
            Unsaved::Failed => tr("The site list couldn’t be written to disk. The site stays as it was."),
        };
        let text = format!("{}\n\n{reason}", tr("Browser couldn’t save the change for this site."));
        self.site_alert = open_alert(cx, "Browser", "warning", &text, &["OK"], |_, _| {});
    }

    pub fn darkening_item(&self) -> (bool, bool) {
        if self.tab().requested && self.showing_page() && !self.tab().state.error_document && self.tab().committed.starts_with("file:") {
            // A local page follows the desktop but has no host to put on the exceptions list.
            return (crate::preferences::dark_desktop() && crate::preferences::options().auto_dark.unwrap_or(true), false);
        }
        let Some(host) = self.darkening_host() else { return (false, false) };
        let Some(hosts) = self.profile.light_sites.hosts() else { return (false, false) };
        (hosts.binary_search(&host).is_err(), crate::preferences::dark_desktop())
    }

    pub fn suggestions(&self, cx: &Cx<Self>) -> Vec<Suggestion> {
        let input = self.address.read(cx).text().trim();
        let query = input.to_lowercase();
        let mut choices = Vec::new();
        if let Some(url) = session::typed(input) {
            choices.push(Suggestion { history: None, kind: tr("Go to"), label: crate::ui::address_label(url.as_str()), url: String::new(), command: "go".into() });
        }
        // A local path should never suggest a site with the same path.
        if session::names_file(input) || !crate::preferences::options().local_suggestions {
            return choices;
        }
        let matches = |name: &str, url: &str| name.to_lowercase().contains(&query) || url.to_lowercase().contains(&query);
        for tab in &self.tabs {
            if tab.id != self.tab().id && !tab.start_page() && matches(&tab.label(), tab.url()) {
                choices.push(Suggestion { history: None, kind: tr("Open tab"), label: tab.label(), url: tab.url().to_owned(), command: format!("tab:{}", tab.id.tab) });
                if choices.len() >= 4 {
                    break;
                }
            }
        }
        for w in &self.library.previous {
            for tab in &w.tabs {
                if choices.len() >= 6 {
                    break;
                }
                if let Some(url) = tab.address()
                    && matches(&tab.title, url)
                {
                    choices.push(Suggestion { history: None, kind: tr("Last session"), label: tab.title.clone(), url: url.into(), command: format!("page:{url}") });
                }
            }
        }
        for (kind, list, recent) in [(tr("Bookmark"), &self.library.bookmarks, false), (tr("History"), &self.library.recent, true)] {
            for place in list {
                if choices.len() >= 9 {
                    break;
                }
                let url = place.url.as_str();
                if matches(&place.title, url) && !choices.iter().any(|c| c.url == url) {
                    choices.push(Suggestion { history: recent.then(|| place.url.clone()), kind, label: place.title.clone(), url: url.into(), command: format!("page:{url}") });
                }
            }
        }
        choices
    }

    // Position zero acts on the typed text. A valid address has a Go to
    // row there. For words, Search is in the footer and Down picks row one.
    fn suggestion_offset(choices: &[Suggestion]) -> usize {
        usize::from(choices.first().is_none_or(|c| c.command != "go"))
    }

    pub fn selected_suggestion(&self, choices: &[Suggestion]) -> Option<usize> {
        self.suggestion.checked_sub(Self::suggestion_offset(choices)).filter(|&i| i < choices.len())
    }

    pub fn enter(&mut self, cx: &mut Cx<Self>) {
        let input = self.address.read(cx).text().trim();
        if self.suggestion != 0 {
            let choices = self.suggestions(cx);
            if let Some(i) = self.selected_suggestion(&choices) {
                self.perform(&choices[i].command, cx);
            } else {
                // A local match disappeared. Don't send its text to the web.
                self.suggestion = 0;
                self.show_panel(Some(Panel::Suggestions), cx);
            }
        } else if input.is_empty() {
            self.show_panel(None, cx);
        } else if let Some(url) = session::typed(input) {
            self.navigate(url.into(), cx);
        } else if session::names_file(input) {
            // The panel says which files Browser opens.
            self.show_panel(Some(Panel::Suggestions), cx);
        } else if session::search_terms(input) {
            self.perform("search", cx);
        } else {
            self.status = tr("Choose Search to send these words to the search provider.").into();
            self.show_panel(Some(Panel::Suggestions), cx);
        }
    }

    pub(super) fn can_find(&self) -> bool {
        let tab = self.tab();
        tab.requested && tab.error.is_none() && tab.state.certificate_error.is_none() && !tab.failed_document()
    }

    pub(super) fn can_raise_limit(&self) -> bool {
        let tab = self.tab();
        self.panel.is_none() && !tab.hung && matches!(tab.error, Some(crate::tabs::PageError::MemoryLimit)) && self.profile.watch.can_raise_page_limit()
    }

    pub fn find(&mut self, cx: &mut Cx<Self>) {
        let query = self.search.read(cx).text().to_owned();
        self.matches = None;
        self.action(if query.is_empty() { Action::EndFind } else { Action::Find { query } }, cx);
        cx.invalidate();
    }

    pub fn keyboard(&mut self, e: &KeyDownEvent, cx: &mut Cx<Self>) {
        if self.suggestion_key(e, cx) {
            cx.stop_propagation();
            return;
        }
        let k = &e.keystroke;
        // One press can close the selected tab. A repeat would act on a
        // different tab, possibly before its title reaches the screen.
        if e.is_held
            && matches!(
                menu::shortcut_command(cx, k).as_deref(),
                Some(
                    "close"
                        | "close-window"
                        | "quit"
                        | "window"
                        | "private"
                        | "new-tab"
                        | "reopen"
                        | "darken-site"
                        | "bookmark"
                        | "prev-tab"
                        | "next-tab"
                        | "last-tab"
                        | "full-screen"
                        | "inspector"
                        | "tasks"
                        | "reload"
                        | "hard-reload"
                        | "forget"
                )
            )
        {
            cx.stop_propagation();
            return;
        }
        let escape = k.key == "escape" && !k.modifiers.modified();
        if escape && self.exit_fullscreen(None, cx) {
            cx.stop_propagation();
            return;
        }
        if self.page.composing() {
            return;
        }
        let step = olo_kit::tab_step(k);
        if escape {
            if self.prompt.is_some() {
                self.dismiss_prompt(cx);
            } else if self.panel.is_some() || self.editing {
                self.show_panel(None, cx);
                self.focus_page(cx);
            } else if self.finding {
                self.perform("end-find", cx);
            } else if self.tab().state.loading {
                self.perform("stop", cx);
            } else {
                return;
            }
        } else if let Some(prompt) = &self.prompt {
            let Question::Chrome(_, scroll) = &prompt.question else { return };
            Self::scroll_by_key(scroll, &k.key, cx);
            return;
        } else if self.extra_shortcut(e, cx) {
            return;
        } else if step != 0 {
            cx.capture_press(e);
            if !e.is_held {
                self.step_tab(step, cx);
            }
            return;
        } else if self.address.is_focused(cx) && self.panel == Some(Panel::Suggestions) && k.key == "delete" && k.modifiers == olo_kit::Modifiers::shift() {
            let choices = self.suggestions(cx);
            if let Some(url) = self.selected_suggestion(&choices).and_then(|i| choices[i].history.clone())
                && let Some(store) = self.library_writer(cx)
            {
                store.edit(Edit::Remove(url));
                let n = choices.len() + Self::suggestion_offset(&choices);
                self.suggestion = self.suggestion.min(n.saturating_sub(2));
            }
        } else if self.address.is_focused(cx) && matches!(k.key.as_str(), "down" | "up") {
            let choices = self.suggestions(cx);
            let n = choices.len() + Self::suggestion_offset(&choices);
            self.suggestion = (self.suggestion + if k.key == "down" { 1 } else { n - 1 }) % n;
            self.show_panel(Some(Panel::Suggestions), cx);
        } else if self.panel.is_none() && self.tab().shows_failure() && !self.address.is_focused(cx) && self.failure_scroll.max_offset().height > px(0.) {
            Self::scroll_by_key(&self.failure_scroll, &k.key, cx);
            return;
        } else {
            return;
        }
        cx.stop_propagation();
    }

    fn scroll_by_key(scroll: &olo_kit::ScrollHandle, key: &str, cx: &mut Cx<Self>) {
        let row = px(style::PLAIN_SIZE * style::LINE_HEIGHT);
        let page = (scroll.bounds().size.height - row).max(row);
        let at = scroll.offset().y;
        let y = match key {
            "up" => at + row,
            "down" => at - row,
            "pageup" => at + page,
            "pagedown" => at - page,
            "home" => px(0.),
            "end" => -scroll.max_offset().height,
            _ => return,
        };
        scroll.set_offset(cx, point(px(0.), y));
        cx.stop_propagation();
    }

    pub fn end_address_edit(&mut self, cx: &mut Cx<Self>) {
        if self.editing {
            self.editing = false;
            self.sync_address(cx);
            if self.panel == Some(Panel::Suggestions) {
                self.show_panel(None, cx);
            }
            if self.address.is_focused(cx) {
                self.page.focus.focus(cx);
            }
            cx.invalidate();
        }
    }

    fn focus_page(&mut self, cx: &mut Cx<Self>) {
        self.suggestion = 0;
        self.editing = self.tab().start_page();
        self.sync_address(cx);
        if self.editing {
            self.address.focus(cx);
        } else {
            self.page.focus.focus(cx);
            if self.showing_page() {
                self.action(Action::Focus { focused: cx.is_window_active() }, cx);
            }
        }
        cx.invalidate();
    }

    pub fn sync_address(&self, cx: &mut Cx<Self>) {
        let url = crate::ui::editable_address(self.tab().url());
        self.address.update(cx, |field, cx| field.set_text(url, cx));
    }

    pub fn navigate(&mut self, url: String, cx: &mut Cx<Self>) {
        self.dismiss_prompt(cx);
        self.show_panel(None, cx);
        self.status.clear();
        if self.tab().error.is_some() || self.tab().hung {
            self.clear_surface(cx);
            self.tabs[self.selected].retire(&self.profile);
        }
        self.tabs[self.selected].forget_related(&self.profile);
        let tab = self.tab_mut();
        tab.pending_url = Some(url.clone());
        tab.error = None;
        tab.state.loading = true;
        tab.hidden = None;
        tab.life = Life::Active;
        if tab.requested {
            self.action(Action::Navigate { url }, cx);
        } else {
            if tab.record.address() != Some(url.as_str()) {
                tab.record.entries.clear();
                tab.record.at = 0;
            }
            self.page.reset();
        }
        self.focus_page(cx);
        self.update_title(cx);
        self.reschedule(cx);
    }

    pub fn open_tab(&mut self, record: Record, url: Option<String>, active: bool, cx: &mut Cx<Self>) {
        let mut tab = Tab::new(self.profile.number, self.id, record);
        tab.pending_url = url;
        self.insert_tab(tab, active, cx);
    }

    pub fn insert_tab(&mut self, mut tab: Tab, active: bool, cx: &mut Cx<Self>) {
        self.cancel_close(cx);
        tab.hidden = Some(Instant::now());
        tab.return_to = Some(self.tab().id.tab);
        let pins = self.tabs.iter().take_while(|t| t.record.pinned).count();
        let pos = if tab.record.pinned { pins } else { (self.selected + 1).max(pins) };
        self.tabs.insert(pos, tab);
        if pos <= self.selected {
            self.selected += 1;
        }
        if active {
            self.select(pos, cx);
        } else {
            self.checkpoint();
            cx.invalidate();
        }
    }

    fn leave_page(&mut self, cx: &mut Cx<Self>) {
        self.exit_fullscreen(None, cx);
        self.cancel_print(cx);
        self.cancel_upload(cx);
        self.end_passwords(cx);
        self.dismiss_prompt(cx);
        self.cancel_input(cx);
        self.clear_surface(cx);
        self.tabs[self.selected].visibility(&self.profile, false);
        if self.finding {
            self.action(Action::EndFind, cx);
            self.finding = false;
        }
        self.engine_check = None;
        self.panel = None;
        self.status.clear();
    }

    pub fn select(&mut self, index: usize, cx: &mut Cx<Self>) {
        if self.selected == index || index >= self.tabs.len() {
            return;
        }
        // In a regular tab switch the document slot stays put. Start the
        // selected page now. The next paint still reports its actual bounds.
        let viewport = if self.tabs[index].life == Life::Discarded
            && !self.tabs[index].requested
            && self.tab().requested
            && self.showing_page()
            && !self.finding
            && !self.expanded()
            && !self.saving_login()
            && self.preparing_files().is_none()
            && self.profile.store.as_ref().is_none_or(|store| store.failure().is_none())
        {
            self.page.current_viewport(self.tab().id.tab, cx)
        } else {
            None
        };
        self.cancel_close(cx);
        self.leave_page(cx);
        self.selected = index;
        self.arrived(cx);
        if let Some(viewport) = viewport
            && self.showing_page()
        {
            self.geometry(self.tab().id.tab, viewport, cx);
        }
    }

    fn arrived(&mut self, cx: &mut Cx<Self>) {
        self.page.reset();
        self.tabs[self.selected].visibility(&self.profile, self.shown);
        self.focus_page(cx);
        self.update_title(cx);
        self.watch_input(cx);
        self.reschedule(cx);
        self.checkpoint();
    }

    pub fn remove(&mut self, i: usize, detach: bool, cx: &mut Cx<Self>) {
        self.cancel_close(cx);
        if self.tabs.len() == 1 {
            self.finish_exit(crate::closing::Exit::default(), cx);
            return;
        }
        let selected = i == self.selected;
        if selected {
            self.leave_page(cx);
        }
        let mut tab = self.tabs.remove(i);
        let return_to = tab.return_to.take();
        for child in &mut self.tabs {
            if child.return_to == Some(tab.id.tab) {
                child.return_to = return_to;
            }
        }
        if detach {
            tab.inspector.take();
            app(AppEvent::Open(self.profile.clone(), Open::Moved(Box::new(tab))));
        } else {
            tab.retire(&self.profile);
            if tab.record.address().is_some() {
                self.closed.push_front(tab.record);
                self.closed.truncate(25);
            }
        }
        if i < self.selected || self.selected == self.tabs.len() {
            self.selected -= 1;
        }
        if selected {
            if let Some(target) = return_to.and_then(|id| self.tabs.iter().position(|t| t.id.tab == id)) {
                self.selected = target;
            }
            self.arrived(cx);
        } else {
            self.checkpoint();
            self.reschedule(cx);
            cx.invalidate();
        }
    }

    fn reorder(&mut self, from: usize, to: usize, cx: &mut Cx<Self>) {
        if from >= self.tabs.len() {
            return;
        }
        let active = self.tab().id.tab;
        let tab = self.tabs.remove(from);
        let pins = self.tabs.iter().take_while(|t| t.record.pinned).count();
        let to = if tab.record.pinned { to.min(pins) } else { to.max(pins).min(self.tabs.len()) };
        self.tabs.insert(to, tab);
        self.selected = self.tabs.iter().position(|t| t.id.tab == active).unwrap();
        self.checkpoint();
        cx.invalidate();
    }

    pub fn strip(&mut self, action: &StripAction, shown: &[u64], cx: &mut Cx<Self>) {
        let first = self.first_visible_tab;
        if !self.tabs.iter().skip(first).take(shown.len()).map(|t| t.id.tab).eq(shown.iter().copied()) {
            return;
        }
        match *action {
            StripAction::Select(i) if i < shown.len() => self.select(first + i, cx),
            StripAction::Close(i) if i < shown.len() => self.close_tab(first + i, cx),
            StripAction::New => self.open_tab(Record::blank(next_id()), None, true, cx),
            StripAction::Move { from, to, .. } if from < shown.len() && to < shown.len() => self.reorder(first + from, first + to, cx),
            StripAction::TearOff { tab, .. } if self.tabs.len() > 1 && tab < shown.len() => self.remove(first + tab, true, cx),
            StripAction::Menu(index, at) if index < shown.len() => {
                let index = first + index;
                let tab = &self.tabs[index];
                let id = tab.id.tab;
                let menu = self.tab_menu(index, true);
                let choose = cx.listener(move |v, command: &str, cx| {
                    if let Some(i) = v.tabs.iter().position(|t| t.id.tab == id) {
                        v.tab_command(command, i, cx);
                    }
                });
                menu::context_menu(cx, menu, at, choose);
            }
            _ => {}
        }
    }

    pub fn tab_menu(&self, index: usize, context: bool) -> Menu {
        let tab = &self.tabs[index];
        let mut menu = Menu::new("Tabs")
            .item("New Tab", "new-tab")
            .key("t")
            .item("Duplicate Tab", "duplicate")
            .item("Move to New Window", "detach")
            .enabled(self.tabs.len() > 1)
            .item("Pin Tab", "pin")
            .checked(tab.record.pinned)
            .item("Sleep Tab", "sleep-tab")
            .enabled(tab.requested && tab.protect().is_none() && tab.transition.is_none() && tab.life != Life::Sleeping)
            .item("Keep Awake", "keep")
            .checked(tab.record.keep_awake)
            .item("Mute Tab", "mute")
            .checked(tab.state.muted)
            .enabled(tab.requested)
            .separator();
        if context {
            menu = menu.item("Close Tab", "close").key("w");
        }
        menu = menu.item("Close Other Tabs", "others").enabled(self.tabs.len() > 1).item("Reopen Closed Tab", "reopen").shift_key("t").enabled(!self.closed.is_empty());
        if let Some(status) = tab.status() {
            menu = menu.separator().note(status);
        }
        menu
    }

    pub fn task(&mut self, id: olo_browser_engine::Identity, document: u64, task: crate::tasks::Task, cx: &mut Cx<Self>) {
        let Some(i) = self.tabs.iter().position(|tab| tab.id == id && tab.generation == document) else { return };
        match task {
            crate::tasks::Task::Show => {
                self.select(i, cx);
                self.show_panel(None, cx);
                cx.activate_window();
            }
            crate::tasks::Task::Sleep => {
                let tab = &mut self.tabs[i];
                if tab.requested && tab.life != Life::Sleeping {
                    tab.change_life(&self.profile, false);
                    self.reschedule(cx);
                    cx.invalidate();
                }
            }
            crate::tasks::Task::End => self.close_tab(i, cx),
        }
    }

    fn tab_command(&mut self, command: &str, i: usize, cx: &mut Cx<Self>) -> bool {
        match command {
            "new-tab" => self.open_tab(Record::blank(next_id()), None, true, cx),
            "duplicate" => {
                let mut record = self.tabs[i].record.clone();
                record.tab = next_id();
                // The record leaves out a local page and an address with a
                // query or a fragment. The tab still has them.
                let address = if record.address().is_none() { session::reopen(self.tabs[i].url()).map(String::from) } else { None };
                self.open_tab(record, address, true, cx);
            }
            "detach" if self.tabs.len() > 1 => self.remove(i, true, cx),
            "pin" => {
                self.tabs[i].record.pinned = !self.tabs[i].record.pinned;
                self.reorder(i, self.tabs.iter().filter(|t| t.record.pinned).count().saturating_sub(usize::from(self.tabs[i].record.pinned)), cx);
            }
            "sleep-tab" => self.task(self.tabs[i].id, self.tabs[i].generation, crate::tasks::Task::Sleep, cx),
            "keep" => {
                let tab = &mut self.tabs[i];
                tab.record.keep_awake = !tab.record.keep_awake;
                if tab.record.keep_awake && tab.life == Life::Sleeping {
                    self.select(i, cx);
                }
                self.checkpoint();
                self.reschedule(cx);
                cx.invalidate();
            }
            "mute" => {
                let _ = self.tabs[i].post(&self.profile, next_id(), Action::Mute);
            }
            "close" => self.close_tab(i, cx),
            "others" => {
                self.select(i, cx);
                self.close_others(cx);
            }
            "reopen" => {
                if let Some(record) = self.closed.pop_front() {
                    self.open_tab(record, None, true, cx);
                }
            }
            _ => return false,
        }
        true
    }

    pub fn page_clipboard(&self) -> bool {
        self.showing_page() && !crate::preferences::options().blocks.clipboard && !crate::capture::locked()
    }

    fn edit(&mut self, command: &str, cx: &mut Cx<Self>) {
        let field = [&self.address, &self.search, &self.response].into_iter().find(|f| f.is_focused(cx));
        if let Some(field) = field {
            field.update(cx, |f, cx| match command {
                "undo" => f.undo_step(cx),
                "redo" => f.redo_step(cx),
                "cut" => {
                    f.copy_to_clipboard();
                    f.insert("", cx);
                }
                "copy" => f.copy_to_clipboard(),
                "paste" => f.paste_from_clipboard(cx),
                _ => f.select_all_text(cx),
            });
        } else {
            if matches!(command, "cut" | "copy" | "paste") && (!self.page_clipboard() || !cx.is_window_active() || (command != "paste" && self.tab().state.sensitive)) {
                return;
            }
            if matches!(command, "undo" | "redo" | "cut" | "paste") {
                self.interrupt_sign_in(cx);
            }
            self.action(
                match command {
                    "undo" => Action::Undo,
                    "redo" => Action::Redo,
                    "cut" => Action::Cut,
                    "copy" => Action::Copy,
                    "paste" => Action::Paste,
                    _ => Action::SelectAll,
                },
                cx,
            );
        }
    }

    pub fn page_menu(&mut self, editable: bool, selected: bool, link: Option<String>, media: Option<olo_browser_engine::MediaMenu>, guesses: Vec<String>, cx: &mut Cx<Self>) {
        self.close_suggestions(cx);
        let tab = self.tab();
        let mut menu = Menu::new("Page");
        let clipboard = self.page_clipboard();
        let guesses: Vec<_> = guesses.into_iter().filter(|s| !s.is_empty() && s.len() <= olo_browser_engine::MAX_SPELLING_GUESS).take(8).collect();
        if editable && !tab.state.sensitive && !guesses.is_empty() {
            for (index, guess) in guesses.iter().enumerate() {
                menu = menu.item(format!("“{guess}”"), format!("spelling:{index}"));
            }
            menu = menu.separator();
        }
        let link = link.and_then(|s| session::address(&s)).filter(|u| matches!(u.scheme(), "https" | "http"));
        if link.is_some() {
            menu = menu.item("Open Link in New Tab", "open-link").item("Copy Link", "copy-link").separator();
        }
        if let Some(media) = media {
            menu = menu
                .item(if media.playing { "Pause" } else { "Play" }, "media-play")
                .item(if media.muted { "Unmute" } else { "Mute" }, "media-mute")
                .item(if media.looped { "Stop Looping" } else { "Loop" }, "media-loop")
                .item("Show or Hide Controls", "media-controls")
                .submenu(
                    Menu::new("Playback Speed")
                        .item("0.5×", "speed:50")
                        .item("0.75×", "speed:75")
                        .item("Normal", "speed:100")
                        .item("1.25×", "speed:125")
                        .item("1.5×", "speed:150")
                        .item("2×", "speed:200"),
                );
            if !media.subtitles.is_empty() {
                let mut tracks = Menu::new("Subtitles").item("Off", "subtitle:0").checked(media.showing_subtitles == 0);
                for (index, label) in media.subtitles.iter().take(32).enumerate() {
                    let choice = index + 1;
                    let label = session::clean_title(label);
                    let mut chars = label.trim().chars();
                    let mut short: String = chars.by_ref().take(32).collect();
                    if chars.next().is_some() {
                        short.push('…');
                    }
                    let title = if short.is_empty() { format!("{} {choice}", tr("Subtitles")) } else { format!("{choice}. {short}") };
                    tracks = tracks.item(title, format!("subtitle:{choice}")).checked(media.showing_subtitles & (1 << index) != 0);
                }
                menu = menu.submenu(tracks);
            }
            if media.video && !self.profile.agent && !media.in_window {
                menu = if self.expanded() { menu.item("Exit Full Screen", "exit-fullscreen") } else { menu.item("Enter Full Screen", "media-fullscreen") };
            }
            if (media.in_window || media.can_pop_out) && !self.profile.agent {
                menu = menu.item(if media.in_window { "Back to Tab" } else { "Picture in Picture" }, "media-pop");
            }
            menu = menu.separator();
        }
        let (mut menu, fields) = if editable { self.field_menu(menu) } else { (menu, None) };
        let field_menu = fields.is_some();
        if editable {
            menu = menu.item("Cut", "cut").enabled(clipboard && selected && !tab.state.sensitive);
        }
        if editable || selected {
            menu = menu.item("Copy", "copy").enabled(clipboard && selected && !tab.state.sensitive);
        }
        if editable {
            menu = menu.item("Paste", "paste").enabled(clipboard);
        }
        if editable || selected {
            menu = menu.item("Select All", "select-all");
        } else {
            menu = menu.item("Back", "back").enabled(tab.can_go_back()).item("Forward", "forward").enabled(tab.can_go_forward()).item("Reload", "reload").enabled(tab.can_reload());
            if let (checked, true) = self.darkening_item() {
                menu = menu.separator().item("Darken This Site", "darken-site").checked(checked);
            }
        }
        let at = cx.mouse_position();
        let expected = (tab.id, tab.generation);
        let choose = cx.listener(move |v, command: &str, cx| {
            if (v.tab().id, v.tab().generation) != expected || !v.showing_page() {
                return;
            }
            if let Some(index) = command.strip_prefix("fill:") {
                if let Some(ref actions) = fields {
                    actions.dispatch(v, index, cx);
                }
                return;
            }
            let control = match command {
                id if id.starts_with("spelling:") => {
                    if let Some(guess) = id[9..].parse::<usize>().ok().and_then(|i| guesses.get(i))
                        && !v.tab().state.sensitive
                    {
                        v.action(Action::ReplaceSpelling { guess: guess.clone() }, cx);
                    }
                    return;
                }
                "media-play" => 0,
                "media-mute" => 1,
                "media-controls" => 2,
                "media-loop" => 3,
                "media-pop" => 5,
                "media-fullscreen" => {
                    v.focus_page(cx);
                    v.expand_video(cx);
                    return;
                }
                id if id.starts_with("subtitle:") => {
                    if let Ok(choice) = id[9..].parse::<u32>() {
                        v.action(Action::Subtitle { choice }, cx);
                    }
                    return;
                }
                rate if rate.starts_with("speed:") => {
                    if let Ok(rate) = rate[6..].parse::<u16>() {
                        v.action(Action::PlaybackRate { rate: f64::from(rate) / 100. }, cx);
                    }
                    return;
                }
                "open-link" | "copy-link" => {
                    if let Some(link) = &link {
                        if command == "open-link" {
                            v.open_tab(Record::blank(next_id()), Some(link.to_string()), true, cx);
                        } else {
                            olo_kit::clipboard::write(olo_kit::ClipboardItem::new_string(link.to_string()));
                        }
                    }
                    return;
                }
                _ => {
                    v.perform(command, cx);
                    return;
                }
            };
            v.action(Action::MediaControl { control }, cx);
        });
        if field_menu {
            let id = self.tab_mut().login.menu_opened();
            let owner = cx.messenger();
            if menu::context_menu_then(cx, menu, at, choose, move |_| {
                owner.send(Msg::FieldMenuClosed(id));
            })
            .is_none()
            {
                self.field_menu_closed(id, cx);
            }
        } else {
            menu::context_menu(cx, menu, at, choose);
        }
    }

    pub fn perform(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        if self.prompt.is_some() {
            match command {
                "decline" => self.dismiss_prompt(cx),
                "accept" => self.accept(cx),
                "undo" | "redo" | "cut" | "copy" | "paste" | "select-all" if self.response.is_focused(cx) => self.edit(command, cx),
                "close" => self.close_tab(self.selected, cx),
                "close-window" => cx.send(Msg::CloseWindow),
                "quit" => self.quit(cx),
                _ => return false,
            }
            return true;
        }
        if self.tab_command(command, self.selected, cx) {
            return true;
        }
        let number = |p: &str| command.strip_prefix(p)?.parse::<u64>().ok();
        // A download's button names the engine run that listed it, then the download.
        let download = |p: &str| {
            let (run, download) = command.strip_prefix(p)?.split_once(':')?;
            Some((run.parse::<u64>().ok()?, download.parse::<u64>().ok()?))
        };
        match command {
            "exit-fullscreen" => return self.exit_fullscreen(None, cx),
            "full-screen" if !self.profile.agent => {
                if !self.exit_fullscreen(None, cx) {
                    cx.toggle_fullscreen();
                }
            }
            "prev-tab" => self.step_tab(-1, cx),
            "next-tab" => self.step_tab(1, cx),
            "last-tab" => self.select(self.tabs.len() - 1, cx),
            "print" => self.open_print(cx),
            "print-now" | "pdf-save" | "pdf-view" | "print-next" | "print-previous" => self.print_command(command, cx),
            "window" => app(AppEvent::Open(self.profile.clone(), Open::pages(Vec::new()))),
            "private" => app(AppEvent::Private(self.profile.folder.clone())),
            "quit" => self.quit(cx),
            "close-window" => cx.send(Msg::CloseWindow),
            "open" if !self.file_panel_open(cx) && self.upload.is_none() && self.preview.is_none() && !crate::capture::locked() => {
                let target = cx.messenger();
                let panel = FilePanel::open(olo_xdg::user_dir("DOCUMENTS").unwrap_or_default()).types(&["html", "htm", "xhtml"]);
                self.saving = None;
                self.files = file_panel::show_here(cx, "Open File", panel, move |answer| {
                    if let PanelResult::Chosen(path) = answer.result
                        && let Some(url) = session::page_at(&path)
                    {
                        target.send(Msg::OpenFile(url));
                    }
                });
                if (self.profile.private || !self.profile.agent)
                    && let Some(panel) = self.files
                {
                    panel.with(cx, |window| olo_kit::agent::protect(window, true));
                }
            }
            "go" => {
                if let Some(url) = session::typed(self.address.read(cx).text()) {
                    self.navigate(url.into(), cx);
                }
            }
            "address" => {
                self.suggestion = 0;
                if !self.editing || !self.address.is_focused(cx) {
                    self.sync_address(cx);
                }
                self.editing = true;
                self.address.focus(cx);
                self.address.update(cx, |field, cx| field.select_all_text(cx));
                cx.invalidate();
            }
            "search" => {
                let text = self.address.read(cx).text().trim();
                if session::names_file(text) {
                    self.show_panel(Some(Panel::Suggestions), cx);
                } else if !text.is_empty() {
                    let url = crate::preferences::search_url(text);
                    if url.len() <= olo_browser_engine::MAX_ADDRESS {
                        self.navigate(url, cx);
                    } else {
                        self.status = tr("Search is too long").into();
                        self.show_panel(Some(Panel::Suggestions), cx);
                    }
                }
            }
            "back" => self.action(Action::Back, cx),
            "forward" => self.action(Action::Forward, cx),
            "reload" | "hard-reload" => match self.tab().reload_command(command == "hard-reload") {
                Some(Action::Navigate { url }) => self.navigate(url, cx),
                Some(action) => self.action(action, cx),
                None => {}
            },
            "stop" if self.preparing_files().is_some() => self.cancel_upload(cx),
            "stop" if !self.tab().committed.is_empty() || !self.tab().state.loading => self.action(Action::Stop, cx),
            "wait" => {
                let tab = self.tab_mut();
                tab.hung = false;
                if tab.awaiting.is_empty() {
                    // A close request or a full queue can stall before
                    // we send a key. Wait for the next input reply.
                    tab.awaiting.push_back((0, Instant::now()));
                } else {
                    tab.restart_input_deadline();
                }
                self.watch_input(cx);
                self.resume_document(cx);
            }
            // There is no document to keep on a first visit. Retire the
            // view even if the engine has yet to take the Open request.
            "stop" | "stop-page" => {
                self.clear_surface(cx);
                let url = self.tab().url().to_owned();
                self.tabs[self.selected].retire(&self.profile);
                self.tab_mut().pending_url = Some(url);
                self.tab_mut().error = Some(crate::tabs::PageError::Stopped);
                self.page.reset();
                self.status.clear();
                self.reschedule(cx);
                cx.invalidate();
            }
            "chrome" if !self.profile.private && !self.profile.agent && self.tab().state.certificate_error.is_none() => {
                if let Some(url) = session::address(self.tab().url()) {
                    self.ask(Question::Chrome(url, Default::default()), cx);
                }
            }
            "undo" | "redo" | "cut" | "copy" | "paste" | "select-all" => self.edit(command, cx),
            "find" if self.can_find() => {
                self.end_address_edit(cx);
                if !self.finding {
                    self.finding = true;
                    self.find(cx);
                }
                self.search.focus(cx);
                self.search.update(cx, |f, cx| f.select_all_text(cx));
                cx.invalidate();
            }
            "end-find" => {
                self.finding = false;
                self.action(Action::EndFind, cx);
                self.focus_page(cx);
            }
            "find-again" => self.action(Action::Next, cx),
            "find-previous" => self.action(Action::Previous, cx),
            "zoom-in" => self.action(Action::ZoomIn, cx),
            "zoom-out" => self.action(Action::ZoomOut, cx),
            "reset-zoom" => self.action(Action::ResetZoom, cx),
            _ if command.starts_with("reading-") && self.tab().requested => {
                let mut reading = self.tab().record.reading;
                match command {
                    "reading-page" => reading.font = session::Typeface::Page,
                    "reading-serif" => reading.font = session::Typeface::Serif,
                    "reading-sans" => reading.font = session::Typeface::Sans,
                    "reading-larger" => reading.larger = !reading.larger,
                    "reading-spacing" => reading.spacing = !reading.spacing,
                    "reading-reset" => reading = session::Reading::default(),
                    _ => return false,
                }
                if reading != self.tab().record.reading {
                    let action = Action::Reading { reading: reading.flags() };
                    if self.tab().post(&self.profile, next_id(), action).is_ok() {
                        self.tab_mut().record.reading = reading;
                        self.checkpoint();
                    } else {
                        self.status = tr("The page is not responding.").into();
                    }
                    cx.invalidate();
                }
            }
            "dismiss" => {
                self.show_panel(None, cx);
                self.focus_page(cx);
            }
            "bookmarks" => self.show_panel(Some(Panel::Bookmarks), cx),
            "history" => self.show_panel(Some(Panel::History), cx),
            "passwords" => self.open_logins(cx),
            "downloads" => self.show_panel(Some(Panel::Downloads), cx),
            "stop-capture" => self.stop_capture(Some(self.tab().id.tab), cx),
            "darken-site" if crate::preferences::dark_desktop() => {
                let Some(host) = self.darkening_host() else { return false };
                let window = cx.messenger();
                self.profile.light_sites.toggle(host, move |why| {
                    window.send(Msg::SiteUnsaved(why));
                });
            }
            "clear-site-data" if !self.profile.agent && self.tab().requested && !self.tab().origin().is_empty() => {
                self.show_panel(None, cx);
                self.ask(Question::ClearSite(self.tab().origin()), cx);
            }
            "shield" if !self.profile.agent => {
                let tab = self.tab();
                if let Some(enabled) = tab.state.shield
                    && tab.requested
                    && !tab.origin().is_empty()
                {
                    self.action(Action::SetShield { origin: tab.origin(), enabled: !enabled }, cx);
                }
            }
            "reset-permissions" if !self.tab().origin().is_empty() => {
                self.tabs[self.selected].stop_display(&self.profile);
                self.action(Action::ResetPermissions { origin: self.tab().origin() }, cx);
            }
            "site" if !self.tab().origin().is_empty() => self.show_panel(Some(Panel::Site), cx),
            "bookmark" => {
                let Some(store) = self.library_writer(cx) else { return false };
                let Some(url) = SavedUrl::new(&self.tab().committed) else { return false };
                if self.library.bookmarks.iter().any(|p| p.url == url) {
                    store.edit(Edit::Bookmark { url, title: String::new(), folder: None });
                } else {
                    self.ask(Question::Bookmark(url, self.tab().label()), cx);
                }
            }
            "forget" => {
                if self.library_writer(cx).is_none() {
                    return false;
                }
                self.ask(Question::forget(&self.library), cx);
            }
            "restore" => self.show_panel(Some(Panel::Recovery), cx),
            "restore-all" => {
                if self.profile.store.is_some() {
                    for w in &self.library.previous {
                        app(AppEvent::Open(self.profile.clone(), Open::Restore(w.clone())));
                    }
                    self.show_panel(None, cx);
                }
            }
            "forget-session" => {
                let Some(store) = self.library_writer(cx) else { return false };
                store.edit(Edit::Dismiss);
                self.show_panel(None, cx);
            }
            "list" | "more" => {
                let menu = if command == "list" { self.list_menu() } else { self.more_menu() };
                let at = cx.mouse_position();
                let choose = cx.listener(|v, command: &str, cx| {
                    v.perform(command, cx);
                });
                menu::context_menu(cx, menu, at, choose);
            }
            "inspector" if !olo_kit::agent::invoking() && self.can_inspect() => self.open_inspector(cx),
            "raise-limit" if self.can_raise_limit() && !crate::capture::locked() => {
                cx.work(
                    || {
                        let program = olo_xdg::find_program("olo-preferences").ok_or(std::io::ErrorKind::NotFound)?;
                        olo_xdg::open::spawn(&[
                            program.into_os_string(),
                            "browser".into(),
                            "--tab".into(),
                            "Tabs and Memory".into(),
                            "--group".into(),
                            "Memory".into(),
                            "--show".into(),
                            "Limit per page".into(),
                        ])
                    },
                    |result| match result {
                        Ok(()) => Msg::OpenedApp,
                        Err(error) => Msg::StoreError(olo_kit::tr!("Couldn’t open {}: {}.", tr("Preferences"), error).to_string()),
                    },
                );
            }
            "tasks" => app(AppEvent::Tasks(self.profile.clone())),
            "about-engine" => self.about_engine(cx),
            "about-desktop" => olo_kit::app_menu::open_settings("about"),
            _ if let Some(page) = command.strip_prefix("page:") => {
                if let Some(url) = session::address(page) {
                    self.navigate(url.into(), cx);
                } else if self.library.recent.iter().chain(&self.library.bookmarks).any(|place| place.url.as_str() == page)
                    || self.library.previous.iter().flat_map(|window| &window.tabs).any(|tab| tab.address() == Some(page))
                {
                    // Only the library can supply a file to this command.
                    self.navigate(page.to_owned(), cx);
                }
            }
            _ if let Some(id) = number("tab:") => {
                if let Some(i) = self.tabs.iter().position(|t| t.id.tab == id) {
                    self.select(i, cx);
                    self.show_panel(None, cx);
                }
            }
            _ if let Some((run, download)) = download("pause:") => {
                let _ = self.profile.send(run, None, 0, next_id(), Action::Pause { download });
            }
            _ if let Some((run, download)) = download("resume:") => {
                let _ = self.profile.send(run, None, 0, next_id(), Action::Resume { download });
            }
            _ if let Some((run, download)) = download("cancel:") => {
                let _ = self.profile.send(run, None, 0, next_id(), Action::Cancel { download });
            }
            _ if let Some((run, id)) = download("reveal:") => {
                if let Some(item) = self.downloads.get(&id).filter(|_| self.downloads.run() == run) {
                    let file = PathBuf::from(&item.path);
                    if file.is_absolute() && item.status == 2 {
                        cx.work(
                            move || olo_kit::tracker::open(&file),
                            |result| match result {
                                Ok(()) => Msg::Command("downloads".into()),
                                Err(error) => Msg::StoreError(error.to_string()),
                            },
                        );
                    }
                }
            }
            _ if let Some(url) = command.strip_prefix("forget:") => {
                let Some(store) = self.library_writer(cx) else { return false };
                let Some(place) = self.library.recent.iter().find(|p| p.url.as_str() == url) else { return false };
                store.edit(Edit::Remove(place.url.clone()));
            }
            _ => return false,
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::window_test;
    use olo_browser_engine::{Change, Event, HistoryEntry, PageState};
    use olo_kit::lint;

    const REFUSAL: &str = "Browser opens only HTML files from this computer.";

    /// Typing a local path used to offer only a search, which would have
    /// sent the path to the search provider. A site the person has been to
    /// can have the same path in its address, and Return must not open it.
    #[test]
    fn the_address_field_opens_local_pages_and_never_searches_for_a_path() {
        let Some(opened) = window_test::open("commands::tests::the_address_field_opens_local_pages_and_never_searches_for_a_path") else { return };
        let home = olo_xdg::home_dir().unwrap();
        let ridge = url::Url::from_file_path(home.join("Field notes/ridge.html")).unwrap().to_string();
        // What Return opens, and whether the panel offers a search.
        let mut cases = vec![
            ("~/Field notes/ridge.html".to_owned(), Some(ridge.clone()), false),
            (format!("'{}/Field notes/ridge.html'", home.display()), Some(ridge.clone()), false),
            (format!("{ridge}?q=1#south"), Some(format!("{ridge}?q=1#south")), false),
            ("FILE://localhost/srv/South.XHTML".into(), Some("file:///srv/South.XHTML".into()), false),
            ("/srv/Meteor #1.htm".into(), Some("file:///srv/Meteor%20%231.htm".into()), false),
            ("~/Field notes/ridge.html?q=1#south".into(), Some(format!("{ridge}?q=1#south")), false),
            ("/srv/Meteor #1.htm#page.2".into(), Some("file:///srv/Meteor%20%231.htm#page.2".into()), false),
            ("/srv/site/index.html#/guide/start.html".into(), Some("file:///srv/site/index.html#/guide/start.html".into()), false),
            ("/srv/a.html?next=b.html".into(), Some("file:///srv/a.html?next=b.html".into()), false),
            ("'/srv/it's.html'".into(), Some("file:///srv/it's.html".into()), false),
            ("example.org/ridge.html".into(), Some("https://example.org/ridge.html".into()), true),
            ("ridge weather".into(), Some("https://duckduckgo.com/?q=ridge+weather".into()), true),
            ("file: address syntax".into(), Some("https://duckduckgo.com/?q=file%3A+address+syntax".into()), true),
            ("~1/2 cup in grams".into(), Some("https://duckduckgo.com/?q=%7E1%2F2+cup+in+grams".into()), true),
            ("about:settings".into(), None, true),
            ("https://user:secret@example.org/".into(), None, true),
            ("example.org:bad-port".into(), None, true),
            ("./notes.txt".into(), None, false),
            ("../private/report.html".into(), None, false),
        ];
        for path in ["file://other-host/srv/ridge.html", "~someone.example/ridge.html", "/srv/notes.txt", "~/", "file:///opt/reports/", "'/srv/notes.txt'", "\"/srv/plan.html"] {
            cases.push((path.into(), None, false));
        }
        const VISITED: &str = "Notes at example.org";
        for (input, address, search) in cases {
            // Start each one on a new Start Page.
            let typed = input.clone();
            opened.with(move |browser, cx| {
                let url = "https://example.org/srv/notes.txt".to_owned().try_into().unwrap();
                let recent = vec![session::Place { url, title: VISITED.into(), folder: String::new(), visited: 1 }];
                browser.library = std::sync::Arc::new(session::Library { recent, ..session::Library::default() });
                browser.perform("new-tab", cx);
                browser.address.update(cx, |field, cx| field.set_text(typed, cx));
                browser.show_panel(Some(Panel::Suggestions), cx);
            });
            let shown: Vec<String> = lint::drawn(&opened.window, |cx| olo_kit::agent::tree(cx).nodes).into_iter().filter_map(|node| node.name).collect();
            assert_eq!(shown.iter().any(|name| name == "Search" || name.starts_with("Search DuckDuckGo")), search, "{input}: the Search button, in {shown:?}");
            assert_eq!(shown.iter().any(|name| name == REFUSAL), address.is_none() && !search, "{input}: the reason, in {shown:?}");
            assert!(!shown.iter().any(|name| name == VISITED), "{input}: a website, in {shown:?}");

            // Go > Search is there with or without the button.
            let (searched, entered) = opened.with(move |browser, cx| {
                let input = browser.address.read(cx).text().to_owned();
                browser.perform("search", cx);
                let searched = browser.tab().pending_url.is_some();
                browser.perform("new-tab", cx);
                browser.address.update(cx, |field, cx| field.set_text(input, cx));
                browser.enter(cx);
                (searched, browser.tab().pending_url.clone())
            });
            assert_eq!(searched, search, "{input}: the Search command");
            assert_eq!(entered, address, "{input}: Return");
        }
        opened.close();
    }

    #[test]
    fn enter_searches_with_the_chosen_provider_unless_an_arrow_selects_a_match() {
        let Some(opened) = window_test::open("commands::tests::enter_searches_with_the_chosen_provider_unless_an_arrow_selects_a_match") else { return };
        let mut settings = olo_protocol::Settings::default();
        settings.browser.search = olo_protocol::browser::Search::Brave;
        crate::preferences::received(Some(settings));
        const QUERY: &str = "café & tea";
        const PAGE: &str = "https://example.org/menu";
        const SEARCH: &str = "https://search.brave.com/search?q=caf%C3%A9+%26+tea";
        let key = |name: &'static str| lint::drawn(&opened.window, move |cx| cx.headless_key(name)).recv_timeout(lint::HANG_GUARD).unwrap();
        for (text, arrow, expected) in [("", true, PAGE), (QUERY, false, SEARCH), (QUERY, true, PAGE)] {
            opened.with(move |browser, cx| {
                browser.perform("new-tab", cx);
                let bookmarks = vec![session::Place { url: PAGE.to_owned().try_into().unwrap(), title: QUERY.into(), folder: String::new(), visited: 1 }];
                browser.library = std::sync::Arc::new(session::Library { bookmarks, ..Default::default() });
                browser.address.update(cx, |field, cx| field.set_text(text, cx));
                browser.show_panel(Some(Panel::Suggestions), cx);
            });
            if arrow {
                key("down");
            }
            assert!(opened.with(|browser, _| browser.tab().start_page()));
            key("enter");
            assert_eq!(opened.with(|browser, _| browser.tab().url().to_owned()), expected);
        }
        opened.close();
    }

    /// Encoded, a name in Russian or Japanese is a row of `%` signs. A name
    /// that can pass itself off as another one stays encoded.
    #[test]
    fn a_local_path_is_shown_as_its_own_name() {
        let Some(opened) = window_test::open("commands::tests::a_local_path_is_shown_as_its_own_name") else { return };
        for (input, label) in [
            ("~/Notizen/Übersicht.html", "~/Notizen/Übersicht.html"),
            ("~/Заметки/Южный хребет.html#юг", "~/Заметки/Южный хребет.html#%D1%8E%D0%B3"),
            ("/srv/記録/尾根.html", "/srv/記録/尾根.html"),
            ("/srv/Meteor #1.htm", "/srv/Meteor #1.htm"),
            ("file:///srv/Meteor%20%231.htm?q=%C3%BC#south", "/srv/Meteor #1.htm?q=%C3%BC#south"),
            // A joiner between Hindi letters, and the mark that makes an emoji of a sign.
            ("/srv/क्\u{200d}ष ☀\u{fe0f}.html", "/srv/क्\u{200d}ष ☀\u{fe0f}.html"),
            // A line break, a mark that turns the direction, a space with no width, a byte that is not text.
            ("file:///srv/ridge%0Asouth.html", "file:///srv/ridge%0Asouth.html"),
            ("file:///srv/%E2%80%AElmth.south.html", "file:///srv/%E2%80%AElmth.south.html"),
            ("file:///srv/rid%E2%80%8Bge.html", "file:///srv/rid%E2%80%8Bge.html"),
            ("file:///srv/%FF.html", "file:///srv/%FF.html"),
            ("https://example.org/S%C3%BCd%20ridge", "https://example.org/S%C3%BCd%20ridge"),
        ] {
            opened.with(move |browser, cx| {
                browser.perform("new-tab", cx);
                browser.address.update(cx, |field, cx| field.set_text(input, cx));
                browser.show_panel(Some(Panel::Suggestions), cx);
            });
            let rows: Vec<String> = lint::drawn(&opened.window, |cx| olo_kit::agent::tree(cx).nodes).into_iter().filter(|node| node.role == "Link").filter_map(|node| node.name).collect();
            assert_eq!(rows, [label], "{input}");
        }
        opened.close();
    }

    #[test]
    fn an_untitled_local_tab_keeps_its_filename_when_the_address_is_edited() {
        let Some(opened) = window_test::open("commands::tests::an_untitled_local_tab_keeps_its_filename_when_the_address_is_edited") else { return };
        for (url, label, text) in [
            ("file:///srv/S%C3%BCd%20ridge.html?q=1#south", "Süd ridge.html", "/srv/Süd ridge.html?q=1#south"),
            ("file:///srv/ridge.html%23copy.html", "ridge.html#copy.html", "file:///srv/ridge.html%23copy.html"),
        ] {
            opened.commit(url, "");
            let (title, field, entered) = opened.with(|browser, cx| {
                let title = cx.window_title().to_string();
                browser.perform("address", cx);
                let field = browser.address.read(cx).text().to_owned();
                browser.enter(cx);
                (title, field, browser.tab().pending_url.clone())
            });
            assert_eq!(title, format!("{label} · Browser"));
            assert_eq!(field, text);
            assert_eq!(entered.as_deref(), Some(url));
        }
        opened.close();
    }

    #[test]
    fn a_local_tab_with_a_query_stays_awake_without_saving_its_name_or_address() {
        let Some(opened) = window_test::open("commands::tests::a_local_tab_with_a_query_stays_awake_without_saving_its_name_or_address") else { return };
        opened.commit("file:///srv/Ridge.html?token=secret", "Ridge");
        let (sleep, saved) = opened.with(|browser, cx| {
            let entries = vec![HistoryEntry { url: Some(browser.tab().committed.clone()), x: 0, y: 0 }];
            browser.tab_mut().record.set_history(entries, 0);
            browser.perform("new-tab", cx);
            let sleep = browser.tab_menu(0, true).find_action("sleep-tab").unwrap().enabled;
            let snapshot = browser.snapshot();
            (sleep, serde_json::to_string(&snapshot).unwrap())
        });
        let names: Vec<_> = lint::drawn(&opened.window, |cx| olo_kit::agent::tree(cx).nodes).into_iter().filter(|n| n.role == "Tab").filter_map(|n| n.name).collect();
        opened.close();
        assert!(names.iter().any(|name| name == "Ridge, Active · On this computer"), "{names:?}");
        assert!(!sleep && !saved.contains("Ridge"), "{saved}");
    }

    #[test]
    fn a_local_bookmark_opens_the_saved_address_without_granting_a_site_origin() {
        let Some(opened) = window_test::open("commands::tests::a_local_bookmark_opens_the_saved_address_without_granting_a_site_origin") else { return };
        const PAGE: &str = "file:///srv/Field%20notes/Ridge%20%231%3F.html";
        opened.commit(PAGE, "Ridge");
        let (saved, address) = opened.with(|browser, cx| {
            let entries = vec![HistoryEntry { url: Some(PAGE.into()), x: 0, y: 0 }];
            let id = Some(browser.tab().id);
            browser.event(3, Event { id, view: 7, change: Change::History { entries, at: 0 } }, cx);
            assert!(browser.tab().origin().is_empty());
            let saved = browser.snapshot().tabs.remove(0);
            browser.perform("new-tab", cx);
            if let Some(entry) = saved.entries.first() {
                let mark = session::Place { url: entry.url.clone(), title: "Ridge".into(), folder: String::new(), visited: 0 };
                browser.library = std::sync::Arc::new(session::Library { bookmarks: vec![mark], ..Default::default() });
            }
            browser.perform(&format!("page:{PAGE}"), cx);
            (saved, browser.tab().url().to_owned())
        });
        opened.close();
        assert_eq!(saved.address(), Some(PAGE));
        assert_eq!(address, PAGE);
    }

    #[test]
    fn a_stopped_background_tab_no_longer_claims_to_be_loading() {
        let Some(opened) = window_test::open("commands::tests::a_stopped_background_tab_no_longer_claims_to_be_loading") else { return };
        opened.commit("https://example.org/", "Ridge");
        let entry = opened.with(|browser, cx| {
            browser.perform("new-tab", cx);
            browser.tabs[0].life = crate::tabs::Life::Throttled;
            crate::lost::retire(&mut browser.tabs, None, 3, "engine stopped");
            cx.invalidate();
            browser.list_menu().find_action(&format!("tab:{}", browser.tabs[0].id.tab)).unwrap().label.to_string()
        });
        let names: Vec<_> = lint::drawn(&opened.window, |cx| olo_kit::agent::tree(cx).nodes).into_iter().filter(|n| n.role == "Tab").filter_map(|n| n.name).collect();
        opened.close();
        assert!(names.iter().any(|name| name == "Ridge, Stopped"), "{names:?}");
        assert_eq!(entry, "Ridge · Stopped");
    }

    /// Duplicate Tab still needs the live address when a query keeps a
    /// page out of the saved session.
    #[test]
    fn duplicate_tab_opens_the_same_page() {
        let Some(opened) = window_test::open("commands::tests::duplicate_tab_opens_the_same_page") else { return };
        for address in ["file:///srv/ridge.html?q=1#south", "https://example.org/readings?night=2#south", "https://example.org/readings"] {
            let copied = opened.with(move |browser, cx| {
                browser.perform("new-tab", cx);
                let tab = &mut browser.tabs[browser.selected];
                (tab.requested, tab.run) = (true, 3);
                let id = Some(tab.id);
                let state = PageState { url: address.into(), document_space: 1, document_serial: 2, ..Default::default() };
                let entries = vec![HistoryEntry { url: Some(address.into()), x: 0, y: 0 }];
                for change in [Change::State(state), Change::ViewTopLevelNavigationCommit, Change::History { entries, at: 0 }] {
                    browser.event(3, Event { id, view: 7, change }, cx);
                }
                assert_eq!(browser.tab().committed, address);
                let tabs = browser.tabs.len();
                browser.perform("duplicate", cx);
                assert_eq!(browser.tabs.len(), tabs + 1);
                browser.tab().url().to_owned()
            });
            assert_eq!(copied, address);
        }
        opened.close();
    }
}

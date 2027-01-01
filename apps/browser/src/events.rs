//! Only the current renderer can update a tab. A reply that crosses
//! navigation is checked again before it can affect the page.

use super::{
    AppEvent, Browser, Msg, Open, app, next_id,
    prompt::Question,
    session::{self, Edit, Record, SavedUrl},
    tabs::{Blocker, Life, PageError},
};
use olo_browser_engine::{Action, Change, Decision, Event, PageState};
use olo_kit::{
    Bounds, ClipboardItem, Cx, clipboard,
    file_panel::{self, FilePanel, PanelResult},
    point, px, size,
    words::tr,
};
use std::path::PathBuf;

impl Browser {
    // `run` is the engine run that sent the event. Its tokens and request numbers mean
    // something to that run alone.
    fn global(&mut self, run: u64, change: Change, cx: &mut Cx<Self>) {
        match change {
            Change::OpenFromNotification { url }
                if self.prompt.is_none() && !self.profile.private && !self.profile.agent && !crate::capture::locked() && !crate::preferences::blocked("notifications") =>
            {
                if let Some(origin) = session::address(&url) {
                    self.open_tab(Record::blank(next_id()), Some(origin.into()), true, cx);
                    cx.activate_window();
                }
            }
            Change::Related { token, active, window, url } => {
                let mut tab = crate::tabs::Tab::blank(self.profile.number, self.id);
                tab.related = Some(crate::tabs::Related { run, token });
                tab.adopting_view = url.is_none().then_some(token);
                // The Hub keeps the navigation behind the token and refuses a
                // local file to a web page. If its run ends first, Browser opens
                // this address itself, so it may only be a web address.
                tab.pending_url = Some(url.and_then(|url| session::address(&url)).map_or_else(|| "about:blank".into(), String::from));
                if window {
                    app(AppEvent::Open(self.profile.clone(), Open::Moved(Box::new(tab))));
                } else {
                    if !active && let Some(viewport) = self.page.viewport {
                        tab.hidden = Some(std::time::Instant::now());
                        tab.open(&self.profile, viewport, self.page.hz, false);
                    }
                    self.insert_tab(tab, active, cx);
                }
            }
            Change::AppOpenUrlInNewTab { url, activate_tab, source_view_id } => {
                if source_view_id.is_some_and(|view| !self.tabs.iter().any(|t| t.on(run) && t.view == view)) {
                    return;
                }
                if let Some(url) = session::address(&url) {
                    self.open_tab(Record::blank(next_id()), Some(url.into()), activate_tab == 0, cx);
                }
            }
            Change::AppOpenUrlsInNewTabs { urls } => {
                for url in urls.into_iter().take(32).rev() {
                    if let Some(url) = session::address(&url) {
                        self.open_tab(Record::blank(next_id()), Some(url.into()), false, cx);
                    }
                }
            }
            Change::AppOpenUrlInNewWindow { url, .. } => {
                if let Some(url) = session::address(&url) {
                    app(AppEvent::Open(self.profile.clone(), Open::pages(vec![url.into()])));
                }
            }
            Change::AppDisplayErrorDialog { message } | Change::Error { message } => {
                self.status = session::clean_title(&message);
                cx.invalidate();
            }
            Change::AppAskUserForDownloadPath { request_id, file } => {
                // The title limit could cut off the file's extension.
                let name = crate::downloads::file_name(&file).replace('\\', "_");
                let name = if name.is_empty() || name.starts_with('.') || name.len() > 255 { tr("Download").to_owned() } else { name };
                cx.work(
                    || olo_xdg::user_dir("DOWNLOAD").unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join("Downloads")),
                    move |folder| Msg::ChooseDownload(run, request_id, name, folder),
                );
            }
            _ => {}
        }
    }

    pub fn paste(&self, request: u64, cx: &mut Cx<Self>) {
        let target = cx.messenger();
        let generation = self.tab().generation;
        let id = self.tab().id;
        clipboard::paste_item(move |item| {
            target.send(Msg::Clipboard(id, generation, request, item.and_then(|i| i.text()).unwrap_or_default()));
        });
    }

    pub fn download_path(&mut self, run: u64, request: u64, name: String, folder: PathBuf, cx: &mut Cx<Self>) {
        // The question can arrive after its engine run has gone. Nobody waits for that
        // answer, and a panel for it would turn away the next run's own question.
        if run != self.profile.transfers.run() {
            return;
        }
        if crate::capture::locked() || !self.showing_page() || !cx.is_window_active() || self.file_panel_open(cx) || self.upload.is_some() {
            let _ = self.profile.send(run, None, 0, request, Action::DownloadPath { path: None });
            return;
        }
        let owner = self.profile.clone();
        let panel = FilePanel::save(folder, name);
        self.files = file_panel::show_here(cx, "Save Download", panel, move |answer| {
            let path = match answer.result {
                PanelResult::Chosen(path) => path.to_str().map(String::from),
                _ => None,
            };
            let _ = owner.send(run, None, 0, request, Action::DownloadPath { path });
        });
        self.saving = self.files.map(|_| run);
        if let Some(panel) = self.files {
            if self.profile.private || !self.profile.agent {
                panel.with(cx, |window| olo_kit::agent::protect(window, true));
            }
        } else {
            let _ = self.profile.send(run, None, 0, request, Action::DownloadPath { path: None });
        }
    }

    fn state(&mut self, index: usize, mut state: PageState, cx: &mut Cx<Self>) {
        let selected = index == self.selected;
        // A child can join this window after the GPU stopped. Adopting
        // its existing view does not ask Hub to start a new compositor.
        if self.tabs[index].adopting_view.is_some() && self.profile.gpu_stop.lock().unwrap().affects(&self.tabs[index]) {
            self.gpu_failed(index, cx);
        }
        let tab = &mut self.tabs[index];
        let gpu_failed = matches!(tab.error, Some(PageError::Gpu));
        // A child can finish before the adapter binds it and sends its first state.
        let adopting_view = tab.adopting_view.take().is_some();
        let finished_adoption =
            adopting_view && tab.committed.is_empty() && (tab.error.is_none() || gpu_failed) && !state.crashed && !state.loading && !matches!(state.url.as_str(), "" | "about:blank");
        if gpu_failed {
            state.loading = false;
        }
        if tab.state == state && !finished_adoption {
            return;
        }
        let title_changed = (!gpu_failed || adopting_view) && !state.error_document && !state.title.is_empty() && state.title != tab.record.title;
        if title_changed {
            tab.record.title = session::clean_title(&state.title);
        }
        let zoom_changed = state.zoom != tab.record.zoom && (0.25..=5.).contains(&state.zoom);
        if zoom_changed {
            tab.record.zoom = state.zoom;
        }
        if state.crashed && !gpu_failed {
            tab.hung = false;
            tab.error = Some(if state.memory_limit { crate::tabs::PageError::MemoryLimit } else { crate::tabs::PageError::Failed(tr("The process showing this page stopped.").into()) });
            tab.sync_inspector_reload();
            tab.awaiting.clear();
        }
        if tab.state.loading != state.loading || tab.state.playing != state.playing || tab.state.editing != state.editing {
            tab.blocked = None;
        }
        // History changes and fragment navigation keep the document.
        // Update the address without resetting its focus or pending edits.
        let address_changed = !gpu_failed
            && state.url != tab.state.url
            && state.document_serial != 0
            && state.document_serial == tab.state.document_serial
            && state.document_space == tab.state.document_space
            && !tab.committed.is_empty()
            && tab.committed == tab.state.url;
        if address_changed {
            tab.committed.clone_from(&state.url);
        }
        if tab.state.loading && !state.loading && !tab.committed.is_empty() {
            tab.pending_url = None;
        }
        let was_failed = tab.failed_document();
        let certificate_changed = tab.state.certificate_error != state.certificate_error;
        let changed = address_changed
            || certificate_changed
            || tab.state.error_document != state.error_document
            || tab.state.missing_local_file != state.missing_local_file
            || tab.state.loading != state.loading
            || tab.state.crashed != state.crashed
            || tab.state.memory_limit != state.memory_limit
            || tab.state.back != state.back
            || tab.state.forward != state.forward
            || tab.state.playing != state.playing
            || tab.state.muted != state.muted
            || tab.state.editing != state.editing
            || tab.state.sensitive != state.sensitive
            || tab.state.camera != state.camera
            || tab.state.microphone != state.microphone
            || tab.state.location != state.location
            || tab.state.blocked != state.blocked
            || tab.state.shield != state.shield
            || tab.state.shield_site != state.shield_site
            || tab.state.permissions != state.permissions;
        for (ended, name) in [(tab.state.camera && !state.camera, "camera"), (tab.state.microphone && !state.microphone, "microphone"), (tab.state.location && !state.location, "geolocation")] {
            if ended && state.permissions.iter().any(|p| p.name == name && p.live) {
                let _ = tab.post(&self.profile, next_id(), Action::RevokePermission { origin: tab.origin(), name: name.into() });
            }
        }
        // A grant may have been in flight when the person blocked the device.
        if state.permissions != tab.state.permissions {
            for grant in &state.permissions {
                if grant.live && crate::preferences::blocked(&grant.name) {
                    let _ = tab.post(&self.profile, next_id(), Action::RevokePermission { origin: tab.origin(), name: grant.name.clone() });
                }
            }
        }
        tab.capture.update(tab.id, &tab.state, &state);
        let caret_moved = tab.state.caret != state.caret;
        let caret = state.caret;
        tab.state = state;
        if selected {
            if self.tab().state.crashed {
                self.cancel_upload(cx);
            }
            if address_changed && !self.editing {
                self.sync_address(cx);
            }
            self.sync_protection(cx);
            if self.tab().error.is_some() || self.tab().state.certificate_error.is_some() || self.tab().failed_document() {
                self.hide_failed_document(cx);
            } else if was_failed {
                self.resume_document(cx);
            } else if certificate_changed {
                self.page.reset();
            }
            if caret_moved {
                self.reader_changed(self.tab().id, cx);
            }
            if self.page.focus.is_focused(cx)
                && self.showing_page()
                && let Some([x, y, w, h]) = caret
            {
                self.page.caret(cx, x, y, w, h);
            }
            if !finished_adoption {
                self.update_title(cx);
            }
        }
        if finished_adoption {
            self.commit(index, cx);
            self.checkpoint();
            return;
        }
        self.reschedule(cx);
        if title_changed || zoom_changed {
            self.checkpoint();
        }
        if title_changed || zoom_changed || changed {
            cx.invalidate();
        }
    }

    fn hide_failed_document(&mut self, cx: &mut Cx<Self>) {
        self.clear_surface(cx);
        self.dismiss_prompt(cx);
        if self.finding {
            self.perform("end-find", cx);
        }
    }

    fn commit(&mut self, index: usize, cx: &mut Cx<Self>) {
        let tab = &mut self.tabs[index];
        if matches!(tab.error, Some(PageError::Gpu)) {
            // A child may commit after we showed the error. Only fill
            // its placeholder with a web address that Reload can open.
            if tab.committed.is_empty()
                && tab.pending_url.as_deref() == Some("about:blank")
                && !tab.state.crashed
                && let Some(url) = session::address(&tab.state.url)
            {
                tab.pending_url = Some(url.into());
                if index == self.selected && !self.editing {
                    self.sync_address(cx);
                }
                cx.invalidate();
            }
            self.update_title(cx);
            self.reschedule(cx);
            return;
        }
        if index == self.selected {
            if self.preview.is_some() {
                self.show_panel(None, cx);
            }
            self.cancel_upload(cx);
            self.dismiss_prompt(cx);
            self.cancel_input(cx);
        }
        if self.tabs[index].generation != 0 {
            // The Hub checks device grants against each document. A late revoke here could stop its successor.
            self.tabs[index].stop_display(&self.profile);
        }
        let current = &mut self.tabs[index];
        current.generation += 1;
        current.icon = None;
        current.committed = current.state.url.clone();
        if current.state.error_document || current.committed.starts_with("file:") && current.state.title.is_empty() {
            current.record.title.clear();
        }
        current.adopting_view = None;
        current.sync_inspector_reload();
        current.login.navigate(&current.origin(), current.generation, cx);
        current.pending_url = None;
        current.draft = false;
        current.blocked = None;
        current.awaiting.clear();
        current.hung = false;
        if index == self.selected {
            if current.failed_document() {
                self.hide_failed_document(cx);
            }
            if !self.editing {
                self.sync_address(cx);
            }
            self.sync_protection(cx);
            self.watch_input(cx);
            self.status.clear();
        }
        self.update_title(cx);
        self.reschedule(cx);
        cx.invalidate();
    }

    // Hold this view until the person chooses Reload. Reload creates a
    // fresh view since Ladybird can retain a failed view's bitmap mode.
    // Other tabs and their downloads keep their existing engine run.
    pub(super) fn gpu_failed(&mut self, i: usize, cx: &mut Cx<Self>) {
        if self.tabs[i].error.is_some() {
            return;
        }
        if self.selected == i {
            // Hiding the tab also resets visible_frame. Release the
            // current Stage buffer while we still know it is attached.
            self.clear_surface(cx);
        }
        let tab = &mut self.tabs[i];
        tab.stop_display(&self.profile);
        tab.visibility(&self.profile, false);
        tab.hung = false;
        tab.awaiting.clear();
        tab.state.loading = false;
        tab.transition = None;
        tab.last_frame = None;
        tab.error = Some(PageError::Gpu);
        tab.sync_inspector_reload();
        if self.selected == i {
            self.cancel_upload(cx);
            self.dismiss_prompt(cx);
            self.watch_input(cx);
        }
        self.reschedule(cx);
        cx.invalidate();
    }

    pub fn event(&mut self, run: u64, event: Event, cx: &mut Cx<Self>) {
        let Event { id, view, change } = event;
        let Some(id) = id else { return self.global(run, change, cx) };
        let Some(i) = self.tabs.iter().position(|tab| tab.id == id && tab.on(run)) else {
            if let Change::PipOpen { player, .. } = change {
                let _ = self.profile.send(run, Some(id), player, next_id(), Action::PipEnd { keep_playing: true });
            }
            if let Change::Related { token, .. } = change {
                let _ = self.profile.send(run, None, 0, next_id(), Action::ForgetRelated { token });
            }
            return;
        };
        if view != 0 {
            if self.tabs[i].view != 0 && self.tabs[i].view != view {
                return;
            }
            self.tabs[i].view = view;
        }
        let active = self.selected == i;
        match change {
            Change::Related { .. } | Change::AppOpenUrlInNewTab { .. } => return self.global(run, change, cx),
            Change::ViewDocumentCount { request, count } => return self.count_documents(id, request, count, cx),
            Change::FocusFromNotification if !self.profile.private && !self.profile.agent && !crate::capture::locked() && !crate::preferences::blocked("notifications") && self.prompt.is_none() => {
                self.select(i, cx);
                self.show_panel(None, cx);
                cx.activate_window();
            }
            Change::State(state) => return self.state(i, state, cx),
            Change::Favicon { width, height, premultiplied, pixels } => {
                self.tabs[i].icon = crate::favicon::Favicon::read(width, height, premultiplied, pixels);
                cx.invalidate();
                return;
            }
            Change::PipOpen { player, width, height } => self.pop_out(i, player, width, height, cx),
            Change::History { entries, at } => {
                let tab = &mut self.tabs[i];
                tab.record.set_history(entries, at);
                self.checkpoint();
                self.reschedule(cx);
                return;
            }
            Change::Context { editable, selected, link, media, guesses, .. } if active && self.showing_page() && cx.is_window_active() => {
                self.page_menu(editable, selected, link, media, guesses, cx);
            }
            Change::ViewAskPasswords { .. }
            | Change::ViewRequestPasskeyChoice { .. }
            | Change::ViewRequestPin { .. }
            | Change::SecurityKey { .. }
            | Change::ViewUpdatePhonePrompt { .. }
            | Change::ViewShowPasskeyMessage { .. }
            | Change::ViewDismissPasskeyPrompt => {
                return self.passkey_event(i, change, cx);
            }
            Change::FilePicker { request, origin, multiple, accepts, directory } => {
                use crate::upload::Picker;
                let picker = if directory {
                    Picker::Folder
                } else if multiple {
                    Picker::Multiple
                } else {
                    Picker::Single
                };
                return self.choose_files(i, request, origin, picker, accepts, cx);
            }
            Change::FilePickerClosed { request } => return self.picker_closed(id, request, cx),
            Change::FileUploadFailed { document, issue } if active && self.tabs[i].state.document_serial == document => {
                self.status = match issue.as_str() {
                    "space" => tr("Browser needs more disk space to prepare these files."),
                    "name" => tr("This folder is too large or has unsupported file names."),
                    _ => tr("Browser couldn’t open the selected files."),
                }
                .into();
                cx.invalidate();
            }
            Change::ViewOfferLogin { origin, username, password } if active => {
                return self.offer_login(origin, username, password, cx);
            }
            Change::ViewLoginFilled { ticket, accepted } if active => return self.filled_field(ticket, accepted, cx),
            Change::ViewOtpImage { request, origin, image } if active => return self.otp_image(request, origin, image, cx),
            Change::ViewLoginField { ticket, origin, purpose, field_key } => {
                return self.field_focus(i, crate::passwords::Field::new(ticket, origin, purpose, field_key), cx);
            }
            Change::ViewVisitedPage { url, title } if crate::preferences::options().visits => {
                if let (Some(store), Some(url)) = (&self.profile.store, SavedUrl::new(&url)) {
                    store.edit(Edit::Visit { url, title: title.unwrap_or_default() });
                }
                return;
            }
            Change::ViewVisitedPageTitleChange { url, title } if crate::preferences::options().visits => {
                if let (Some(store), Some(url)) = (&self.profile.store, SavedUrl::new(&url)) {
                    store.edit(Edit::Title { url, title });
                }
                return;
            }
            Change::ViewFullscreenWindow => return self.enter_fullscreen(id, cx),
            Change::ViewExitFullscreenWindow => {
                self.exit_fullscreen(Some(id), cx);
                return;
            }
            Change::ViewLoadStart if !matches!(self.tabs[i].error, Some(PageError::Gpu)) => {
                if active {
                    self.close_suggestions(cx);
                    self.cancel_conditional(cx);
                    self.tab_mut().login.forget_field();
                    self.exit_fullscreen(None, cx);
                    self.cancel_upload(cx);
                    self.dismiss_prompt(cx);
                }
                self.tabs[i].state.loading = true;
            }
            Change::ViewTopLevelNavigationCommit => return self.commit(i, cx),
            Change::ViewLoadFinish { url } => {
                self.profile.ask(Action::Processes);
                self.tabs[i].state.loading = false;
                if self.tabs[i].committed.is_empty() && url != "about:blank" {
                    self.tabs[i].state.url = url;
                    self.commit(i, cx);
                }
                if active {
                    self.check_login(false, cx);
                    self.scan_after_action(true, cx);
                }
                self.checkpoint();
            }
            Change::ViewLinkHover { url } if active && self.showing_page() => self.page.link = Some(session::clean_title(&url)),
            Change::ViewLinkUnhover if active => self.page.link = None,
            Change::ViewReleaseInput { input_id } | Change::ViewFinishHandlingMouseEvent { input_id } | Change::ViewFinishHandlingKeyEvent { input_id } => {
                // The hub can finish and then release the same input.
                // Neither reply acknowledges a later key in the batch.
                let tab = &mut self.tabs[i];
                if let Ok(index) = tab.awaiting.binary_search_by_key(&input_id, |&(request, _)| request) {
                    tab.awaiting.remove(index);
                    if index != 0 {
                        return;
                    }
                } else if tab.awaiting.front().is_some_and(|&(id, _)| id == 0) {
                    tab.awaiting.pop_front();
                } else {
                    return;
                }
                if tab.hung {
                    tab.hung = false;
                    if active {
                        self.resume_document(cx);
                    }
                }
                if active {
                    self.watch_input(cx);
                }
                return;
            }
            Change::ViewSiteDataCleared { origin, success } if active && origin == self.tab().origin() => {
                self.status = if success { tr("Browser cleared this site’s data.") } else { tr("Browser couldn’t clear all site data.") }.into();
                cx.invalidate();
            }
            Change::ViewRequestDisplay { ticket, origin } => {
                if active && self.showing_page() && cx.is_window_active() && self.may_share(&origin) {
                    self.ask(Question::Display(ticket, origin), cx);
                } else {
                    let _ = self.tabs[i].post(&self.profile, ticket, Action::StopDisplay);
                }
            }
            Change::ViewDisplayState { ticket, sharing, window } => {
                if active && self.prompt.as_ref().is_some_and(|p| matches!(p.question, Question::Display(t, _) if t == ticket)) {
                    self.dismiss_prompt(cx);
                }
                let tab = &mut self.tabs[i];
                if tab.capture.display.as_ref().is_some_and(|s| s.ticket == ticket) {
                    if !sharing {
                        tab.capture.display = None;
                        tab.capture.publish(tab.id, &tab.state);
                    } else if tab.capture.display.as_ref().and_then(|s| s.window) != Some(window) {
                        tab.stop_display(&self.profile);
                    }
                } else if sharing {
                    let _ = tab.post(&self.profile, ticket, Action::StopDisplay);
                }
            }
            Change::ViewReadClipboard { answer_id, origin } => {
                if active && !crate::preferences::options().blocks.clipboard && self.showing_page() && cx.is_window_active() && !crate::capture::locked() && !self.tab().origin().is_empty() {
                    if origin.is_empty() {
                        self.paste(answer_id, cx);
                    } else {
                        let frame = (origin != self.tab().origin()).then_some(origin);
                        self.ask(Question::Clipboard(answer_id, frame), cx);
                    }
                } else {
                    let _ = self.tabs[i].post(&self.profile, answer_id, Action::Clipboard { text: String::new() });
                }
            }
            Change::ViewWriteClipboard { text } | Change::ViewSelectedText { text: Some(text), .. }
                if active && !self.tab().state.sensitive && !crate::preferences::options().blocks.clipboard && self.showing_page() && cx.is_window_active() && !crate::capture::locked() =>
            {
                clipboard::write(ClipboardItem::new_string(text));
            }
            Change::ViewFindInPage { current_match_index, total_match_count } if active && self.finding => {
                self.matches = total_match_count.map(|n| (current_match_index.saturating_add(1).min(n), n));
            }
            Change::ViewRequestBeforeUnload { answer_id, .. } => {
                if active {
                    self.before_unload(answer_id, cx);
                } else {
                    let _ = self.tabs[i].post(&self.profile, answer_id, Action::Answer { accepted: false });
                }
            }
            Change::ViewRequestExternalUrlConfirmation { answer_id } => {
                let _ = self.tabs[i].post(&self.profile, answer_id, Action::Answer { accepted: false });
            }
            Change::Permission { answer, name, origin, requester, subframe, devices, notice, synthetic } => {
                if active
                    && self.showing_page()
                    && self.prompt.is_none()
                    && !crate::capture::locked()
                    && cx.is_window_active()
                    && origin == self.tab().origin()
                    && !origin.is_empty()
                    && !crate::preferences::blocked(&name)
                    && (name != "notifications" || (!self.profile.private && !self.profile.agent))
                    && (notice || matches!(name.as_str(), "camera" | "microphone" | "geolocation" | "notifications"))
                {
                    let frame = (subframe || (!requester.is_empty() && requester != origin)).then_some(requester);
                    self.ask(Question::Permission { answer, name, origin, frame, devices, notice, synthetic }, cx);
                } else {
                    let _ = self.tabs[i].post(&self.profile, answer, Action::Permission { decision: Decision::Cancel, device: None });
                }
            }
            Change::ViewCancelPermissionPrompt { answer } if active => {
                if self.prompt.as_ref().is_some_and(|p| matches!(p.question, Question::Permission { answer: current, .. } if current == answer)) {
                    self.dismiss_prompt(cx);
                }
            }
            Change::ViewRequestPrint => {
                if active && self.showing_page() && cx.is_window_active() && !self.profile.agent {
                    self.open_print(cx);
                }
            }
            Change::ViewRequestAlert { message } => {
                if active && self.showing_page() {
                    self.ask(Question::Alert(message), cx);
                } else {
                    let _ = self.tabs[i].post(&self.profile, next_id(), Action::AlertClosed);
                }
            }
            Change::ViewRequestConfirm { message } => {
                if active && self.showing_page() {
                    self.ask(Question::Confirm(message), cx);
                } else {
                    let _ = self.tabs[i].post(&self.profile, next_id(), Action::ConfirmClosed { accepted: false });
                }
            }
            Change::ViewRequestPrompt { message, default_value } => {
                if active && self.showing_page() {
                    self.ask(Question::Prompt(message, default_value), cx);
                } else {
                    let _ = self.tabs[i].post(&self.profile, next_id(), Action::PromptClosed { response: None });
                }
            }
            Change::ViewActivateTab => self.select(i, cx),
            Change::ViewClose => self.remove(i, false, cx),
            Change::ViewShowForClose { request_id } => self.show_for_close(i, request_id, cx),
            Change::ViewClosePreflightFinished { request_id, may_close } => self.checked_close(i, request_id, may_close, cx),
            Change::ViewDiscard => {
                let tab = &mut self.tabs[i];
                if tab.protect().is_some() {
                    let _ = tab.post(&self.profile, next_id(), Action::DeclineDiscard);
                } else {
                    tab.change_life(&self.profile, true);
                }
            }
            Change::Lifecycle { request, sleeping, discard, blockers } => {
                let tab = &mut self.tabs[i];
                if request == 0 {
                    if tab.hidden.is_none() {
                        return;
                    }
                    if blockers == 0 && tab.life == Life::Sleeping {
                        tab.life = Life::Throttled;
                        tab.hidden = Some(std::time::Instant::now());
                    } else if tab.blocked.is_some() && tab.blocked == Blocker::pending(blockers) {
                        tab.blocked = None;
                    } else {
                        return;
                    }
                    self.reschedule(cx);
                    cx.invalidate();
                    return;
                }
                if tab.transition != Some(request) {
                    return;
                }
                tab.transition = None;
                if discard && tab.hidden.is_some() && blockers == 0 {
                    tab.retire(&self.profile);
                    tab.life = Life::Discarded;
                } else if sleeping && tab.hidden.is_some() && blockers == 0 {
                    tab.life = Life::Sleeping;
                } else if blockers & (1 << 13) != 0 {
                    tab.draft = true;
                } else {
                    tab.blocked = Blocker::pending(blockers).or(Some(Blocker::Busy));
                }
            }
            Change::Fallback => return self.gpu_failed(i, cx),
            Change::Clear if active => self.clear_surface(cx),
            Change::Error { message } if !matches!(self.tabs[i].error, Some(PageError::Gpu)) => {
                let tab = &mut self.tabs[i];
                tab.error = Some(crate::tabs::PageError::Failed(message));
                tab.sync_inspector_reload();
                if active {
                    self.clear_surface(cx);
                }
            }
            Change::ViewWebContentCrashed => {
                self.tabs[i].stop_display(&self.profile);
                let tab = &mut self.tabs[i];
                tab.hung = false;
                tab.error.get_or_insert_with(|| crate::tabs::PageError::Failed(tr("The process showing this page stopped.").into()));
                tab.sync_inspector_reload();
                tab.awaiting.clear();
                if active {
                    self.cancel_upload(cx);
                    self.clear_surface(cx);
                    self.dismiss_prompt(cx);
                    self.watch_input(cx);
                }
                if let Some(request) = self.checking_close(i) {
                    self.checked_close(i, request, true, cx);
                }
            }
            _ => return,
        }
        self.reschedule(cx);
        cx.invalidate();
    }
}

impl crate::Page {
    fn caret(&self, cx: &mut Cx<Browser>, x: i32, y: i32, w: i32, h: i32) {
        let Some(viewport) = self.viewport else { return };
        let to_points = |v: i32| px(v as f32 / viewport.scale as f32);
        let origin = self.origin() + point(to_points(x), to_points(y));
        cx.set_ime_position(Bounds::new(origin, size(to_points(w.max(1)), to_points(h.max(1)))));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::window_test;

    #[test]
    fn a_view_losing_its_gpu_buffer_keeps_the_address_and_offers_reload() {
        let Some(opened) = window_test::open("events::tests::a_view_losing_its_gpu_buffer_keeps_the_address_and_offers_reload") else { return };
        opened.commit("https://example.org/ridge", "Ridge");
        opened.with(|browser, cx| {
            let id = Some(browser.tab().id);
            browser.event(3, Event { id, view: 7, change: Change::Fallback }, cx);
            assert!(!browser.showing_page());
            assert!(matches!(browser.tab().reload_command(false), Some(Action::Navigate { url }) if url == "https://example.org/ridge"));
        });
        let nodes = olo_kit::lint::drawn(&opened.window, |cx| olo_kit::agent::tree(cx).nodes);
        assert!(nodes.iter().any(|node| node.name.as_deref().is_some_and(|name| name.contains("GPU"))));
        assert!(nodes.iter().any(|node| node.name.as_deref() == Some("Reload") && node.enabled));
        opened.close();
    }

    #[test]
    fn a_child_can_reload_its_own_address_after_the_gpu_stops_during_adoption() {
        let Some(opened) = window_test::open("events::tests::a_child_can_reload_its_own_address_after_the_gpu_stops_during_adoption") else { return };
        const CHILD: &str = "https://example.org/north-fork";
        opened.commit("https://example.org/guide", "Guide");
        for loading in [false, true] {
            opened.with(move |browser, cx| {
                let run = 3;
                browser.event(run, Event { id: None, view: 0, change: Change::Related { token: next_id(), active: true, window: false, url: None } }, cx);
                // The adapter has accepted Open but has yet to send the child's state.
                let tab = browser.tab_mut();
                (tab.requested, tab.run, tab.related) = (true, run, None);
                let id = Some(tab.id);
                let view = next_id();
                browser.event(run, Event { id, view, change: Change::Fallback }, cx);
                let state = PageState { url: CHILD.into(), title: "North fork".into(), loading, document_space: 1, document_serial: 2, ..PageState::default() };
                browser.event(run, Event { id, view, change: Change::State(state) }, cx);
                if loading {
                    browser.event(run, Event { id, view, change: Change::ViewTopLevelNavigationCommit }, cx);
                }
            });
            let (caption, nodes) = olo_kit::lint::drawn(&opened.window, |cx| (cx.window_title().to_string(), olo_kit::agent::tree(cx).nodes));
            assert_eq!(caption, "North fork · Browser");
            assert!(nodes.iter().any(|n| n.name.as_deref() == Some("Address") && n.value.as_deref() == Some(CHILD)));
            opened.with(|browser, cx| {
                let (id, view) = (Some(browser.tab().id), browser.tab().view);
                let stale = PageState { url: "https://example.org/old".into(), loading: true, crashed: true, ..PageState::default() };
                for change in [Change::Error { message: "Late failure".into() }, Change::State(stale), Change::ViewTopLevelNavigationCommit] {
                    browser.event(3, Event { id, view, change }, cx);
                }
            });
            let nodes = olo_kit::lint::drawn(&opened.window, |cx| olo_kit::agent::tree(cx).nodes);
            assert!(nodes.iter().any(|node| node.name.as_deref().is_some_and(|name| name.contains("GPU"))));
            assert!(nodes.iter().any(|node| node.name.as_deref() == Some("Reload") && node.enabled));
            assert!(!nodes.iter().any(|node| node.name.as_deref() == Some("Stop") && node.enabled));
            opened.with(|browser, cx| {
                let id = browser.tab().id;
                browser.perform("reload", cx);
                assert_ne!(id, browser.tab().id);
                assert_eq!(browser.tab().url(), CHILD);
            });
        }
        opened.close();
    }

    #[test]
    fn a_restart_keeps_the_failed_child_and_the_fresh_view_apart() {
        let Some(opened) = window_test::open("events::tests::a_restart_keeps_the_failed_child_and_the_fresh_view_apart") else { return };
        opened.commit("https://example.org/guide", "Guide");
        opened.with(|browser, cx| {
            let run = 3;
            // The first view's compositor stopped. The window handles the
            // broadcast after another Open on the same run restarted it.
            *browser.profile.gpu_stop.lock().unwrap() = crate::profile::GpuStop { run, before: next_id(), last_child: 5 };
            for (token, address) in [(5, "https://example.org/trail"), (6, "https://example.org/lake")] {
                browser.event(run, Event { id: None, view: 0, change: Change::Related { token, active: true, window: false, url: None } }, cx);
                let tab = browser.tab_mut();
                (tab.requested, tab.run, tab.related, tab.open_request) = (true, run, None, next_id());
                let id = Some(tab.id);
                let view = next_id();
                let previous = PageState { url: "https://example.org/old".into(), ..PageState::default() };
                browser.event(run - 1, Event { id, view, change: Change::State(previous) }, cx);
                let state = PageState { url: address.into(), document_space: 1, document_serial: token, ..PageState::default() };
                browser.event(run, Event { id, view, change: Change::State(state) }, cx);
            }
            olo_kit::View::message(browser, Msg::GpuStopped(run), cx);
            assert!(browser.showing_page());
            assert_eq!(browser.tab().url(), "https://example.org/lake");
            assert!(matches!(browser.tab().reload_command(false), Some(Action::Reload { .. })));
            for (index, url) in [(0, "https://example.org/guide"), (1, "https://example.org/trail")] {
                browser.select(index, cx);
                assert!(!browser.showing_page());
                assert!(matches!(browser.tab().reload_command(false), Some(Action::Navigate { url: address }) if address == url));
            }
        });
        opened.close();
    }

    #[test]
    fn downloads_puts_away_the_link_preview_even_if_the_page_replies_late() {
        const LINK: &str = "https://example.org/next";
        let Some(opened) = window_test::open("events::tests::downloads_puts_away_the_link_preview_even_if_the_page_replies_late") else { return };
        opened.commit("https://example.org/", "Ridge");
        let hover = || {
            opened.with(|browser, cx| {
                let event = Event { id: Some(browser.tab().id), view: 7, change: Change::ViewLinkHover { url: LINK.into() } };
                browser.event(3, event, cx);
            })
        };
        let preview = || olo_kit::lint::drawn(&opened.window, |cx| olo_kit::review::drawn_lines(cx).iter().any(|(text, ..)| text == LINK));
        hover();
        assert!(preview());
        opened.with(|browser, cx| {
            browser.perform("downloads", cx);
        });
        let covering = preview();
        hover();
        let late = preview();
        opened.with(|browser, cx| {
            browser.perform("dismiss", cx);
        });
        let back = preview();
        opened.close();
        assert!(!covering && !late && !back, "covered {covering}, late {late}, back on the page {back}");
    }

    #[test]
    fn a_finished_related_view_can_reload_and_go_back_on_adoption() {
        let Some(opened) = window_test::open("events::tests::a_finished_related_view_can_reload_and_go_back_on_adoption") else { return };
        const ADDRESS: &str = "http://127.0.0.1:12345/child";
        let snapshots = opened.with(|browser, cx| {
            let mut seen = Vec::new();
            for (prepared, url, loading, replay) in
                [(Some(ADDRESS.to_owned()), ADDRESS, false, false), (None, "about:blank", false, false), (None, ADDRESS, true, false), (None, ADDRESS, false, false), (None, ADDRESS, true, true)]
            {
                let run = 3;
                browser.event(run, Event { id: None, view: 0, change: Change::Related { token: next_id(), active: false, window: false, url: prepared } }, cx);
                let tab = &mut browser.tabs[browser.selected + 1];
                // The engine would have accepted Open before the state arrived.
                tab.requested = true;
                tab.run = run;
                tab.related = None;
                let id = tab.id;
                let state = PageState { url: url.into(), loading, back: true, forward: true, document_space: 1, document_serial: 2, ..PageState::default() };
                let view = next_id();
                browser.event(run, Event { id: Some(id), view, change: Change::State(state) }, cx);
                if replay {
                    // The child is still waiting for an image. Its top-level
                    // commit reached the adapter before it had a tab.
                    browser.event(run, Event { id: Some(id), view, change: Change::ViewTopLevelNavigationCommit }, cx);
                }
                let tab = &browser.tabs[browser.selected + 1];
                seen.push((
                    tab.committed.clone(),
                    tab.pending_url.clone(),
                    [tab.can_reload(), tab.can_reload_live(), tab.can_go_back(), tab.can_go_forward()],
                    [false, true].map(|bypass| matches!(tab.reload_command(bypass), Some(Action::Reload { bypass: actual }) if bypass == actual)),
                ));
            }
            seen
        });
        opened.close();

        for (committed, _, controls, reloads) in &snapshots[..3] {
            assert!(committed.is_empty());
            assert_eq!(*controls, [false; 4]);
            assert_eq!(*reloads, [false; 2]);
        }
        for (committed, pending, controls, reloads) in &snapshots[3..] {
            assert_eq!(committed, ADDRESS);
            assert_eq!(*pending, None);
            assert_eq!(*controls, [true; 4]);
            assert_eq!(*reloads, [true; 2]);
        }
    }

    /// The engine can stop after a page asks for a window and before the
    /// window opens. Browser then opens the address itself, and the engine
    /// takes that as the person's own choice.
    #[test]
    fn a_page_cannot_name_a_local_file_for_browser_to_open() {
        let Some(opened) = window_test::open("events::tests::a_page_cannot_name_a_local_file_for_browser_to_open") else { return };
        let addresses = opened.with(|browser, cx| {
            ["file:///srv/notes.html", "data:text/html,x", "https://example.org/notes.html"].map(|url| {
                browser.event(3, Event { id: None, view: 0, change: Change::Related { token: next_id(), active: true, window: false, url: Some(url.into()) } }, cx);
                browser.tab().url().to_owned()
            })
        });
        opened.close();
        assert_eq!(addresses, ["about:blank", "about:blank", "https://example.org/notes.html"]);
    }
}

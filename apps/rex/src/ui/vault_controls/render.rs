use super::*;

impl Surface {
    pub(in crate::ui) fn menu(&self, cx: &WindowCx) -> Menu {
        let vault = self.pane.read(cx);
        let mut menu = Menu::new("Vault");
        let selection = vault.more_selection().next();
        for (index, action) in vault.menu_actions().into_iter().enumerate() {
            if index != 0 && (selection == Some(action) || action == Tool::Dismiss) {
                menu = menu.separator();
            }
            menu = vault.menu_item(menu, action, format!("vault-tool-{action:?}"));
        }
        menu
    }

    pub(in crate::ui) fn command(&self, command: &str, cx: &mut WindowCx) -> bool {
        self.pane.update(cx, |v, cx| {
            if agent::invoking() || !v.permitted() || !cx.is_window_shown() {
                return false;
            }
            let Some(action) = v.menu_actions().into_iter().find(|t| command == format!("vault-tool-{t:?}")) else { return false };
            if !v.enabled(action) {
                return false;
            }
            v.invoke(action, cx);
            true
        })
    }
}

impl Vault {
    fn title(&self) -> &'static str {
        if self.page == Page::Entries && !self.layout.rex && self.layout.pages.is_empty() { "Secrets Vault" } else { self.page.title() }
    }

    fn label(&self, action: Tool) -> &'static str {
        match action {
            Tool::New => "New Secret…",
            Tool::Passwords => "Add from Passwords…",
            Tool::Share => "Share…",
            Tool::Access => "Access…",
            Tool::ReviewAccess => "Review Access…",
            Tool::Edit => "Edit…",
            Tool::Revoke => "Revoke…",
            Tool::Delete => "Delete…",
            Tool::History => "History",
            Tool::Hosts => "Host Sync",
            Tool::Sync if self.status.error == Some(Failure::Keyring) => "Try Again",
            Tool::Sync => "Sync Now",
            Tool::Pause => "Pause Access…",
            Tool::Resume => "Resume Access…",
            Tool::SelectAll => "Select All",
            Tool::SelectNone => "Select None",
            Tool::Invert => "Invert Selection",
            Tool::Stop => "Stop",
            Tool::Dismiss if self.page == Page::Entries => "Close",
            Tool::Dismiss if self.parent.is_some() => "Cancel",
            Tool::Dismiss => "Done",
            Tool::Accept => match self.page {
                Page::Passwords if self.status.link_allowed => "Link Selected",
                Page::Passwords => "Add Selected…",
                Page::Target if self.lifetime.is_none() => "Lifetime",
                Page::Target => "Review…",
                _ => "Next",
            },
        }
    }

    fn caption(&self, action: Tool) -> olo_kit::SharedString {
        if action == Tool::Edit {
            let count = self.selected().filter(|row| row.custom).count();
            if count > 0 && count != self.list.state().selected.len() {
                return words::count(count as u64, "Edit {n} Custom Entry…", "Edit {n} Custom Entries…").into();
            }
        }
        self.label(action).into()
    }

    fn menu_item(&self, menu: Menu, action: Tool, command: String) -> Menu {
        use Tool::*;
        let menu = menu.item(self.caption(action), command).enabled(self.enabled(action));
        menu.keys(match action {
            New => "Ctrl+N",
            Passwords | Pause => "Ctrl+P",
            Share => "Ctrl+S",
            Access => "Ctrl+G",
            ReviewAccess => "Ctrl+Shift+R",
            Edit => "Ctrl+E",
            Revoke | Resume => "Ctrl+R",
            Delete => "Delete",
            History => "Ctrl+L",
            Hosts => "Ctrl+H",
            Sync => "F5",
            SelectAll => "Ctrl+A",
            SelectNone => "Ctrl+Shift+A",
            Invert => "Ctrl+I",
            Accept => "Enter",
            Dismiss | Stop => "Esc",
        })
    }

    // A selection command promoted to the entry toolbar can still
    // overflow into More. The other pages keep their usual commands.
    fn more_selection(&self) -> impl Iterator<Item = Tool> + '_ {
        [Tool::SelectAll, Tool::SelectNone, Tool::Invert].into_iter().filter(move |tool| self.multiple() && (self.page != Page::Entries || !self.layout.tools.contains(tool)))
    }

    fn menu_actions(&self) -> Vec<Tool> {
        let mut actions = self.actions();
        actions.extend(self.more_selection());
        actions.push(Tool::Dismiss);
        actions
    }

    pub(super) fn button(&self, action: Tool, cx: &Cx<Self>) -> Button {
        Button::new(self.caption(action)).min_width(0.).enabled(self.enabled(action)).on_click(cx.listener(move |v, _: &ClickEvent, cx| v.invoke(action, cx)))
    }

    fn popup(&self, at: Point<Pixels>, skip: usize, cx: &mut Cx<Self>) {
        if !self.permitted() || agent::invoking() || self.question.is_some() || self.dialog.is_some() {
            return;
        }
        let mut menu = Menu::new(self.title());
        let all = if skip == 0 { self.actions() } else { self.toolbar_actions() };
        let mut actions = all.into_iter().skip(skip).collect::<Vec<_>>();
        let split = actions.len();
        actions.extend(self.more_selection());
        for (index, action) in actions.iter().enumerate() {
            if index == split && split > 0 {
                menu = menu.separator();
            }
            menu = self.menu_item(menu, *action, format!("vault-{index}"));
        }
        let owner = cx.view_ref();
        let selected = self.list.selected_rows();
        let generation = self.generation;
        menu::context_menu(cx, menu, at, move |cmd, cx| {
            let Some(&action) = cmd.strip_prefix("vault-").and_then(|v| v.parse::<usize>().ok()).and_then(|i| actions.get(i)) else { return };
            let selected = selected.clone();
            owner.update(cx, move |v, cx| {
                if v.generation == generation && selected == v.list.selected_rows() {
                    v.invoke(action, cx);
                }
            });
        });
    }

    fn toolbar(&self, width: f32, cx: &Cx<Self>) -> Element {
        let mut row = div().flex().items_center().gap(px(m::SPACING)).flex_shrink_0().min_w_0();
        let label = if self.page == Page::History { olo_kit::SharedString::new(words::tr_keyed("List selection", "Selection")) } else { "More".into() };
        let more = Button::new(label).menu().min_width(0.);
        let actions = self.toolbar_actions();
        let selection_in_more = self.more_selection().next().is_some();
        let mut room = width;
        if self.page == Page::Access && !self.entries.is_empty() {
            let filter = widgets::MenuField::new("vault-grants", vec!["All Entries".into(), "Selected Entries".into()], usize::from(self.selected_only))
                .name("Show")
                .enabled(self.can_navigate())
                .on_change(cx.listener(|v, &i: &usize, cx| v.show_access(i == 1, cx)));
            room -= filter.natural_width() + m::SPACING;
            row = row.child(filter);
        }
        let mut count = 0;
        for (i, &action) in actions.iter().enumerate() {
            let button = self.button(action, cx);
            let reserve = if i + 1 < actions.len() || selection_in_more { more.natural_width() + m::SPACING } else { 0. };
            if button.natural_width() + reserve > room {
                break;
            }
            room -= button.natural_width() + m::SPACING;
            row = row.child(button);
            count += 1;
        }
        if count != actions.len() || selection_in_more {
            row = row.child(more.max_width(room.max(1.)).on_click(cx.listener(move |v, event: &ClickEvent, cx| v.popup(event.position(), count, cx))));
        }
        row
    }

    pub(super) fn status_line(&self) -> String {
        if self.job.is_some() || self.status.busy || !self.status.ready && matches!(self.page, Page::Hosts | Page::Entries) {
            return match self.page {
                Page::Passwords if self.entries.is_empty() => tr!("Loading Passwords…"),
                Page::Passwords if self.status.link_allowed => tr!("Linking selected fields…"),
                Page::Passwords => tr!("Waiting for approval in Passwords…"),
                _ => tr!("Updating the vault…"),
            }
            .to_owned();
        }
        let n = self.list.state().selected.len();
        if self.page == Page::Hosts
            && n == 1
            && let Some(Key::Host(id)) = self.selected().next().map(|r| &r.key)
            && let Some(host) = self.status.hosts.iter().find(|h| h.id == *id)
        {
            match host.state {
                Delivery::Untrusted => return tr!("Check the SSH account and saved address. Reconnect the original server to sync.").to_owned(),
                Delivery::Failed => return tr!("Check the host helper and use the OTalk profile that first synced this host.").to_owned(),
                _ if host.recovering && !host.pending => return tr!("The host had a different copy. Review the grants before you resume access.").to_owned(),
                _ => {}
            }
        }
        match self.page {
            Page::Target if n == 0 => tr!("Select one session or a group. You’ll review access before sharing.").to_owned(),
            Page::Hosts if n == 0 => words::count(self.rows.len() as u64, "{n} host", "{n} hosts"),
            Page::History if n == 0 => words::count(self.rows.len() as u64, "{n} change", "{n} changes"),
            Page::Access if n == 0 => words::count(self.rows.len() as u64, "{n} grant", "{n} grants"),
            Page::Passwords if n == 0 && self.status.link_allowed => tr!("You’ve allowed links from Passwords. Review Access lets you change this.").to_owned(),
            Page::Passwords if n == 0 => tr!("Choose items here, then approve the selection in Passwords.").to_owned(),
            Page::Entries if n == 0 && self.layout.rex && self.status.hosts.iter().any(|h| h.pending) => tr!("Some hosts still need to sync. Check Host Sync.").to_owned(),
            Page::Entries if n == 0 && self.layout.rex && self.status.hosts.iter().any(|h| h.recovering) => tr!("Rex paused access after a restore. Open Host Sync to review it.").to_owned(),
            Page::Entries if n == 0 && self.status.source == SourceState::Locked => tr!("Unlock Passwords to update linked entries.").to_owned(),
            Page::Entries if n == 0 && self.status.source == SourceState::Unavailable => tr!("Open Olo Passwords to update linked entries.").to_owned(),
            Page::Entries if n == 0 && self.layout.rex => {
                let synced = self.status.hosts.iter().filter(|h| h.state == Delivery::Synced).count();
                tr!("Entries {} · Hosts synced {}", self.rows.len(), synced)
            }
            _ if n == 1 => self.selected().next().map(|r| r.cells.iter().filter(|s| !s.is_empty()).map(String::as_str).collect::<Vec<_>>().join(" · ")).unwrap_or_default(),
            _ => tr!("{} selected of {}", n, self.rows.len()),
        }
    }

    fn page_status(&self, room: f32, short: bool, cx: &Cx<Self>) -> Element {
        if self.page != Page::Hosts || !self.list.state().selected.is_empty() || self.error.is_some() || self.status.error.is_some() || !self.status.ready || self.status.busy || self.job.is_some() {
            return self.status(short);
        }
        let note = tr!("Protected hosts can restore grants for all sessions after a restart. In-memory hosts need one desktop connection. Grants for individual sessions end when Rex restarts.");
        let text = StringView::new(note).dim(true);
        if text.lines_at(room) <= 2 {
            return div().flex_shrink_0().min_w_0().child(text.lines(2));
        }
        let details = Button::new("Details…").enabled(self.can_navigate()).on_click(cx.listener(move |v, _: &ClickEvent, cx| {
            if !agent::invoking() && v.can_navigate() {
                let info = widgets::alert::open_protected_alert_over(cx.window_id(), "Host Sync", "info", note, &["OK"], |_| {});
                v.info = Some(info);
            }
        }));
        div().flex().items_center().flex_shrink_0().min_w_0().gap(px(m::SPACING)).child(div().flex_1().min_w_0().child(self.status(short))).child(details)
    }

    pub(super) fn status(&self, short: bool) -> Element {
        let error = self.error.or(self.status.error).map(Failure::caption);
        // Keep the next step visible when Host Sync or Passwords needs attention.
        let guidance = error.is_some() || self.page == Page::Hosts || self.layout.rex && self.page == Page::Entries && self.list.state().selected.is_empty();
        let lines = if short && !guidance {
            1
        } else if guidance {
            if short { 3 } else { 5 }
        } else {
            2
        };
        let text = match error {
            Some(text) => StringView::private_lines(text, lines).color(style::c(theme::palette().failure)),
            None => StringView::private_lines(self.status_line(), lines).dim(true),
        };
        div().flex_shrink_0().min_w_0().child(text)
    }

    fn columns(&self, width: f32) -> Vec<Column> {
        let titles = match self.page {
            Page::Entries if !self.layout.rex => ["Name", "", if self.layout.source { "Source" } else { "" }],
            Page::Entries => ["Name", "Access", if self.layout.source { "Source" } else { "" }],
            Page::Passwords => ["Name", "Vault", if self.layout.accounts { "Account" } else { "" }],
            Page::Target => ["Share with", "Scope", ""],
            Page::Access => ["Name", "Access", "Expires"],
            Page::Hosts => ["Host", "Sync", "Next expiration"],
            Page::History => ["Change", "When", if self.layout.rex { "Access" } else { "" }],
        };
        let mut columns = Vec::new();
        for (index, title) in titles.into_iter().enumerate() {
            if title.is_empty() || index == 2 && width < 505. || index == 1 && width < 260. {
                continue;
            }
            let title = match title {
                "Sync" => olo_kit::SharedString::new(words::tr_keyed("Sync status", "Sync")),
                "Change" => olo_kit::SharedString::new(words::tr_keyed("Type of change", "Change")),
                _ => title.into(),
            };
            columns.push(Column::new(title, 110.).no_sort().fits_title());
        }
        let available = width - 20.;
        let count = columns.len();
        let reserve = |column: &mut Column, label: &'static str| {
            let width = f32::from(style::text_width(label, style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL)));
            column.min_width = column.min_width.max((width + 2. * m::CELL_INSET).ceil() + 1.);
            column.width = column.width.max(column.min_width);
        };
        if self.page == Page::Target
            && let [target, scope] = columns.as_mut_slice()
        {
            // Keep the trusted scope intact beside a variable-length name.
            for label in [tr!("One session"), tr!("One host"), tr!("All hosts")] {
                reserve(scope, label);
            }
            scope.width = scope.width.max(0.32 * available);
            target.width = target.width.max(available - scope.width);
            return columns;
        }
        match (self.page, columns.as_mut_slice()) {
            (Page::Access, [_, _, expires]) => {
                reserve(expires, rows::no_expiration());
                reserve(expires, tr!("Session end"));
            }
            (Page::History, [change, ..]) if self.layout.rex => {
                for label in [tr!("Sharing requested"), tr!("Revocation requested"), tr!("Pause requested"), tr!("Resume requested")] {
                    reserve(change, label);
                }
            }
            _ => {}
        }
        for (index, column) in columns.iter_mut().enumerate() {
            let share = match (self.page, count) {
                (Page::Entries | Page::Hosts, 3) => [0.34, 0.46, 0.20][index],
                (Page::Access, 3) => [0.32, 0.46, 0.22][index],
                _ => 1. / count as f32,
            };
            column.width = column.width.max(share * available);
        }
        columns
    }

    fn empty(&self) -> &'static str {
        if self.filter.is_some() || self.job.is_some() || self.status.busy {
            return "Loading…";
        }
        match self.page {
            Page::Entries if self.status.items.is_empty() => "No secrets yet",
            Page::Passwords if self.status.passwords.as_ref().is_none_or(Vec::is_empty) => "No items available from Passwords",
            Page::Hosts if self.status.hosts.is_empty() => "No hosts",
            Page::Access => "No matching grants",
            Page::Target => "No matching sessions or hosts",
            Page::History if self.status.audit.is_empty() => "No changes yet",
            _ => "No matches",
        }
    }

    fn table(&self, width: f32, height: f32, cx: &Cx<Self>) -> Element {
        // A shorter list after a resize or a wrapped status must keep
        // the visible end of the selection within keyboard reach.
        if let Some(cursor) = self.list.state().cursor() {
            let last = self.rows.len().saturating_sub(1);
            let end_selected = self.list.at_end() && self.list.state().selected.contains(&last);
            self.list.keep_in_sight(if end_selected { last } else { cursor });
        }
        let columns = self.columns(width);
        let empty = self.empty();
        let prompt = self.rows.is_empty() && self.page == Page::Entries && self.status.items.is_empty() && self.status.error.is_none() && !self.status.busy && self.filter.is_none() && height >= 280.;
        let page = self.page;
        let generation = self.generation;
        let rows = ColumnListView::new(cx, format!("vault-list-{}", page as usize), &self.list, columns, self.rows.len(), |v: &Self, cell, g| {
            let Some(row) = v.rows.get(cell.row) else { return };
            let column = if v.page == Page::Entries && !v.layout.rex && cell.column == 1 { 2 } else { cell.column };
            let inset = px(m::CELL_INSET);
            style::label_secret_fit(
                g,
                cell.bounds.left() + inset,
                cell.bounds.center().y,
                style::Align::Left,
                row.cells[column].clone(),
                style::PLAIN_SIZE,
                style::ui_font(FontWeight::NORMAL),
                cell.text_color,
                cell.bounds.size.width - inset * 2.,
            );
        })
        .fit_columns()
        .empty_text(if prompt { "" } else { empty })
        .on_select(cx.listener(|_, _: &(), cx| cx.invalidate()))
        .on_context(cx.listener(move |v, &(_, point): &(usize, Point<Pixels>), cx| {
            if v.generation == generation {
                v.popup(point, 0, cx);
            }
        }))
        .on_context_past_rows(cx.listener(move |v, &point: &Point<Pixels>, cx| v.popup(point, 0, cx)))
        .on_open(cx.listener(move |v, _: &usize, cx| {
            if v.generation != generation {
                return;
            }
            let action = match v.page {
                Page::Entries if v.enabled(Tool::Edit) => Tool::Edit,
                Page::Entries => Tool::Access,
                _ => Tool::Accept,
            };
            v.invoke(action, cx);
        }));
        let mut body = div().relative().flex_1().min_w_0().min_h_0().child(rows);
        if prompt {
            let mut state = widgets::EmptyState::new("No secrets yet").icon("key").compact(height < 345.);
            if self.layout.tools.contains(&Tool::New) && self.layout.tools.contains(&Tool::Passwords) {
                state = state.detail("Create a secret or add items from Passwords.");
            }
            body = body.child(div().absolute().inset_0().pt(px(m::CONTROL_HEIGHT)).child(state));
        }
        body
    }

    fn can_search(&self) -> bool {
        self.layout.sections.contains(&VaultSection::Search)
    }

    fn key(&mut self, event: &KeyDownEvent, cx: &mut Cx<Self>) {
        let k = &event.keystroke;
        if k.composing || agent::invoking() {
            return;
        }
        let action = match (k.modifiers.control, k.key.to_ascii_lowercase().as_str()) {
            (false, "escape") if self.job.is_some() => Tool::Stop,
            (false, "escape") if self.parent.is_some() => Tool::Dismiss,
            (false, "escape") if self.query.is_focused(cx) && !self.query.read(cx).text().is_empty() => {
                self.query.update(cx, |q, cx| q.clear_secret(cx));
                self.rebuild(cx);
                cx.stop_propagation();
                return;
            }
            (false, "escape") => Tool::Dismiss,
            (true, "f") if self.can_search() => {
                self.query.focus(cx);
                cx.stop_propagation();
                return;
            }
            (true, "r") if k.modifiers.shift => Tool::ReviewAccess,
            (true, "s") if self.page == Page::Target => Tool::Accept,
            _ if self.query.is_focused(cx) || self.duration.is_focused(cx) => return,
            (true, "n") => Tool::New,
            (true, "a") if k.modifiers.shift => Tool::SelectNone,
            (true, "a") => Tool::SelectAll,
            (true, "i") => Tool::Invert,
            (true, "e") | (false, "f2") => Tool::Edit,
            (true, "s") => Tool::Share,
            (true, "r") if self.page == Page::Hosts => Tool::Resume,
            (true, "r") => Tool::Revoke,
            (true, "p") if self.page == Page::Hosts => Tool::Pause,
            (true, "p") => Tool::Passwords,
            (true, "g") => Tool::Access,
            (true, "h") => Tool::Hosts,
            (true, "l") => Tool::History,
            (false, "f5") => Tool::Sync,
            (false, "delete") if self.page == Page::Access => Tool::Revoke,
            (false, "delete") => Tool::Delete,
            (false, "menu") | (false, "f10") if k.key == "menu" || k.modifiers.shift => {
                self.popup(self.list.rows_bounds().center(), 0, cx);
                cx.stop_propagation();
                return;
            }
            _ => return,
        };
        self.invoke(action, cx);
        cx.stop_propagation();
    }

    fn dialog_body(&mut self, cx: &mut Cx<Self>) -> Element {
        let room = (f32::from(cx.viewport_size().width) - 2. * m::WINDOW_INSET).max(1.);
        let sharing = self.page == Page::Target;
        let title = if sharing { StringView::new("Who can use these entries?") } else { StringView::new(words::count(self.rows.len() as u64, "{n} entry", "{n} entries")) };
        let mut heading = div().flex().items_center().gap(px(m::SPACING)).child(div().flex_1().min_w_0().child(title.bold(true).lines(2)));
        if self.can_search() {
            heading = heading.child(TextControl::new(cx, &self.query).width((room * 0.38).min(225.)));
        }
        let rows = if sharing { 6 } else { 9 };
        let height = widgets::list_height(rows, m::LIST_ROW, true);
        let table = div().flex().flex_col().w_full().h(px(height)).flex_shrink_0().child(self.table(room, height, cx));
        let body = div().flex().flex_col().w_full().p(px(m::WINDOW_INSET)).gap(px(m::SPACING)).capture_key_down(cx.listener(Self::key)).child(heading).child(table);
        let (body, accept) = if sharing {
            (
                body.child(self.sharing_footer(room, cx)),
                Button::new("Review…")
                    .enabled(self.enabled(Tool::Accept) && self.lifetime.is_some_and(|choice| self.minutes(choice, cx).is_ok()))
                    .on_click(cx.listener(|v, _: &ClickEvent, cx| v.invoke(Tool::Accept, cx))),
            )
        } else {
            (body.child(self.status(false)), self.button(Tool::Accept, cx))
        };
        let cancel = Button::new("Cancel").enabled(self.question.is_none()).on_click(cx.listener(|v, _: &ClickEvent, cx| v.invoke(Tool::Dismiss, cx)));
        body.child(widgets::button_row().flex_wrap().child(cancel).child(accept))
    }

    pub(super) fn render(&mut self, cx: &mut Cx<Self>) -> Element {
        if !self.permitted() {
            return div();
        }
        let locale = language_and_clock();
        if self.locale != locale {
            self.locale = locale;
            if self.parent.is_some() {
                cx.set_window_title(words::of(self.title()));
            } else if self.layout.rex {
                cx.set_window_title(words::of("Secrets Vault"));
            }
            self.search_label(cx);
            self.duration.update(cx, |field, cx| field.set_name("Number", cx));
            self.rebuild(cx);
        }
        if self.parent.is_some() {
            return self.dialog_body(cx);
        }
        let (width, height) = self.bounds;
        let short = height < Page::MIN_TAB_HEIGHT;
        let mut root = div()
            .size_full()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .on_bounds_changed(cx.listener(|v, b: &Bounds<Pixels>, cx| {
                let next = (f32::from(b.size.width), f32::from(b.size.height));
                if v.bounds != next {
                    v.bounds = next;
                    cx.invalidate();
                }
            }))
            .capture_key_down(cx.listener(Self::key));
        let line = || div().flex().items_center().gap(px(m::SPACING)).flex_shrink_0().min_w_0();
        if self.status.locked {
            let reason = self.status.error.unwrap_or(Failure::Locked);
            root = root.p(px(m::WINDOW_INSET)).gap(px(m::SPACING));
            if reason == Failure::Keyring {
                root = root.child(line().flex_wrap().child(self.button(Tool::Sync, cx)).child(self.button(Tool::ReviewAccess, cx)));
            }
            return root.child(widgets::EmptyState::new(reason.caption()).icon("key").compact(short));
        }

        let pages = &self.layout.pages;
        let selected = pages.iter().position(|&page| page == self.page);
        let tabs = selected.filter(|_| pages.len() > 1).map(|i| {
            let labels = pages.iter().map(|p| p.title().into()).collect::<Vec<_>>();
            widgets::TabView::new("vault-pages", labels, i).enabled(self.can_navigate()).on_select(cx.listener(|v, &i: &usize, cx| v.navigate(i, cx)))
        });
        let inset = if tabs.is_some() || width <= 480. { m::SPACING } else { m::WINDOW_INSET };
        root = root.p(px(inset));
        let outer = (width - 2. * inset).max(130.);
        let full = tabs.as_ref().is_some_and(|t| Page::tabs_fit(width, height, t.whole_width()));
        let room = if full { outer - 2. * m::WINDOW_INSET } else { outer };
        let mut content = div().flex().flex_col().flex_1().min_h_0().min_w_0().gap(px(if short { m::TIGHT } else { m::SPACING }));
        let first_search = self.layout.sections.first() == Some(&VaultSection::Search);
        let hint = if !full && first_search { "Search" } else { self.page.search() };
        self.query.update(cx, |field, cx| field.set_hint(hint, cx));
        let mut inline = false;
        if !full {
            let mut heading = line();
            if tabs.is_some() {
                let labels = pages.iter().map(|p| p.title().into()).collect::<Vec<_>>();
                let menu =
                    widgets::MenuField::new("vault-pages", labels, selected.unwrap_or(0)).name("Tabs").enabled(self.can_navigate()).on_change(cx.listener(|v, &i: &usize, cx| v.navigate(i, cx)));
                heading = heading.child(menu);
                // The compact menu keeps the same shortcuts as TabView.
                heading = heading.on_window_key_down(cx.listener(|v, event: &KeyDownEvent, cx| {
                    let step = olo_kit::tab_step(&event.keystroke);
                    if step != 0
                        && let Some(i) = v.layout.pages.iter().position(|&page| page == v.page)
                    {
                        v.navigate((i as i32 + step).rem_euclid(v.layout.pages.len() as i32) as usize, cx);
                        cx.stop_propagation();
                    }
                }));
            } else {
                if self.page != Page::Entries {
                    heading = heading.child(self.button(Tool::Dismiss, cx));
                }
                heading = heading.child(div().flex_1().min_w_0().child(StringView::new(self.title()).bold(true).cut(true)));
            }
            if first_search {
                inline = true;
                heading = if tabs.is_some() {
                    heading.child(div().flex_1().min_w_0().child(TextControl::new(cx, &self.query)))
                } else {
                    heading.child(TextControl::new(cx, &self.query).width((room * 0.46).min(260.)))
                };
            }
            content = content.child(heading);
        }
        // Join adjacent tools and search only when they are the leading
        // controls. A custom section order still puts each one where asked.
        let joined = full && first_search && self.layout.sections.get(1) == Some(&VaultSection::Tools) && room >= 560.;
        for section in &self.layout.sections {
            content = match section {
                VaultSection::Search if inline || joined => continue,
                VaultSection::Search => content.child(TextControl::new(cx, &self.query)),
                VaultSection::Tools if joined => {
                    // Give commands a chance to fit before widening the search field.
                    const MIN_SEARCH: f32 = 180.;
                    let buttons = self.toolbar(room - m::SPACING - MIN_SEARCH, cx);
                    let search = div().flex_1().min_w(px(MIN_SEARCH)).max_w(px(260.)).child(TextControl::new(cx, &self.query));
                    content.child(line().justify_between().child(buttons).child(search))
                }
                VaultSection::Tools => content.child(self.toolbar(room, cx)),
                VaultSection::Entries => content.child(self.table(room, height, cx)),
                VaultSection::Status => content.child(self.page_status(room, short, cx)),
            };
        }
        if let Some(tabs) = tabs.filter(|_| full) { root.child(tabs.child(content)) } else { root.child(content) }
    }
}

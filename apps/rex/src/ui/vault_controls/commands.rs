use super::*;

impl Vault {
    pub(super) fn selected(&self) -> impl Iterator<Item = &Row> {
        self.list.selected_rows().into_iter().filter_map(|i| self.rows.get(i))
    }

    pub(super) fn item_ids(&self) -> Vec<String> {
        self.selected()
            .filter_map(|row| match &row.key {
                Key::Entry(id) => Some(id.clone()),
                _ => None,
            })
            .collect()
    }

    pub(super) fn actions(&self) -> Vec<Tool> {
        use Tool::*;
        let mut actions = match self.page {
            Page::Entries => self.layout.tools.clone(),
            Page::Passwords | Page::Target => vec![Accept],
            Page::Access if self.layout.tools.contains(&Revoke) => vec![Revoke],
            Page::Hosts => {
                let mut tools = Vec::new();
                if self.layout.tools.contains(&Sync) {
                    tools.push(Sync);
                }
                tools.extend([Pause, Resume]);
                tools
            }
            _ => vec![],
        };
        if self.page == Page::Entries {
            actions.push(ReviewAccess);
        }
        if self.job.is_some() {
            actions.insert(0, Stop);
        }
        actions
    }

    pub(super) fn toolbar_actions(&self) -> Vec<Tool> {
        let mut tools = self.actions();
        if self.page == Page::Entries {
            tools.retain(|tool| match tool {
                Tool::History => !self.layout.pages.contains(&Page::History),
                Tool::Hosts | Tool::Sync => !self.layout.pages.contains(&Page::Hosts),
                _ => true,
            });
        }
        tools
    }

    pub(super) fn multiple(&self) -> bool {
        matches!(self.page, Page::Entries | Page::Passwords | Page::Access | Page::History | Page::Hosts)
    }

    pub(super) fn enabled(&self, tool: Tool) -> bool {
        use Tool::*;
        if !self.permitted() || self.question.is_some() || self.editing.is_some() || self.dialog.is_some() {
            return false;
        }
        if tool == ReviewAccess {
            return self.parent.is_none() && (!self.status.locked || self.status.error == Some(Failure::Keyring));
        }
        if tool == Dismiss {
            return self.page != Page::Entries || self.layout.rex;
        }
        if tool == Stop {
            return self.job.is_some();
        }
        if self.status.locked {
            return tool == Sync && self.status.error == Some(Failure::Keyring) && self.job.is_none() && !self.status.busy;
        }
        if self.job.is_some() || self.status.busy || self.filter.is_some() {
            return false;
        }
        let count = self.list.state().selected.len();
        match tool {
            SelectAll | SelectNone | Invert => self.multiple() && !self.rows.is_empty() && (tool != SelectNone || count != 0),
            _ if !self.actions().contains(&tool) => false,
            Pause | Resume => self.status.ready && self.hosts_for(tool).is_some(),
            Edit => self.selected().any(|row| row.custom),
            Share => count > 0 && self.status.ready && (self.status.source == SourceState::Available || self.selected().all(|row| row.custom)),
            Delete | Access => count > 0,
            Revoke => count > 0 && (self.page == Page::Access || self.selected().any(|r| r.shared)),
            Accept => match self.page {
                Page::Passwords => count > 0,
                Page::Target => self.status.ready && count == 1,
                _ => false,
            },
            _ => true,
        }
    }

    pub(super) fn invoke(&mut self, tool: Tool, cx: &mut Cx<Self>) {
        if agent::invoking() || !self.enabled(tool) || !cx.is_window_shown() {
            return;
        }
        use Tool::*;
        self.error = None;
        match tool {
            ReviewAccess => cx.emit(OpenReview),
            Dismiss | Stop if self.parent.is_some() => return self.finish_dialog(None, cx),
            Dismiss if self.page == Page::Entries => cx.emit(Return),
            Dismiss | Stop => {
                if self.job.is_some() {
                    self.cancel();
                }
                if self.page == Page::Entries {
                    self.rebuild(cx);
                } else {
                    self.go(Page::Entries, cx);
                }
            }
            SelectAll => self.list.state_mut().select_all(self.rows.len()),
            SelectNone => self.list.state_mut().selected.clear(),
            Invert => self.list.state_mut().invert(self.rows.len()),
            New | Edit => {
                let drafts = if tool == New {
                    vec![Draft::default()]
                } else {
                    let ids = self.item_ids().into_iter().collect::<HashSet<_>>();
                    self.status
                        .items
                        .iter()
                        .filter(|item| item.source == Source::Custom && ids.contains(&item.id))
                        .map(|item| Draft { id: Some(item.id.clone()), name: item.name.clone(), ..Draft::default() })
                        .collect()
                };
                self.editing = Some(editor::open(self, drafts, cx));
            }
            Delete => {
                let ids = self.item_ids();
                let summary = if self.layout.rex {
                    tr!("Deleting the selection also revokes its grants. Original items stay in Passwords. Offline hosts receive the change when they sync.")
                } else {
                    tr!("This removes the selected entries from this app’s vault. Original items stay in Passwords.")
                }
                .to_owned();
                self.ask("Delete Entries?", summary, "Delete", Change::Delete(ids), cx);
            }
            Revoke => {
                let change = if self.page == Page::Entries {
                    Change::Revoke { ids: self.item_ids(), scope: None }
                } else {
                    Change::RevokeGrants(
                        self.selected()
                            .filter_map(|row| match &row.key {
                                Key::Access(id, scope) => Some((id.clone(), scope.clone())),
                                _ => None,
                            })
                            .collect(),
                    )
                };
                let summary = if self.page == Page::Entries {
                    tr!("Revoke all access to the selection? Offline hosts apply the change when they sync.").to_owned()
                } else {
                    tr!("Revoke the selected grants? Other grants still apply. Offline hosts receive the change when they sync.").to_owned()
                };
                self.ask("Revoke Access?", summary, "Revoke", change, cx);
            }
            Share => self.open_dialog(Page::Target, cx),
            Access => self.show_access(true, cx),
            Hosts => self.go(Page::Hosts, cx),
            Pause | Resume => self.ask_hosts(tool, cx),
            History => self.go(Page::History, cx),
            Passwords => self.open_dialog(Page::Passwords, cx),
            Sync => self.submit(self.status.revision, Action::Refresh, cx),
            Accept => self.accept(cx),
        }
        cx.invalidate();
    }

    pub(super) fn show_access(&mut self, selected: bool, cx: &mut Cx<Self>) {
        if self.can_navigate() && !agent::invoking() {
            if self.page != Page::Access {
                self.switch_page(Page::Access, selected, cx);
                return;
            }
            if selected != self.selected_only && (!selected || !self.entries.is_empty()) {
                self.selected_only = selected;
                self.list.state_mut().selected.clear();
                self.rebuild(cx);
            }
        }
    }

    // An ineligible row blocks the whole operation. In particular, a
    // returning host must first acknowledge the earlier empty copy.
    fn hosts_for(&self, action: Tool) -> Option<Vec<&vault::Host>> {
        let mut targets = Vec::new();
        for row in self.selected() {
            let Key::Host(id) = &row.key else { return None };
            let host = self.status.hosts.iter().find(|h| h.id == *id)?;
            if !(if action == Tool::Resume { host.can_resume } else { host.can_pause }) {
                return None;
            }
            targets.push(host);
        }
        (!targets.is_empty()).then_some(targets)
    }

    fn ask_hosts(&mut self, tool: Tool, cx: &mut Cx<Self>) {
        let Some(hosts) = self.hosts_for(tool) else { return };
        let permitted = tool == Tool::Resume;
        // A removed row can include a historical label for search. Build
        // the confirmation from the current targets alone.
        let names = hosts.iter().map(|host| rows::host_name(&self.status, host)).collect::<Vec<_>>();
        let ids = hosts.iter().map(|host| host.id.clone()).collect::<Vec<_>>();
        let (title, approve, detail) = if permitted {
            (
                "Resume Access?",
                "Resume Access",
                tr!("Programs in these sessions can read entries covered by active grants again. This includes grants for all hosts. Linked entries need Passwords to be unlocked."),
            )
        } else {
            ("Pause Access?", "Pause Access", tr!("These hosts lose access when they next sync. Your grants stay in the vault."))
        };
        let host_count = words::count(names.len() as u64, "{n} host", "{n} hosts");
        self.confirm(title, detail.to_owned(), approve, (host_count, names), Action::SetHosts { ids, permitted }, cx);
    }

    pub(super) fn custom_minutes(&self, cx: &Cx<Self>) -> Result<u64, String> {
        let factor = [1_u64, 60, 1440][self.unit];
        let limit = 525600 / factor;
        self.duration.read(cx).text().trim().parse::<u64>().ok().filter(|n| (1..=limit).contains(n)).map(|n| n * factor).ok_or_else(|| tr!("Enter a number from 1 to {}.", style::integer(limit)))
    }

    fn accept(&mut self, cx: &mut Cx<Self>) {
        match self.page {
            Page::Passwords => {
                let ids = self
                    .selected()
                    .filter_map(|row| match &row.key {
                        Key::Password(id) => Some(id.clone()),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                if !ids.is_empty()
                    && let Some(id) = self.picker.clone()
                {
                    self.entries = ids.clone();
                    self.submit(self.status.revision, Action::Import(id, ids), cx);
                }
            }
            Page::Target => {
                let Some(Key::Scope(scope)) = self.selected().next().map(|row| row.key.clone()) else { return };
                let Some(choice) = self.lifetime else {
                    self.lifetime_menu.open(cx);
                    return;
                };
                let minutes = match self.minutes(choice, cx) {
                    Ok(value) => value,
                    Err(error) => {
                        self.error = Some(error);
                        self.duration.focus(cx);
                        return;
                    }
                };
                let target = rows::scope_name(&self.status, &scope);
                let until = minutes.map(|m| now() + 60 * m);
                let end = until.map_or_else(|| tr!("Until revoked").to_owned(), |at| tr!("Until {}", rows::time(at)));
                let mut text = format!("{}\n{target}", tr!("Share the selection with this destination?"));
                text.push_str("\n\n");
                text.push_str(&end);
                text.push_str("\n\n");
                text.push_str(match scope {
                    Scope::Everywhere => tr!("This includes future sessions on every trusted host with the helper enabled, including hosts you add later."),
                    Scope::Host { .. } => tr!("This includes future sessions on this host."),
                    Scope::Session { .. } => tr!("Only this session receives the new grant."),
                });
                text.push_str("\n\n");
                text.push_str(tr!("Programs can read these secrets without asking again. An offline host keeps access until the grant expires or the host receives your revocation."));
                let approve = if scope == Scope::Everywhere { "Share with All Hosts" } else { "Share" };
                self.ask("Share Secrets?", text, approve, Change::Share { ids: self.entries.clone(), grant: Grant { scope, until } }, cx);
            }
            _ => {}
        }
    }

    fn ask(&mut self, title: &'static str, message: String, approve: &'static str, change: Change, cx: &mut Cx<Self>) {
        let names = match &change {
            Change::Share { ids, .. } => {
                let mut labels = rows::entry_labels(&self.status);
                ids.iter().filter_map(|id| labels.remove(id.as_str())).collect::<Vec<_>>()
            }
            Change::RevokeGrants(_) => self.selected().map(|row| row.cells.join(" · ")).collect(),
            _ => self.selected().map(|row| row.cells[0].clone()).collect(),
        };
        let count = if matches!(change, Change::RevokeGrants(_)) { words::count(names.len() as u64, "{n} grant", "{n} grants") } else { words::count(names.len() as u64, "{n} entry", "{n} entries") };
        self.confirm(title, message, approve, (count, names), Action::Change(change), cx);
    }

    fn confirm(&mut self, title: &'static str, message: String, approve: &'static str, items: (String, Vec<String>), request: Action, cx: &mut Cx<Self>) {
        self.token = self.token.wrapping_add(1);
        let token = self.token;
        let window = approval::Review::open(self, title, message, items, approve, &request, cx);
        self.question = Some(Question { token, revision: self.status.revision, request, window });
    }
}

//! Confirm the native selection over its owning window. Entry and target
//! names never pass through a catalog lookup or a script-provided label.

mod grants;

use super::*;
use olo_kit::widgets::alert::{AlertFrame, alert_title, button_row};
use std::sync::atomic::{AtomicBool, Ordering};

struct Targets {
    status: Arc<Status>,
    ids: Vec<String>,
    resume: bool,
}

type Answer = Result<bool, Failure>;

// Keep only presentation data from the reviewed request. The owner keeps
// the action, its revision and the token that can answer this question.
enum Selection {
    Entries(Vec<String>),
    Share { status: Arc<Status>, grant: Grant, names: Vec<String> },
    Hosts { status: Arc<Status>, hosts: Vec<usize> },
    Grants { status: Arc<Status>, names: Vec<String>, grants: Vec<(usize, usize)> },
}

impl Selection {
    fn capture(status: &Arc<Status>, request: &Action) -> Option<Self> {
        match request {
            Action::SetHosts { ids, .. } => {
                let indices: HashMap<_, _> = status.hosts.iter().enumerate().map(|(i, h)| (h.id.as_str(), i)).collect();
                let hosts = ids.iter().map(|id| indices.get(id.as_str()).copied()).collect::<Option<_>>()?;
                Some(Self::Hosts { status: status.clone(), hosts })
            }
            Action::Change(Change::RevokeGrants(selected)) => {
                let entries = status.items.iter().enumerate().map(|(i, item)| (item.id.as_str(), i)).collect::<HashMap<_, _>>();
                let mut grants = Vec::with_capacity(selected.len());
                // Index scopes for one entry at a time. Select All can
                // include every grant in the vault.
                let mut scopes = HashMap::new();
                for group in selected.chunk_by(|a, b| a.0 == b.0) {
                    let &i = entries.get(group[0].0.as_str())?;
                    scopes.clear();
                    scopes.extend(status.items[i].grants.iter().enumerate().map(|(j, grant)| (&grant.scope, j)));
                    for (_, scope) in group {
                        grants.push((i, *scopes.get(scope)?));
                    }
                }
                let mut labels = rows::entry_labels(status);
                let names = status.items.iter().map(|entry| labels.remove(entry.id.as_str())).collect::<Option<_>>()?;
                Some(Self::Grants { status: status.clone(), names, grants })
            }
            Action::Change(change) => {
                let ids = match change {
                    Change::Share { ids, .. } | Change::Delete(ids) | Change::Revoke { ids, .. } => ids,
                    _ => return None,
                };
                let mut labels = rows::entry_labels(status);
                let names = ids.iter().map(|id| labels.remove(id.as_str())).collect::<Option<_>>()?;
                Some(match change {
                    Change::Share { grant, .. } => Self::Share { status: status.clone(), grant: grant.clone(), names },
                    _ => Self::Entries(names),
                })
            }
            _ => None,
        }
    }

    fn message(&self, key: &'static str) -> String {
        let Self::Share { status, grant, .. } = self else { return words::tr(key).to_owned() };
        let target = rows::scope_name(status, &grant.scope);
        let end = rows::share_limit(Some(&grant.scope), grant.until);
        let scope = match grant.scope {
            Scope::Everywhere => tr!("This includes future sessions on every trusted host with the helper enabled, including hosts you add later."),
            Scope::Host { .. } => tr!("This includes future sessions on this host."),
            Scope::Session { .. } => tr!("Only this session receives the new grant. It ends if the session ends or its Rex server restarts."),
        };
        let warning = tr!("Programs can read these secrets without asking again. An offline host keeps access until the grant expires or the host receives your revocation.");
        format!("{}\n{target}\n\n{end}\n\n{scope}\n\n{warning}", words::tr(key))
    }

    fn count(&self) -> (usize, String) {
        match self {
            Self::Entries(names) | Self::Share { names, .. } => (names.len(), words::count(names.len() as u64, "{n} entry", "{n} entries")),
            Self::Hosts { hosts, .. } => (hosts.len(), words::count(hosts.len() as u64, "{n} host", "{n} hosts")),
            Self::Grants { grants, .. } => (grants.len(), words::count(grants.len() as u64, "{n} grant", "{n} grants")),
        }
    }

    fn label(&self, row: usize) -> String {
        match self {
            Self::Entries(names) | Self::Share { names, .. } => names[row].clone(),
            // Use the current target at review time, never its historical search label.
            Self::Hosts { status, hosts } => rows::host_name(status, &status.hosts[hosts[row]]),
            Self::Grants { status, names, grants } => {
                let (i, j) = grants[row];
                let grant = &status.items[i].grants[j];
                format!("{} · {} · {}", names[i], rows::scope_name(status, &grant.scope), rows::expiry(grant, now()))
            }
        }
    }
}

pub(super) struct Review {
    title: &'static str,
    prompt: &'static str,
    selection: Selection,
    locale: Option<(&'static str, bool)>,
    message: String,
    count: String,
    labels: Vec<std::cell::OnceCell<String>>,
    list: ListModel,
    approve: &'static str,
    answer: Option<Box<dyn FnOnce(Answer)>>,
    focus: FocusHandle,
    loading: Option<Arc<AtomicBool>>,
    summary: Option<grants::Summary>,
    grants: ListModel,
    share_until: Option<u64>,
    expiry: Due,
}

impl Drop for Review {
    fn drop(&mut self) {
        if let Some(cancel) = self.loading.take() {
            cancel.store(true, Ordering::Release);
        }
    }
}

impl Review {
    pub(super) fn open(owner: &Vault, title: &'static str, prompt: &'static str, approve: &'static str, request: &Action, cx: &Cx<Vault>) -> Option<WindowHandle<Self>> {
        let selection = Selection::capture(&owner.status, request)?;
        let token = owner.token;
        let targets = match request {
            Action::SetHosts { ids, permitted } => Some(Targets { status: owner.status.clone(), ids: ids.clone(), resume: *permitted }),
            _ => None,
        };
        let share_until = match request {
            Action::Change(Change::Share { grant, .. }) => grant.until,
            _ => None,
        };
        let send = cx.messenger();
        let width = if targets.as_ref().is_some_and(|targets| targets.resume) { 850. } else { 530. };
        let options = WindowOptions::alert(title, width, 1.).closes_with_parent();
        Some(olo_kit::open_window_over(cx.window_id(), options, move |cx| {
            agent::protect(cx, true);
            let focus = FocusHandle::new();
            focus.focus(cx);
            cx.activate_window();
            let answer = Box::new(move |result| {
                send.send(Event::Answer(token, result));
            });
            let loading = targets.map(|targets| {
                let cancel = Arc::new(AtomicBool::new(false));
                let stop = cancel.clone();
                cx.work(move || targets.project(&stop), |result| result);
                cancel
            });
            let mut view = Self {
                title,
                prompt,
                selection,
                locale: None,
                message: String::new(),
                count: String::new(),
                labels: vec![],
                list: ListModel::new(false),
                approve,
                answer: Some(answer),
                focus,
                loading,
                summary: None,
                grants: ListModel::new(false),
                share_until,
                expiry: Due::default(),
            };
            view.current(cx);
            view
        }))
    }

    fn finish(&mut self, result: Answer, cx: &mut Cx<Self>) {
        if let Some(answer) = self.answer.take() {
            answer(result);
        }
        cx.request_close();
    }

    // Localize only visible rows. A large revocation can contain many
    // grants for the same entry.
    fn label(&self, index: usize) -> Option<&str> {
        self.labels.get(index).map(|text| text.get_or_init(|| self.selection.label(index)).as_str())
    }

    fn ready(&self) -> bool {
        self.loading.is_none() && self.summary.as_ref().is_none_or(|s| s.blocked().is_none())
    }

    // A grant may expire without a change to the saved vault or the
    // connected hosts. Recheck on the actual click as well as the timer.
    fn current(&mut self, cx: &mut Cx<Self>) -> bool {
        let Some(end) = self.share_until.or_else(|| self.summary.as_ref().and_then(|s| s.until)) else { return true };
        let at = now();
        if end <= at {
            let failure = if self.share_until.is_some() { Failure::ReviewExpired } else { Failure::Vault(olo_secret_vault::Error::Conflict) };
            self.finish(Err(failure), cx);
            return false;
        }
        let next = Instant::now().checked_add(Duration::from_secs(end - at));
        self.expiry.at(next, cx, |v, cx| {
            v.current(cx);
        });
        true
    }
}

impl View for Review {
    type Message = Option<grants::Summary>;

    fn message(&mut self, result: Self::Message, cx: &mut Cx<Self>) {
        let Some(summary) = result else { return };
        self.loading = None;
        self.summary = Some(summary);
        if self.current(cx) {
            cx.invalidate();
        }
    }

    fn close_requested(&mut self, _: &mut Cx<Self>) -> bool {
        if let Some(answer) = self.answer.take() {
            answer(Ok(false));
        }
        true
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let locale = language_and_clock();
        if self.locale != Some(locale) {
            self.locale = Some(locale);
            cx.set_window_title(words::tr(self.title));
            self.message = self.selection.message(self.prompt);
            let (n, count) = self.selection.count();
            self.count = count;
            self.labels = vec![std::cell::OnceCell::new(); n];
        }
        let buttons = button_row()
            .flex_wrap()
            .child(Button::new(self.approve).enabled(self.ready()).on_click(cx.listener(|v, _: &ClickEvent, cx| {
                if v.ready() && cx.is_window_active() && !agent::invoking() && v.current(cx) {
                    v.finish(Ok(true), cx);
                }
            })))
            .child(Button::new("Cancel").default(true).on_click(cx.listener(|v, _: &ClickEvent, cx| v.finish(Ok(false), cx))));
        let mut details = div().flex().flex_col().gap(px(m::SPACING)).pt(px(m::SPACING));
        for (index, line) in self.message.lines().filter(|s| !s.is_empty()).enumerate() {
            details = details.child(StringView::private_lines(line.to_owned(), 36).bold(index == 1));
        }
        if self.labels.len() == 1 {
            details = details.child(StringView::private_lines(self.label(0).unwrap().to_owned(), 36).bold(true));
        } else {
            let rows = ColumnListView::new(cx, "vault-review", &self.list, vec![Column::new(self.count.clone(), 360.).no_sort()], self.labels.len(), |v: &Self, cell, g| {
                if let Some(name) = v.label(cell.row) {
                    private_cell(cell, g, name.to_owned());
                }
            })
            .fit_columns()
            .on_select(cx.listener(|v, _: &(), cx| {
                v.grants.state_mut().selected.clear();
                cx.invalidate();
            }));
            let height = widgets::list_height(self.labels.len().min(if self.summary.is_some() { 4 } else { 6 }), m::LIST_ROW, true);
            details = details.child(div().h(px(height)).child(rows));
            if let Some(item) = self.list.selected_row().and_then(|i| self.label(i)) {
                details = details.child(StringView::private_lines(item.to_owned(), 36));
            }
        }
        if let Some(summary) = &self.summary {
            details = details.child(summary.panel(&self.grants, cx));
        } else if self.loading.is_some() {
            details = details.child(StringView::new("Loading…").dim(true));
        }
        AlertFrame::new("warning").child(alert_title(self.title)).child(details).child(div().pt(px(m::SECTION)).child(buttons)).into_element().track_focus(&self.focus).on_key_down(cx.listener(
            |_, event: &KeyDownEvent, cx| {
                if event.keystroke.key == "escape" {
                    cx.stop_propagation();
                    cx.request_close();
                }
            },
        ))
    }
}

fn private_cell(cell: &widgets::Cell<'_>, g: &mut Painter, text: String) {
    let inset = px(m::CELL_INSET);
    style::label_secret_fit(
        g,
        cell.bounds.left() + inset,
        cell.bounds.center().y,
        style::Align::Left,
        text,
        style::PLAIN_SIZE,
        style::ui_font(FontWeight::NORMAL),
        cell.text_color,
        cell.bounds.size.width - inset * 2.,
    );
}

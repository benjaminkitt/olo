//! Project the active grants for the hosts in one protected review.

use super::*;

pub(in super::super) struct Summary {
    status: Arc<Status>,
    names: Vec<String>,
    // One pair of indices per actual grant. A grant for all hosts has
    // one row even when the person resumes hundreds of hosts together.
    rows: Vec<(usize, usize)>,
    count: usize,
    linked: bool,
    resume: bool,
    pub(super) until: Option<u64>,
}

impl Targets {
    pub(super) fn project(self, cancel: &AtomicBool) -> Option<Summary> {
        let Self { status, ids, resume } = self;
        let pins = ids.iter().map(String::as_str).collect::<HashSet<_>>();
        let sessions = status.hosts.iter().filter(|h| pins.contains(h.id.as_str())).flat_map(|h| h.sessions.iter().map(move |s| (h.id.as_str(), s.id.as_str()))).collect::<HashSet<_>>();
        let at = now();
        let mut count = 0;
        let mut linked = false;
        let mut rows = Vec::new();
        let mut until = None;
        for (i, entry) in status.items.iter().enumerate() {
            if cancel.load(Ordering::Acquire) {
                return None;
            }
            let mut matched = false;
            for (j, grant) in entry.grants.iter().enumerate() {
                if !grant.active(at) {
                    continue;
                }
                let applies = match &grant.scope {
                    Scope::Everywhere => true,
                    Scope::Host { host } => pins.contains(host.as_str()),
                    Scope::Session { host, session } if resume => sessions.contains(&(host.as_str(), session.as_str())),
                    // An offline host can still hold a session grant.
                    Scope::Session { host, .. } => pins.contains(host.as_str()),
                };
                if !applies {
                    continue;
                }
                matched = true;
                if !resume {
                    break;
                }
                rows.push((i, j));
                if let Some(end) = grant.until {
                    until = Some(until.map_or(end, |old: u64| old.min(end)));
                }
            }
            if matched {
                count += 1;
                linked |= entry.source != Source::Custom;
            }
        }
        let names = if resume && !rows.is_empty() {
            let mut labels = rows::entry_labels(&status);
            status.items.iter().map(|entry| labels.remove(entry.id.as_str()).unwrap_or_default()).collect()
        } else {
            vec![]
        };
        Some(Summary { status, names, rows, count, linked, resume, until })
    }
}

const COLUMNS: [(&str, f32); 5] = [("Name", 172.), ("Source", 108.), ("Host", 176.), ("Session", 136.), ("Expires", 144.)];

impl Summary {
    pub(super) fn blocked(&self) -> Option<&'static str> {
        if !self.resume || !self.linked {
            return None;
        }
        match self.status.source {
            SourceState::Available => None,
            SourceState::Locked => Some(tr!("Unlock Passwords to review linked entries before resuming access.")),
            SourceState::Unavailable | SourceState::Unknown => Some(tr!("Open Olo Passwords to update linked entries.")),
        }
    }

    fn cell(&self, row: usize, column: usize) -> String {
        let (i, j) = self.rows[row];
        let entry = &self.status.items[i];
        let grant = &entry.grants[j];
        match column {
            0 => self.names[i].clone(),
            1 => words::tr(if entry.source == Source::Custom { "Custom" } else { "Passwords" }).to_owned(),
            2 => match &grant.scope {
                Scope::Everywhere => tr!("All hosts").to_owned(),
                Scope::Host { host } | Scope::Session { host, .. } => {
                    self.status.hosts.iter().find(|h| h.id == *host).map(|h| rows::host_name(&self.status, h)).unwrap_or_else(|| tr!("Unavailable host").to_owned())
                }
            },
            3 => match &grant.scope {
                Scope::Session { host, session } => self.status.hosts.iter().find(|h| h.id == *host).map(|h| rows::session_name(h, session)).unwrap_or_else(|| tr!("Unavailable session").to_owned()),
                _ => tr!("All sessions").to_owned(),
            },
            _ => rows::expiry(grant, now()),
        }
    }

    pub(super) fn panel(&self, list: &ListModel, cx: &Cx<Review>) -> Element {
        let count = words::count(self.count as u64, "{n} entry", "{n} entries");
        let count = if self.rows.len() > self.count {
            let grants = words::count(self.rows.len() as u64, "{n} grant", "{n} grants");
            format!("{count} · {grants}")
        } else {
            count
        };
        let mut panel = div().flex().flex_col().gap(px(m::SPACING)).child(StringView::private_lines(count, 2).bold(true));
        if !self.resume || self.rows.is_empty() {
            return panel;
        }
        let mut columns = COLUMNS.into_iter().map(|(title, width)| Column::new(title, width).no_sort().fits_title()).collect::<Vec<_>>();
        for (index, text) in [(1, tr!("Custom")), (1, tr!("Passwords")), (2, tr!("All hosts")), (3, tr!("All sessions")), (4, rows::no_expiration()), (4, tr!("Session end"))] {
            let width = f32::from(style::text_width(text, style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL)));
            let required = (width + 2.0 * m::CELL_INSET).ceil() + 1.;
            columns[index].min_width = columns[index].min_width.max(required);
            columns[index].width = columns[index].width.max(required);
        }
        let grants = ColumnListView::new(cx, "vault-review-grants", list, columns, self.rows.len(), |v: &Review, cell, g| {
            if let Some(data) = &v.summary {
                private_cell(cell, g, data.cell(cell.row, cell.column));
            }
        })
        .fit_columns()
        .on_select(cx.listener(|v, _: &(), cx| {
            v.list.state_mut().selected.clear();
            cx.invalidate();
        }));
        let height = widgets::list_height(self.rows.len().min(7), m::LIST_ROW, true);
        panel = panel.child(div().h(px(height)).child(grants));
        if let Some(row) = list.selected_row() {
            let font = style::ui_font(FontWeight::NORMAL);
            let width = COLUMNS.iter().map(|(title, _)| style::text_width_app(words::tr(title), style::PLAIN_SIZE, &font)).fold(0., f32::max).ceil() + m::TIGHT;
            let mut detail = div().flex().flex_col().gap(px(m::TIGHT));
            for (index, (title, _)) in COLUMNS.iter().enumerate() {
                let content = self.cell(row, index);
                detail = detail.child(
                    div()
                        .flex()
                        .gap(px(m::SPACING))
                        .child(div().w(px(width)).flex_shrink_0().child(StringView::private_lines(words::tr(title), 2).dim(true)))
                        .child(div().flex_1().min_w_0().child(StringView::private_lines(content, 36))),
                );
            }
            panel = panel.child(detail);
        }
        if let Some(guidance) = self.blocked() {
            panel = panel.child(StringView::private_lines(guidance, 6).color(style::c(theme::palette().failure)));
        }
        panel
    }
}

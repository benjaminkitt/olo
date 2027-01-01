//! Only live windows hold remote sessions. Private restart state keeps local files.

use super::*;
use olo_kit::{style, widgets::MenuField};

#[derive(Clone)]
pub(super) struct Source {
    pub at: Location,
    pub filter: db::Filter,
    pub remote: Option<remote::Connection>,
}

impl Source {
    fn label(&self) -> String {
        if let Some(connection) = &self.remote { connection.label() } else { self.at.file.path.file_name().unwrap_or_default().to_string_lossy().into_owned() }
    }
}

impl Workspace {
    pub(super) fn can_switch(&self) -> bool {
        self.free() && !self.history.active && !self.history.showing
    }

    pub(super) fn connect_remote(&mut self, cx: &mut Cx<Self>) {
        if !self.can_switch() {
            return;
        }
        self.panel = true;
        self.open_login(cx);
    }

    pub(super) fn connection_cancelled(&mut self, cx: &mut Cx<Self>) {
        self.panel = false;
        cx.invalidate();
    }

    pub(super) fn connected(&mut self, connection: remote::Connection, cx: &mut Cx<Self>) {
        self.panel = false;
        if !self.can_switch() {
            return;
        }
        self.run_with_login(
            "Connecting…",
            connection.saved_login(),
            move |stop| {
                let database = connection.browse("", 0, &db::Filter::default(), stop)?;
                Ok(Done::Connected(database, Some(connection), None))
            },
            cx,
        );
    }

    pub(super) fn switch(&mut self, index: usize, cx: &mut Cx<Self>) {
        if !self.can_switch() || self.source == Some(index) {
            return;
        }
        let Some(source) = self.connections.get(index).cloned() else { return };
        self.run_with_login(
            "Reading database…",
            source.remote.as_ref().and_then(remote::Connection::saved_login),
            move |stop| {
                let at = source.at;
                let data = match &source.remote {
                    Some(db) => db.browse(&at.name, at.offset, &source.filter, stop)?,
                    None => db::browse_filtered(at.file, &at.name, at.offset, &source.filter, stop)?,
                };
                Ok(Done::Connected(data, source.remote, Some(index)))
            },
            cx,
        );
    }

    pub(super) fn attach(&mut self, db: Browser, remote: Option<remote::Connection>, existing: Option<usize>, cx: &mut Cx<Self>) {
        self.remote = remote.clone();
        // The offset belongs to this particular filter and sort order.
        // Opening the file afresh starts at the beginning instead.
        let filter = existing.and_then(|i| self.connections.get(i)).filter(|s| s.at.name == db.at.name).map(|s| s.filter.clone()).unwrap_or_default();
        let existing = existing.or_else(|| self.connections.iter().position(|s| s.remote.is_none() && remote.is_none() && s.at.file == db.at.file));
        self.source = Some(existing.unwrap_or_else(|| {
            self.connections.push(Source { at: db.at.clone(), filter: db::Filter::default(), remote });
            self.connections.len() - 1
        }));
        self.grid.restore_filter(filter, cx);
        self.install(db, true, cx);
    }

    pub(super) fn disconnect(&mut self, cx: &mut Cx<Self>) {
        if !self.can_switch() {
            return;
        }
        if let Some(active) = self.source.take() {
            self.connections.remove(active);
        }
        self.remote = None;
        self.browser = None;
        self.book.clear_results();
        self.grid.reset(cx);
        self.grid.epoch = self.grid.epoch.wrapping_add(1);
        if !self.connections.is_empty() {
            self.switch(self.connections.len() - 1, cx);
        }
        cx.invalidate();
    }

    pub(super) fn connection_menu(&self, width: f32, cx: &Cx<Self>) -> MenuField {
        let names = self.connections.iter().map(|s| style::one_line(&s.label()).into_owned().into()).collect();
        MenuField::new("db-connection", names, self.source.unwrap_or(0)).width(width).opens_below().name("Connection").enabled(self.can_switch()).on_change(cx.listener(|v, &index, cx| {
            if !v.can_switch() || v.source == Some(index) {
                return;
            }
            let Some(source) = v.connections.get(index) else { return };
            let login = source.remote.as_ref().and_then(remote::Connection::saved_login);
            v.with_source_login(login, cx, move |workspace, cx| workspace.switch(index, cx));
        }))
    }

    pub fn document_paths(&self) -> Vec<PathBuf> {
        self.connections.iter().filter(|s| s.remote.is_none()).map(|s| s.at.file.path.clone()).collect()
    }

    pub fn distraction_free(&mut self, enabled: bool, cx: &mut Cx<Self>) {
        self.focus_mode = enabled;
        cx.invalidate();
    }
}

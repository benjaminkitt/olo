use super::*;
use olo_kit::when;
use olo_secret_vault::Action as ChangeKind;
use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Clone, Eq, Hash, PartialEq)]
pub(super) enum Key {
    Entry(String),
    Password(String),
    Scope(Scope),
    Access(String, Scope),
    Host(String),
    Audit(u64, Option<Scope>, std::mem::Discriminant<ChangeKind>),
}

pub(super) struct Row {
    pub key: Key,
    pub cells: [String; 3],
    pub custom: bool,
    pub shared: bool,
}

pub(super) fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

pub(super) fn time(at: u64) -> String {
    when::ahead(at.min(i64::MAX as u64) as i64, now() as i64, when::twenty_four_hour())
}

pub(super) fn no_expiration() -> &'static str {
    words::tr_keyed("No expiration", "Always")
}

pub fn lifetime(minutes: Option<u64>) -> String {
    match minutes {
        None => no_expiration().to_owned(),
        Some(n) if n % 1440 == 0 => words::count(n / 1440, "1 day", "{n} days"),
        Some(n) if n % 60 == 0 => words::count(n / 60, "1 hour", "{n} hours"),
        Some(n) => words::count(n, "1 minute", "{n} minutes"),
    }
}

pub(super) fn share_limit(scope: Option<&Scope>, until: Option<u64>) -> String {
    match (scope, until) {
        (Some(Scope::Session { .. }), None) => tr!("Until this session ends").to_owned(),
        (Some(Scope::Session { .. }), Some(end)) => tr!("No later than {}", time(end)),
        (_, None) => tr!("Until revoked").to_owned(),
        (_, Some(end)) => tr!("Until {}", time(end)),
    }
}

pub(super) fn expiry(grant: &Grant, at: u64) -> String {
    match grant.until {
        None if matches!(grant.scope, Scope::Session { .. }) => tr!("Session end").to_owned(),
        None => no_expiration().to_owned(),
        Some(end) if end <= at => tr!("Expired").to_owned(),
        Some(end) => time(end),
    }
}

fn delivery(host: &vault::Host) -> String {
    let state = match host.state {
        Delivery::Offline => "Offline",
        Delivery::NeedsSsh => "Connect to this host over SSH",
        Delivery::Untrusted => "Check host identity",
        Delivery::Unsupported => "Update the host helper",
        Delivery::HelperOff => "Helper disabled",
        Delivery::Unshared => "Not shared",
        Delivery::Pending => "Sync pending",
        Delivery::Sending => "Syncing…",
        Delivery::Synced => "Synced",
        Delivery::Failed => "Sync failed",
    };
    if host.paused {
        let pause = if host.pending {
            tr!("Pause pending")
        } else if host.recovering {
            tr!("Paused after restore")
        } else {
            tr!("Access paused")
        };
        return if matches!(host.state, Delivery::Synced | Delivery::Unshared | Delivery::Sending | Delivery::Pending) { pause.to_owned() } else { format!("{pause} · {}", words::tr(state)) };
    }
    let sync = if host.pending && !matches!(host.state, Delivery::Sending | Delivery::Pending) { tr!("{} · Changes pending", words::tr(state)) } else { words::tr(state).to_owned() };
    if host.protected.is_none() && (!host.eligible() || host.state == Delivery::Unshared) {
        return sync;
    }
    let storage = words::tr(match host.protected {
        Some(true) => "Protected",
        Some(false) => "In memory",
        None => "Storage unknown",
    });
    format!("{sync} · {storage}")
}

// Host and session names are supplied by another computer. Keep them
// on one line and distinguish duplicates in the picker and confirmation.
fn label(name: &str, id: &str, duplicate: bool) -> String {
    let clean: String = name.chars().filter(|c| !c.is_control() && !matches!(c, '\u{061c}'|'\u{200e}'|'\u{200f}'|'\u{2028}'..='\u{202e}'|'\u{2066}'..='\u{2069}')).take(512).collect();
    // Session keys on one server share a long prefix. Distinguish the
    // complete stable keys, even where the list clips the name.
    if duplicate || clean.trim().is_empty() || clean != name || clean.chars().count() > 32 {
        let tail = if name.chars().nth(512).is_some() { "…" } else { "" };
        format!("[{:08x}] {}{tail}", style::key(id) as u32, clean.trim())
    } else {
        clean
    }
}

pub(super) fn entry_labels(status: &Status) -> HashMap<&str, String> {
    let mut names = HashSet::new();
    let duplicates = status.items.iter().filter(|item| !names.insert(item.name.as_str())).map(|item| item.name.as_str()).collect::<HashSet<_>>();
    status.items.iter().map(|item| (item.id.as_str(), label(&item.name, &item.id, duplicates.contains(item.name.as_str())))).collect()
}

// A host or session can have the same name as a scope in the
// current language. Mark the real destination as we mark duplicates.
fn matches_scope(name: &str, scope: &str) -> bool {
    name.trim().chars().flat_map(char::to_lowercase).eq(scope.chars().flat_map(char::to_lowercase))
}

pub(super) fn host_name(status: &Status, host: &vault::Host) -> String {
    let name = host.display_name();
    let ambiguous = matches_scope(&name, tr!("All hosts")) || matches_scope(&name, tr!("All trusted hosts and sessions")) || status.hosts.iter().any(|h| h.id != host.id && h.display_name() == name);
    label(&name, &host.id, ambiguous)
}

pub(super) fn session_name(host: &vault::Host, id: &str) -> String {
    let Some(s) = host.sessions.iter().find(|s| s.id == id) else { return label(tr!("Unavailable session"), id, true) };
    let ambiguous = matches_scope(&s.name, tr!("All sessions")) || host.sessions.iter().any(|other| other.id != s.id && other.name == s.name);
    label(&s.name, &s.id, ambiguous)
}

pub(super) fn scope_name(status: &Status, target: &Scope) -> String {
    let id = match target {
        Scope::Everywhere => return tr!("All trusted hosts and sessions").to_owned(),
        Scope::Host { host } | Scope::Session { host, .. } => host,
    };
    let Some(host) = status.hosts.iter().find(|h| h.id == *id) else { return format!("{} ({})", tr!("Unavailable host"), id.chars().take(12).collect::<String>()) };
    let name = host_name(status, host);
    if let Scope::Session { session, .. } = target { format!("{name} · {}", session_name(host, session)) } else { format!("{name} · {}", tr!("All sessions")) }
}

impl Vault {
    pub(super) fn rebuild(&mut self, cx: &mut Cx<Self>) {
        self.generation = self.generation.wrapping_add(1);
        if let Some(pending) = self.filter.take() {
            pending.store(true, Ordering::Release);
        }
        if self.closed || self.status.locked {
            self.expiry.at(None, cx, |_, _| {});
            self.rows.clear();
            cx.invalidate();
            return;
        }
        let projection = Projection {
            layout: self.layout.clone(),
            page: self.page,
            status: self.status.clone(),
            query: self.query.read(cx).text().trim().to_lowercase(),
            selected: if self.selected_only { self.entries.iter().cloned().collect() } else { HashSet::new() },
        };
        let generation = self.generation;
        let cancel = Arc::new(AtomicBool::new(false));
        self.filter = Some(cancel.clone());
        cx.work(move || projection.rows(&cancel), move |result| Event::Rows(generation, result));
        cx.invalidate();
    }

    pub(super) fn show_rows(&mut self, rows: Vec<Row>, expiry: Option<u64>, cx: &mut Cx<Self>) {
        self.filter = None;
        let positions: HashMap<_, _> = rows.iter().enumerate().map(|(i, row)| (&row.key, i)).collect();
        if self.page == Page::Entries
            && let Some(saved) = self.saved.take()
        {
            self.entries.clear();
            let focused = !self.query.is_focused(cx);
            self.list = saved.list;
            self.list.state_mut().remap_rows(|i| saved.keys.get(i).and_then(|key| positions.get(key).copied()));
            if focused {
                let list = self.list.clone();
                cx.after_flush(move |cx| list.focus(cx));
            }
        } else {
            self.list.let_go();
            self.list.state_mut().remap_rows(|i| self.rows.get(i).and_then(|row| positions.get(&row.key).copied()));
        }
        self.rows = rows;
        if let Some(page) = self.pending_page.take()
            && self.can_navigate()
            && self.layout.pages.contains(&page)
        {
            self.go(page, cx);
            return;
        }
        let next = expiry.and_then(|t| Instant::now().checked_add(Duration::from_secs(t.saturating_sub(now()))));
        self.expiry.at(next, cx, |v, cx| v.rebuild(cx));
        cx.invalidate();
    }
}

pub(super) struct Projection {
    layout: Layout,
    page: Page,
    status: Arc<Status>,
    query: String,
    selected: HashSet<String>,
}

impl Projection {
    fn rows(self, cancel: &AtomicBool) -> (Vec<Row>, Option<u64>) {
        let mut out = Vec::new();
        let status = &*self.status;
        let stopped = || cancel.load(Ordering::Acquire);
        let at = now();
        let mut nearest = None;
        let labels = entry_labels(status);
        let entries = status.items.iter().map(|v| (&v.id, v)).collect::<HashMap<_, _>>();
        let mut add = |key, cells: [String; 3]| {
            if self.query.is_empty() || cells.iter().any(|c| c.to_lowercase().contains(&self.query)) {
                let item = match &key {
                    Key::Entry(id) => entries.get(id),
                    _ => None,
                };
                let custom = item.is_some_and(|item| item.source == Source::Custom);
                let shared = item.is_some_and(|item| !item.grants.is_empty());
                out.push(Row { key, cells, custom, shared });
            }
        };
        let mut note = |until: Option<u64>| {
            if let Some(end) = until.filter(|end| *end > at) {
                nearest = Some(nearest.map_or(end, |old: u64| old.min(end)));
            }
        };
        let empty = String::new;
        match self.page {
            Page::Entries | Page::Access => {
                for item in &status.items {
                    if stopped() {
                        break;
                    }
                    if self.page == Page::Access && !self.selected.is_empty() && !self.selected.contains(&item.id) {
                        continue;
                    }
                    for grant in &item.grants {
                        note(grant.until);
                        if self.page == Page::Access {
                            add(Key::Access(item.id.clone(), grant.scope.clone()), [labels[item.id.as_str()].clone(), scope_name(status, &grant.scope), expiry(grant, at)]);
                        }
                    }
                    if self.page == Page::Access {
                        continue;
                    }
                    let active = item.grants.iter().filter(|g| g.active(at)).count();
                    let source = words::tr(match item.source {
                        Source::Custom => "Custom",
                        Source::Passwords { .. } => "Passwords",
                    });
                    let access = match active {
                        _ if !self.layout.rex => empty(),
                        0 if item.grants.is_empty() => tr!("Not shared").to_owned(),
                        0 => tr!("Expired").to_owned(),
                        1 => item.grants.iter().find(|g| g.active(at)).map(|g| format!("{} · {}", scope_name(status, &g.scope), expiry(g, at))).unwrap_or_default(),
                        n => words::count(n as u64, "{n} grant", "{n} grants"),
                    };
                    add(Key::Entry(item.id.clone()), [labels[item.id.as_str()].clone(), access, if self.layout.source { source.into() } else { empty() }]);
                }
            }
            Page::Passwords => {
                let mut seen = HashSet::new();
                let duplicates = status.passwords.iter().flatten().filter(|v| !seen.insert(v.name.as_str())).map(|v| v.name.as_str()).collect::<HashSet<_>>();
                for item in status.passwords.iter().flatten() {
                    if stopped() {
                        break;
                    }
                    add(
                        Key::Password(item.id.clone()),
                        [label(&item.name, &item.id, duplicates.contains(item.name.as_str())), item.vault.clone(), if self.layout.accounts { item.username.clone() } else { empty() }],
                    );
                }
            }
            Page::Target => {
                for host in status.hosts.iter().filter(|h| h.eligible()) {
                    for session in &host.sessions {
                        if stopped() {
                            break;
                        }
                        let key = Scope::Session { host: host.id.clone(), session: session.id.clone() };
                        let name = scope_name(status, &key);
                        add(Key::Scope(key), [name, tr!("One session").to_owned(), empty()]);
                    }
                    let key = Scope::Host { host: host.id.clone() };
                    let name = scope_name(status, &key);
                    add(Key::Scope(key), [name, tr!("One host").to_owned(), empty()]);
                }
                if self.layout.all_hosts {
                    add(Key::Scope(Scope::Everywhere), [scope_name(status, &Scope::Everywhere), tr!("All hosts").to_owned(), empty()]);
                }
            }
            Page::Hosts => {
                for host in &status.hosts {
                    if stopped() {
                        break;
                    }
                    note(host.expires);
                    let mut name = host_name(status, host);
                    if let Some(label) = status.removed_label(&host.id) {
                        name.push_str(" · ");
                        name.push_str(label);
                    }
                    add(Key::Host(host.id.clone()), [name, delivery(host), host.expires.map(time).unwrap_or_default()]);
                }
            }
            Page::History => {
                for audit in status.audit.iter().rev() {
                    if stopped() {
                        break;
                    }
                    let action = match audit.action {
                        ChangeKind::Add => words::tr_keyed("Entry added", "Added"),
                        ChangeKind::Update => words::tr_keyed("Entry edited", "Edited"),
                        ChangeKind::Refresh => words::tr_keyed("Entry updated from Passwords", "Updated from Passwords"),
                        ChangeKind::Delete => words::tr_keyed("Entry deleted", "Deleted"),
                        // History records the desktop's request. Host Sync tracks delivery.
                        ChangeKind::Share => tr!("Sharing requested"),
                        ChangeKind::Revoke => tr!("Revocation requested"),
                        ChangeKind::Filter { permitted: true, include_passwords: false } => tr!("Linked updates paused"),
                        ChangeKind::Filter { permitted: true, include_passwords: true } => tr!("Host enabled"),
                        ChangeKind::Filter { permitted: false, .. } => tr!("Host disabled"),
                        ChangeKind::SetHost { permitted: false } => tr!("Pause requested"),
                        ChangeKind::SetHost { permitted: true } => tr!("Resume requested"),
                    };
                    let subject = match audit.ids.as_slice() {
                        [] => empty(),
                        [id] => labels.get(id.as_str()).cloned().unwrap_or_else(|| tr!("Deleted entry").to_owned()),
                        ids => words::count(ids.len() as u64, "{n} entry", "{n} entries"),
                    };
                    let audience = audit.scope.as_ref().map(|s| scope_name(status, s)).unwrap_or_default();
                    let change = if subject.is_empty() { action.to_owned() } else { format!("{action} · {subject}") };
                    add(Key::Audit(audit.revision, audit.scope.clone(), std::mem::discriminant(&audit.action)), [change, time(audit.at), audience]);
                }
            }
        }
        (out, nearest)
    }
}

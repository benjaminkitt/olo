//! Subscribe before taking the initial SQLite snapshot. A wakeup carries no
//! data. The cursor in each delivered batch identifies the next history read.

use std::collections::BTreeSet;
use std::os::{fd::OwnedFd, unix::net::UnixStream};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, ensure};
use otalk_lang::access::Access;
use otalk_store::{Door, Find, Seen, Store, Touched, data::Subscription};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::time::{Itimerspec, TimerfdClockId, TimerfdFlags, TimerfdTimerFlags, timerfd_create, timerfd_settime};
use serde::{Deserialize, Serialize};

use crate::service::now;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Event {
    Added,
    Updated,
    Removed,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Delta {
    pub kind: Arc<str>,
    pub event: Event,
    pub id: Arc<str>,
    pub revision: i64,
    /// A removal discloses only the previous ID.
    pub row: Option<Seen>,
}

impl Delta {
    fn add(kind: Arc<str>, row: Seen, event: Event) -> Self {
        Self { kind, event, id: row.id.clone(), revision: row.revision, row: Some(row) }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Batch {
    /// An initial batch replaces the entire result, including after a gap or revocation.
    pub initial: bool,
    pub sequence: i64,
    pub changes: Vec<Delta>,
}

pub(crate) struct Stream {
    queries: Vec<Find>,
    window: bool,
    pub resumable: bool,
    wake: Subscription,
    sequence: i64,
    generation: u64,
    expires: Option<i64>,
    timer: Option<OwnedFd>,
    pending: Option<Batch>,
    first_day: Option<u8>,
}

impl Stream {
    pub fn new(door: &mut Door, find: Option<Find>, since: Option<i64>, first_day: Option<u8>, window: bool) -> Result<Self> {
        ensure!(first_day.is_none() || find.is_some(), "A weekly subscription needs a query.");
        let queries = if let Some(find) = find {
            door.check_fields(&find.kind, find.filters.iter().map(|(f, ..)| &**f))?;
            vec![find]
        } else {
            door.ready
                .program
                .needs
                .iter()
                .filter_map(|n| {
                    let Access::Read(k) = &n.access else { return None };
                    Some(Find { kind: k.clone(), ..Default::default() })
                })
                .collect()
        };
        let generation = door.store.gate_count();
        let at = now();
        let (wake, resumable) = Self::subscribe(door, &queries, at, window)?;
        let mut this = Self { first_day, queries, window, resumable, wake, sequence: since.unwrap_or(0), generation, expires: None, timer: None, pending: None };
        if since.is_none() || first_day.is_some() || !resumable || this.gap(door)? {
            this.pending = Some(this.snapshot(door, at)?);
        } else {
            this.arm(door.store.next_expiry(&door.ready, at)?)?;
        }
        Ok(this)
    }

    fn subscribe(door: &Door, queries: &[Find], at: i64, window: bool) -> Result<(Subscription, bool)> {
        let mut kinds = BTreeSet::new();
        if window {
            let mut layer = Door::new(&door.store, door.ready.clone());
            let owners = door.ready.version.parts.extra.get("otalk_reads").and_then(|v| v.as_object());
            for query in queries {
                let Some(via) = door.ready.vias.get(&query.kind) else { continue };
                if let Some(owners) = owners {
                    for (owner, reads) in owners {
                        if !reads.as_array().is_some_and(|names| names.iter().any(|n| n.as_str() == Some(&query.kind))) {
                            continue;
                        }
                        layer.scope.layer.clone_from(owner);
                        if layer.may_read_all_fields(&query.kind, at)? {
                            kinds.insert(via.kind.clone());
                            break;
                        }
                    }
                } else if door.may_read_all_fields(&query.kind, at)? {
                    kinds.insert(via.kind.clone());
                }
            }
            return Ok((door.store.subscribe_kinds(kinds)?, false));
        }
        let mut all = true;
        for query in queries {
            if let Some(via) = door.ready.vias.get(&query.kind)
                && door.may_observe(&query.kind, at)?
            {
                kinds.insert(via.kind.clone());
                // A sequence alone cannot identify the old subset of fields.
                // Replay only between two complete projections.
                all &= door.may_read_all_fields(&query.kind, at)?;
            } else {
                all = false;
            }
        }
        Ok((door.store.subscribe_kinds(kinds)?, all))
    }

    fn reset(&mut self, door: &mut Door) -> Result<()> {
        self.pending = None;
        self.generation = door.store.gate_count();
        door.refresh_binding()?;
        let at = now();
        // Drop subscriptions for revoked kinds. Keep a grant notification
        // so renewal can subscribe before reading its replacement snapshot.
        (self.wake, self.resumable) = Self::subscribe(door, &self.queries, at, self.window)?;
        self.pending = Some(self.snapshot(door, at)?);
        Ok(())
    }

    // Use wall time so suspend or a clock correction cannot delay a grant
    // expiry. The kernel wakes us on a discontinuous clock change, too.
    fn arm(&mut self, end: Option<i64>) -> Result<()> {
        self.expires = end;
        self.timer = match end {
            Some(end) => {
                let fd = timerfd_create(TimerfdClockId::Realtime, TimerfdFlags::CLOEXEC | TimerfdFlags::NONBLOCK)?;
                let spec = Itimerspec { it_interval: Timespec::default(), it_value: Timespec::try_from(Duration::from_millis(end.max(1) as u64))? };
                timerfd_settime(&fd, TimerfdTimerFlags::ABSTIME | TimerfdTimerFlags::CANCEL_ON_SET, &spec)?;
                Some(fd)
            }
            None => None,
        };
        Ok(())
    }

    fn gap(&self, door: &Door) -> Result<bool> {
        Ok(self.sequence < door.store.oldest_cursor()? || self.sequence > door.store.newest()?)
    }

    fn snapshot(&mut self, door: &mut Door, at: i64) -> Result<Batch> {
        let mut expiry = door.store.next_expiry(&door.ready, at)?;
        door.refresh_zone();
        if let Some(day) = self.first_day {
            let range = door.store.week(at, day)?;
            self.queries[0].between = Some(range);
            expiry = Some(expiry.map_or(range.1, |t| t.min(range.1)));
        }
        self.arm(expiry)?;
        if self.window {
            return Ok(Batch { initial: true, sequence: 0, changes: vec![] });
        }
        let (seq, rows) = door.snapshot(&self.queries, at)?;
        self.sequence = seq;
        let changes = rows.into_iter().map(|(k, s)| Delta::add(k, s, Event::Added)).collect();
        Ok(Batch { initial: true, sequence: seq, changes })
    }

    pub fn deadline(&self) -> Option<i64> {
        self.expires
    }

    pub fn invalid(&self, door: &Door) -> bool {
        self.generation != door.store.gate_count() || self.expires.is_some_and(|t| now() >= t)
    }

    pub fn next(&mut self, door: &mut Door, socket: &UnixStream) -> Result<Batch> {
        self.next_with(door, socket, Store::touched_since)
    }

    fn next_with(&mut self, door: &mut Door, socket: &UnixStream, mut load: impl FnMut(&Store, i64) -> Result<Vec<Touched>>) -> Result<Batch> {
        loop {
            if self.invalid(door) || (!self.window && self.gap(door)?) {
                self.reset(door)?;
                continue;
            }
            if let Some(batch) = self.pending.take() {
                return Ok(batch);
            }
            let latest = if self.window { self.sequence } else { door.store.newest()? };
            if self.sequence < latest {
                let mut changes = Vec::new();
                let since = self.sequence;
                let page = load(&door.store, since)?;
                for t in &page {
                    for query in &self.queries {
                        let (before, after) = door.project_change(query, t, now())?;
                        let mut old = before.into_iter().map(|s| s.id).collect::<BTreeSet<_>>();
                        for new in after {
                            // A lens can round away a change. The next edit still needs the new revision.
                            let event = if old.remove(&new.id) { Event::Updated } else { Event::Added };
                            changes.push(Delta::add(query.kind.clone(), new, event));
                        }
                        for id in old {
                            changes.push(Delta { kind: query.kind.clone(), event: Event::Removed, id, revision: t.seq, row: None });
                        }
                    }
                    self.sequence = t.seq;
                    if changes.len() >= 256 {
                        break;
                    }
                }
                // A legacy import can replace an occurrence after the gap
                // check. Refresh the snapshot even if a filter hides its new owner.
                if page.iter().any(|t| t.id.contains('@')) && since < door.store.oldest_cursor()? {
                    self.reset(door)?;
                    continue;
                }
                if page.is_empty() {
                    self.sequence = latest
                }
                if !changes.is_empty() && !self.invalid(door) {
                    return Ok(Batch { initial: false, sequence: self.sequence, changes });
                }
                continue;
            }
            let mut fds = vec![PollFd::new(socket, PollFlags::IN), PollFd::new(&self.wake, PollFlags::IN)];
            if let Some(timer) = &self.timer {
                fds.push(PollFd::new(timer, PollFlags::IN));
            }
            match poll(&mut fds, None) {
                Err(rustix::io::Errno::INTR) => continue,
                result => {
                    result?;
                }
            }
            ensure!(fds[0].revents().is_empty(), "The subscription closed.");
            let timer_fired = fds.get(2).is_some_and(|fd| !fd.revents().is_empty());
            if !fds[1].revents().is_empty() {
                self.wake.wait()?;
                if self.window {
                    self.pending = Some(Batch { initial: false, sequence: 0, changes: vec![] });
                }
            }
            if timer_fired {
                self.reset(door)?;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use otalk_store::{Archive, Archived, Edit, Long, Parts, Who, repeat};
    use serde_json::json;

    #[test]
    fn a_literal_imported_after_the_gap_check_replaces_the_watch_snapshot() -> Result<()> {
        let dir = tempfile::tempdir_in(std::env::var_os("TMPDIR").unwrap_or_else(|| "/var/tmp".into()))?;
        let db = Store::open(dir.path())?;
        let code = r#"app Hours {
            needs Event read because "Show the next meeting"
            view { for e in Event.all() { Text(e.title) } }
        }"#;
        let ready = db.bind("hours", Parts { title: "Hours".into(), code: code.into(), ..Default::default() }, 0)?;
        db.grant(&ready, &Access::Read("Event".into()), Long::Always, 0)?;
        let mut door = Door::new(&db, ready);
        let who = Who::default();
        let series = "atlas@work";
        let id = format!("{series}@{}", repeat::local(0, &db.zone()).0);
        let body = json!({"title":"Weekly","start":0,"end":3_600_000,"repeat":{"every":"week"}});
        db.edit(&[Edit::Add { kind: "Event".into(), id: series.into(), body }], &who)?;
        let find = Find { kind: "Event".into(), between: Some((0, 3_600_000)), ..Default::default() };
        let mut stream = Stream::new(&mut door, Some(find), None, None, false)?;
        let (socket, _keep) = UnixStream::pair()?;
        let first = stream.next(&mut door, &socket)?;
        assert_eq!(first.changes[0].id.as_ref(), id);
        db.edit(&[Edit::Add { kind: "Task".into(), id: "other".into(), body: json!({"text":"Other work"}) }], &who)?;
        let next = stream.next_with(&mut door, &socket, |db, since| {
            let body = json!({"title":"Imported","start":0,"end":3_600_000});
            let old = Archived { kind: "Event".into(), id: id.as_str().into(), revision: 1, body: Arc::new(body) };
            db.import(&Archive { format: 1, records: vec![old], excluded: vec![], retained_by_source: vec![] }, &who)?;
            db.touched_since(since)
        })?;
        assert!(next.initial);
        assert_eq!(next.changes.len(), 1);
        assert_eq!(next.changes[0].row.as_ref().unwrap().body["title"], "Imported");
        Ok(())
    }
}

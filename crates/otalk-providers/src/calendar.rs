//! A calendar grant covers one calendar and seven days on the viewer's
//! clock. Calendar's engine expands the original series and overrides.

use std::{collections::BTreeMap, sync::Arc};

use jiff::{Timestamp, Zoned, civil::Date, tz::TimeZone};
use olo_calendar::{
    dav,
    event::{self, Status, When},
    ical::{Component, Line},
    store::{self, Kept},
};
use serde_json::{Value, json};

use crate::{Approval, Error, Grant, Kind, MAX_BYTES, MAX_ROWS, Request, Result, Row, id};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Access {
    Availability,
    Meetings,
    MoveOccurrence,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Interval {
    pub start: i64,
    pub end: i64,
}

#[derive(Clone)]
pub struct Meeting {
    pub title: String,
    pub start: When,
    pub end: When,
    key: String,
    href: String,
    uid: String,
    recurrence: Option<When>,
    etag: String,
}

impl Meeting {
    pub fn id(&self) -> &str {
        &self.key
    }

    pub fn version(&self) -> &str {
        &self.etag
    }

    fn editable_id(&self) -> Option<&When> {
        self.recurrence.as_ref().filter(|_| !self.uid.is_empty() && !self.etag.is_empty())
    }

    fn row(&self, viewer: &TimeZone) -> Row {
        let kind = match self.start {
            When::Date(_) => "date",
            When::Floating(_) => "floating",
            When::Zoned(_) => "zoned",
        };
        Row {
            id: self.key.clone(),
            body: json!({
                "title": self.title, "timeKind": kind,
                "start": millis(&self.start.moment(viewer)), "end": millis(&self.end.moment(viewer)),
                "startsAt": local(&self.start), "endsAt": local(&self.end),
            }),
        }
    }
}

pub enum Week {
    Meetings(Vec<Meeting>),
    Availability { busy: Vec<Interval>, free: Vec<Interval> },
}

pub struct Calendar {
    grant: Grant,
    source: Kept,
    from: Zoned,
    to: Zoned,
}

fn failure(error: dav::Error) -> Error {
    match error {
        dav::Error::Changed => Error::Conflict,
        dav::Error::Gone => Error::Missing,
        dav::Error::SignIn => Error::Denied,
        dav::Error::Status(429) => Error::RateLimited,
        _ => Error::Unavailable,
    }
}

// During a spring clock change a floating 02:30 can resolve to 03:30.
// Keep the authored wall time and the rule's original occurrence start.
fn authored(event: &event::Event, occurrence: &event::Occurrence) -> Result<(When, When)> {
    let Some(start) = occurrence.id.as_ref().filter(|_| occurrence.changed.is_none()) else {
        return Ok((event.start.clone(), event.end.clone()));
    };
    let end = match &event.end {
        When::Zoned(z) => When::Zoned(occurrence.end.with_time_zone(z.time_zone().clone())),
        other => {
            let span = event.end.local().since(event.start.local()).map_err(|_| Error::Invalid)?;
            other.at(start.local().checked_add(span).map_err(|_| Error::Invalid)?)
        }
    };
    Ok((start.clone(), end))
}

fn validate_move(from: &Zoned, to: &Zoned, previous: (&When, &When), proposed: (&When, &When)) -> Result<()> {
    let (start, end) = proposed;
    let (s, e) = (start.moment(from.time_zone()), end.moment(from.time_zone()));
    let valid = |a: &When, b: &When| std::mem::discriminant(a) == std::mem::discriminant(b) && When::read(&b.line("DTSTART")).as_ref() == Some(b);
    if s >= e || s < *from || e > *to || !valid(previous.0, start) || !valid(previous.1, end) {
        return Err(Error::Invalid);
    }
    Ok(())
}

// A preview needs the granted week and the clocks of movable occurrences.
// It never needs a server connection, calendar component or version token.
pub(super) struct Moves {
    from: Zoned,
    to: Zoned,
    occurrences: BTreeMap<String, (When, When)>,
}

impl Moves {
    pub(super) fn simulate(&self, row: &mut Row, changes: &Value) -> Result<()> {
        let (old_start, old_end) = self.occurrences.get(&row.id).ok_or(Error::ReadOnly)?;
        let viewer = self.from.time_zone();
        let parse = |key: &str, original: &When| -> Result<When> {
            let value = changes[key].as_i64().ok_or(Error::Invalid)?;
            if millis(&original.moment(viewer)) == value {
                return Ok(original.clone());
            }
            let instant = Timestamp::from_millisecond(value).map_err(|_| Error::Invalid)?;
            let when = match original {
                When::Zoned(z) => When::Zoned(instant.to_zoned(z.time_zone().clone())),
                other => other.at(instant.to_zoned(viewer.clone()).datetime()),
            };
            // A date can represent only its first instant. A repeated
            // hour on a floating clock must also round-trip exactly.
            if millis(&when.moment(viewer)) != value {
                return Err(Error::Invalid);
            }
            Ok(when)
        };
        let (start, end) = (parse("start", old_start)?, parse("end", old_end)?);
        validate_move(&self.from, &self.to, (old_start, old_end), (&start, &end))?;
        row.body["start"] = changes["start"].clone();
        row.body["end"] = changes["end"].clone();
        for (name, value) in [("startsAt", start), ("endsAt", end)] {
            if let Some(field) = row.body.get_mut(name) {
                *field = Value::String(local(&value));
            }
        }
        Ok(())
    }
}

/// A civil date, a floating wall time or a timestamp with its zone.
pub(crate) fn local(when: &When) -> String {
    match when {
        When::Date(day) => day.to_string(),
        When::Floating(t) => t.to_string(),
        When::Zoned(z) => z.to_string(),
    }
}

fn millis(z: &Zoned) -> i64 {
    z.timestamp().as_millisecond()
}

impl Calendar {
    pub fn open(approval: Approval, access: Access, source: Kept, first: Date, viewer: TimeZone) -> Result<Self> {
        let end = first.checked_add(jiff::Span::new().days(7)).map_err(|_| Error::Invalid)?;
        let midnight = |d: Date| d.at(0, 0, 0, 0).to_zoned(viewer.clone()).map_err(|_| Error::Invalid);
        let kind = if access == Access::Availability { Kind::Busy } else { Kind::Meeting };
        let grant = Grant::new(approval, kind, source.writable && access == Access::MoveOccurrence);
        Ok(Self { grant, source, from: midnight(first)?, to: midnight(end)? })
    }

    pub fn grant(&self) -> &Grant {
        &self.grant
    }

    /// The native Calendar service owns the authenticated server. Reuse
    /// the sync token on reconnect and discard rows from an older revision.
    pub fn sync(&mut self, request: &Request, server: &dav::Server) -> Result<()> {
        self.grant.clone().refresh(request, || {
            self.source.sync(server).map_err(failure)?;
            self.project(request).map(|_| ())
        })
    }

    pub fn week(&self, request: &Request) -> Result<Week> {
        self.grant.refresh(request, || self.project(request))
    }

    fn project(&self, request: &Request) -> Result<Week> {
        let week = self.expand(request)?;
        let viewer = self.from.time_zone();
        let rows = match &week {
            Week::Meetings(list) => list.iter().map(|m| m.row(viewer)).collect(),
            Week::Availability { busy, .. } => busy.iter().map(|b| Row { id: id((b.start, b.end)), body: json!({"start": b.start, "end": b.end}) }).collect(),
        };
        let mut snapshot = self.grant.prepare(rows)?;
        if let Week::Meetings(list) = &week
            && self.grant.0.writable
            && self.grant.allows("start")
            && self.grant.allows("end")
        {
            let occurrences = list.iter().filter(|m| m.editable_id().is_some()).map(|m| (m.key.clone(), (m.start.clone(), m.end.clone()))).collect();
            snapshot.moves = Some(Arc::new(Moves { from: self.from.clone(), to: self.to.clone(), occurrences }));
        }
        self.grant.publish_snapshot(request, snapshot)?;
        Ok(week)
    }

    fn expand(&self, request: &Request) -> Result<Week> {
        let viewer = self.from.time_zone();
        let mut busy = Vec::new();
        let mut meetings = Vec::new();
        for (href, record) in &self.source.items {
            self.grant.check(request)?;
            if record.ics.len() > MAX_BYTES {
                return Err(Error::Limit);
            }
            let Some(stored) = store::read(href, &record.ics) else { continue };
            if stored.event.status == Status::Cancelled {
                continue;
            }
            for occurrence in event::occurrences(&stored.event, &stored.overrides, &self.from, &self.to, viewer) {
                if busy.len() + meetings.len() >= MAX_ROWS {
                    return Err(Error::Limit);
                }
                let event = occurrence.changed.map_or(&stored.event, |i| &stored.overrides[i]);
                if self.grant.0.kind == Kind::Busy {
                    if !event.free {
                        let start = millis(&occurrence.start).max(millis(&self.from));
                        let end = millis(&occurrence.end).min(millis(&self.to));
                        if start < end {
                            busy.push(Interval { start, end });
                        }
                    }
                    continue;
                }
                let (start, end) = authored(event, &occurrence)?;
                let recurrence = occurrence.id.or_else(|| event.recurrence_id.clone());
                let stamp = recurrence.as_ref().map(|w| w.line("RECURRENCE-ID").write());
                let key = id((&self.source.account, &self.source.href, &event.uid, stamp));
                meetings.push(Meeting { key, href: href.clone(), uid: event.uid.clone(), recurrence, title: event.summary.clone(), start, end, etag: record.etag.clone() });
                request.progress(meetings.len());
            }
        }
        self.grant.check(request)?;
        if self.grant.0.kind == Kind::Meeting {
            meetings.sort_by_cached_key(|m| millis(&m.start.moment(viewer)));
            return Ok(Week::Meetings(meetings));
        }
        busy.sort_by_key(|i| i.start);
        let mut merged: Vec<Interval> = Vec::new();
        let mut free = Vec::new();
        let mut cursor = millis(&self.from);
        for interval in busy {
            if let Some(last) = merged.last_mut()
                && interval.start <= last.end
            {
                last.end = last.end.max(interval.end);
            } else {
                if cursor < interval.start {
                    free.push(Interval { start: cursor, end: interval.start });
                }
                merged.push(interval);
            }
            cursor = cursor.max(interval.end);
        }
        if cursor < millis(&self.to) {
            free.push(Interval { start: cursor, end: millis(&self.to) });
        }
        Ok(Week::Availability { busy: merged, free })
    }

    /// The only write targets one occurrence in the granted week. A
    /// successful PUT must use the ETag of the version the user saw.
    pub fn move_occurrence(&mut self, request: &Request, server: &dav::Server, base: &Meeting, start: When, end: When, now: Timestamp) -> Result<()> {
        self.grant.writing(request)?;
        if !self.grant.allows("start") || !self.grant.allows("end") {
            return Err(Error::Denied);
        }
        let Week::Meetings(meetings) = self.expand(request)? else { return Err(Error::Denied) };
        let current = meetings.iter().find(|m| m.key == base.key).ok_or(Error::Missing)?;
        if current.etag != base.etag || current.href != base.href {
            return Err(Error::Conflict);
        }
        let viewer = self.from.time_zone();
        let rid = current.editable_id().ok_or(Error::ReadOnly)?;
        validate_move(&self.from, &self.to, (&current.start, &current.end), (&start, &end))?;
        if current.start == start && current.end == end {
            return Ok(());
        }
        self.grant.check(request)?;
        let changed = self
            .source
            .change(server, &current.href, |cal| {
                let entry = override_for(cal, &current.uid, rid, viewer)?;
                let sequence = entry.text("SEQUENCE").as_deref().unwrap_or("0").parse::<u32>().ok().and_then(|s| s.checked_add(1)).ok_or(dav::Error::Changed)?;
                entry.set(Line::new("SEQUENCE", sequence.to_string()));
                entry.set(start.line("DTSTART"));
                entry.set(end.line("DTEND"));
                entry.remove("DURATION");
                event::stamp(entry, now);
                #[cfg(test)]
                crate::recovery::interrupt(crate::recovery::Cut::BeforePut);
                Ok(())
            })
            .map_err(|e| match e {
                dav::Error::Network(_) | dav::Error::Answer(_) => Error::Uncertain,
                other => failure(other),
            });
        #[cfg(test)]
        if changed.is_ok() {
            crate::recovery::interrupt(crate::recovery::Cut::AfterPut);
        }
        if matches!(changed, Ok(()) | Err(Error::Conflict)) {
            self.project(request).inspect_err(|_| self.grant.invalidate())?;
        } else {
            self.grant.invalidate();
        }
        changed
    }
}

/// Keep organizer, attendees, alarms and extension lines in the original
/// component. Only a new exception starts with a copy of the series.
fn override_for<'a>(cal: &'a mut Component, uid: &str, rid: &When, viewer: &TimeZone) -> std::result::Result<&'a mut Component, dav::Error> {
    let mut found = None;
    let mut master = None;
    for (i, c) in cal.children.iter().enumerate() {
        if c.name != "VEVENT" {
            continue;
        }
        if c.text("UID").as_deref() != Some(uid) {
            return Err(dav::Error::Changed);
        }
        if let Some(line) = c.get("RECURRENCE-ID") {
            if event::same(&When::read(line).ok_or(dav::Error::Changed)?, rid, viewer) && (line.param("RANGE").is_some() || found.replace(i).is_some()) {
                return Err(dav::Error::Changed);
            }
        } else if master.replace(i).is_some() {
            return Err(dav::Error::Changed);
        }
    }
    let i = match found {
        Some(i) => i,
        None => {
            let mut one = cal.children[master.ok_or(dav::Error::Changed)?].clone();
            for name in ["RRULE", "EXDATE", "RDATE", "EXRULE"] {
                one.remove(name);
            }
            one.set(rid.line("RECURRENCE-ID"));
            cal.children.push(one);
            cal.children.len() - 1
        }
    };
    Ok(&mut cal.children[i])
}

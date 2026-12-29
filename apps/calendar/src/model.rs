//! What the window shows: every calendar kept (`olo_calendar::store`),
//! read, each in its colour, and their events' occurrences between two
//! days on the person's own clock.

use std::sync::Arc;

use jiff::{
    civil::{Date, DateTime},
    tz::TimeZone,
};
use olo_calendar::{
    event::{self, Event, Status, When},
    store::{Kept, Stored},
};
use olo_theme::Hue;

pub use olo_calendar::store::{CalendarId, Choices};

/// A calendar kept, read.
#[derive(Debug, Clone)]
pub struct Cal {
    pub id: Arc<CalendarId>,
    pub kept: Kept,
    pub events: Vec<Stored>,
}

impl Cal {
    /// Every event of `kept` read (off the UI thread: a calendar can
    /// hold thousands).
    pub fn read(kept: Kept) -> Cal {
        let id = Arc::new(CalendarId::from(&kept));
        Cal { id, events: kept.events(), kept }
    }
}

/// The colours calendars take in turn where their server says none.
const TURN: [Hue; 8] = [Hue::Blue, Hue::Green, Hue::Red, Hue::Purple, Hue::Orange, Hue::Teal, Hue::Pink, Hue::Brown];

pub fn hue_named(name: &str) -> Option<Hue> {
    Hue::ALL.into_iter().find(|h| h.name().eq_ignore_ascii_case(name))
}

/// The look's colour nearest "#RRGGBB" (a server's colour for a
/// calendar): Olo draws each calendar in one of its look's own colours,
/// so it reads in every look by day and by night.
pub fn hue_of(color: &str) -> Option<Hue> {
    let hex = color.strip_prefix('#')?;
    let n = u32::from_str_radix(hex.get(..6)?, 16).ok()?;
    let (r, g, b) = (((n >> 16) & 255) as f32 / 255.0, ((n >> 8) & 255) as f32 / 255.0, (n & 255) as f32 / 255.0);
    let (max, min) = (r.max(g).max(b), r.min(g).min(b));
    let (light, spread) = ((max + min) / 2.0, max - min);
    let saturation = if spread == 0.0 { 0.0 } else { spread / (1.0 - (2.0 * light - 1.0).abs()) };
    if saturation < 0.16 {
        return Some(Hue::Gray);
    }
    let angle = 60.0
        * if max == r {
            ((g - b) / spread).rem_euclid(6.0)
        } else if max == g {
            (b - r) / spread + 2.0
        } else {
            (r - g) / spread + 4.0
        };
    Some(match angle {
        // (A dark, dull orange is brown.)
        a if (12.0..48.0).contains(&a) && light < 0.42 && saturation < 0.75 => Hue::Brown,
        a if a < 12.0 => Hue::Red,
        a if a < 42.0 => Hue::Orange,
        a if a < 68.0 => Hue::Yellow,
        a if a < 160.0 => Hue::Green,
        a if a < 198.0 => Hue::Teal,
        a if a < 258.0 => Hue::Blue,
        a if a < 300.0 => Hue::Purple,
        a if a < 345.0 => Hue::Pink,
        _ => Hue::Red,
    })
}

/// One time an event happens, as the views draw it.
#[derive(Debug, Clone, PartialEq)]
pub struct Shown {
    /// Which calendar (in the book) and which event there.
    pub cal: usize,
    pub calendar: Arc<CalendarId>,
    pub href: Arc<str>,
    pub title: Arc<str>,
    pub location: Arc<str>,
    /// On the person's clock; the end isn't part of it.
    pub start: DateTime,
    pub end: DateTime,
    pub all_day: bool,
    pub hue: Hue,
    /// Which of a repeating event's it is.
    pub id: Option<When>,
    pub repeats: bool,
    pub tentative: bool,
    /// The person is one of its guests: what they've answered (not yet,
    /// too). None: it isn't an invitation of theirs.
    pub going: Option<olo_calendar::event::Answer>,
    /// The account may change the organizer’s event fields.
    pub editable: bool,
    /// Takes no time (shown lighter).
    pub free: bool,
}

impl Shown {
    /// What tells it from every other occurrence shown (a selection's).
    pub fn key(&self) -> crate::Key {
        (self.calendar.clone(), self.href.clone(), self.id.as_ref().map_or(self.start, |w| w.local()))
    }

    /// The days it's on: its first, and its last (an event ending at
    /// midnight isn't on the day that starts then).
    pub fn days(&self) -> (Date, Date) {
        let first = self.start.date();
        let last = if self.end > self.start && self.end.time() == jiff::civil::Time::midnight() { self.end.date().yesterday().unwrap_or(first) } else { self.end.date() };
        (first, last.max(first))
    }

    /// Drawn as a bar across its days (an all-day event, or one on more
    /// than a day), not as a time and a title in one.
    pub fn bar(&self) -> bool {
        let (first, last) = self.days();
        self.all_day || first != last
    }
}

/// Every calendar kept, in the order shown: by account (as they were
/// added), then by name.
#[derive(Debug, Clone, Default)]
pub struct Book {
    pub cals: Vec<Arc<Cal>>,
}

/// What an occurrence shows of the event it's of.
#[derive(Clone)]
struct Said {
    title: Arc<str>,
    location: Arc<str>,
    tentative: bool,
    going: Option<olo_calendar::event::Answer>,
    editable: bool,
    free: bool,
}

/// What a search found: the occurrences listed, in order; how many
/// there were in all; and which of the list is the first from today on
/// (its length: none is).
#[derive(Debug, Default, Clone)]
pub struct Found {
    pub list: Arc<Vec<Shown>>,
    pub total: usize,
    pub upcoming: usize,
}

impl Book {
    pub fn position(&self, id: &CalendarId) -> Option<usize> {
        self.cals.iter().position(|c| *c.id == *id)
    }

    /// The ordinary Show command needs an account only for shared URLs.
    pub fn shared(&self, id: &CalendarId) -> bool {
        self.cals.iter().any(|c| c.id.href == id.href && c.id.account != id.account)
    }

    /// `cals`, with the accounts in `order` (their ids).
    pub fn new(mut cals: Vec<Arc<Cal>>, order: &[String]) -> Book {
        let place = |c: &Cal| order.iter().position(|id| *id == c.kept.account).unwrap_or(usize::MAX);
        cals.sort_by(|a, b| (place(a), a.kept.name.to_lowercase(), &a.kept.href).cmp(&(place(b), b.kept.name.to_lowercase(), &b.kept.href)));
        Book { cals }
    }

    /// With `account`'s calendars now `theirs` (the others as they were,
    /// nothing of them read again).
    pub fn with(&self, account: &str, theirs: Vec<Cal>, order: &[String]) -> Book {
        let others = self.cals.iter().filter(|c| c.kept.account != account).cloned();
        Book::new(others.chain(theirs.into_iter().map(Arc::new)).collect(), order)
    }

    /// Calendar `i`'s colour: the person's own, else the look's nearest
    /// its server's, else one of its own by its place.
    pub fn hue(&self, i: usize, choices: &Choices) -> Hue {
        let Some(c) = self.cals.get(i) else { return Hue::Blue };
        choices.hues.get(&c.kept.href).and_then(|n| hue_named(n)).or_else(|| c.kept.color.as_deref().and_then(hue_of)).unwrap_or(TURN[i % TURN.len()])
    }

    /// The occurrences on the days from `from` to `to` (not `to` itself)
    /// of every calendar shown, in order: by start, the longer first.
    pub fn shown(&self, from: Date, to: Date, zone: &TimeZone, me: &[(String, String)], choices: &Choices) -> Vec<Shown> {
        self.shown_where(from, to, zone, me, choices, |_| true, || false)
    }

    /// What a search finds (Find): the occurrences from `from` to `to`
    /// of the calendars shown whose title, place or notes have every
    /// word of `query`, in order; an occurrence changed by itself by its
    /// own words. Of more than `most` (the most that's any use to list),
    /// the ones round `today`: a quarter before it, the rest from it on.
    /// Given up (nothing found) as soon as `stop` says so: a search the
    /// next letter typed has overtaken.
    pub fn find(&self, query: &olo_kit::search::Query, span: (Date, Date), today: Date, zone: &TimeZone, me: &[(String, String)], choices: &Choices, most: usize, stop: impl Fn() -> bool) -> Found {
        let mut list = self.shown_where(span.0, span.1, zone, me, choices, |e| query.words_in(&[&e.summary, &e.location, &e.description]), stop);
        let total = list.len();
        let now = today.at(0, 0, 0, 0);
        let mut upcoming = list.partition_point(|s| s.start < now);
        if total > most {
            let end = (upcoming.saturating_sub(most / 4) + most).min(total);
            let start = end - most;
            list.truncate(end);
            list.drain(..start);
            upcoming -= start;
        }
        Found { list: Arc::new(list), total, upcoming }
    }

    /// [`Book::shown`], of the events (or the occurrences changed by
    /// themselves) that `keep` keeps: one none of whose forms it keeps
    /// has no occurrence worked out at all.
    fn shown_where(&self, from: Date, to: Date, zone: &TimeZone, me: &[(String, String)], choices: &Choices, keep: impl Fn(&Event) -> bool, stop: impl Fn() -> bool) -> Vec<Shown> {
        let (Ok(a), Ok(b)) = (from.at(0, 0, 0, 0).to_zoned(zone.clone()), to.at(0, 0, 0, 0).to_zoned(zone.clone())) else { return Vec::new() };
        let mut out = Vec::new();
        for (i, cal) in self.cals.iter().enumerate() {
            if !choices.shows(&cal.id) {
                continue;
            }
            let hue = self.hue(i, choices);
            let address = me.iter().find(|(account, _)| account == &cal.kept.account).map(|(_, address)| address.as_str());
            for stored in &cal.events {
                if stored.event.status == Status::Cancelled {
                    continue;
                }
                if !keep(&stored.event) && !stored.overrides.iter().any(&keep) {
                    continue;
                }
                if stop() {
                    return Vec::new();
                }
                let href: Arc<str> = Arc::from(stored.href.as_str());
                // What an occurrence says of its event: worked out once
                // for the event's own (every occurrence not changed by
                // itself), not anew for each.
                let said = |e: &Event| -> Option<Said> {
                    if !keep(e) {
                        return None;
                    }
                    let organizer = e.organizer.as_ref().or(stored.event.organizer.as_ref());
                    let organizes = organizer.is_some_and(|o| address.is_some_and(|address| o.address.eq_ignore_ascii_case(address)));
                    let mine = address.filter(|_| !organizes).and_then(|address| e.attendees.iter().find(|p| p.address.eq_ignore_ascii_case(address)));
                    let invited = mine.is_some() || address.is_some_and(|address| stored.event.attendees.iter().any(|p| p.address.eq_ignore_ascii_case(address)));
                    let editable = cal.kept.writable && (organizes || (organizer.is_none() && !invited));
                    Some(Said {
                        title: Arc::from(if e.summary.trim().is_empty() { "(No title)" } else { e.summary.trim() }),
                        location: Arc::from(e.location.trim()),
                        tentative: e.status == Status::Tentative,
                        going: mine.map(|p| p.answer),
                        editable,
                        free: e.free,
                    })
                };
                let mut own: Option<Option<Said>> = None;
                let repeats = stored.event.repeats || !stored.event.rdates.is_empty();
                for o in event::occurrences(&stored.event, &stored.overrides, &a, &b, zone) {
                    let it = match o.changed.and_then(|i| stored.overrides.get(i)) {
                        Some(e) => said(e),
                        None => own.get_or_insert_with(|| said(&stored.event)).clone(),
                    };
                    let Some(it) = it else { continue };
                    out.push(Shown {
                        cal: i,
                        calendar: cal.id.clone(),
                        href: href.clone(),
                        title: it.title,
                        location: it.location,
                        start: o.start.datetime(),
                        end: o.end.datetime(),
                        all_day: o.all_day,
                        hue,
                        id: o.id,
                        repeats,
                        tentative: it.tentative,
                        going: it.going,
                        editable: it.editable,
                        free: it.free,
                    });
                }
            }
        }
        out.sort_by(|x, y| (x.start, std::cmp::Reverse(x.end), &x.title).cmp(&(y.start, std::cmp::Reverse(y.end), &y.title)));
        out
    }

    /// The event an occurrence is of.
    pub fn stored(&self, shown: &Shown) -> Option<&Stored> {
        self.cals.get(self.position(&shown.calendar)?)?.events.iter().find(|s| *s.href == *shown.href)
    }

    /// A guest copy with only a detached occurrence still has a
    /// recurrence ID. Its own DTSTART may be the meeting's moved time.
    pub fn invitation_occurrence(&self, shown: &Shown) -> (Option<When>, bool) {
        if shown.repeats && shown.id.is_some() {
            return (shown.id.clone(), true);
        }
        let stored = self.stored(shown);
        let id = shown.id.clone().or_else(|| {
            let event = &stored?.event;
            event.recurrence_id.clone().or_else(|| shown.repeats.then(|| event.start.clone()))
        });
        let ask_scope = id.is_some() && (shown.repeats || stored.is_some_and(|s| !s.overrides.is_empty()));
        (id, ask_scope)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use olo_calendar::store::Item;

    /// Find: every word, in the title, the place or the notes, whatever
    /// its case (the kit's search, as every app's); a hidden calendar's
    /// not found; no more than asked for.
    #[test]
    fn what_a_search_finds() {
        let zone = TimeZone::get("Europe/Amsterdam").unwrap();
        let work = kept(
            "Work",
            None,
            &[
                "DTSTART;TZID=Europe/Amsterdam:20261118T140000\nDTEND;TZID=Europe/Amsterdam:20261118T153000\nSUMMARY:Design review\nLOCATION:Room 2\nDESCRIPTION:The new month view",
                "DTSTART;TZID=Europe/Amsterdam:20261116T093000\nDTEND;TZID=Europe/Amsterdam:20261116T094500\nRRULE:FREQ=DAILY;COUNT=5\nSUMMARY:Standup",
                "DTSTART;TZID=Europe/Amsterdam:20261120T120000\nDTEND;TZID=Europe/Amsterdam:20261120T130000\nSUMMARY:Déjeuner avec Kim\nLOCATION:Café Review",
            ],
        );
        let book = Book::new(vec![Arc::new(Cal::read(work))], &["a".to_owned()]);
        let (from, to) = (jiff::civil::date(2026, 1, 1), jiff::civil::date(2027, 12, 31));
        let today = jiff::civil::date(2026, 11, 18);
        let find = |text: &str, choices: &Choices| -> Vec<String> {
            let q = olo_kit::search::Query::parse(text, &[]);
            book.find(&q, (from, to), today, &zone, &[], choices, 100, || false).list.iter().map(|s| format!("{} {}", s.start.strftime("%d"), s.title)).collect()
        };
        let all = Choices::default();
        assert_eq!(find("review", &all), ["18 Design review", "20 Déjeuner avec Kim"]);
        assert_eq!(find("month view", &all), ["18 Design review"]);
        assert_eq!(find("KIM café", &all), ["20 Déjeuner avec Kim"]);
        assert_eq!(find("standup", &all).len(), 5);
        assert_eq!(find("review nothing", &all), [] as [String; 0]);
        let mut hidden = Choices::default();
        hidden.hidden.insert(book.cals[0].kept.href.clone());
        assert!(find("review", &hidden).is_empty());
        // Of more than there's room to list: the ones round today (a
        // quarter of them before it), and how many there were.
        let q = olo_kit::search::Query::parse("standup", &[]);
        let some = book.find(&q, (from, to), today, &zone, &[], &all, 4, || false);
        let days: Vec<i8> = some.list.iter().map(|s| s.start.day()).collect();
        assert_eq!((days, some.total, some.upcoming), (vec![17, 18, 19, 20], 5, 1));
        // (All of them: the first from today on is the third.)
        let every = book.find(&q, (from, to), today, &zone, &[], &all, 100, || false);
        assert_eq!((every.list.len(), every.total, every.upcoming), (5, 5, 2));
        // (With none left to come: the last ones.)
        let late = book.find(&q, (from, to), jiff::civil::date(2027, 1, 1), &zone, &[], &all, 2, || false);
        assert_eq!((late.list.iter().map(|s| s.start.day()).collect::<Vec<_>>(), late.upcoming), (vec![19, 20], 2));
        // Overtaken: given up.
        assert!(book.find(&q, (from, to), today, &zone, &[], &all, 100, || true).list.is_empty());
    }

    /// An invitation shows the calendar account's answer, even when
    /// another signed-in account appears first on the guest list.
    #[test]
    fn what_the_person_answered() {
        let zone = TimeZone::get("Europe/Amsterdam").unwrap();
        let at = |h: u8, more: &str| format!("DTSTART;TZID=Europe/Amsterdam:20261118T{h:02}0000\nDTEND;TZID=Europe/Amsterdam:20261118T{h:02}3000\n{more}");
        let mut work = kept(
            "Work",
            None,
            &[
                &at(9, "SUMMARY:Mine"),
                &at(10, "SUMMARY:Asked\nORGANIZER:mailto:kim@example.org\nATTENDEE;PARTSTAT=NEEDS-ACTION:mailto:Me@Example.org"),
                &at(11, "SUMMARY:Declined\nATTENDEE;PARTSTAT=ACCEPTED:mailto:dana@example.org\nATTENDEE;PARTSTAT=DECLINED:mailto:me@example.org"),
                &at(12, "SUMMARY:Others\nATTENDEE;PARTSTAT=ACCEPTED:mailto:kim@example.org"),
            ],
        );
        work.writable = true;
        let book = Book::new(vec![Arc::new(Cal::read(work))], &["a".to_owned()]);
        let day = jiff::civil::date(2026, 11, 18);
        let accounts = [("a".to_owned(), "me@example.org".to_owned()), ("b".to_owned(), "dana@example.org".to_owned())];
        let shown = book.shown(day, day.tomorrow().unwrap(), &zone, &accounts, &Choices::default());
        use olo_calendar::event::Answer;
        let going: Vec<(&str, Option<Answer>)> = shown.iter().map(|s| (&*s.title, s.going)).collect();
        assert_eq!(going, [("Mine", None), ("Asked", Some(Answer::NotYet)), ("Declined", Some(Answer::No)), ("Others", None)]);
        assert_eq!(shown.iter().map(|occurrence| occurrence.editable).collect::<Vec<_>>(), [true, false, false, true]);
    }

    #[test]
    fn an_invitation_to_one_occurrence_names_its_original_time() {
        let mut work = kept("Work", None, &[
            "SUMMARY:Moved meeting\nDTSTART:20261118T150000Z\nDTEND:20261118T160000Z\nRECURRENCE-ID:20261118T140000Z\nORGANIZER:mailto:sam@example.org\nATTENDEE;PARTSTAT=NEEDS-ACTION:mailto:ana@example.org",
        ]);
        work.writable = true;
        let account = ("a".to_owned(), "ana@example.org".to_owned());
        let book = |kept| Book::new(vec![Arc::new(Cal::read(kept))], std::slice::from_ref(&account.0));
        let day = jiff::civil::date(2026, 11, 18);
        let shown_by = |book: &Book| book.shown(day, day.tomorrow().unwrap(), &TimeZone::UTC, std::slice::from_ref(&account), &Choices::default());
        let single = book(work.clone());
        let shown = shown_by(&single);
        let [meeting] = shown.as_slice() else { panic!("expected one meeting, got {shown:?}") };
        assert_eq!(meeting.going, Some(event::Answer::NotYet));
        assert!(!meeting.repeats);
        assert_eq!(meeting.start, day.at(15, 0, 0, 0));
        let (id, ask_scope) = single.invitation_occurrence(meeting);
        assert_eq!(id.map(|id| id.local()), Some(day.at(14, 0, 0, 0)));
        assert!(!ask_scope);

        let item = work.items.values_mut().next().unwrap();
        item.ics = item.ics.replace("END:VCALENDAR", "BEGIN:VEVENT\nUID:Work0\nSUMMARY:Also invited\nDTSTART:20261118T170000Z\nDTEND:20261118T180000Z\nRECURRENCE-ID:20261118T170000Z\nORGANIZER:mailto:sam@example.org\nATTENDEE;PARTSTAT=NEEDS-ACTION:mailto:ana@example.org\nEND:VEVENT\nEND:VCALENDAR");
        let multiple = book(work);
        let shown = shown_by(&multiple);
        assert_eq!(shown.len(), 2);
        assert!(shown.iter().all(|meeting| multiple.invitation_occurrence(meeting).1));
    }

    #[test]
    fn a_servers_colour_is_the_looks_nearest() {
        for (color, hue) in [
            ("#4285F4", Hue::Blue),
            ("#0B8043", Hue::Green),
            ("#D50000", Hue::Red),
            ("#F4511E", Hue::Orange),
            ("#F6BF26", Hue::Yellow),
            ("#8E24AA", Hue::Purple),
            ("#E67C73", Hue::Red),
            ("#039BE5", Hue::Blue),
            ("#33B679", Hue::Green),
            ("#616161", Hue::Gray),
            ("#795548", Hue::Brown),
            ("#D81B60", Hue::Pink),
            ("#009688", Hue::Teal),
            ("#3F51B5FF", Hue::Blue),
        ] {
            assert_eq!(hue_of(color), Some(hue), "{color}");
        }
        assert_eq!((hue_of("blue"), hue_of("#12"), hue_named("teal"), hue_named("mauve")), (None, None, Some(Hue::Teal), None));
    }

    fn kept(name: &str, color: Option<&str>, events: &[&str]) -> Kept {
        let mut k = Kept { account: "a".into(), href: format!("https://x/{name}/"), name: name.into(), color: color.map(str::to_owned), ..Default::default() };
        for (i, body) in events.iter().enumerate() {
            let ics = format!("BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:{name}{i}\n{body}\nEND:VEVENT\nEND:VCALENDAR\n");
            k.items.insert(format!("https://x/{name}/{i}.ics"), Item { etag: "e".into(), ics });
        }
        k
    }

    /// Every calendar's occurrences together, in order, each in its
    /// calendar's colour; a hidden calendar's left out; an event ending at
    /// midnight isn't on the next day.
    #[test]
    fn every_calendar_in_one() {
        let zone = TimeZone::get("Europe/Amsterdam").unwrap();
        let home = kept("Home", Some("#0B8043"), &["DTSTART;VALUE=DATE:20261120\nDTEND;VALUE=DATE:20261123\nSUMMARY:Away", "DTSTART:20261120T170000Z\nDTEND:20261120T230000Z\nSUMMARY:Party"]);
        let work = kept(
            "Work",
            None,
            &[
                "DTSTART;TZID=Europe/Amsterdam:20261116T090000\nDTEND;TZID=Europe/Amsterdam:20261116T093000\nRRULE:FREQ=DAILY;COUNT=5\nSUMMARY:Standup",
                "DTSTART:20261120T130000Z\nDTEND:20261120T140000Z\nSUMMARY: ",
            ],
        );
        let order = ["a".to_owned()];
        let mut choices = Choices::default();
        let book = Book::new(vec![Arc::new(Cal::read(work.clone())), Arc::new(Cal::read(home.clone()))], &order);
        assert_eq!(book.cals.iter().map(|c| c.kept.name.as_str()).collect::<Vec<_>>(), ["Home", "Work"]);
        assert_eq!((book.hue(0, &choices), book.hue(1, &choices)), (Hue::Green, Hue::Green));
        let day = |d: i8| jiff::civil::date(2026, 11, d);
        let shown = book.shown(day(20), day(21), &zone, &[], &choices);
        let said: Vec<String> = shown.iter().map(|s| format!("{} {}-{} {:?}", s.title, s.start.time(), s.end.time(), s.hue)).collect();
        assert_eq!(said, ["Away 00:00:00-00:00:00 Green", "Standup 09:00:00-09:30:00 Green", "(No title) 14:00:00-15:00:00 Green", "Party 18:00:00-00:00:00 Green"]);
        // Away is on the 20th to the 22nd; the party, ending at midnight, on the 20th alone.
        assert_eq!((shown[0].days(), shown[0].bar()), ((day(20), day(22)), true));
        assert_eq!((shown[3].days(), shown[3].bar()), ((day(20), day(20)), false));
        assert!(shown[1].repeats && shown[1].id.is_some() && !shown[0].repeats);
        // Each occurrence its own, the event it's of found again.
        assert_ne!(shown[1].key(), book.shown(day(19), day(20), &zone, &[], &choices)[0].key());
        assert_eq!(book.stored(&shown[3]).map(|s| s.event.summary.as_str()), Some("Party"));
        // Hidden: left out. A colour of the person's own: that one.
        choices.hidden.insert(home.href.clone());
        choices.hues.insert(work.href.clone(), "Purple".into());
        assert_eq!(book.shown(day(20), day(21), &zone, &[], &choices).iter().map(|s| (&*s.title, s.hue)).collect::<Vec<_>>(), [("Standup", Hue::Purple), ("(No title)", Hue::Purple)]);
        // An account's calendars replaced: the others as they were, the very same.
        let again = book.with("b", vec![Cal::read(Kept { account: "b".into(), name: "Other".into(), ..Default::default() })], &["b".to_owned(), "a".to_owned()]);
        assert_eq!(again.cals.iter().map(|c| c.kept.name.as_str()).collect::<Vec<_>>(), ["Other", "Home", "Work"]);
        assert!(Arc::ptr_eq(&again.cals[1], &book.cals[0]));
    }

    /// What working out a view's occurrences costs with a great many
    /// events (it runs on a worker; this says how long the window shows
    /// the days before their events). `cargo test --release -p
    /// olo-calendar-app shown_cost -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn shown_cost() {
        let zone = TimeZone::get("Europe/Amsterdam").unwrap();
        let mut cals = Vec::new();
        for c in 0..4 {
            let mut events = Vec::new();
            for i in 0..2500u32 {
                // Spread over eight years; a third repeat weekly, from their day on.
                let day = jiff::civil::date(2019, 1, 1).checked_add(jiff::Span::new().days((i as i64 * 7919 + c * 13) % 2900)).unwrap();
                let (h, rule) = (8 + (i % 10) as i8, if i % 3 == 0 { "\nRRULE:FREQ=WEEKLY" } else { "" });
                events.push(format!("DTSTART;TZID=Europe/Amsterdam:{}T{h:02}0000\nDTEND;TZID=Europe/Amsterdam:{}T{h:02}4500{rule}\nSUMMARY:Event {i}", day.strftime("%Y%m%d"), day.strftime("%Y%m%d")));
            }
            let refs: Vec<&str> = events.iter().map(String::as_str).collect();
            let t = std::time::Instant::now();
            let cal = Cal::read(kept(&format!("Cal{c}"), None, &refs));
            eprintln!("read a calendar of {} events in {:.1} ms", cal.events.len(), t.elapsed().as_secs_f64() * 1e3);
            cals.push(Arc::new(cal));
        }
        let book = Book::new(cals, &["a".to_owned()]);
        let choices = Choices::default();
        for (what, from, days) in [("a week", jiff::civil::date(2026, 11, 16), 7), ("a month and as much either side", jiff::civil::date(2026, 9, 21), 126)] {
            let to = from.checked_add(jiff::Span::new().days(days)).unwrap();
            let t = std::time::Instant::now();
            let shown = book.shown(from, to, &zone, &[], &choices);
            eprintln!("{what}: {} occurrences of 10,000 events in {:.1} ms", shown.len(), t.elapsed().as_secs_f64() * 1e3);
        }
        // Find, across three years: a word few have, one a tenth have,
        // one they all have (listed: the first 500).
        let (from, to) = (jiff::civil::date(2025, 11, 17), jiff::civil::date(2028, 11, 19));
        for text in ["1234", "event 7", "event"] {
            let q = olo_kit::search::Query::parse(text, &[]);
            let t = std::time::Instant::now();
            let found = book.find(&q, (from, to), jiff::civil::date(2026, 11, 18), &zone, &[], &choices, 500, || false);
            eprintln!("find “{text}” in three years: {} of {} listed in {:.1} ms", found.list.len(), found.total, t.elapsed().as_secs_f64() * 1e3);
        }
    }
}

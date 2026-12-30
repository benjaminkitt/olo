//! Reminders: `olo-todo --service`, which the session keeps running (with
//! no window). It shows each to-do's reminder at its time as a
//! notification: the to-do's title, when it's due and its list, in its
//! list's colour, with Done (it's checked off, there and then), In an
//! Hour (the reminder comes again then) and Show (To-Do opens on it).
//!
//! It sleeps until the next reminder is due, on the wall's clock
//! (`olo_kit::clock::Alarm`: through a sleep of the computer, and a clock
//! set), and is woken when a list or a to-do changes, reading again only
//! what changed. With no to-do to remind of it waits for one, doing
//! nothing.
//!
//! Upgraded (olo-session's SIGURG), it becomes the new version in place
//! before it sleeps again: the reminders it showed are sent and kept, and
//! a button pressed on one is done first (`olo_kit::restore::Upgrade`).

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::PathBuf,
    sync::{Arc, Mutex},
};

use jiff::{Zoned, tz::TimeZone};
use olo_kit::{
    clock::Alarm,
    notify::{Note, NoteEvent, NoteId, NoteKind, Notifier},
    restore::Upgrade,
};
use olo_todo::{Book, Item, Remind, item::remind_at, store};
use serde::{Deserialize, Serialize};

use crate::words;

/// A reminder comes again this long after In an Hour.
const SNOOZE: i64 = 3600;
/// One whose time passed longer ago than this (the computer was off) is
/// let go: its to-do says it's overdue.
const STALE: i64 = 86_400;

/// What's kept between runs (`$XDG_STATE_HOME/olo/todo-reminders.json`):
/// the reminders shown already (by key, with when), not shown again
/// after a restart; and those put off (by UID, until when).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Kept {
    pub fired: BTreeMap<String, i64>,
    /// Only for alarms recent enough to repeat or still snoozed.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    fired_files: BTreeMap<String, store::ReminderFile>,
    pub snoozed: BTreeMap<String, i64>,
    /// Alongside the original map, only while a snooze is outstanding.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    snoozed_for: BTreeMap<String, Source>,
}

/// Which task and schedule a button refers to. Keep the calendar values
/// so a change of time zone doesn't look like a reschedule.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Source {
    list: String,
    uid: String,
    due: Option<String>,
    alarm: Option<String>,
}

impl Source {
    fn of(item: &Item) -> Self {
        let due = item.todo.due.as_ref().map(|when| when.line("DUE").write());
        let alarm = item.todo.remind.as_ref().map(|r| match r {
            Remind::Before(secs) => secs.to_string(),
            Remind::At(when) => when.line("TRIGGER").write(),
        });
        Self { list: item.list.clone(), uid: item.todo.uid.clone(), due, alarm }
    }
}

/// A click belongs to the file shown. A copy imported with the same
/// UID must not receive it if that file disappears.
#[derive(Clone)]
struct Shown {
    source: Source,
    file: PathBuf,
}

impl Shown {
    fn find<'a>(&self, book: &'a Book) -> Option<&'a Item> {
        book.items.iter().find(|i| i.file == self.file && i.todo.open() && Source::of(i) == self.source)
    }
}

fn kept_path() -> PathBuf {
    olo_kit::state_dir().join("todo-reminders.json")
}

/// A reminder to show: of which to-do, when.
#[derive(Debug, Clone, PartialEq)]
pub struct Reminder<'a> {
    /// What tells it from another (its to-do, its time).
    pub key: String,
    item: &'a Item,
    id: String,
    later: bool,
    pub at: i64,
}

/// Every reminder of what's still to do: each to-do's own, and one for
/// each put off, at the time it was put off to.
pub fn reminders<'a>(book: &'a Book, kept: &Kept, zone: &TimeZone) -> Vec<Reminder<'a>> {
    let mut counts = HashMap::new();
    for item in &book.items {
        *counts.entry(item.todo.uid.as_str()).or_insert(0usize) += 1;
    }
    let mut out = Vec::new();
    for item in book.items.iter().filter(|i| i.todo.open()) {
        let uid = &item.todo.uid;
        let Some(at) = remind_at(&item.todo, zone).map(|t| t.as_second()) else { continue };
        // A new list can acquire the same UID while a reminder is
        // snoozed. The original alarm must stay fired in either case.
        let qualified = format!("{}\0{uid}", item.list);
        let unique = counts[uid.as_str()] == 1;
        let id = if unique { uid.clone() } else { qualified.clone() };
        out.push(Reminder { key: format!("{qualified}@{at}"), item, id: id.clone(), at, later: false });
        // A saved snooze may use either spelling. Check its list and
        // schedule before carrying it across a change to the other list.
        let snooze = [&qualified, uid].into_iter().find_map(|key| {
            let &until = kept.snoozed.get(key)?;
            let matches = match kept.snoozed_for.get(key) {
                Some(source) => source == &Source::of(item),
                None => (unique || key == &qualified) && at <= until,
            };
            matches.then_some(until)
        });
        if let Some(until) = snooze {
            out.push(Reminder { key: format!("{id}@later@{until}"), item, id, at: until, later: true });
        }
    }
    out.sort_by(|a, b| a.at.cmp(&b.at).then_with(|| a.key.cmp(&b.key)));
    out
}

impl Kept {
    /// Only the reminder follows a move. A button on an old notification
    /// must still find the task in the very list it named.
    fn follow_moves(&mut self, book: &Book, alarms: &[Reminder<'_>], unix: i64, paths: &[PathBuf], reload: bool) -> bool {
        let paths: HashSet<_> = paths.iter().map(PathBuf::as_path).collect();
        // A reminder can be put off again long after its original
        // alarm expired. The file check still has to establish the move.
        let snoozed: HashSet<_> = self.snoozed_for.values().map(|s| s.uid.as_str()).collect();
        let mut arrivals = HashMap::new();
        for alarm in alarms.iter().filter(|r| !r.later) {
            let deferred = alarm.at < unix - STALE && (snoozed.contains(alarm.item.todo.uid.as_str()) || self.snoozed.contains_key(&alarm.id));
            let due = deferred || (unix - STALE..=unix).contains(&alarm.at);
            let new = due && !self.fired.contains_key(&alarm.key);
            let newly_snoozed = deferred && !self.fired_files.contains_key(&alarm.key);
            let file = &alarm.item.file;
            if !new && !newly_snoozed && !reload && !paths.contains(file.as_path()) && !file.parent().is_some_and(|p| paths.contains(p)) {
                continue;
            }
            let Some((current, old)) = store::ReminderFile::take(alarm.item) else {
                self.fired_files.remove(&alarm.key);
                continue;
            };
            if due {
                self.fired_files.insert(alarm.key.clone(), current);
            }
            if new {
                let (_, key) = alarm.key.split_once('\0').unwrap();
                arrivals.entry((old, key)).and_modify(|item| *item = None).or_insert(Some(alarm));
            }
        }
        if arrivals.is_empty() {
            return false;
        }

        // Both ends must be unambiguous, including when two list
        // folders are aliases. Never take an alarm from a live task.
        let present: HashSet<_> = book.items.iter().map(|i| (i.list.as_str(), i.todo.uid.as_str())).collect();
        let mut moves = HashMap::new();
        for (key, &file) in &self.fired_files {
            let Some((list, when)) = key.split_once('\0') else { continue };
            let Some(&Some(alarm)) = arrivals.get(&(file, when)) else { continue };
            if self.fired.contains_key(key) && !present.contains(&(list, alarm.item.todo.uid.as_str())) {
                moves.entry(&alarm.key).and_modify(|candidate| *candidate = None).or_insert(Some((key.clone(), list.to_owned(), alarm)));
            }
        }

        let mut rebuild = false;
        for (previous, list, alarm) in moves.into_values().flatten() {
            self.fired.remove(&previous);
            self.fired_files.remove(&previous);
            self.fired.insert(alarm.key.clone(), alarm.at);
            let mut before = Source::of(alarm.item);
            before.list = list;
            let qualified = format!("{}\0{}", before.list, before.uid);
            for key in [&qualified, &before.uid] {
                if self.snoozed_for.get(key) == Some(&before)
                    && let Some(until) = self.snoozed.remove(key)
                {
                    self.snoozed_for.remove(key);
                    self.snoozed.insert(alarm.id.clone(), until);
                    self.snoozed_for.insert(alarm.id.clone(), Source::of(alarm.item));
                    rebuild = true;
                    break;
                }
            }
        }
        rebuild
    }
}

/// What a reminder says under its to-do's title: when it's due, and its
/// list.
pub fn said(item: &olo_todo::Item, book: &Book, now: &Zoned, h24: bool) -> String {
    let list = book.list(&item.list).map(|l| l.name.clone()).unwrap_or_default();
    match &item.todo.due {
        Some(due) if olo_todo::view::overdue(due, now) => olo_kit::tr!("Was due {} · {}", words::due_in_words(due, now, h24), list),
        Some(due) => olo_kit::tr!("Due {} · {}", words::due_in_words(due, now, h24), list),
        None => list,
    }
}

pub fn run() -> std::process::ExitCode {
    let alarm = match Alarm::new() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("olo-todo: no timer to remind with: {e}");
            return std::process::ExitCode::FAILURE;
        }
    };
    let upgrade = Upgrade::listen(Vec::new(), {
        let waker = alarm.waker();
        move || waker.wake()
    });
    let root = store::root();
    let _ = std::fs::create_dir_all(&root);
    // What changed since the last waking (the watch's), read then.
    let changed: Arc<Mutex<Vec<PathBuf>>> = Arc::default();
    // Which to-do each notification is of, and what's asked of it there
    // (done on this loop, which owns the files' reading).
    let showing: Arc<Mutex<HashMap<NoteId, Shown>>> = Arc::default();
    let asked: Arc<Mutex<Vec<(String, Shown)>>> = Arc::default();
    let notes = {
        let (showing, asked, waker) = (showing.clone(), asked.clone(), alarm.waker());
        Notifier::with_events("To-Do", "olo-todo", move |e| match e {
            NoteEvent::Action { id, key, token } => {
                let Some(shown) = showing.lock().unwrap().get(&id).cloned() else { return };
                if key == "done" || key == "later" {
                    asked.lock().unwrap().push((key, shown));
                    waker.wake();
                    return;
                }
                let Ok(exe) = olo_kit::restore::program() else { return };
                let mut cmd = std::process::Command::new(exe);
                cmd.args(crate::show_args(&shown.source.uid, &shown.source.list)).stdin(std::process::Stdio::null());
                if let Some(token) = token {
                    cmd.env("XDG_ACTIVATION_TOKEN", token);
                }
                let _ = cmd.spawn().map(olo_xdg::reap_child);
            }
            NoteEvent::Closed { id } => {
                showing.lock().unwrap().remove(&id);
            }
            _ => {}
        })
    };
    let mut kept: Kept = olo_kit::store::load(&kept_path()).unwrap_or_default();
    let mut book = Book::load(&root);
    let mut watched: Vec<PathBuf> = Vec::new();
    let mut _watch = None;
    loop {
        // What changed, read again; the folders watched, as the lists are now.
        let paths = std::mem::take(&mut *changed.lock().unwrap());
        if !paths.is_empty() {
            book.refresh(&root, &paths);
        }
        let mut folders = vec![root.clone()];
        folders.extend(book.lists.iter().map(|l| root.join(&l.id)));
        let reload = folders != watched;
        if reload {
            watched = folders.clone();
            let (changed, waker) = (changed.clone(), alarm.waker());
            _watch = olo_kit::watch::watch(folders, move |p| {
                changed.lock().unwrap().extend(p.iter().cloned());
                waker.wake();
            });
            // (Whatever changed while they weren't watched.)
            book = Book::load(&root);
        }
        let zone = TimeZone::system();
        let now = crate::now(&zone);
        let unix = now.timestamp().as_second();
        let before = kept.clone();
        // What was asked of a notification: its to-do done, or put off.
        for (key, shown) in std::mem::take(&mut *asked.lock().unwrap()) {
            let Some(item) = shown.find(&book) else { continue };
            if book.items.iter().any(|i| i.list == item.list && i.todo.uid == item.todo.uid && i.file != item.file) {
                continue;
            }
            match key.as_str() {
                "done" => {
                    let mut todo = item.todo.clone();
                    todo.status = olo_todo::Status::Done;
                    todo.done_at = Some(now.timestamp());
                    match store::change(item, &todo) {
                        Ok(_) => {
                            let path = item.file.clone();
                            book.refresh(&root, &[path]);
                        }
                        Err(e) => tracing::warn!("to-do: {}: {e}", shown.source.uid),
                    }
                }
                _ => {
                    let task = format!("{}\0{}", item.list, item.todo.uid);
                    kept.snoozed.insert(task.clone(), unix + SNOOZE);
                    kept.snoozed_for.insert(task, shown.source);
                }
            }
        }
        // Read the language and clock together before showing any reminders.
        olo_kit::words::choose();
        let mut list = reminders(&book, &kept, &zone);
        if kept.follow_moves(&book, &list, unix, &paths, reload) {
            list = reminders(&book, &kept, &zone);
        }
        // Keep the two maps in step, including on the first start with
        // an older version's snoozes. Retire a changed schedule now.
        kept.snoozed.clear();
        kept.snoozed_for.clear();
        for r in list.iter().filter(|r| r.later && r.at > unix) {
            kept.snoozed.insert(r.id.clone(), r.at);
            kept.snoozed_for.insert(r.id.clone(), Source::of(r.item));
        }
        for r in list.iter().filter(|r| r.at <= unix) {
            // A UID-only fired record from an older service can be
            // assigned to a list only when there is one possible owner.
            let legacy = !r.later && r.id == r.item.todo.uid && kept.fired.remove(&format!("{}@{}", r.id, r.at)).is_some();
            if kept.fired.insert(r.key.clone(), r.at).is_some() || legacy {
                continue;
            }
            let item = r.item;
            if unix - r.at > STALE {
                continue;
            }
            let fill = olo_kit::theme::palette().hue(book.list(&item.list).map_or(olo_theme::Hue::Blue, |l| l.hue));
            let note = Note::new(item.todo.title.clone())
                .body(said(item, &book, &now, olo_kit::when::twenty_four_hour()))
                .icon("todo")
                .kind(NoteKind::Important)
                .accent([fill[0], fill[1], fill[2]])
                .action("done", olo_kit::words::tr("Done"))
                .action("later", olo_kit::words::tr("In an Hour"))
                .action("show", olo_kit::words::tr("Show"))
                .shows(crate::show_args(&item.todo.uid, &item.list))
                .sticky(true);
            let id = notes.show(None, note);
            showing.lock().unwrap().insert(id, Shown { source: Source::of(item), file: item.file.clone() });
        }
        // A to-do done or gone meanwhile: its notification goes.
        let stale: Vec<NoteId> = showing.lock().unwrap().iter().filter(|(_, shown)| shown.find(&book).is_none()).map(|(id, _)| *id).collect();
        for id in stale {
            notes.close(id);
            showing.lock().unwrap().remove(&id);
        }
        // (Those long past are forgotten; one put off for a to-do that's
        // done or gone, too.)
        let pending: HashSet<_> = list.iter().filter(|r| !r.later && kept.snoozed.contains_key(&r.id)).map(|r| &r.key).collect();
        kept.fired.retain(|key, at| *at > unix - 7 * 86_400 || pending.contains(key));
        kept.fired_files.retain(|key, _| kept.fired.get(key).is_some_and(|at| *at >= unix - STALE || pending.contains(key)));
        if kept != before {
            olo_kit::store::save(kept_path(), &kept);
        }
        let next = list.iter().filter(|r| r.at > unix).map(|r| r.at).min();
        drop(list);
        if upgrade.asked() {
            // (A button pressed meanwhile is in `asked`, and is done before
            // the new version, which wouldn't know of it. Looked for last:
            // the disk can be slow.)
            upgrade.deliver(&notes);
            olo_kit::store::flush();
            if !asked.lock().unwrap().is_empty() {
                continue;
            }
            upgrade.become_new_version();
        }
        alarm.wait(next);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use olo_calendar::event::When;
    use olo_todo::{Item, List, Remind, ToDo};

    #[test]
    fn reminders_of_what_is_still_to_do() {
        let zone = TimeZone::UTC;
        let at = |h: i8| When::Zoned(jiff::civil::date(2026, 11, 20).at(h, 0, 0, 0).to_zoned(TimeZone::UTC).unwrap());
        let item = |uid: &str, due: Option<When>, remind: Option<Remind>, done: bool| {
            let mut t = ToDo::new(uid, uid);
            t.due = due;
            t.remind = remind;
            if done {
                t.status = olo_todo::Status::Done;
            }
            Item { list: "home".into(), file: format!("/x/{uid}.ics").into(), changed: None, todo: t }
        };
        let book = Book {
            lists: vec![List { id: "home".into(), name: "Home".into(), hue: olo_theme::Hue::Green, sections: vec![] }],
            items: vec![
                item("call", Some(at(15)), Some(Remind::Before(900)), false),
                item("rent", Some(When::Date(jiff::civil::date(2026, 11, 21))), Some(Remind::Before(-9 * 3600)), false),
                item("done", Some(at(10)), Some(Remind::Before(0)), true),
                item("none", Some(at(11)), None, false),
            ],
        };
        let mut kept = Kept::default();
        let unix = |text: &str| olo_todo::item::moment(text).unwrap().as_second();
        let list = reminders(&book, &kept, &zone);
        assert_eq!(list.iter().map(|r| (r.item.todo.uid.as_str(), r.at)).collect::<Vec<_>>(), [("call", unix("20261120T144500Z")), ("rent", unix("20261121T090000Z"))]);
        // Put off: once more, then.
        kept.snoozed.insert("call".into(), unix("20261120T160000Z"));
        let list = reminders(&book, &kept, &zone);
        assert_eq!(list.len(), 3);
        assert_eq!(list[1].key, format!("call@later@{}", unix("20261120T160000Z")));
        // What it says: when it's due, its list.
        let now = jiff::civil::date(2026, 11, 20).at(14, 45, 0, 0).to_zoned(TimeZone::UTC).unwrap();
        assert_eq!(said(&book.items[0], &book, &now, false), "Due today, 3 PM · Home");
        let late = jiff::civil::date(2026, 11, 20).at(16, 0, 0, 0).to_zoned(TimeZone::UTC).unwrap();
        assert_eq!(said(&book.items[0], &book, &late, false), "Was due today, 3 PM · Home");
    }
}

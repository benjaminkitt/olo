//! The phone's other notifications (an iPhone's, over Apple's
//! Notification Center Service: `olo_system::phone::ancs`): which of
//! them are shown here, and what's asked of the phone to show them.
//!
//! The phone says a notification was added, changed or removed, by a
//! number; what it says is asked for, one question at a time (an answer
//! comes in pieces on one stream, so two asked at once couldn't be told
//! apart), and its app's name the first time the app is met. Then it's
//! shown, with its actions: an incoming call's Answer and Decline, a
//! notification's Clear. When the phone removes it (read there, the
//! call ended), it goes here too.
//!
//! Not shown: what was on the phone before this computer listened
//! (old news, but for a call ringing now), and text messages while they
//! come the other way, whole (the Message Access Profile), with their
//! own notification.
//!
//! Only what to do is decided here ([`Effect`]): the service writes to
//! the phone and shows the notifications.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    time::{Duration, Instant},
};

use olo_protocol::phone::{Link, Notify, PhoneSettings};
use olo_system::phone::ancs::{self, Answer, Category, Event, Notification, Told};

/// How long an answer is waited for before the question is given up on
/// (the link went quiet, the notification went meanwhile).
const ANSWER_WITHIN: Duration = Duration::from_secs(5);

/// No more questions than this wait at once (a phone with a flood of
/// them: the oldest are let go).
const MOST_WAITING: usize = 64;

/// A notification to show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shown {
    /// The phone's number for it.
    pub uid: u32,
    /// Its app, as the phone names it ("Mail").
    pub app: String,
    pub title: String,
    pub body: String,
    /// Its actions' labels, where it has them.
    pub positive: Option<String>,
    pub negative: Option<String>,
    /// An incoming call: it stays until answered, declined or over.
    pub call: bool,
    /// Delivered quietly on the phone.
    pub quiet: bool,
}

/// What the service is to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    /// Write this to the phone's Control Point.
    Write(Vec<u8>),
    /// Show it (again, if it's shown already: it changed).
    Show(Shown),
    /// The phone removed it or Olo now shows it elsewhere.
    Close(u32),
}

/// Whether Olo's Calendar reminds, now, of an event with this title
/// (the service's: `olo_protocol::calendar::Coming::reminds`). None: it
/// reminds of nothing.
#[derive(Default)]
pub struct Reminded(pub Option<Box<dyn Fn(&str) -> bool + Send>>);

impl std::fmt::Debug for Reminded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.0.is_some() { "Reminded(asked)" } else { "Reminded(none)" })
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Question {
    Notification(u32),
    App(String),
}

impl Question {
    // A late fragment can start with the same command byte as
    // the answer we expect. Compare as much of its echo as arrived.
    fn starts(&self, packet: &[u8]) -> bool {
        match (self, packet) {
            (Self::Notification(uid), [0, rest @ ..]) => uid.to_le_bytes().iter().zip(rest).all(|(a, b)| a == b),
            (Self::App(id), [1, rest @ ..]) => id.bytes().chain([0]).zip(rest).all(|(a, &b)| a == b),
            _ => false,
        }
    }

    fn matches(&self, answer: &Answer) -> bool {
        match (self, answer) {
            (Self::Notification(uid), Answer::Notification(n)) => *uid == n.uid,
            (Self::App(id), Answer::App(app, _)) => id == app,
            _ => false,
        }
    }
}

#[derive(Debug, Default)]
pub struct Others {
    /// MAP already delivers texts, or the phone alone should show them.
    pub messages_elsewhere: bool,
    hide_text: bool,
    // Until MAP answers, keep only notification IDs on this ANCS link.
    opening_messages: bool,
    waiting_texts: VecDeque<u32>,
    /// An event Olo's Calendar reminds of at this moment: the phone's
    /// own reminder of it isn't shown as well (the one here opens
    /// Calendar on the event).
    pub reminded: Reminded,
    /// Apps' names, by their identifiers.
    names: HashMap<String, String>,
    /// The notifications to be shown, as the phone last told of each.
    live: HashMap<u32, Told>,
    /// Answered, their app's name still asked for.
    unnamed: Vec<Notification>,
    /// Questions not yet asked, and since when one is out.
    queue: VecDeque<Question>,
    asked: Option<(Instant, Question)>,
    /// Its details changed while the phone was answering this question.
    changed: bool,
    number: u64,
    reader: ancs::Reader,
    shown: HashSet<u32>,
}

impl Others {
    /// A channel can open and then fail before MAP supplies its inbox.
    /// Return whether the waiting notifications can be resolved now.
    pub(crate) fn message_settings(&mut self, map: Option<Link>, settings: &PhoneSettings) -> bool {
        self.messages_elsewhere = map == Some(Link::Ready) || settings.notify == Notify::Nothing;
        self.opening_messages = map.is_some() && !self.messages_elsewhere;
        self.hide_text = !settings.show_text;
        !self.opening_messages && !self.waiting_texts.is_empty() && (self.messages_elsewhere || self.asked.is_none())
    }

    pub(crate) fn discard_texts(&mut self) -> Vec<Effect> {
        let mut effects = Vec::new();
        for uid in std::mem::take(&mut self.waiting_texts) {
            self.dismiss(uid, &mut effects);
        }
        effects
    }

    fn route_text(&mut self, n: &Notification, effects: &mut Vec<Effect>) -> bool {
        if n.app != ancs::MESSAGES_APP || !(self.messages_elsewhere || self.opening_messages) {
            return false;
        }
        // Only the presence of a subtitle can be logged.
        tracing::info!("phone: a text message's notification has {} subtitle", if n.subtitle.is_empty() { "no" } else { "a" });
        if self.opening_messages {
            if self.shown.remove(&n.uid) {
                effects.push(Effect::Close(n.uid));
            }
            if self.waiting_texts.len() >= MOST_WAITING
                && let Some(old) = self.waiting_texts.pop_front()
            {
                self.dismiss(old, effects);
            }
            self.waiting_texts.push_back(n.uid);
        } else {
            self.dismiss(n.uid, effects);
        }
        true
    }

    /// The phone told of a notification (a Notification Source packet).
    pub fn told(&mut self, packet: &[u8], now: Instant) -> Vec<Effect> {
        let Some(t) = ancs::told(packet) else { return Vec::new() };
        let mut effects = Vec::new();
        match t.event {
            Event::Removed => self.dismiss(t.uid, &mut effects),
            // (There before this computer listened: old news, but for
            // a call ringing now.)
            Event::Added if t.pre_existing && t.category != Category::IncomingCall => {}
            // (A change to one that isn't shown: nothing to change.)
            Event::Modified if !self.live.contains_key(&t.uid) => {}
            Event::Added | Event::Modified => {
                // Finish reading the old answer to keep the stream in sync.
                // Only the next lookup can supply the new text and actions.
                if self.asked.as_ref().is_some_and(|(_, q)| *q == Question::Notification(t.uid)) {
                    self.changed = true;
                }
                self.waiting_texts.retain(|uid| *uid != t.uid);
                self.unnamed.retain(|n| n.uid != t.uid);
                self.live.insert(t.uid, t);
                self.ask(Question::Notification(t.uid));
            }
        }
        self.next(now, &mut effects);
        effects
    }

    /// An answer's packet came (the Data Source).
    pub fn data(&mut self, packet: &[u8], now: Instant) -> Vec<Effect> {
        let mut effects = Vec::new();
        let Some((_, question)) = &self.asked else { return effects };
        if !self.reader.waiting() && !question.starts(packet) {
            return effects;
        }
        for answer in self.reader.push(packet) {
            // An answer can outlast the request and arrive during the next one.
            if !self.asked.as_ref().is_some_and(|(_, q)| q.matches(&answer)) {
                continue;
            }
            self.asked = None;
            if self.changed {
                continue;
            }
            match answer {
                Answer::Notification(n) => {
                    if !self.live.contains_key(&n.uid) || self.route_text(&n, &mut effects) {
                        continue;
                    }
                    // (A calendar's reminder of what Calendar here reminds
                    // of now: once is enough.)
                    if ancs::CALENDAR_APPS.contains(&n.app.as_str()) && self.reminded.0.as_ref().is_some_and(|reminded| reminded(&n.title)) {
                        tracing::info!("phone: its calendar's reminder of an event Calendar reminds of here: not shown twice");
                        self.dismiss(n.uid, &mut effects);
                        continue;
                    }
                    if self.names.contains_key(&n.app) {
                        self.show(n, &mut effects);
                    } else {
                        if !self.unnamed.iter().any(|u| u.app == n.app) {
                            self.ask(Question::App(n.app.clone()));
                        }
                        self.unnamed.push(n);
                    }
                }
                Answer::App(id, name) => {
                    // (An app with no name of its own: its identifier's
                    // last word.)
                    let name = if name.is_empty() { id.rsplit('.').next().unwrap_or(&id).to_owned() } else { name };
                    self.names.insert(id.clone(), name);
                    let (named, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut self.unnamed).into_iter().partition(|n| n.app == id);
                    self.unnamed = rest;
                    for n in named {
                        // Messages can reconnect while the name is on its way.
                        if !self.route_text(&n, &mut effects) {
                            self.show(n, &mut effects);
                        }
                    }
                }
            }
        }
        self.next(now, &mut effects);
        effects
    }

    /// Do a shown notification's action on the phone (Answer, Decline,
    /// Clear): nothing if the phone has removed it since.
    pub fn act(&self, uid: u32, positive: bool) -> Vec<Effect> {
        if self.live.contains_key(&uid) { vec![Effect::Write(ancs::act(uid, positive))] } else { Vec::new() }
    }

    // Writes finish on another thread. An error can arrive after this
    // request timed out or another lookup of the same UID began.
    pub(crate) fn lookup_number(&self, command: &[u8]) -> Option<u64> {
        let (_, question) = self.asked.as_ref()?;
        match (question, ancs::command(command)?) {
            (Question::Notification(uid), ancs::Command::GetNotification(id)) if *uid == id => Some(self.number),
            (Question::App(app), ancs::Command::GetApp(id)) if *app == id => Some(self.number),
            _ => None,
        }
    }

    pub(crate) fn write_failed(&mut self, number: Option<u64>, error: &olo_system::Error, now: Instant) -> Vec<Effect> {
        tracing::info!("phone: it didn't take a question of its notifications: {error}");
        // BlueZ explicitly refused this lookup. A removal alone, or a
        // transport error, cannot tell us whether an answer is on its way.
        if number == Some(self.number) && !self.reader.waiting() && matches!(error, olo_system::Error::MethodError(name, ..) if name.as_str() == "org.bluez.Error.InvalidArguments") {
            if let Some((_, question)) = self.asked.take() {
                self.abandon(question);
            }
            return self.tick(now);
        }
        Vec::new()
    }

    /// Time passed: a question never answered is given up on, and the
    /// next asked.
    pub fn tick(&mut self, now: Instant) -> Vec<Effect> {
        let mut effects = Vec::new();
        if self.messages_elsewhere {
            effects.extend(self.discard_texts());
        }
        if self.due().is_some_and(|at| now >= at)
            && let Some((_, question)) = self.asked.take()
        {
            self.abandon(question);
            self.reader.reset();
        }
        self.next(now, &mut effects);
        effects
    }

    /// When `tick` next has something to do.
    pub fn due(&self) -> Option<Instant> {
        self.asked.as_ref().map(|(at, _)| *at + ANSWER_WITHIN)
    }

    fn abandon(&mut self, question: Question) {
        // Waiting for a name that will never come would stop the next
        // notification from asking for it.
        if let Question::App(id) = question {
            self.unnamed.retain(|n| n.app != id);
        }
    }

    fn ask(&mut self, question: Question) {
        if self.queue.contains(&question) {
            return;
        }
        if self.queue.len() >= MOST_WAITING
            && let Some(old) = self.queue.pop_front()
        {
            self.abandon(old);
        }
        self.queue.push_back(question);
    }

    /// Ask the next question, if none is out.
    fn next(&mut self, now: Instant, effects: &mut Vec<Effect>) {
        if self.asked.is_some() {
            return;
        }
        // After a failed handshake, ask for fresh details one at a
        // time without pushing other notifications out of the queue.
        while let Some(question) = self.queue.pop_front().or_else(|| if self.messages_elsewhere || self.opening_messages { None } else { self.waiting_texts.pop_front().map(Question::Notification) }) {
            let command = match &question {
                Question::Notification(uid) if self.live.contains_key(uid) => ancs::get_notification(*uid),
                Question::App(id) if self.unnamed.iter().any(|n| &n.app == id) => ancs::get_app(id),
                _ => continue,
            };
            self.reader.reset();
            self.number = self.number.wrapping_add(1);
            self.changed = false;
            self.asked = Some((now, question));
            effects.push(Effect::Write(command));
            break;
        }
    }

    fn dismiss(&mut self, uid: u32, effects: &mut Vec<Effect>) {
        self.waiting_texts.retain(|id| *id != uid);
        self.queue.retain(|q| *q != Question::Notification(uid));
        self.live.remove(&uid);
        self.unnamed.retain(|n| n.uid != uid);
        if self.shown.remove(&uid) {
            effects.push(Effect::Close(uid));
        }
    }

    fn show(&mut self, n: Notification, effects: &mut Vec<Effect>) {
        let Some(t) = self.live.get(&n.uid) else { return };
        let app = self.names.get(&n.app).cloned().unwrap_or_default();
        let call = t.category == Category::IncomingCall;
        let label = |has: bool, said: &str, or: &str| has.then(|| if said.is_empty() { or.to_owned() } else { said.to_owned() });
        let body =
            if self.hide_text && n.app == ancs::MESSAGES_APP { String::new() } else { [n.subtitle.as_str(), n.message.as_str()].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join("\n") };
        self.shown.insert(n.uid);
        effects.push(Effect::Show(Shown {
            uid: n.uid,
            title: if n.title.is_empty() { app.clone() } else { n.title },
            app,
            body,
            positive: label(t.positive, &n.positive, if call { "Answer" } else { "Open" }),
            negative: label(t.negative, &n.negative, if call { "Decline" } else { "Clear" }),
            call,
            quiet: t.silent,
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn told(event: Event, uid: u32, category: Category, pre_existing: bool, actions: (bool, bool)) -> Vec<u8> {
        ancs::told_bytes(&Told { event, silent: false, important: false, pre_existing, positive: actions.0, negative: actions.1, category, uid }, 1)
    }

    fn says(uid: u32, app: &str, title: &str, message: &str, labels: (&str, &str)) -> Vec<u8> {
        ancs::answer_bytes(&Answer::Notification(Notification {
            uid,
            app: app.into(),
            title: title.into(),
            subtitle: String::new(),
            message: message.into(),
            positive: labels.0.into(),
            negative: labels.1.into(),
        }))
    }

    /// A notification from an app not met before: what it says is asked,
    /// then the app's name, then it's shown; the next from that app at
    /// once; removed on the phone, it goes.
    #[test]
    fn asked_named_shown_and_gone() {
        let (mut o, now) = (Others::default(), Instant::now());
        assert_eq!(o.told(&told(Event::Added, 5, Category::Other, false, (false, true)), now), [Effect::Write(ancs::get_notification(5))]);
        // (A second meanwhile waits its turn.)
        assert_eq!(o.told(&told(Event::Added, 6, Category::Other, false, (false, true)), now), []);
        let mail = says(5, "com.apple.mobilemail", "Jun Tanaka", "Photos are up", ("", "Clear"));
        // Its answer in two pieces: whole at the second, and the app's
        // name asked next (before the second notification).
        assert_eq!(o.data(&mail[..20], now), []);
        assert_eq!(o.data(&mail[20..], now), [Effect::Write(ancs::get_notification(6))]);
        assert_eq!(o.data(&says(6, "com.apple.mobilemail", "Ada", "Lunch?", ("", "Clear")), now), [Effect::Write(ancs::get_app("com.apple.mobilemail"))]);
        let shown = o.data(&ancs::answer_bytes(&Answer::App("com.apple.mobilemail".into(), "Mail".into())), now);
        let show = |uid: u32, title: &str, body: &str| {
            Effect::Show(Shown { uid, app: "Mail".into(), title: title.into(), body: body.into(), positive: None, negative: Some("Clear".into()), call: false, quiet: false })
        };
        assert_eq!(shown, [show(5, "Jun Tanaka", "Photos are up"), show(6, "Ada", "Lunch?")]);
        // Changed on the phone: asked again and shown again.
        assert_eq!(o.told(&told(Event::Modified, 6, Category::Other, false, (false, true)), now), [Effect::Write(ancs::get_notification(6))]);
        assert_eq!(o.data(&says(6, "com.apple.mobilemail", "Ada", "Lunch at one?", ("", "Clear")), now), [show(6, "Ada", "Lunch at one?")]);
        assert_eq!(o.act(6, false), [Effect::Write(ancs::act(6, false))]);
        assert_eq!(o.told(&told(Event::Removed, 6, Category::Other, false, (false, false)), now), [Effect::Close(6)]);
        assert_eq!(o.act(6, false), [], "gone: nothing to do");
        assert_eq!(o.told(&told(Event::Removed, 6, Category::Other, false, (false, false)), now), [], "removed once");
    }

    /// What was there before isn't shown, but for a call ringing; text
    /// messages aren't while they come the other way; a change to
    /// something not shown is nothing.
    #[test]
    fn what_is_not_shown() {
        let (mut o, now) = (Others::default(), Instant::now());
        assert_eq!(o.told(&told(Event::Added, 1, Category::Other, true, (false, true)), now), []);
        assert_eq!(o.told(&told(Event::Modified, 1, Category::Other, false, (false, true)), now), []);
        assert_eq!(o.told(&told(Event::Removed, 1, Category::Other, false, (false, false)), now), []);
        // A call ringing as the link came: shown, with its actions.
        assert_eq!(o.told(&told(Event::Added, 2, Category::IncomingCall, true, (true, true)), now), [Effect::Write(ancs::get_notification(2))]);
        assert_eq!(o.data(&says(2, "com.apple.mobilephone", "Mira Kovač", "Incoming Call", ("", "")), now), [Effect::Write(ancs::get_app("com.apple.mobilephone"))]);
        let shown = o.data(&ancs::answer_bytes(&Answer::App("com.apple.mobilephone".into(), String::new())), now);
        assert_eq!(
            shown,
            [Effect::Show(Shown {
                uid: 2,
                app: "mobilephone".into(),
                title: "Mira Kovač".into(),
                body: "Incoming Call".into(),
                positive: Some("Answer".into()),
                negative: Some("Decline".into()),
                call: true,
                quiet: false
            })]
        );
        assert_eq!(o.act(2, true), [Effect::Write(ancs::act(2, true))]);
        // A text message, while messages come whole the other way.
        o.messages_elsewhere = true;
        assert_eq!(o.told(&told(Event::Added, 3, Category::Other, false, (false, true)), now), [Effect::Write(ancs::get_notification(3))]);
        assert_eq!(o.data(&says(3, ancs::MESSAGES_APP, "Mira Kovač", "On my way", ("", "Clear")), now), []);
        assert_eq!(o.told(&told(Event::Removed, 3, Category::Other, false, (false, false)), now), []);
        // And when they don't: shown as any other.
        o.messages_elsewhere = false;
        o.told(&told(Event::Added, 4, Category::Other, false, (false, true)), now);
        assert_eq!(o.data(&says(4, ancs::MESSAGES_APP, "Mira Kovač", "On my way", ("", "Clear")), now), [Effect::Write(ancs::get_app(ancs::MESSAGES_APP))]);
    }

    /// The phone's calendar reminding of what Calendar here reminds of
    /// at that moment: not shown twice. Of anything else: shown. The
    /// same words from another app aren't a calendar's reminder.
    #[test]
    fn a_reminder_calendar_shows_itself() {
        let (mut o, now) = (Others::default(), Instant::now());
        o.reminded = Reminded(Some(Box::new(|title| title == "Design review")));
        assert_eq!(o.told(&told(Event::Added, 7, Category::Other, false, (false, true)), now), [Effect::Write(ancs::get_notification(7))]);
        assert_eq!(o.data(&says(7, "com.apple.mobilecal", "Design review", "Today at 2:00 PM", ("", "Clear")), now), []);
        assert_eq!(o.told(&told(Event::Removed, 7, Category::Other, false, (false, false)), now), [], "never shown: nothing to close");
        o.told(&told(Event::Added, 8, Category::Other, false, (false, true)), now);
        assert_eq!(o.data(&says(8, "com.apple.mobilecal", "Dentist", "Today at 4:00 PM", ("", "Clear")), now), [Effect::Write(ancs::get_app("com.apple.mobilecal"))]);
        let shown = o.data(&ancs::answer_bytes(&Answer::App("com.apple.mobilecal".into(), "Calendar".into())), now);
        assert!(matches!(&shown[..], [Effect::Show(s)] if s.uid == 8 && s.app == "Calendar" && s.title == "Dentist"), "{shown:?}");
        o.told(&told(Event::Added, 9, Category::Other, false, (false, true)), now);
        assert_eq!(o.data(&says(9, "com.apple.mobilemail", "Design review", "Agenda attached", ("", "Clear")), now), [Effect::Write(ancs::get_app("com.apple.mobilemail"))]);
        // With no Calendar to ask, the phone's is shown.
        let mut plain = Others::default();
        plain.told(&told(Event::Added, 7, Category::Other, false, (false, true)), now);
        assert_eq!(plain.data(&says(7, "com.apple.mobilecal", "Design review", "Today at 2:00 PM", ("", "Clear")), now), [Effect::Write(ancs::get_app("com.apple.mobilecal"))]);
    }

    #[test]
    fn a_refused_notification_lookup_releases_the_next_call() {
        let (mut o, now) = (Others::default(), Instant::now());
        let rejected = zbus::Error::MethodError(
            zbus::names::OwnedErrorName::try_from("org.bluez.Error.InvalidArguments").unwrap(),
            Some("0xa2: no such notification".into()),
            zbus::Message::method_call("/", "WriteValue").unwrap().build(&()).unwrap(),
        );
        let first = o.told(&told(Event::Added, 1, Category::Other, false, (false, false)), now);
        let [Effect::Write(command)] = &first[..] else { panic!("expected the first lookup") };
        let number = o.lookup_number(command);
        o.told(&told(Event::Removed, 1, Category::Other, false, (false, false)), now);
        o.told(&told(Event::Added, 2, Category::IncomingCall, false, (true, true)), now);
        o.told(&told(Event::Added, 3, Category::Other, false, (false, false)), now);

        // A refused action or a missing confirmation doesn't mean the
        // outstanding question was rejected.
        assert!(o.write_failed(o.lookup_number(&ancs::act(1, false)), &rejected, now).is_empty());
        assert!(o.write_failed(number, &zbus::Error::Failure("no reply".into()), now).is_empty());
        assert_eq!(o.write_failed(number, &rejected, now), [Effect::Write(ancs::get_notification(2))]);
        assert!(o.write_failed(number, &rejected, now).is_empty());

        // Once the reply starts, keep its fragments together.
        let call = says(2, "test.call", "Call", "", ("", ""));
        let second = o.lookup_number(&ancs::get_notification(2));
        assert!(o.data(&call[..7], now).is_empty());
        assert!(o.write_failed(second, &rejected, now).is_empty());
        assert_eq!(o.data(&call[7..], now), [Effect::Write(ancs::get_notification(3))]);

        // A refused app name must also let the next incoming call through.
        let name = o.data(&says(3, "test.call", "Alert", "", ("", "")), now);
        let [Effect::Write(lookup)] = &name[..] else { panic!("expected the app lookup") };
        assert_eq!(*lookup, ancs::get_app("test.call"));
        let name_number = o.lookup_number(lookup);
        o.told(&told(Event::Added, 4, Category::IncomingCall, false, (true, true)), now);
        assert_eq!(o.write_failed(name_number, &rejected, now), [Effect::Write(ancs::get_notification(4))]);
    }

    #[test]
    fn a_partial_app_name_does_not_hide_future_notifications_from_the_app() {
        let (mut o, now) = (Others::default(), Instant::now());
        let app = "test.clock";
        let name = ancs::answer_bytes(&Answer::App(app.into(), "Clock".into()));
        o.told(&told(Event::Added, 1, Category::Other, false, (false, false)), now);
        assert_eq!(o.data(&says(1, app, "One", "", ("", "")), now), [Effect::Write(ancs::get_app(app))]);
        // The late fragment starts at the app identifier's terminating
        // zero, which also starts a notification answer.
        let split = 1 + app.len();
        assert!(o.data(&name[..split], now).is_empty());
        let later = now + ANSWER_WITHIN;
        o.tick(later);

        o.told(&told(Event::Added, 2, Category::Other, false, (false, false)), later);
        assert!(o.data(&name[split..], later).is_empty());
        let second = says(2, app, "Two", "", ("", ""));
        assert!(o.data(&second[..2], later).is_empty());
        assert_eq!(o.data(&second[2..], later), [Effect::Write(ancs::get_app(app))]);
        let shown = o.data(&name, later);
        assert!(shown.iter().any(|e| matches!(e, Effect::Show(s) if s.uid == 2 && s.app == "Clock")));
    }

    #[test]
    fn a_late_notification_answer_cannot_finish_the_next_request() {
        let (mut o, now) = (Others::default(), Instant::now());
        for uid in [1, 2, 3] {
            o.told(&told(Event::Added, uid, Category::Other, false, (false, false)), now);
        }
        let later = now + ANSWER_WITHIN;
        assert_eq!(o.tick(later), [Effect::Write(ancs::get_notification(2))]);
        assert!(o.data(&says(1, "test.clock", "Old", "", ("", "")), later).is_empty());
        assert_eq!(o.due(), Some(later + ANSWER_WITHIN));
        assert_eq!(o.data(&says(2, "test.clock", "New", "", ("", "")), later), [Effect::Write(ancs::get_notification(3))]);
    }

    #[test]
    fn removed_notifications_do_not_hold_up_a_call_in_the_queue() {
        let (mut o, now) = (Others::default(), Instant::now());
        for uid in [1, 2] {
            o.told(&told(Event::Added, uid, Category::Other, false, (false, false)), now);
        }
        o.told(&told(Event::Removed, 2, Category::Other, false, (false, false)), now);
        o.told(&told(Event::Added, 3, Category::IncomingCall, false, (true, true)), now);
        // A burst of notifications that have already gone should not
        // push the still ringing call out of the queue.
        for uid in 4..4 + MOST_WAITING as u32 {
            o.told(&told(Event::Added, uid, Category::Other, false, (false, false)), now);
            o.told(&told(Event::Removed, uid, Category::Other, false, (false, false)), now);
        }
        assert_eq!(o.data(&says(1, "test.clock", "One", "", ("", "")), now), [Effect::Write(ancs::get_notification(3))]);
    }

    #[test]
    fn a_text_changed_during_a_lookup_shows_only_its_latest_details() {
        let (mut o, now) = (Others::default(), Instant::now());
        let app = ancs::MESSAGES_APP;
        let old = says(7, app, "Jo", "Monday", ("", "Clear"));
        let update = told(Event::Modified, 7, Category::Other, false, (true, false));
        o.told(&told(Event::Added, 7, Category::Other, false, (false, true)), now);
        assert_eq!(o.data(&old, now), [Effect::Write(ancs::get_app(app))]);
        o.told(&update, now);
        let name = ancs::answer_bytes(&Answer::App(app.into(), "Messages".into()));
        assert_eq!(o.data(&name, now), [Effect::Write(ancs::get_notification(7))]);

        // The phone changes the text again while the previous details are arriving.
        let next = says(7, app, "Jo", "Tuesday", ("Read", ""));
        assert!(o.data(&next[..9], now).is_empty());
        o.told(&update, now);
        assert_eq!(o.data(&next[9..], now), [Effect::Write(ancs::get_notification(7))]);
        let latest = ancs::answer_bytes(&Answer::Notification(Notification {
            uid: 7,
            app: app.into(),
            title: "Outing".into(),
            subtitle: "Jo".into(),
            message: "Wednesday".into(),
            positive: "Open".into(),
            ..Default::default()
        }));
        let shown = o.data(&latest, now);
        assert!(matches!(&shown[..], [Effect::Show(s)] if s.title == "Outing" && s.body == "Jo\nWednesday" && s.positive.as_deref() == Some("Open") && s.negative.is_none()));
    }

    #[test]
    fn a_changed_text_now_delivered_by_messages_closes_its_old_notification() {
        let (mut o, now) = (Others::default(), Instant::now());
        let app = ancs::MESSAGES_APP;
        o.told(&told(Event::Added, 7, Category::Other, false, (false, true)), now);
        o.data(&says(7, app, "Jo", "Monday", ("", "Clear")), now);
        let name = ancs::answer_bytes(&Answer::App(app.into(), "Messages".into()));
        assert!(matches!(&o.data(&name, now)[..], [Effect::Show(_)]));
        o.messages_elsewhere = true;
        o.told(&told(Event::Modified, 7, Category::Other, false, (false, true)), now);
        assert_eq!(o.data(&says(7, app, "Jo", "Tuesday", ("", "Clear")), now), [Effect::Close(7)]);
        assert!(o.act(7, false).is_empty());
        assert!(o.told(&told(Event::Removed, 7, Category::Other, false, (false, false)), now).is_empty());
    }

    #[test]
    fn a_delayed_app_name_does_not_duplicate_a_text_when_messages_return() {
        let (mut o, now) = (Others::default(), Instant::now());
        o.told(&told(Event::Added, 7, Category::Other, false, (false, true)), now);
        assert_eq!(o.data(&says(7, ancs::MESSAGES_APP, "Test", "Two", ("", "Clear")), now), [Effect::Write(ancs::get_app(ancs::MESSAGES_APP))]);
        o.messages_elsewhere = true;
        let name = ancs::answer_bytes(&Answer::App(ancs::MESSAGES_APP.into(), "Messages".into()));
        assert!(o.data(&name, now).is_empty());
        assert!(o.act(7, false).is_empty());
    }

    /// A question never answered is given up on after a while, half an
    /// answer with it, and the next is asked.
    #[test]
    fn a_question_never_answered() {
        let (mut o, now) = (Others::default(), Instant::now());
        o.told(&told(Event::Added, 5, Category::Other, false, (false, false)), now);
        o.told(&told(Event::Added, 6, Category::Other, false, (false, false)), now);
        assert_eq!(o.due(), Some(now + ANSWER_WITHIN));
        assert_eq!(o.data(&says(5, "a.b", "T", "M", ("", ""))[..9], now), []);
        assert_eq!(o.tick(now + Duration::from_secs(1)), []);
        assert_eq!(o.tick(now + ANSWER_WITHIN), [Effect::Write(ancs::get_notification(6))]);
        // (The next answer is read from its start, not onto the half.)
        assert_eq!(o.data(&says(6, "a.b", "T", "M", ("", "")), now + ANSWER_WITHIN), [Effect::Write(ancs::get_app("a.b"))]);
    }
}

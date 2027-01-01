//! The event's window: a new event, or one being changed. Its title and
//! where, its calendar, all day or from when to when, how it repeats and
//! until when, a reminder, notes. Days and times are typed as people
//! write them ("Nov 20", "fri", "2:30pm": `edit::date`, `edit::time`);
//! moving the start moves the end with it. Save hands the main window a
//! draft, and it does the rest (which occurrences, the server). An
//! event with guests lists them with what each has answered; where the
//! person is one of them, Going holds their reply until Save.

use jiff::civil::{Date, DateTime};
use olo_calendar::event::{Answer, GuestEdit, When};
use olo_kit::{
    Bounds, Child, Cx, Element, FontWeight, InteractiveElement as _, IntoElement as _, KeyDownEvent, Messenger, ParentElement as _, ScrollHandle, SharedString, Styled as _, View, WindowHandle,
    WindowOptions, agent, canvas, div, metrics as m, point, px, style, theme,
    widgets::{Button, CheckBox, MenuField, ScrollView, StringView, TextControl, TextField, TextFieldEvent, button_row, button_width, divider_for, text_field},
};

use crate::{
    Deletion, Msg,
    edit::{self, Draft, REMINDERS, Repeat},
    words,
};

/// Where the fields begin, past their labels.
const DIVIDER: f32 = 84.0;
const DAY_FIELD: f32 = 150.0;
const TIME_FIELD: f32 = 92.0;
const WIDTH: f32 = 460.0;
const NOTES: f32 = 84.0;

/// Which event a draft is for.
#[derive(Debug, Clone, PartialEq)]
pub enum Target {
    /// A new one.
    New,
    /// One there: its address,
    /// which occurrence (of a repeating one), and that occurrence's start
    /// on the event's own clock before anything was changed.
    Existing { href: String, id: Option<When>, from: DateTime, repeats: bool },
}

/// One of an event's guests (or who asked them, where that's not one of
/// them), as the window lists them.
#[derive(Debug, Clone, PartialEq, Hash)]
pub struct Guest {
    /// Their name, or their address where no name is given.
    pub name: String,
    /// What they've answered (None: the organizer, where they aren't
    /// among the guests).
    pub answer: Option<Answer>,
    pub organizer: bool,
    pub optional: bool,
    /// The person themselves.
    pub me: bool,
}

impl Guest {
    /// What's said of them beside their name: "organizer", "you",
    /// "optional" (in the person's language: drawn, not handed to a
    /// widget, so asked for here).
    fn note(&self) -> String {
        [(self.me, "you"), (self.organizer, "organizer"), (self.optional, "optional")].iter().filter(|(on, _)| *on).map(|(_, word)| olo_kit::words::tr(word)).collect::<Vec<_>>().join(", ")
    }

    /// Their answer in a word.
    fn answered(&self) -> &'static str {
        match self.answer {
            Some(Answer::Yes) => "yes",
            Some(Answer::No) => "no",
            Some(Answer::Maybe) => "maybe",
            Some(Answer::NotYet) => "not answered",
            None => "",
        }
    }
}

/// The most guests listed before the list scrolls.
const GUEST_ROWS: usize = 5;
/// What Going offers, in order.
const GOING: [(Answer, &str); 3] = [(Answer::Yes, "Yes"), (Answer::Maybe, "Maybe"), (Answer::No, "No")];

/// How many of `n` guests show at once.
fn guests_shown(n: usize) -> usize {
    n.clamp(1, GUEST_ROWS)
}

/// Where a guest's name starts in its row: past their answer's mark.
pub const GUEST_MARK: f32 = m::TIGHT + 10.0 + m::SPACING;

/// Each guest a row: their answer's mark (✓, ✗, ?, a dash for not yet),
/// their name, and what they are ("you", "organizer", "optional"); one
/// list item each for agents. The event window's guest list and the
/// preview pane's (`preview.rs`).
pub fn guest_rows(guests: Vec<Guest>) -> Element {
    let tall = guests.len() as f32 * m::LIST_ROW;
    let key = style::key((&guests, olo_kit::words::current().code));
    let rows = canvas(move |g, b| {
        let p = theme::palette();
        let (text, quiet) = (style::c(p.document_text), style::secondary_text(&p));
        let (regular, bold) = (style::ui_font(FontWeight::NORMAL), style::ui_font(FontWeight::BOLD));
        for (i, guest) in guests.iter().enumerate() {
            let row = Bounds::from_corners(point(b.left(), b.top() + px(i as f32 * m::LIST_ROW)), point(b.right(), b.top() + px((i + 1) as f32 * m::LIST_ROW)));
            let mid = row.center().y;
            let mark = style::snap_centred(g, point(row.left() + px(m::TIGHT + 5.0), mid), 9.0, 9.0);
            match guest.answer {
                Some(Answer::Yes) => style::check_mark(g, mark, style::c(p.success)),
                Some(Answer::No) => style::cross_mark(g, style::inset(g, mark, 1.0), style::c(p.failure)),
                Some(Answer::Maybe) => {
                    style::label(g, mark.center().x, mid, style::Align::Center, "?", style::PLAIN_SIZE, bold.clone(), quiet);
                }
                Some(Answer::NotYet) => style::hline(g, mark.left() + px(1.0), mark.right() - px(1.0), mid, quiet),
                None => {}
            }
            let x = row.left() + px(GUEST_MARK);
            let note = guest.note();
            let baseline = style::baseline_at(g, mid, style::PLAIN_SIZE);
            let noted = style::label_on_baseline(g, row.right() - px(m::TIGHT), baseline, style::Align::Right, note.clone(), style::SMALL_SIZE, regular.clone(), quiet);
            let room = (if note.is_empty() { row.right() - px(m::TIGHT) } else { noted.left() - px(m::SPACING) } - x).max(px(0.0));
            style::label_on_baseline_fit(g, x, baseline, style::Align::Left, guest.name.clone(), style::PLAIN_SIZE, regular.clone(), text, room);
            let said: Vec<&str> = [guest.name.as_str(), note.as_str(), guest.answered()].into_iter().filter(|w| !w.is_empty()).collect();
            g.agent(agent::Node { role: "ListItem", name: Some(said.join(", ").into()), bounds: row, enabled: true, ..Default::default() });
        }
    })
    // (Drawn again only when they change: the preview's are in the main
    // window, whose body runs on every change.)
    .paint_key(key)
    .w_full()
    .h(px(tall))
    .flex_shrink_0();
    rows.into_element()
}

/// What Save hands over.
#[derive(Debug, Clone)]
pub struct Saving {
    pub target: Target,
    pub draft: Draft,
    /// The calendar chosen when the window opened or the person changed it.
    pub cal: std::sync::Arc<crate::model::CalendarId>,
}

/// An invitation tied to the calendar account and the occurrence opened.
#[derive(Debug, Clone)]
pub struct Invitation {
    pub account: String,
    pub calendar: String,
    pub href: String,
    pub id: Option<When>,
    pub ask_scope: bool,
    pub title: String,
    pub answer: Answer,
}

/// What the window is opened with.
pub struct Opening {
    pub target: Target,
    pub draft: Draft,
    /// The calendars it can be put in: identity, name. And which
    /// is chosen (among these).
    pub calendars: Vec<(std::sync::Arc<crate::model::CalendarId>, String)>,
    pub calendar: usize,
    pub today: Date,
    pub h24: bool,
    pub month_first: bool,
    /// Its times are on another clock than the person's: said ("Times in
    /// New York").
    pub clock: Option<String>,
    /// Its guests (none: an event of one's own), and what the person has
    /// answered, where they're one of them and can say.
    pub guests: Vec<Guest>,
    pub invitation: Option<Invitation>,
    /// The organizer can change the event fields.
    pub editable: bool,
    pub deletion: Option<Deletion>,
    /// Who's invited is the person's to say (a new event, or one they
    /// organize): the guests' addresses now. None: someone else's.
    pub invite: Option<Vec<String>>,
}

pub struct Editor {
    target: Target,
    calendars: Vec<(std::sync::Arc<crate::model::CalendarId>, String)>,
    calendar: usize,
    title: Child<TextField>,
    location: Child<TextField>,
    start_day: Child<TextField>,
    start_time: Child<TextField>,
    end_day: Child<TextField>,
    end_time: Child<TextField>,
    until: Child<TextField>,
    notes: Child<TextField>,
    all_day: bool,
    /// How it can repeat (what's offered, and its own way if that's
    /// another), and which is chosen.
    repeats: Vec<Repeat>,
    repeat: usize,
    reminder: Option<i64>,
    initial_reminder: Option<i64>,
    today: Date,
    h24: bool,
    month_first: bool,
    clock: Option<String>,
    /// The start as last read, to move the end with it.
    start: DateTime,
    /// A failed Save reports the first problem until the fields are valid.
    wrong: Option<String>,
    guests: Vec<Guest>,
    going: Option<Answer>,
    invitation: Option<Invitation>,
    editable: bool,
    deletion: Option<Deletion>,
    guests_scroll: ScrollHandle,
    /// The notes' scroll view: they're as tall as their lines in it.
    notes_scroll: ScrollHandle,
    /// The guests' addresses, where they're the person's to say.
    invite: Option<Child<TextField>>,
    to_main: Messenger<Msg>,
}

#[derive(Clone)]
pub enum Edit {
    AllDay(bool),
    Calendar(usize),
    Repeat(usize),
    Reminder(usize),
    /// The start was typed in: the end follows.
    StartTyped,
    Going(Answer),
    KeepGoing,
    Save,
    Delete,
    Cancel,
}

impl Editor {
    pub fn open(o: Opening, to_main: Messenger<Msg>) -> WindowHandle<Editor> {
        let name = if o.target == Target::New { olo_kit::tr!("New Event") } else { olo_kit::tr!("Event") };
        olo_kit::open_window(WindowOptions::new(name, WIDTH, 420.0).dialog().fits_content(), move |cx| {
            let d = &o.draft;
            let field = |cx: &mut Cx<Editor>, name: &'static str, text: String, hint: &'static str| text_field(cx, |f| f.name(name).hint(hint).with_text(text));
            let title = text_field(cx, |f| f.name("Title").with_text(d.title.clone()).may_shorten());
            let location = text_field(cx, |f| f.name("Where").with_text(d.location.clone()).may_shorten());
            let start_day = field(cx, olo_kit::en!("Start Day"), edit::date_text(d.start.date()), "");
            let start_time = field(cx, olo_kit::en!("Start Time"), words::time(d.start.time(), o.h24), "");
            let end_day = field(cx, olo_kit::en!("End Day"), edit::date_text(d.end.date()), "");
            let end_time = field(cx, olo_kit::en!("End Time"), words::time(d.end.time(), o.h24), "");
            let until = field(cx, olo_kit::en!("Repeats Until"), d.until.map(edit::date_text).unwrap_or_default(), olo_kit::en!("Forever"));
            // (In a scroll view, as tall as their lines: scrolled by the
            // wheel and the bar, the caret kept in sight as it's typed.)
            let notes_scroll = ScrollHandle::new();
            let notes = text_field(cx, |f| f.name("Notes").multiline(false).with_text(d.notes.clone()).scrolled_by(&notes_scroll));
            let invite = o.invite.as_ref().map(|guests| text_field(cx, |f| f.hint("Email addresses separated by commas").with_text(guests.join(", ")).may_shorten()));
            for start in [&start_day, &start_time] {
                cx.subscribe(start, |_: &mut Editor, e: &TextFieldEvent, cx| {
                    if matches!(e, TextFieldEvent::Changed) {
                        cx.send(Edit::StartTyped);
                    }
                });
            }
            if o.editable {
                for field in [&end_day, &end_time, &until].into_iter().chain(invite.iter()) {
                    cx.subscribe(field, |editor: &mut Editor, e: &TextFieldEvent, cx| {
                        if matches!(e, TextFieldEvent::Changed) {
                            editor.recheck(cx);
                        }
                    });
                }
                title.focus(cx);
            } else {
                for field in [&title, &location, &start_day, &start_time, &end_day, &end_time, &until, &notes] {
                    field.update(cx, |f, cx| f.set_enabled(false, cx));
                }
            }
            let mut repeats = Repeat::OFFERED.to_vec();
            let repeat = match repeats.iter().position(|r| *r == d.repeat) {
                Some(i) => i,
                None => {
                    repeats.push(d.repeat.clone());
                    repeats.len() - 1
                }
            };
            Editor {
                target: o.target.clone(),
                calendars: o.calendars.clone(),
                calendar: o.calendar.min(o.calendars.len().saturating_sub(1)),
                title,
                location,
                start_day,
                start_time,
                end_day,
                end_time,
                until,
                notes,
                all_day: d.all_day,
                repeats,
                repeat,
                reminder: d.reminder,
                initial_reminder: d.reminder,
                today: o.today,
                h24: o.h24,
                month_first: o.month_first,
                clock: o.clock.clone(),
                start: d.start,
                wrong: None,
                guests: o.guests.clone(),
                going: o.invitation.as_ref().map(|i| i.answer),
                invitation: o.invitation.clone(),
                editable: o.editable,
                deletion: o.deletion,
                guests_scroll: ScrollHandle::new(),
                notes_scroll,
                invite,
                to_main,
            }
        })
    }

    /// A day and a time read from their fields (the time midnight, all
    /// day); or what's wrong with them.
    /// (`ends`: the end's fields; each said whole, as languages say
    /// "when it starts" each their own way.)
    fn read(&self, day: &Child<TextField>, time: &Child<TextField>, ends: bool, cx: &Cx<Self>) -> Result<DateTime, String> {
        let typed = day.read(cx).text().to_owned();
        let date = edit::date(&typed, self.today, self.month_first).ok_or_else(|| {
            if ends {
                olo_kit::tr!("“{}” isn’t a day I can read for when it ends: try Nov 20, 2026-11-20 or Friday.", typed.trim())
            } else {
                olo_kit::tr!("“{}” isn’t a day I can read for when it starts: try Nov 20, 2026-11-20 or Friday.", typed.trim())
            }
        })?;
        if self.all_day {
            return Ok(date.at(0, 0, 0, 0));
        }
        let typed = time.read(cx).text().to_owned();
        let time = edit::time(&typed).ok_or_else(|| {
            if ends {
                olo_kit::tr!("“{}” isn’t a time I can read for when it ends: try 14:30 or 2:30 PM.", typed.trim())
            } else {
                olo_kit::tr!("“{}” isn’t a time I can read for when it starts: try 14:30 or 2:30 PM.", typed.trim())
            }
        })?;
        Ok(date.to_datetime(time))
    }

    /// The draft the fields say; or what's wrong with them.
    fn draft(&self, cx: &Cx<Self>) -> Result<Draft, String> {
        let start = self.read(&self.start_day, &self.start_time, false, cx)?;
        let end = self.read(&self.end_day, &self.end_time, true, cx)?;
        let repeat = self.repeats[self.repeat.min(self.repeats.len() - 1)].clone();
        let typed = self.until.read(cx).text().trim().to_owned();
        let until = match (typed.is_empty() || matches!(repeat, Repeat::Never | Repeat::Other(_)), edit::date(&typed, self.today, self.month_first)) {
            (true, _) => None,
            (false, Some(day)) => Some(day),
            (false, None) => return Err(olo_kit::tr!("“{}” isn’t a day I can read for when it stops repeating: leave it empty to go on for good.", typed)),
        };
        let draft = Draft {
            title: self.title.read(cx).text().to_owned(),
            location: self.location.read(cx).text().to_owned(),
            notes: self.notes.read(cx).text().to_owned(),
            all_day: self.all_day,
            start,
            end,
            repeat,
            until,
            reminder: self.reminder,
            invite: match &self.invite {
                Some(field) => {
                    let guests =
                        edit::Invite::read(field.read(cx).text()).map_err(|word| olo_kit::tr!("“{}” isn’t an address I can invite: write each as name@example.org, with commas between.", word))?;
                    Some(edit::Invite { guests, organizer: String::new() })
                }
                None => None,
            },
        };
        match draft.wrong() {
            Some(wrong) => Err(olo_kit::words::tr(wrong).to_owned()),
            None => Ok(draft),
        }
    }

    // Keep a new draft quiet until Save. An existing warning has to
    // follow corrections, including fields hidden by All day or Never.
    fn recheck(&mut self, cx: &mut Cx<Self>) {
        if self.wrong.is_some() {
            let wrong = self.draft(cx).err();
            if self.wrong != wrong {
                self.wrong = wrong;
                cx.invalidate();
            }
        }
    }

    /// The guests: each with a mark for their answer (a check, a cross,
    /// a question mark, a dash for none yet), their name, and what they
    /// are to it; in a list that scrolls past a few.
    fn guest_list(&self) -> Element {
        let rows = guest_rows(self.guests.clone());
        let p = theme::palette();
        let shown = guests_shown(self.guests.len()) as f32 * m::LIST_ROW + 4.0;
        // (The well drawn here, the list two points inside it, and the
        // label two points down at a row's height: label and first
        // guest are laid out alike, so they're level at every scale.)
        let well = canvas(|g, b| {
            let p = theme::palette();
            style::fill_rect(g, style::inset(g, b, 2.0), style::c(p.document_background));
            style::sunken(g, b, &p, false);
        })
        .absolute()
        .inset_0();
        div()
            .w_full()
            .flex()
            .flex_row()
            .child(div().w(px(DIVIDER)).flex_shrink_0().pt(px(2.0)).child(StringView::new("Guests:").height(m::LIST_ROW)))
            .child(
                div()
                    .relative()
                    .flex_1()
                    .h(px(shown))
                    .child(well)
                    .child(div().absolute().inset(px(2.0)).child(ScrollView::new(&self.guests_scroll).border(false).auto_hide(true).background(p.document_background).child(rows))),
            )
            .into_element()
    }

    fn set(&self, field: &Child<TextField>, text: String, cx: &mut Cx<Self>) {
        if field.read(cx).text() != text {
            field.update(cx, |f, cx| f.set_text(text, cx));
        }
    }
}

impl View for Editor {
    type Message = Edit;

    fn message(&mut self, message: Edit, cx: &mut Cx<Self>) {
        match message {
            Edit::AllDay(on) => {
                self.all_day = on;
                self.recheck(cx);
            }
            Edit::Calendar(i) => self.calendar = i,
            Edit::Repeat(i) => {
                self.repeat = i;
                self.recheck(cx);
            }
            Edit::Reminder(i) => self.reminder = REMINDERS.get(i).and_then(|r| r.0),
            Edit::StartTyped => {
                // The end keeps its distance from the start (once what's
                // typed reads as a day and a time).
                if let (Ok(start), Ok(end)) = (self.read(&self.start_day, &self.start_time, false, cx), self.read(&self.end_day, &self.end_time, true, cx))
                    && start != self.start
                {
                    let moved = start.since(self.start).unwrap_or_default();
                    self.start = start;
                    if let Ok(end) = end.checked_add(moved) {
                        self.set(&self.end_day, edit::date_text(end.date()), cx);
                        if !self.all_day {
                            self.set(&self.end_time, words::time(end.time(), self.h24), cx);
                        }
                    }
                }
                self.recheck(cx);
                return;
            }
            Edit::Going(answer) if self.invitation.is_some() => {
                self.going = Some(answer);
                for g in self.guests.iter_mut().filter(|g| g.me) {
                    g.answer = Some(answer);
                }
            }
            Edit::Going(_) | Edit::KeepGoing => return,
            Edit::Save if !self.editable => {
                if let Some(invitation) = self.invitation.clone() {
                    let answer = self.going.filter(|answer| *answer != invitation.answer);
                    let reminder = (self.reminder != self.initial_reminder).then_some(self.reminder);
                    if answer.is_some() || reminder.is_some() {
                        self.to_main.send(Msg::SaveGuest(Box::new(invitation), GuestEdit { answer, reminder }));
                    }
                }
                cx.close_window();
                return;
            }
            Edit::Save => match self.draft(cx) {
                Ok(draft) => {
                    let Some((cal, _)) = self.calendars.get(self.calendar) else { return };
                    self.to_main.send(Msg::Save(Box::new(Saving { target: self.target.clone(), draft, cal: cal.clone() })));
                    cx.close_window();
                    return;
                }
                Err(wrong) => self.wrong = Some(wrong),
            },
            Edit::Delete => {
                let Some(deletion) = self.deletion.take() else { return };
                self.to_main.send(Msg::Delete(Box::new(deletion)));
                cx.close_window();
                return;
            }
            Edit::Cancel => {
                cx.close_window();
                return;
            }
        }
        cx.invalidate();
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let p = theme::palette();
        let existing = self.target != Target::New;
        let divider = DIVIDER.max(divider_for(&["Title:", "Where:", "Calendar:", "Starts:", "Ends:", "Repeats:", "Until:", "Reminder:", "Going:", "Invite:", "Notes:"]));
        let row = || div().w_full().flex().flex_row().items_center().gap(px(m::TIGHT));
        let names: Vec<SharedString> = self.calendars.iter().map(|c| SharedString::from(c.1.clone())).collect();
        let mut col = div()
            .w_full()
            .p(px(m::WINDOW_INSET))
            .flex()
            .flex_col()
            .gap(px(m::STACK))
            // (Escape wherever the keyboard is in the window: after a
            // menu's choice it's in no field.)
            .on_window_key_down(cx.listener(|_: &mut Editor, e: &KeyDownEvent, cx| {
                if e.keystroke.key == "escape" && !e.keystroke.modifiers.modified() {
                    cx.stop_propagation();
                    cx.send(Edit::Cancel);
                }
            }))
            .child(TextControl::new(cx, &self.title).label("Title:").divider(divider))
            .child(TextControl::new(cx, &self.location).label("Where:").divider(divider))
            // (An event there stays in its calendar.)
            .child(
                MenuField::new("event-calendar", names, self.calendar)
                    .label("Calendar:")
                    .divider(divider)
                    .width(divider + DAY_FIELD)
                    .enabled(!existing && self.calendars.len() > 1)
                    .on_change(cx.msg_with(|i: &usize| Edit::Calendar(*i))),
            )
            .child(div().pl(px(divider)).child(CheckBox::new("All day", self.all_day).id("all-day").enabled(self.editable).on_toggle(cx.msg_with(|on: &bool| Edit::AllDay(*on)))));
        let mut starts = row().child(TextControl::new(cx, &self.start_day).label("Starts:").divider(divider).width(divider + DAY_FIELD));
        let mut ends = row().child(TextControl::new(cx, &self.end_day).label("Ends:").divider(divider).width(divider + DAY_FIELD));
        if !self.all_day {
            starts = starts.child(TextControl::new(cx, &self.start_time).width(TIME_FIELD));
            ends = ends.child(TextControl::new(cx, &self.end_time).width(TIME_FIELD));
        }
        col = col.child(starts).child(ends);
        if let Some(clock) = &self.clock {
            col = col.child(div().pl(px(divider)).child(StringView::new(olo_kit::tr!("Times in {}.", clock)).small(true).dim(true).height(m::LABEL_ROW)));
        }
        let repeats: Vec<SharedString> = self.repeats.iter().map(|r| SharedString::from(r.name())).collect();
        col = col.child(MenuField::new("event-repeat", repeats, self.repeat).label("Repeats:").divider(divider).width(divider + DAY_FIELD).enabled(self.editable).on_change(cx.msg_with(|i: &usize| Edit::Repeat(*i))));
        if !matches!(self.repeats[self.repeat], Repeat::Never | Repeat::Other(_)) {
            col = col.child(TextControl::new(cx, &self.until).label("Until:").divider(divider).width(divider + DAY_FIELD));
        }
        let reminders: Vec<SharedString> = REMINDERS.iter().map(|r| SharedString::from(r.1)).collect();
        // (One it has that isn't offered shows as the nearest longer.)
        let reminder = REMINDERS.iter().position(|r| r.0 == self.reminder).or_else(|| REMINDERS.iter().position(|r| r.0 >= self.reminder)).unwrap_or(0);
        col = col.child(MenuField::new("event-reminder", reminders, reminder).label("Reminder:").divider(divider).width(divider + DAY_FIELD).enabled(self.editable || self.invitation.is_some()).on_change(cx.msg_with(|i: &usize| Edit::Reminder(*i))));
        // An invitation: what the person answers, and who else is asked.
        if let Some(going) = self.going {
            let unanswered = self.invitation.as_ref().is_some_and(|invitation| invitation.answer == Answer::NotYet);
            let choices = unanswered.then_some((Answer::NotYet, "Not Answered")).into_iter().chain(GOING).collect::<Vec<_>>();
            let at = choices.iter().position(|(answer, _)| *answer == going).unwrap_or(0);
            let offered = choices.iter().map(|(_, name)| SharedString::from(*name)).collect();
            let chosen = cx.msg_with(move |i: &usize| choices.get(*i).map_or(Edit::KeepGoing, |&(answer, _)| Edit::Going(answer)));
            col = col.child(MenuField::new("event-going", offered, at).label("Going:").divider(divider).width(divider + DAY_FIELD).on_change(chosen));
        }
        // Who's invited, where that's the person's to say (saving it is
        // what invites them), and what each has answered.
        if let Some(invite) = &self.invite {
            col = col.child(TextControl::new(cx, invite).label("Invite:").divider(divider));
        }
        if !self.guests.is_empty() {
            col = col.child(self.guest_list());
        }
        // Notes: several lines, in a scroll view (its bar while they
        // overflow), its frame the keyboard's while they have it.
        let notes_focused = self.notes.read(cx).is_focused();
        col = col.child(div().w_full().flex().flex_row().child(div().w(px(divider)).flex_shrink_0().child(StringView::new("Notes:"))).child(div().flex_1().min_w_0().h(px(NOTES)).child(
            ScrollView::new(&self.notes_scroll).auto_hide(true).focused(notes_focused).background(p.document_background).child(
                // (All of the box takes a click, as a text view's does: below
                // the text, the caret goes to its end. The field alone is as
                // tall as its lines, and a click under a short note's went to
                // nothing: what was typed next went to the title.)
                div().min_h(px(NOTES - 4.0)).flex().flex_col().px(px(m::TIGHT)).py(px(m::TIGHT / 2.0)).child(&self.notes).child(div().flex_1().on_mouse_down(
                    olo_kit::MouseButton::Left,
                    cx.listener(|ed: &mut Editor, _: &olo_kit::MouseDownEvent, cx| {
                        ed.notes.focus(cx);
                        ed.notes.update(cx, |f, cx| f.caret_to_end(cx));
                    }),
                )),
            ),
        )));
        if let Some(wrong) = &self.wrong {
            col = col.child(div().pl(px(divider)).child(StringView::new(wrong.clone()).wrap(true).color(style::failure_ink(&p, p.panel_background))));
        }
        let wide = button_width("Cancel", false).max(button_width("Save", false)).max(button_width("Delete", false));
        let mut buttons = div().w_full().mt(px(m::TIGHT)).flex().flex_row().items_center();
        if self.deletion.is_some() {
            buttons = buttons.child(Button::new("Delete").id("delete").min_width(wide).on_click(cx.msg(Edit::Delete)));
        }
        buttons = buttons.child(div().flex_1()).child(
            button_row()
                .child(Button::new("Cancel").id("cancel").min_width(wide).on_click(cx.msg(Edit::Cancel)))
                .child(Button::new("Save").id("save").default(true).min_width(wide).enabled(self.editable || self.invitation.is_some()).on_click(cx.msg(Edit::Save))),
        );
        col.child(buttons).into_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn correcting_an_overnight_event_updates_the_warning_before_save() {
        use olo_kit::{app_kit::Looper, lint};

        if !crate::tests::own_home() {
            return;
        }
        let _lint = lint::Lint::new();
        let day = jiff::civil::date(2026, 12, 31);
        let start = day.at(23, 30, 0, 0);
        let opening = Opening {
            target: Target::New,
            draft: Draft { title: "Night shift".into(), ..Draft::new(start, false) },
            calendars: vec![(Default::default(), "Family".into())],
            calendar: 0,
            today: day,
            h24: true,
            month_first: true,
            clock: None,
            guests: Vec::new(),
            invitation: None,
            editable: true,
            deletion: None,
            invite: Some(Vec::new()),
        };
        // The editor hands the draft to this receiver. No account is involved.
        let app = Looper::spawn("saved draft", |_| {});
        let (tx, rx) = std::sync::mpsc::channel();
        let window = Editor::open(
            opening,
            Messenger::new(app.clone(), move |_, message| {
                if let Msg::Save(saving) = message {
                    let _ = tx.send(saving.draft);
                }
            }),
        );
        let replace = |field: fn(&Editor) -> &Child<TextField>, text: &'static str| {
            window.update(move |v, cx| field(v).update(cx, |f, cx| f.replace_all(text, cx)));
        };
        let has = |word: &str| {
            lint::settle(&window);
            lint::nodes(&window).iter().any(|n| n.name.as_deref().is_some_and(|s| s.contains(word)))
        };
        let save = || {
            lint::settle(&window);
            let button = lint::nodes(&window).into_iter().find(|n| n.role == "Button" && n.name.as_deref() == Some(olo_kit::words::tr("Save"))).unwrap();
            let at = point(px(button.x + button.width / 2.), px(button.y + button.height / 2.));
            lint::drawn(&window, move |cx| cx.headless_click(at)).recv_timeout(lint::DRAWN_GUARD).unwrap();
        };

        let order = "It ends before it starts.";
        replace(|v| &v.end_day, "2026-12-30");
        assert!(!has(order));
        save();
        assert!(has(order));
        replace(|v| &v.end_day, "2026-12-29");
        assert!(has(order));
        replace(|v| &v.end_day, "2027-01-01");
        assert!(!has(order));
        replace(|v| &v.end_time, "01:15");

        replace(|v| &v.start_time, "invalid");
        save();
        assert!(has("isn’t a time I can read"));
        replace(|v| &v.start_time, "23:30");
        assert!(!has("isn’t a time I can read"));
        let start_day = edit::date_text(day);
        window.with(|cx| {
            olo_kit::words::set("de");
            cx.refresh();
        });
        replace(|v| &v.end_day, "2026-12-30");
        save();
        assert!(has("Der Termin endet, bevor er beginnt."));
        replace(|v| &v.end_day, "2027-01-01");
        assert!(!has("Der Termin endet, bevor er beginnt."));
        window.messenger().send(Edit::Repeat(1));
        lint::settle(&window);
        let fields = lint::nodes(&window);
        for (name, value) in [("Startdatum", start_day.as_str()), ("Startzeit", "23:30"), ("Enddatum", "2027-01-01"), ("Endzeit", "01:15"), ("Wiederholen bis", "")] {
            assert!(fields.iter().any(|n| n.role == "TextInput" && n.name.as_deref() == Some(name) && n.value.as_deref() == Some(value)), "missing {name} with {value}");
        }
        let ink = lint::drawn(&window, olo_kit::review::drawn_lines);
        assert!(ink.iter().any(|(text, ..)| text == "Für immer"));
        replace(|v| &v.until, "2026-12-30");
        save();
        assert!(has("Die Wiederholung endet vor Beginn des Termins."));
        window.messenger().send(Edit::Repeat(0));
        assert!(!has("Die Wiederholung endet vor Beginn des Termins."));
        save();
        let event = rx.recv_timeout(lint::DRAWN_GUARD).unwrap();
        app.quit();
        assert_eq!(event.title, "Night shift");
        assert_eq!((event.start, event.end), (start, day.tomorrow().unwrap().at(1, 15, 0, 0)));
    }

    /// What's said beside a guest's name, and their answer in a word;
    /// the list shows up to five before it scrolls.
    #[test]
    fn a_guest_said() {
        let guest = |organizer, optional, me, answer| Guest { name: "Kim".into(), answer, organizer, optional, me };
        assert_eq!((guest(true, false, false, Some(Answer::Yes)).note().as_str(), guest(true, false, false, Some(Answer::Yes)).answered()), ("organizer", "yes"));
        assert_eq!((guest(true, true, true, Some(Answer::NotYet)).note().as_str(), guest(true, true, true, Some(Answer::NotYet)).answered()), ("you, organizer, optional", "not answered"));
        assert_eq!((guest(false, false, false, None).note().as_str(), guest(false, false, false, None).answered()), ("", ""));
        assert_eq!((guest(false, true, false, Some(Answer::No)).answered(), guest(false, false, false, Some(Answer::Maybe)).answered()), ("no", "maybe"));
        assert_eq!([0, 1, 3, 5, 9].map(guests_shown), [1, 1, 3, 5, 5]);
    }
}

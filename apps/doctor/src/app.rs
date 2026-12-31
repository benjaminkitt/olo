//! Olo Doctor's window and command line. Doctor looks the computer over
//! for what gets in Olo's way (an input remapper grabbing the mice,
//! another desktop's daemons, USB receivers allowed to sleep, Olo's udev
//! rules missing, rtkit down, programs left on an old version) and what
//! Olo suggests for the best of it (suggest.rs: brush as the login shell,
//! programs worth having; once an app of its own, Olo Suggestions), and
//! shows it as one list, most pressing first, each item tagged with its
//! kind (Critical, Problem, Recommended, Suggestion) and fixed or applied
//! with its button, or with the others checked (`olo_kit::chosen`: the
//! problems and recommendations checked to begin with, the suggestions
//! when the person wants them; Choose All, Problems, Suggestions,
//! Recommendations, None; one button saying what it will do, "Fix 3
//! Problems", "Fix 10 and Apply 3"). Any of it can be ignored. What
//! needs root is done by the program run again as root (helper.rs),
//! asked for once.
//!
//! `--report` prints the report as JSON and opens nothing (for agents
//! and scripts); `--fix` (`--apply`) does what the buttons do,
//! `--ignore` and `--unignore` what Ignore and Stop Ignoring do
//! (ignored.rs: set aside, untold, listed last); `--watch` is the
//! session's: the look at login and the Wi-Fi healer's news
//! (notify.rs).

use std::{collections::BTreeMap, time::Duration};

use crate::{
    checks::{self, Finding, Fix, Report, Severity},
    fix::Step,
    helper::{self, FromHelper, Helper, ToHelper},
    network, notify,
};
use olo_kit::{
    ClickEvent, Cx, Element, Hsla, IntoElement as _, Menu, MenuBar, ParentElement as _, ScrollHandle, Styled as _, View, WindowOptions, canvas,
    chosen::{self, Choice, Chosen, Kind},
    div, icons,
    instance::{self, Launch},
    metrics as m, px, style, theme,
    widgets::{Button, CheckBox, DEFAULT_RING, LinkButton, MENU_MARK_ROOM, PaneSwitch, ScrollView, StringView, Tag, button_width, link_button_width},
};
use serde::{Deserialize, Serialize};

const APP_ID: &str = "olo.doctor";
const TITLE: &str = "Olo Doctor";
const PROGRAM: &str = "olo-doctor";
/// The window's least: a third of the smallest screen, either way, as
/// tiling has it beside Deskbar (349 points of content across;
/// CLAUDE.md, "Every tiling layout").
const MIN_WIDTH: f32 = 346.0;
const MIN_HEIGHT: f32 = 220.0;
/// In a window less tall than this (a third of a screen's height), the
/// summary is one line, without the icon: the list has the room.
const SUMMARY_FOLDS: f32 = 300.0;
/// The least of the summary's second part beside its first on that line.
const DETAIL_LEAST: f32 = 80.0;
/// A short window this wide has each card's actions beside its title.
const INLINE_LEAST: f32 = 640.0;

enum Msg {
    /// Opened again: look again.
    Again,
    Network(String),
    NetworkDecision(Option<Box<network::Check>>),
    NetworkHistoryFailed,
    /// A root fix's `prepare` done: its steps, for the helper.
    Prepared(String, Vec<Step>),
    Scanned(Report),
    /// A fix run as this user: the finding and its steps' outcomes.
    /// A fix's steps ran (as this user): how each went, and what undoes
    /// those that did.
    Ran(String, helper::Ran),
    Recorded(String, Outcome, Option<crate::applied::Applied>),
    /// How a fix run as this user is going (a download's share).
    Progress(String, String),
    Helper(Option<FromHelper>),
    HelperEnded(Vec<String>, &'static str),
    /// What a fix left to do as this user is done (`checks::after_fix`).
    Followed,
    /// A fix has been at it a while: how long is said again (`status`).
    Tick,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
enum Outcome {
    Fixing,
    Fixed,
    Failed(String),
    /// Only a failed fix can turn the fix button into Try Again.
    IgnoreFailed(String),
}

/// What comes back after an upgrade: what was fixed this time, and
/// which sections are open.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Saved {
    network: NetworkView,
    fixed: Vec<String>,
    show_fine: Option<bool>,
    show_fixed: Option<bool>,
    show_ignored: bool,
    chosen: Chosen,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct NetworkView {
    target: Option<String>,
    open: std::collections::BTreeSet<String>,
    #[serde(skip)]
    confirming: Option<olo_kit::LocalWindow<olo_kit::widgets::Alert>>,
    #[serde(skip)]
    check: Option<Box<network::Check>>,
    #[serde(skip)]
    verify: bool,
    #[serde(skip)]
    result: Option<String>,
    #[serde(skip)]
    history_error: bool,
}

/// A later fix can reuse the same ID. Only the original receipt can
/// show this failure and offer to undo the completed steps.
struct FixedFailure {
    receipt: crate::applied::Applied,
    action: String,
    reason: String,
}

#[derive(Default)]
struct Doctor {
    network: NetworkView,
    report: Option<Report>,
    scanning: bool,
    /// Another look is due once this one is in (a fix finished meanwhile).
    rescan: bool,
    /// Fixes whose after-step (as this user) is still running.
    following: usize,
    history: crate::applied::Pending,
    /// By finding id.
    outcomes: BTreeMap<String, Outcome>,
    fixed_failures: BTreeMap<String, FixedFailure>,
    /// What was fixed and has since gone from the report, by title.
    fixed: Vec<String>,
    /// What's fine shown (its latch): None as it comes, shown only while
    /// nothing is found.
    show_fine: Option<bool>,
    /// What was fixed this time shown (its latch; open as it comes).
    show_fixed: bool,
    /// What's ignored shown (its latch; folded as it comes: it isn't to
    /// draw attention).
    show_ignored: bool,
    helper: Option<Helper>,
    helper_ready: bool,
    /// Root fixes waiting for the helper: run id, finding id, steps.
    queued: Vec<(u64, String, Vec<Step>)>,
    /// Root fixes the helper is running: run id → finding id.
    running: BTreeMap<u64, String>,
    /// How each fix running goes, as the helper last said (a package
    /// download's progress): finding id → its words.
    progress: BTreeMap<String, String>,
    /// When each fix under way began its work (its first word, or its
    /// start as this user), for how long it has been at it; and whether
    /// the window is being told again as that grows (`tick`).
    began: BTreeMap<String, std::time::Instant>,
    ticking: bool,
    next_run: u64,
    scroll: ScrollHandle,
    /// What's checked to be fixed or applied together (`chosen`: the
    /// problems to begin with, the suggestions when the person checks
    /// them).
    chosen: Chosen,
    /// Says what's waiting in Olo Doctor (`notify::waiting`) after each
    /// look and each Ignore here: made at the first.
    notes: Option<olo_kit_base::notify::Notifier>,
    /// Live Post-Quantum Transition Wizard window, if opened.
    wizard: Option<olo_kit::WindowHandle<crate::pqc_wizard::PqcWizard>>,
}

/// What's fixed: the critical and the problems, and what's recommended,
/// checked to begin with (all but the suggestions, as Fix All was). Two
/// kinds of one verb, so the button names what it fixes: "Fix 3
/// Problems", "Fix 7 Recommendations", or both together "Fix 10" (one
/// kind, its button said "Fix 10 Problems" under "3 problems, 8
/// recommendations and 8 suggestions": QA, 2026-11-28).
const PROBLEMS: Kind = Kind { verb: "Fix", one: "Problem", many: "Problems", by_default: true };
const RECOMMENDED: Kind = Kind { verb: "Fix", one: "Recommendation", many: "Recommendations", by_default: true };
/// What's applied, checked when the person wants it (Ben, 2026-11-14:
/// "the fix all button only fixes all problems but there's no way to
/// apply all suggestions. we need a way to do both and either/or").
const SUGGESTED: Kind = Kind { verb: "Apply", one: "Suggestion", many: "Suggestions", by_default: false };
/// The kinds, in the order the Choose links and the button have them.
/// (Suggestions second, as they always were: `choose-kind-1`, a
/// command and a control agents use, is still them; Astra's review,
/// 2026-11-28. Recommendations, new, come last.)
const KINDS: [&Kind; 3] = [&PROBLEMS, &SUGGESTED, &RECOMMENDED];

/// How the footer is set out ([`footer`]): the Choose links over the
/// buttons, or beside them, or folded into "Choose ▾"; and whether, even
/// so, the button (with what's beside it) has a row of its own under
/// Check Again.
#[derive(Debug, PartialEq)]
struct FooterFit {
    links_over: bool,
    links_beside: bool,
    menu: bool,
    under: bool,
}

/// [`FooterFit`] for a footer `room` wide, `beside` of it beside Check
/// Again; the links `links_w` wide, Choose ▾ `menu_w`, the button `act`
/// (its own width, by the rule every button has, its ring's room after
/// it). One row where it can be: "Fix 10" sized for "Fix 8
/// Recommendations" put it under Check Again in a third, a row of its
/// own; and wider than Check Again by half at the window's own width
/// (Opus's and Neon's reviews, 2026-11-28).
fn footer_fit(room: f32, beside: f32, links_w: f32, menu_w: f32, act: f32) -> FooterFit {
    let (links_over, links_beside, menu) = if links_w + m::SPACING + act <= beside {
        (false, true, false)
    } else if links_w <= room {
        (true, false, false)
    } else {
        (false, false, true)
    };
    let with = act
        + if menu {
            menu_w + m::SPACING
        } else if links_beside {
            links_w + m::SPACING
        } else {
            0.0
        };
    FooterFit { links_over, links_beside, menu, under: with > beside }
}

/// The footer: Check Again at the left; the Choose links (or Choose ▾)
/// and the counted default button at the right, as [`footer_fit`] sets
/// them out. The counts in the order shown ([`SHOWN`]).
fn footer(
    counts: &[chosen::Count<'static>],
    enabled: bool,
    room: f32,
    check_again: Button,
    on_choice: impl Fn(&Choice, &mut olo_kit::WindowCx) + 'static,
    on_act: impl Fn(&ClickEvent, &mut olo_kit::WindowCx) + 'static,
) -> Element {
    let checked: Vec<(&Kind, usize)> = counts.iter().map(|&(k, n, _)| (k, n)).collect();
    let label = chosen::label(&checked);
    let any = counts.iter().any(|(_, n, _)| *n > 0);
    let beside = room - button_width("Check Again", false) - m::SPACING;
    let menu_w = link_button_width(olo_kit::words::tr("Choose")) + MENU_MARK_ROOM;
    // (The button with its ring's room each side, which the kit keeps in
    // its row (`widgets::DEFAULT_RING`): the default always, its ring
    // dimmed with it, so nothing moves as it counts, as `chosen::act`.)
    let fit = footer_fit(room, beside, chosen::choose_width(counts), menu_w, button_width(&label, false) + 2.0 * DEFAULT_RING);
    let act = Button::new(label).id("chosen-act").default(true).enabled(any && enabled).on_click(on_act);
    let choose = if fit.menu { chosen::choose_menu("chosen", counts, enabled, on_choice) } else { chosen::choose("chosen", counts, enabled, on_choice) };
    let (over, beside_act) = if fit.links_over { (Some(div().flex().justify_end().child(choose).into_element()), None) } else { (None, Some(choose)) };
    let group = div().flex().items_center().gap(px(m::SPACING)).children(beside_act).child(act);
    // (The links a stack's spacing over the buttons: a default
    // button's ring takes some of a tight one.)
    let rows = div().flex().flex_col().gap(px(m::STACK)).children(over);
    if fit.under {
        rows.child(div().flex().child(check_again)).child(div().flex().justify_end().child(group)).into_element()
    } else {
        // (Check Again at the left, the group at the right, one gap at
        // least between: as `footer_fit` counts them. A spacer between
        // them was a second gap, and a row that just fit ran 12 points
        // over: Astra's review, 2026-11-29.)
        rows.child(div().flex().items_center().justify_between().gap(px(m::SPACING)).child(check_again).child(group)).into_element()
    }
}

/// The kinds in the order the window shows them, most pressing first, as
/// its summary says them ("3 problems, 8 recommendations and 8
/// suggestions"): each one's place in [`KINDS`], whose order the
/// commands keep (`choose-kind-1` is still the suggestions'). Shown in
/// that order, the chooser said "Problems · Suggestions ·
/// Recommendations" (Opus's and Neon's reviews, 2026-11-28).
const SHOWN: [usize; 3] = [0, 2, 1];

/// A choice made among the kinds as shown ([`SHOWN`]), as the commands
/// have it.
fn as_command(choice: Choice) -> Choice {
    match choice {
        Choice::Kind(i) => Choice::Kind(SHOWN.get(i).copied().unwrap_or(i)),
        other => other,
    }
}

/// The Fix menu: the button's command (its words as the button's), then
/// Choose All (⌘A), each kind in the order shown, by its command
/// ([`SHOWN`]), and None: `chosen::menu`'s, its kinds' commands by their
/// place in [`KINDS`], not in what's shown.
fn fix_menu(counts: &[chosen::Count<'static>], enabled: bool) -> Menu {
    let checked: Vec<(&Kind, usize)> = counts.iter().map(|&(k, n, _)| (k, n)).collect();
    let any = counts.iter().any(|(_, n, _)| *n > 0);
    Menu::new("Fix")
        .item(chosen::label(&checked), "fix-all")
        .enabled(any && enabled)
        .separator()
        .item("Choose All", "choose-all")
        .key("a")
        .enabled(enabled)
        .item("Choose Problems", "choose-kind-0")
        .enabled(enabled)
        .item("Choose Recommendations", "choose-kind-2")
        .enabled(enabled)
        .item("Choose Suggestions", "choose-kind-1")
        .enabled(enabled)
        .item("Choose None", "choose-none")
        .enabled(enabled)
}

fn kind_of(f: &Finding) -> &'static Kind {
    match f.severity {
        Severity::Suggestion => &SUGGESTED,
        Severity::Advice => &RECOMMENDED,
        _ => &PROBLEMS,
    }
}

/// A kind's tag colour: critical red, a problem orange, what's
/// recommended blue, a suggestion green.
fn tag_fill(s: Severity, p: &olo_theme::Palette) -> olo_theme::Rgba {
    p.hue(match s {
        Severity::Critical => olo_theme::Hue::Red,
        Severity::Problem => olo_theme::Hue::Orange,
        Severity::Advice => olo_theme::Hue::Blue,
        Severity::Suggestion => olo_theme::Hue::Green,
    })
}

/// "1 critical", "2 problems", "3 recommendations", "1 suggestion"
/// (`alone`: "1 critical problem").
fn counted(n: usize, s: Severity, alone: bool) -> String {
    use olo_kit::words::count;
    let n = n as u64;
    match s {
        Severity::Critical if alone => count(n, "1 critical problem", "{n} critical problems"),
        Severity::Critical => olo_kit::tr!("{} critical", n),
        Severity::Problem => count(n, "1 problem", "{n} problems"),
        Severity::Advice => count(n, "1 recommendation", "{n} recommendations"),
        Severity::Suggestion => count(n, "1 suggestion", "{n} suggestions"),
    }
}

/// What a fix of `s` is doing and has done: "Fixing…" and "Fixed.", a
/// suggestion's "Applying…" and "Applied.".
fn words(s: Option<Severity>) -> (&'static str, &'static str) {
    if s == Some(Severity::Suggestion) { ("Applying…", "Applied.") } else { ("Fixing…", "Fixed.") }
}

/// From when a fix says how long it has been at it, and from when that
/// it may never end.
const SAY_HOW_LONG: Duration = Duration::from_secs(15);
const SAY_STILL: Duration = Duration::from_secs(180);

/// What a fix under way says of itself, beside its buttons: what it is
/// doing (`said`, as it last told; `doing` before it told anything),
/// that it waits where another fix as the administrator is ahead of it
/// (they go one at a time), and, once that is worth saying, how long it
/// has been at it. (A fix that called into a driver never came back,
/// and the window said "Fixing…" for hours under a finding whose own
/// fix was only waiting behind it: 2026-11-20.)
fn status(doing: &'static str, said: Option<&str>, waiting: bool, at_it: Option<Duration>) -> String {
    let Some(said) = said else {
        return if waiting { olo_kit::words::tr("Waiting for another fix to finish…").to_owned() } else { olo_kit::words::tr(doing).to_owned() };
    };
    match at_it.filter(|t| *t >= SAY_HOW_LONG) {
        None => said.to_owned(),
        Some(t) => olo_kit::tr!("{} ({})", said, how_long(t)),
    }
}

/// What a fix run as the administrator says once it has been at it so
/// long that it may never end, on a line of its own under the
/// finding's words (those call into the system, and go one at a
/// time): None before then, and of a fix run as this user.
fn still(at_it: Option<Duration>, root: bool) -> Option<String> {
    let t = at_it.filter(|t| root && *t >= SAY_STILL)?;
    Some(olo_kit::tr!("Still going after {}. Other fixes wait until it's done; if it never finishes, restarting the computer stops it.", how_long(t)))
}

/// "20 s", "55 s" (to five seconds), then "1 min", "12 min" (a count
/// that moved every few seconds would move the words' wrap with it).
fn how_long(t: Duration) -> String {
    match t.as_secs() {
        s if s < 60 => olo_kit::tr!("{} s", s / 5 * 5),
        s => olo_kit::tr!("{} min", s / 60),
    }
}

impl Doctor {
    fn scan(&mut self, cx: &mut Cx<Self>) {
        if !self.network.verify {
            self.network.result = None;
        }
        if self.scanning {
            self.rescan = true;
            return;
        }
        self.scanning = true;
        // Off the window's looper: it asks systemd and reads /proc and /sys.
        cx.work(checks::look, Msg::Scanned);
        cx.invalidate();
    }

    fn scanned(&mut self, report: Report, cx: &mut Cx<Self>) {
        self.scanning = false;
        // A scan already running when the helper replied predates the
        // repair. Wait for the new scan before reporting recovery.
        if !self.rescan && self.network.verify {
            self.network.verify = false;
            if let Some(check) = self.network.check.take() {
                let (message, next) = report.network.as_deref().map(|h| check.result(h)).unwrap_or((olo_kit::en!("Doctor couldn’t check this network problem. Click Check Again to retry."), None));
                if self.network.target.as_ref().is_none_or(|target| target == &check.id) {
                    self.network.target = next.filter(|id| report.findings.iter().any(|f| &f.id == id));
                    self.scroll.set_offset(cx, olo_kit::point(px(0.), px(0.)));
                }
                self.network.result = Some(message.into());
            }
        }
        if let Some(check) = self.network.check.as_ref()
            && let Some(Outcome::Failed(why)) = self.outcomes.get(&check.id)
            && report.action(&check.id).and_then(|fix| network::step(&fix.steps)) != Some(&check.repair)
        {
            self.network.result = Some(why.clone());
            self.fixed_failures.retain(|_, failure| failure.action != check.id);
            self.outcomes.remove(&check.id);
            self.network.check = None;
        }
        self.network.open.retain(|id| report.find(id).is_some() || self.network.target.as_ref() == Some(id));
        // An earlier scan can finish before the scan of the saved change.
        if !self.rescan {
            self.fixed_failures.retain(|id, failure| report.applied.get(id) == Some(&failure.receipt));
        }
        // What was fixed and isn't found any more is listed as fixed;
        // what failed or is still found keeps its outcome.
        let found = |id: &str| report.find(id).is_some();
        let old = self.report.take();
        self.outcomes.retain(|id, o| {
            if found(id) || *o == Outcome::Fixing {
                return true;
            }
            if *o == Outcome::Fixed
                && let Some(f) = old.as_ref().and_then(|r| r.find(id))
                && !self.fixed.contains(&f.title)
            {
                self.fixed.push(f.title.clone());
            }
            false
        });
        self.chosen.keep(report.findings.iter().map(|f| f.id.as_str()));
        self.report = Some(report);
        self.tell_waiting();
        if std::mem::take(&mut self.rescan) {
            self.scan(cx);
        }
        cx.invalidate();
    }

    fn busy(&self) -> bool {
        self.following > 0 || self.outcomes.values().any(|o| *o == Outcome::Fixing)
    }

    fn open_wizard(&mut self, cx: &mut Cx<Self>) {
        if let Some(w) = &self.wizard
            && olo_kit::raise(Some(w))
        {
            return;
        }
        let to = cx.messenger();
        self.wizard = Some(crate::pqc_wizard::PqcWizard::open(Some(std::sync::Arc::new(move || {
            to.send(Msg::Again);
        }))));
    }

    fn focus_network(&mut self, id: String, cx: &mut Cx<Self>) {
        self.network.open.insert(id.clone());
        self.network.target = Some(id);
        self.network.result = None;
        self.scroll.set_offset(cx, olo_kit::point(px(0.), px(0.)));
    }

    fn fix(&mut self, ids: &[String], cx: &mut Cx<Self>) {
        let Some(report) = &self.report else { return };
        if let [id] = ids
            && let Some(check) = network::Check::from(report, id)
        {
            if self.scanning || self.network.confirming.is_some() || self.network.verify || self.busy() {
                return;
            }
            let (action, message) = check.repair.confirmation(report, id);
            let to = cx.messenger();
            // Both Return and Escape take Cancel. Opening or closing the
            // alert never starts the helper.
            self.network.confirming = olo_kit::widgets::open_alert(cx, TITLE, "warning", &message, &[action, "Cancel"], move |choice, _| {
                to.send(Msg::NetworkDecision((*choice == Some(0)).then(|| Box::new(check.clone()))));
            });
            return;
        }
        self.dispatch(ids, None, cx);
    }

    fn network_decision(&mut self, accepted: Option<Box<network::Check>>, cx: &mut Cx<Self>) {
        self.network.confirming = None;
        let Some(check) = accepted else { return };
        let same = self.report.as_ref().and_then(|r| network::Check::from(r, &check.id)).is_some_and(|now| now.repair == check.repair);
        if self.scanning || !same {
            self.network.result = Some(olo_kit::en!("The network changed. Click Check Again before trying this repair.").into());
            return cx.invalidate();
        }
        self.dispatch(std::slice::from_ref(&check.id), Some(&check), cx);
    }

    fn network_cards(&self, report: &Report, ink: &style::CardInk, inline: bool, cx: &mut Cx<Self>) -> Element {
        let gap = if inline { m::TIGHT } else { m::SPACING };
        let mut group = div().flex().flex_col().gap(px(gap)).child(StringView::new("Network").bold(true));
        if let Some(text) = &self.network.result {
            group = group.child(StringView::new(curled(text)).wrap(true));
        }
        if self.network.history_error {
            group = group.child(StringView::new("Doctor made the change but couldn’t update the Undo history.").wrap(true).color(style::c(theme::palette().failure)));
        }
        let target = self.network.target.as_deref();
        if let Some(id) = target {
            if let Some(f) = report.find(id) {
                group = group.child(self.finding_card(f, ink, inline, cx));
            } else if !self.scanning && self.network.result.is_none() {
                let message = if report.network.as_ref().is_some_and(|h| h.available) {
                    "This network problem is no longer listed."
                } else {
                    "Doctor couldn’t check this network problem. Click Check Again to retry."
                };
                group = group.child(StringView::new(message).wrap(true));
            }
        }
        for f in &report.findings {
            if Some(f.id.as_str()) != target && network::problem(report, &f.id).is_some() {
                group = group.child(self.finding_card(f, ink, inline, cx));
            }
        }
        group
    }

    /// Fix the findings `ids` (those with a fix, or an undo): as this
    /// user at once, as root through the helper (one password for them
    /// all).
    fn dispatch(&mut self, ids: &[String], confirmed: Option<&network::Check>, cx: &mut Cx<Self>) {
        let mut wants_wizard = false;
        {
            let Some(report) = &self.report else { return };
            for id in ids {
                let Some(fix) = report.action(id) else { continue };
                if fix.steps.iter().any(|s| matches!(s, Step::OpenPqcWizard)) {
                    wants_wizard = true;
                    continue;
                }
                if let Some(repair) = network::step(&fix.steps)
                    && !confirmed.is_some_and(|check| &check.id == id && &check.repair == repair)
                {
                    continue;
                }
                if !self.history.dispatch_with(id, Some(report)) {
                    continue;
                }
                if let Some(check) = confirmed {
                    self.network.check = Some(Box::new(check.clone()));
                    self.network.result = None;
                    self.network.history_error = false;
                    self.network.target = network::problem(report, id).map(|_| id.clone());
                }
                self.fixed_failures.retain(|undo, failure| undo != id && &failure.action != id);
                self.outcomes.insert(id.clone(), Outcome::Fixing);
                // (As this user it begins at once; as the administrator, when
                // the helper comes to it and says its first word: `heard`.)
                if !fix.root || crate::demo::on() {
                    self.began.insert(id.clone(), std::time::Instant::now());
                }
                // On a worker: what's done as the person first (`prepare`:
                // the start-up screen drawn, a suggestion's state kept), then
                // the steps here, or handed to the root helper.
                let applied_at = report.applied.get(id).map(|a| a.at);
                let (to, id, steps, root, demo) = (cx.messenger(), id.clone(), fix.steps.clone(), fix.root, crate::demo::on());
                std::thread::spawn(move || {
                    if demo {
                        let results = crate::demo::fix(&id, &mut |text| {
                            to.send(Msg::Progress(id.clone(), text));
                        });
                        to.send(Msg::Ran(id, helper::Ran { results, ..Default::default() }));
                    } else if let Err(e) = crate::applied::prepare(std::path::Path::new("/"), &id, applied_at) {
                        to.send(Msg::Ran(id, helper::Ran { results: vec![Err(e)], ..Default::default() }));
                    } else if root {
                        to.send(Msg::Prepared(id, steps));
                    } else {
                        let ran = helper::run_steps_keeping(&steps, &mut |text| {
                            to.send(Msg::Progress(id.clone(), text));
                        });
                        to.send(Msg::Ran(id, ran));
                    }
                });
            }
        }
        if wants_wizard {
            self.open_wizard(cx);
        }
        self.tick(cx);
        cx.invalidate();
    }

    /// While a fix is under way the window is told again every five
    /// seconds, for how long it has been at it (`status`); not once
    /// none is.
    fn tick(&mut self, cx: &mut Cx<Self>) {
        if !self.ticking && self.outcomes.values().any(|o| *o == Outcome::Fixing) {
            self.ticking = true;
            // (As often as what is said changes: by five seconds in a
            // fix's first minute, by the minute after.)
            let young = self.began.is_empty() || self.began.values().any(|t| t.elapsed() < Duration::from_secs(60));
            cx.after(Duration::from_secs(if young { 5 } else { 20 }), Msg::Tick);
        }
    }

    /// Root steps for finding `id`, once prepared: to the helper (started
    /// the first time: one password for all that come while it waits).
    fn as_root(&mut self, id: String, steps: Vec<Step>, cx: &mut Cx<Self>) {
        if self.helper.is_none() {
            let to = cx.messenger();
            match Helper::for_window(move |m| {
                to.send(Msg::Helper(m));
            }) {
                Ok(h) => {
                    self.helper = Some(h);
                    self.helper_ready = false;
                }
                Err(e) => {
                    self.finish_action(id, Outcome::Failed(e.into()), None, cx);
                    return cx.invalidate();
                }
            }
        }
        self.next_run += 1;
        self.queued.push((self.next_run, id, steps));
        self.send_queued(cx);
        cx.invalidate();
    }

    /// Ignore finding `id` (`on`), or stop: kept (ignored.rs), the window
    /// and the tray as it says at once.
    fn ignore(&mut self, id: &str, on: bool, cx: &mut Cx<Self>) {
        if let Err(e) = crate::ignored::set(id, on) {
            use std::io::ErrorKind;
            let reason = match e.kind() {
                ErrorKind::InvalidData | ErrorKind::UnexpectedEof | ErrorKind::InvalidInput => olo_kit::en!("The file couldn't be read.").into(),
                _ => e.to_string(),
            };
            self.outcomes.insert(id.to_owned(), Outcome::IgnoreFailed(reason));
            return cx.invalidate();
        }
        if matches!(self.outcomes.get(id), Some(Outcome::IgnoreFailed(_))) {
            self.outcomes.remove(id);
        }
        if let Some(r) = self.report.as_mut() {
            r.move_ignored(id, on);
            if on && self.network.target.as_deref() == Some(id) {
                self.network.target = None;
            }
            r.sort();
            checks::tell_tray(r);
        }
        self.tell_waiting();
        cx.invalidate();
    }

    /// What's waiting here, as this report has it, to Deskbar and
    /// Notifications (the watcher says it too, at its own looks). Not the
    /// demo's: it tells nothing.
    fn tell_waiting(&mut self) {
        let Some(r) = &self.report else { return };
        if crate::demo::on() {
            return;
        }
        let n = crate::notify::waiting(r);
        self.notes.get_or_insert_with(|| olo_kit_base::notify::Notifier::with_events("Olo Doctor", "olo-doctor", |_| {})).badge(n);
    }

    /// The findings that can be checked (those with a fix, not being
    /// fixed now).
    fn choosable(&self) -> impl Iterator<Item = &Finding> {
        self.report.iter().flat_map(|r| r.findings.iter()).filter(|f| f.fix.as_ref().is_some_and(|fix| fix.batchable()) && self.outcomes.get(&f.id) != Some(&Outcome::Fixing))
    }

    /// How many of each kind are checked, of how many, in the order shown
    /// ([`SHOWN`]): the button's words, and its width.
    fn counts(&self) -> [chosen::Count<'static>; 3] {
        let n = |kind: &Kind| self.choosable().filter(|f| kind_of(f) == kind && self.chosen.is(&f.id, kind)).count();
        // (Of all there are, those being fixed too: the button keeps its
        // width while they run.)
        let of = |kind: &Kind| self.report.iter().flat_map(|r| r.findings.iter()).filter(|f| f.fix.as_ref().is_some_and(|fix| fix.batchable()) && kind_of(f) == kind).count();
        SHOWN.map(|i| (KINDS[i], n(KINDS[i]), of(KINDS[i])))
    }

    /// The button ("Fix 3 Problems", "Fix 10 and Apply 3"): what's
    /// checked, fixed and applied.
    fn act(&mut self, cx: &mut Cx<Self>) {
        let ids: Vec<String> = self.choosable().filter(|f| self.chosen.is(&f.id, kind_of(f))).map(|f| f.id.clone()).collect();
        self.fix(&ids, cx);
    }

    /// Choose: All, Problems, Suggestions, Recommendations or None.
    fn choose(&mut self, choice: Choice, cx: &mut Cx<Self>) {
        let items: Vec<(String, &'static Kind)> = self.choosable().map(|f| (f.id.clone(), kind_of(f))).collect();
        self.chosen.choose(items.iter().map(|(id, k)| (id.as_str(), *k)), |k| KINDS.iter().position(|o| *o == k).is_some_and(|i| choice.picks(i)));
        cx.invalidate();
    }

    /// Check finding `id` (`on`), or uncheck it.
    fn check(&mut self, id: &str, on: bool, cx: &mut Cx<Self>) {
        if let Some(f) = self.report.as_ref().and_then(|r| r.find(id)) {
            let kind = kind_of(f);
            self.chosen.set(id, kind, on);
        }
        cx.invalidate();
    }

    fn send_queued(&mut self, cx: &mut Cx<Self>) {
        if !self.helper_ready {
            return;
        }
        let Some(h) = &self.helper else { return };
        let mut failed = Vec::new();
        for (run, id, steps) in self.queued.drain(..) {
            match h.submit(&ToHelper::Run { id: run, steps }) {
                Ok(()) => {
                    self.running.insert(run, id);
                }
                Err(why) => failed.push((id, why)),
            }
        }
        for (id, why) in failed {
            self.finish_action(id, Outcome::Failed(why), None, cx);
        }
    }

    fn finished(&mut self, id: String, ran: helper::Ran, cx: &mut Cx<Self>) {
        let outcome = match ran.results.iter().find_map(|r| r.as_ref().err()) {
            Some(e) => Outcome::Failed(e.clone()),
            None if ran.results.is_empty() && !crate::demo::on() => Outcome::Failed(olo_kit::en!("the request failed").into()),
            None => Outcome::Fixed,
        };
        if crate::demo::on() {
            return self.recorded(id, outcome, None, cx);
        }
        // A command-line fix may hold the history lock. Leave the row
        // busy until our update completes, before we scan the list again.
        let entry = self.history.take_entry(&id);
        let network = self.network.check.as_ref().is_some_and(|check| check.id == id);
        let to = cx.messenger();
        cx.work(
            move || {
                let receipt = match keep_applied(&id, entry, &ran, outcome == Outcome::Fixed) {
                    Ok(receipt) => receipt,
                    Err(e) => {
                        tracing::warn!("doctor: what undoes {id} couldn't be kept: {e}");
                        if network {
                            to.send(Msg::NetworkHistoryFailed);
                        }
                        None
                    }
                };
                (id, outcome, receipt)
            },
            |(id, outcome, receipt)| Msg::Recorded(id, outcome, receipt),
        );
    }

    fn finish_action(&mut self, id: String, outcome: Outcome, receipt: Option<crate::applied::Applied>, cx: &mut Cx<Self>) {
        // A helper that stopped before replying left the selected Undo
        // in the pending request. A partial fix returns its saved steps.
        if let Outcome::Failed(why) = &outcome
            && let Some(receipt) = receipt.or_else(|| crate::applied::of(&id).and_then(|_| self.history.take_entry(&id)))
            && !receipt.undo.is_empty()
        {
            let undo = format!("{}{}", crate::applied::PREFIX, receipt.id);
            self.fixed_failures.insert(undo, FixedFailure { receipt, action: id.clone(), reason: why.clone() });
            self.show_fixed = true;
        }
        self.history.end(&id, cx);
        self.outcomes.insert(id, outcome);
    }

    fn recorded(&mut self, id: String, outcome: Outcome, receipt: Option<crate::applied::Applied>, cx: &mut Cx<Self>) {
        let fixed = outcome == Outcome::Fixed;
        self.finish_action(id.clone(), outcome, receipt, cx);
        if self.network.check.as_ref().is_some_and(|check| check.id == id) && fixed {
            self.outcomes.remove(&id);
            self.network.verify = true;
            self.network.result = Some(olo_kit::en!("Checking the connection…").into());
            self.show_fixed = true;
        }
        if let Some(then) = crate::checks::after_fix(&id).filter(|_| fixed) {
            // What the fix leaves to do as the person (off this thread:
            // it asks rtkit), then the look.
            self.following += 1;
            cx.work(then, |()| Msg::Followed);
        } else if !self.busy() {
            self.scan(cx);
        }
        cx.invalidate();
    }

    fn heard(&mut self, m: Option<FromHelper>, cx: &mut Cx<Self>) {
        match m {
            Some(FromHelper::Ready) => {
                self.helper_ready = true;
                self.send_queued(cx);
            }
            Some(FromHelper::Progress { id, text }) => {
                if let Some(finding) = self.running.get(&id) {
                    self.began.entry(finding.clone()).or_insert_with(std::time::Instant::now);
                    self.progress.insert(finding.clone(), text);
                }
            }
            Some(FromHelper::Done { id, results, undo, kept }) => {
                if let Some(finding) = self.running.remove(&id) {
                    self.progress.remove(&finding);
                    self.began.remove(&finding);
                    self.finished(finding, helper::Ran { results, undo, kept }, cx);
                }
            }
            None => {
                let helper = self.helper.take();
                let ready = std::mem::take(&mut self.helper_ready);
                let left: Vec<String> = self.queued.drain(..).map(|(_, id, _)| id).chain(std::mem::take(&mut self.running).into_values()).collect();
                if !left.is_empty() {
                    cx.work(move || Helper::window_error(helper, ready), move |why| Msg::HelperEnded(left, why));
                }
            }
        }
        cx.invalidate();
    }

    fn menus(&self) -> Vec<Menu> {
        vec![
            // (What it checks most: the power modes and the scheduler.)
            Menu::new("File").app_items(Some("doctor")).item("Check Again", "check").key("r").enabled(!self.scanning).item("Post-Quantum Transition…", "pqc-wizard").close_quit(),
            // The button's command ("Fix 10 and Apply 3", ⇧⌘F), and
            // Choose All (⌘A), Problems, Suggestions, Recommendations,
            // None.
            fix_menu(&self.counts(), self.report.is_some()),
        ]
    }

    fn fixed_failure(&self, report: &Report, id: &str) -> Option<&FixedFailure> {
        self.fixed_failures.get(id).filter(|e| report.applied.get(id) == Some(&e.receipt))
    }

    /// The summary at the top: what was found, by kind ("1 critical, 2
    /// problems and 3 suggestions."), and how it goes.
    fn summary(&self) -> (String, String) {
        let Some(r) = &self.report else {
            return (olo_kit::tr!("Looking this computer over…").into(), olo_kit::tr!("Checking programs, services, devices and Olo settings.").into());
        };
        // A failed action can outlast its finding. Include it once in
        // the title while Fixed still offers the matching Undo. Only
        // the scan contributes to the checked and passed totals.
        let failures = r.undo.iter().filter_map(|u| self.fixed_failure(r, &u.id)).filter(|e| !r.findings.iter().any(|f| f.id == e.receipt.id)).count();
        let kinds: Vec<(Severity, usize)> = [Severity::Critical, Severity::Problem, Severity::Advice, Severity::Suggestion]
            .into_iter()
            .map(|s| (s, r.count(s) + if s == Severity::Problem { failures } else { 0 }))
            .filter(|(_, n)| *n > 0)
            .collect();
        let parts: Vec<String> = kinds.iter().map(|&(s, n)| counted(n, s, kinds.len() == 1)).collect();
        let title = match parts.as_slice() {
            [] => olo_kit::tr!("Nothing to fix.").to_owned(),
            [one] => olo_kit::words::fill(olo_kit::words::tr_keyed("Doctor summary: {}.", "{}."), &[one]),
            [rest @ .., last] => olo_kit::tr!("{} and {}.", rest.join(&checks::Join::Names.separator(true)), last),
        };
        let detail = if !self.queued.is_empty() && !self.helper_ready {
            olo_kit::tr!("Waiting for the administrator’s password…").to_owned()
        } else if self.busy() {
            let suggestion = self.outcomes.iter().filter(|(_, o)| **o == Outcome::Fixing).all(|(id, _)| r.find(id).is_some_and(|f| f.severity == Severity::Suggestion));
            let doing = words(suggestion.then_some(Severity::Suggestion)).0;
            // (With how long the longest of them has been at it, as its
            // card says: the card may be out of sight.)
            match self.began.values().map(|t| t.elapsed()).max().filter(|t| *t >= SAY_HOW_LONG) {
                Some(t) => olo_kit::tr!("{} ({})", olo_kit::words::tr(doing), how_long(t)),
                None => olo_kit::words::tr(doing).to_owned(),
            }
        } else if self.scanning {
            olo_kit::tr!("Looking again…").to_owned()
        } else {
            let n = r.findings.len() + r.fine.len() + r.ignored.len();
            let mut d = olo_kit::tr!("{} checked · {} passed", n, r.fine.len());
            if !r.ignored.is_empty() {
                d.push_str(&format!(" · {}", olo_kit::tr!("{} ignored", r.ignored.len())));
            }
            d
        };
        (title, detail)
    }

    /// How the fix of finding `id` under way says it goes: beside its
    /// buttons (`status`), and on a line of its own once it may never
    /// end (`still`).
    fn status_of(&self, id: &str, doing: &'static str) -> (String, Option<String>) {
        // (Waiting: it has told nothing yet, and another fix as the
        // administrator has.)
        let waiting = self.running.values().any(|other| other != id && self.progress.contains_key(other)) || self.queued.iter().any(|(_, queued, _)| queued == id) && !self.running.is_empty();
        let root = self.report.as_ref().and_then(|r| r.action(id)).is_some_and(|fix| fix.root);
        let at_it = self.began.get(id).map(|t| t.elapsed());
        let translated = self.progress.get(id).filter(|_| self.network.check.as_ref().is_some_and(|check| check.id == id)).map(|s| curled(s));
        (status(doing, translated.as_deref().or_else(|| self.progress.get(id).map(String::as_str)), waiting, at_it), still(at_it, root))
    }

    /// A finding's card: its kind's tag and its title, what it is, and
    /// its buttons (Ignore, its fix) under it, with how its fix goes.
    /// `inline`: its Ignore and its fix at the right of its title, not
    /// in a row under its words (a short, wide window: each card whole,
    /// with what does it, in the room there is).
    fn finding_card(&self, f: &Finding, ink: &style::CardInk, inline: bool, cx: &mut Cx<Self>) -> Element {
        let problem = self.report.as_ref().and_then(|r| network::problem(r, &f.id));
        let ignored = problem.is_some() && self.report.as_ref().is_some_and(|r| r.ignored.iter().any(|i| i.id == f.id));
        let title = self.report.as_ref().and_then(|r| r.shown_detail(&f.title)).unwrap_or_else(|| curled(&f.title));
        let p = theme::palette();
        let outcome = self.outcomes.get(&f.id);
        let (doing, done) = words(Some(f.severity));
        // (What a fix under way says is read, not set aside: darker than
        // the dimmed buttons beside it. Both reviewers' looks.)
        let going = {
            let (_, paper) = style::card_paper(&p);
            style::c(olo_theme::mix(paper, p.document_text, 0.72))
        };
        let (said, still) = if outcome == Some(&Outcome::Fixing) { self.status_of(&f.id, doing) } else { (String::new(), None) };
        let still = still.map(|text| StringView::new(text).wrap(true).color(going));
        let status = match outcome {
            // (What it's doing now, while it says: a download; that it
            // waits behind another; how long it has been at it.)
            Some(Outcome::Fixing) => Some(StringView::new(said).wrap(true).color(going)),
            Some(Outcome::Fixed) => Some(StringView::new(done).color(style::c(p.hue_text(olo_theme::Hue::Green)))),
            Some(Outcome::Failed(e)) => Some(StringView::new(failure(e)).wrap(true).color(style::c(p.failure))),
            Some(Outcome::IgnoreFailed(e)) => Some(ignore_error(e)),
            None => None,
        };
        // Checked to be done with the others (the button under the list),
        // named by its title for agents; a finding with nothing to do
        // keeps the room, so the tags line up.
        let choose = match &f.fix {
            Some(fix) if fix.batchable() => {
                let id = f.id.clone();
                CheckBox::new(title.clone(), self.chosen.is(&f.id, kind_of(f)))
                    .id(format!("choose-{}", f.id))
                    .mark_only()
                    .height(style::line_row(style::PLAIN_SIZE))
                    .enabled(outcome != Some(&Outcome::Fixing))
                    .on_toggle(cx.listener(move |d: &mut Doctor, on: &bool, cx| d.check(&id, *on, cx)))
                    .into_element()
            }
            // A fix that is never done with the others (`Fix::batchable`):
            // its mark is there, not to be checked, and says why. (Left
            // empty, the place read as a mark that had failed to draw:
            // Opus's look, 2026-11-21.)
            Some(_) => CheckBox::new(title.clone(), false)
                .id(format!("choose-{}", f.id))
                .mark_only()
                .height(style::line_row(style::PLAIN_SIZE))
                .enabled(false)
                .tip("Not fixed with the others: it has its own button.")
                .into_element(),
            None => div().w(px(m::MARK_SIZE)).flex_shrink_0(),
        };
        let top = div()
            .flex()
            .items_start()
            .gap(px(m::MARK_GAP))
            .child(choose)
            .child(Tag::new(f.severity.label()).fill(tag_fill(f.severity, &p)).beside_paragraph(style::PLAIN_SIZE))
            .child(div().flex_1().min_w_0().child(StringView::new(title.clone()).bold(true).wrap(true).color(ink.text)));
        let mut buttons = finding_actions();
        // Keep the two actions together below an error saving Ignore.
        let status = if inline || problem.is_some() || matches!(outcome, Some(Outcome::IgnoreFailed(_))) {
            status
        } else {
            if let Some(status) = status {
                buttons = buttons.child(div().flex_1().flex_basis(px(DETAIL_LEAST)).min_w_0().child(status));
            }
            None
        };
        // Not wanted: set aside, quietly (ignored.rs). A link, so the
        // fix is what stands out.
        {
            let id = f.id.clone();
            buttons = buttons.child(
                LinkButton::new(if ignored { "Stop Ignoring" } else { "Ignore" })
                    .id(format!("ignore-{}", f.id))
                    .enabled(outcome != Some(&Outcome::Fixing))
                    .on_click(cx.listener(move |d: &mut Doctor, _: &ClickEvent, cx| d.ignore(&id, !ignored, cx))),
            );
        }
        if let Some(fix) = &f.fix {
            let button = fix_button(f, fix, outcome, cx);
            buttons = buttons.child(if problem.is_some() { button.enabled(!self.busy() && !self.scanning && !self.network.verify) } else { button });
        }
        // (Its paragraphs, a blank line between them in the text, set
        // half a line apart: a whole empty line was as much as the room
        // over the buttons, and the card fell into equal blocks.)
        let shown = problem.map(|p| network::summary(p, true)).or_else(|| self.report.as_ref().and_then(|r| r.shown_detail(&f.id)));
        let detail = div().flex().flex_col().gap(px(m::TIGHT)).children(shown.as_deref().unwrap_or(&f.detail).split("\n\n").map(|paragraph| {
            let text = if shown.is_some() { paragraph.to_owned() } else { curled(paragraph) };
            StringView::new(text).wrap(true).color(ink.text)
        }));
        // Keep the actions beside the title in a horizontal third and
        // above any expanded evidence in every other layout.
        let mut row = card(Some(title)).gap(px(m::TIGHT));
        if inline {
            let top = top.items_center().child(buttons.flex_shrink_0());
            row = row.child(top).child(detail).children(status).children(still);
        } else {
            // The long-running warning needs the card's whole width.
            row = row.child(top).child(detail).children(status).children(still).child(div().pt(px(m::TIGHT)).child(buttons));
        }
        if let Some(problem) = problem {
            let id = f.id.clone();
            let open = self.network.open.contains(&id);
            row = row.child(PaneSwitch::new("Details", open).id(format!("network-details-{id}")).on_toggle(cx.listener(move |d: &mut Doctor, open: &bool, cx| {
                if *open {
                    d.network.open.insert(id.clone());
                } else {
                    d.network.open.remove(&id);
                }
                cx.invalidate();
            })));
            if open {
                row = row.children(network::details(problem, true).into_iter().map(|text| StringView::new(text).wrap(true).color(ink.dim)));
            }
        }
        row
    }
}

/// A long translated fix can take a line of its own below Ignore.
fn finding_actions() -> Element {
    div().flex().flex_wrap().items_center().justify_end().gap(px(m::SPACING))
}

fn fix_button(f: &Finding, fix: &Fix, outcome: Option<&Outcome>, cx: &mut Cx<Doctor>) -> Button {
    let label = if matches!(outcome, Some(Outcome::Failed(_))) { olo_kit::words::tr("Try Again").to_owned() } else { button_label(f, fix) };
    let button = Button::new(label);
    // The list has a scrollbar and a two-line border. Some translations
    // need the small button even when the fix has the whole row.
    let scale = cx.scale_factor();
    let edge = 2.0 * style::line_pixels(scale) / scale;
    let room = f32::from(cx.viewport_size().width) - olo_kit::widgets::SCROLL_BAR - 2.0 * (m::WINDOW_INSET + edge + m::SPACING + m::CARD_INSET);
    let button = if button.natural_width() > room { button.small().max_width(room) } else { button };
    let id = f.id.clone();
    button.id(format!("fix-{id}")).enabled(outcome != Some(&Outcome::Fixing)).on_click(cx.listener(move |d: &mut Doctor, _: &ClickEvent, cx| d.fix(std::slice::from_ref(&id), cx)))
}

fn button_label(f: &Finding, fix: &Fix) -> String {
    // A single verb before a name is too short for of_said to recognise.
    if let Some(program) = f.id.strip_prefix("remapper:")
        && fix.label.strip_prefix("Stop ") == Some(program)
    {
        return olo_kit::tr!("Stop {}", program);
    }
    curled(&fix.label)
}

fn failure(text: &str) -> String {
    use olo_kit::tr;

    if let Some(message) = crate::fix::package_refusal(text) {
        return message;
    }
    if text == "RPM Fusion's repository couldn't be reached: no network." {
        return tr!("RPM Fusion’s repository couldn’t be reached: no network.").into();
    }
    // Only Doctor's own service failure includes this command. Leave
    // replies from the service manager in the words it sent.
    if let Some((step, reason)) = text.split_once(": ")
        && let Some(unit) = step.strip_prefix("Restarting ").or_else(|| step.strip_prefix("Starting "))
        && unit.ends_with(".service")
        && !unit.contains(char::is_whitespace)
    {
        let command = format!("journalctl --user -u {unit}");
        if reason == format!("{unit} failed to start ({command} says why)") {
            return tr!("{} failed to start. Run “{}” to see why.", unit, command);
        }
        if step.starts_with("Restarting ") {
            return tr!("Couldn’t restart {}. {}", unit, reason);
        }
        return tr!("Couldn’t start {}. {}", unit, reason);
    }
    // A colon or an apostrophe can belong to the path. Only separate
    // a known error at the end, keeping the complete path intact.
    if let Some(detail) = text.strip_prefix("Writing ").or_else(|| text.strip_prefix("Removing "))
        && detail.starts_with('/')
        && detail.contains(": ")
    {
        if let Some(path) = detail.strip_suffix(": Kache’s settings changed. Check them again.") {
            return tr!("Kache’s settings in {} changed. Check them again.", path);
        }
        if text.starts_with("Writing ")
            && let Some((path, reason)) = detail.rsplit_once(": ")
            && [libc::EACCES, libc::EPERM].iter().any(|&code| reason == std::io::Error::from_raw_os_error(code).to_string())
        {
            return tr!("Couldn’t save “{}”: {}", path, olo_kit::words::tr("you don’t have permission"));
        }
        return if text.starts_with("Writing ") { tr!("Writing {}", detail) } else { tr!("Couldn’t remove the file. {}", detail) };
    }
    curled(text)
}

fn ignore_error(error: &str) -> StringView {
    let reason = curled(olo_kit_base::files::system_reason(error));
    StringView::new(olo_kit::tr!("Couldn’t save “{}”: {}", "doctor-ignored.json", reason)).wrap(true).color(style::c(theme::palette().failure))
}

/// Words as the window shows them: an apostrophe between two letters
/// curled (Olo’s, isn’t), and one closing a plural’s (readers’), as on the
/// rest of the desktop. Only what the window draws: the checks' words
/// stay as they are where they are read or written (the files a fix
/// installs, their own errors matched again, `--report` for agents and
/// scripts). (Straight, Doctor's were the only ones left: Opus's review,
/// 2026-11-28.)
pub(crate) fn curled(text: &str) -> String {
    let said = olo_kit::words::of_said(text);
    if said != text || !text.contains('\'') {
        return said;
    }
    olo_kit::words::of_said(&apostrophes(text))
}

pub(crate) fn apostrophes(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut word_start = 0;
    let mut out = String::with_capacity(text.len() + 8);
    for (i, &c) in chars.iter().enumerate() {
        if c.is_whitespace() {
            word_start = i + 1;
        }
        let before = i.checked_sub(1).map(|b| chars[b]);
        let after = chars.get(i + 1).copied();
        let between = before.is_some_and(char::is_alphabetic) && after.is_some_and(char::is_alphabetic);
        // (A plural's: "readers' " — not the end of a word quoted 'so'.)
        let plural = before == Some('s') && after.is_none_or(|a| a.is_whitespace() || ",.;:)".contains(a)) && chars[word_start] != '\'';
        out.push(if c == '\'' && (between || plural) { '’' } else { c });
    }
    out
}

/// The list gives each card a gutter. Agents read the finding’s title as the card’s name.
fn card(name: Option<String>) -> Element {
    let paper = canvas(move |g, b| {
        style::card(g, b, &theme::palette(), false, false);
        if let Some(n) = &name {
            g.agent(olo_kit::agent::Node { role: "Group", name: Some(n.clone().into()), bounds: b, enabled: true, ..Default::default() });
        }
    })
    .paint_key(0)
    .absolute()
    .inset_0();
    div().relative().flex().flex_col().p(px(m::CARD_INSET)).child(paper)
}

/// A section's latch on the gutter ("As It Should Be (12)"), folding
/// what's under it: `set` keeps whether it's open.
fn latch(label: String, id: &'static str, open: bool, set: fn(&mut Doctor, bool), cx: &mut Cx<Doctor>) -> Element {
    // (Its latch over the cards' marks and tags, its label over their
    // lines' text.)
    div().pl(px(m::CARD_INSET)).child(PaneSwitch::new(label, open).id(id).on_toggle(cx.listener(move |d: &mut Doctor, open: &bool, cx| {
        set(d, *open);
        cx.invalidate();
    })))
}

/// A line in a card: its marker (a check mark, a tag) level with the
/// first line of its text, and what acts on it (`side`) at the right,
/// centred on the whole.
fn row(marker: Element, text: Element, side: Option<Element>) -> Element {
    let main = div().flex_1().min_w_0().flex().items_start().gap(px(m::MARK_GAP)).child(marker).child(div().flex_1().min_w_0().child(text));
    div().flex().items_center().gap(px(m::SPACING)).child(main).children(side.map(|s| s.flex_shrink_0()))
}

/// A check mark in `color`, level with the first line of a paragraph
/// beside it.
fn mark(color: Hsla) -> Element {
    let middle = style::paragraph_caps_middle(style::PLAIN_SIZE);
    canvas(move |g, b| {
        let r = style::snap_centred(g, olo_kit::point(b.center().x, b.top() + px(middle)), 10.0, 8.0);
        style::check_mark(g, r, color);
    })
    .paint_key(style::key(("mark", color.h.to_bits(), color.s.to_bits(), color.l.to_bits())))
    .w(px(m::MARK_SIZE))
    .h(px(style::line_row(style::PLAIN_SIZE)))
    .flex_shrink_0()
}

fn failed_mark() -> Element {
    canvas(|g, b| {
        let line = style::PLAIN_SIZE * style::LINE_HEIGHT;
        let baseline = style::paragraph_baseline(g, b.top(), line, style::PLAIN_SIZE, style::ui_font(olo_kit::FontWeight::NORMAL));
        olo_kit::widgets::error_mark(g, b.left(), baseline);
    })
    .paint_key(style::key("doctor-failed-mark"))
    .w(px(m::MARK_SIZE))
    .h(px(style::line_row(style::PLAIN_SIZE)))
    .flex_shrink_0()
}

impl View for Doctor {
    type Message = Msg;

    fn message(&mut self, msg: Msg, cx: &mut Cx<Self>) {
        match msg {
            Msg::Again => self.scan(cx),
            Msg::Network(id) => {
                self.focus_network(id, cx);
                self.scan(cx);
            }
            Msg::NetworkDecision(choice) => self.network_decision(choice, cx),
            Msg::NetworkHistoryFailed => {
                self.network.history_error = true;
                cx.invalidate();
            }
            Msg::Prepared(id, steps) => self.as_root(id, steps, cx),
            Msg::Scanned(r) => self.scanned(r, cx),
            Msg::Followed => {
                self.following = self.following.saturating_sub(1);
                if !self.busy() {
                    self.scan(cx);
                }
            }
            Msg::Recorded(id, outcome, receipt) => self.recorded(id, outcome, receipt, cx),
            Msg::Ran(id, ran) => {
                self.progress.remove(&id);
                self.began.remove(&id);
                self.finished(id, ran, cx)
            }
            Msg::Tick => {
                self.ticking = false;
                self.tick(cx);
                // (Only where a fix has been at it long enough to say so.)
                if self.began.values().any(|t| t.elapsed() >= SAY_HOW_LONG) {
                    cx.invalidate();
                }
            }
            Msg::Progress(id, text) => {
                if self.outcomes.get(&id) == Some(&Outcome::Fixing) {
                    self.progress.insert(id, text);
                    cx.invalidate();
                }
            }
            Msg::Helper(m) => self.heard(m, cx),
            Msg::HelperEnded(left, why) => {
                for id in left {
                    self.progress.remove(&id);
                    self.began.remove(&id);
                    self.finish_action(id, Outcome::Failed(why.into()), None, cx);
                }
                cx.invalidate();
            }
        }
    }

    fn close_requested(&mut self, _: &mut Cx<Self>) -> bool {
        self.history.close_requested()
    }

    fn command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        match command {
            "check" => self.scan(cx),
            "pqc-wizard" => self.open_wizard(cx),
            "fix-all" => self.act(cx),
            c if Choice::of_command(c).is_some() => self.choose(Choice::of_command(c).expect("just seen"), cx),
            "close" | "quit" => olo_kit::close_all_and_quit(),
            _ => return false,
        }
        true
    }

    /// What comes back after an upgrade: what was fixed this time.
    fn save_state(&mut self, _: &mut Cx<Self>) -> Option<String> {
        serde_json::to_string(&Saved {
            network: NetworkView { target: self.network.target.clone(), open: self.network.open.clone(), ..NetworkView::default() },
            fixed: self.fixed.clone(),
            show_fine: self.show_fine,
            show_fixed: Some(self.show_fixed),
            show_ignored: self.show_ignored,
            chosen: self.chosen.clone(),
        })
        .ok()
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let p = theme::palette();
        let ink = style::card_ink(&p);
        let bar = MenuBar::of(self, cx, |v, _| v.menus());
        let (title, detail) = self.summary();
        let (title, detail) = (curled(&title), curled(&detail));
        let counts = self.counts();
        let icon = canvas(|g, b| {
            icons::paint(g, style::snap_centred(g, b.center(), 32.0, 32.0), "doctor");
        })
        .paint_key(style::key("doctor-icon"))
        .size(px(32.0))
        .flex_shrink_0();
        let vs = cx.viewport_size();
        let room = f32::from(vs.width) - 2.0 * m::WINDOW_INSET;
        // A short window (a third of a screen high) as wide as a screen:
        // each card's actions beside its title, the card a row shorter.
        let inline = f32::from(vs.height) < SUMMARY_FOLDS && room >= INLINE_LEAST;
        let header = if f32::from(vs.height) >= SUMMARY_FOLDS {
            // (Its lines wrap in a narrow window, never cut: a third of a
            // screen's width has the height for them.)
            div()
                .flex()
                .items_center()
                .gap(px(m::SPACING))
                .child(icon)
                .child(div().flex_1().min_w_0().flex().flex_col().child(StringView::new(title).bold(true).wrap(true)).child(StringView::new(detail).dim(true).wrap(true)))
        } else {
            // (A window a third of a screen high: one line, what's said
            // first whole and the rest cut where it must be; in one narrow
            // too, what's said first alone, cut.)
            let gap = m::TIGHT * 2.0;
            let title_w = f32::from(style::text_width(title.clone(), style::PLAIN_SIZE, style::ui_font(olo_kit::FontWeight::BOLD))).ceil();
            let line = div().flex().items_center().gap(px(gap));
            if title_w + gap + DETAIL_LEAST <= room {
                line.child(div().flex_shrink_0().child(StringView::new(title).bold(true))).child(div().flex_1().min_w_0().child(StringView::new(detail).dim(true).cut(true)))
            } else {
                line.child(div().flex_1().min_w_0().child(StringView::new(title).bold(true).cut(true)))
            }
        };
        // (Under the list, as a dialog's: the summary has the width.)
        // What's checked, done together: Choose All, a kind, None, and the
        // button saying what it will do (olo_kit::chosen); the links over
        // the row where it hasn't room for them beside the buttons.
        let check_again = Button::new("Check Again").enabled(!self.scanning).on_click(cx.listener(|d: &mut Doctor, _: &ClickEvent, cx| d.scan(cx)));
        let footer = footer(
            &counts,
            self.report.is_some(),
            room,
            check_again,
            cx.listener(|d: &mut Doctor, c: &Choice, cx| d.choose(as_command(*c), cx)),
            cx.listener(|d: &mut Doctor, _: &ClickEvent, cx| d.act(cx)),
        );
        let mut list = div().flex().flex_col().gap(px(m::SPACING)).p(px(m::SPACING));
        if let Some(r) = &self.report {
            // A specific launch goes straight to the finding. Otherwise
            // keep critical cards before the Network section.
            let focused = self.network.target.is_some() || self.network.result.is_some() || self.network.history_error;
            let mut network_shown = focused;
            if focused {
                list = list.child(self.network_cards(r, &ink, inline, cx));
            }
            for f in &r.findings {
                if network::problem(r, &f.id).is_some() {
                    if !network_shown {
                        list = list.child(self.network_cards(r, &ink, inline, cx));
                        network_shown = true;
                    }
                } else {
                    list = list.child(self.finding_card(f, &ink, inline, cx));
                }
            }
            let fine_ink = style::c(p.hue_text(olo_theme::Hue::Green));
            let undo_label = |u: &checks::Undo| r.shown_detail(&u.id).unwrap_or_else(|| curled(&u.fix.label));
            // What was fixed: each thing applied that can be put back,
            // with Undo (applied.rs: kept from one day to the next), then
            // what was fixed this time that left nothing to undo.
            let applied: Vec<&checks::Undo> = r.undo.iter().filter(|u| crate::applied::of(&u.id).is_some()).collect();
            let plain: Vec<&String> = self.fixed.iter().filter(|t| !applied.iter().any(|u| u.title == **t)).collect();
            if !applied.is_empty() || !plain.is_empty() {
                let open = self.show_fixed;
                list = list.child(latch(olo_kit::tr!("Fixed ({})", applied.len() + plain.len()), "fixed", open, |d, open| d.show_fixed = open, cx));
                if open {
                    let mut lines = card(None).gap(px(m::STACK));
                    for u in applied {
                        let saved = r.applied.get(&u.id);
                        let failed = self.fixed_failure(r, &u.id);
                        let error = failed.filter(|e| r.find(&e.action).is_none());
                        let outcome = self.outcomes.get(&u.id);
                        let id = u.id.clone();
                        let label = match outcome {
                            Some(Outcome::Fixing) => olo_kit::words::tr("Undoing…").to_owned(),
                            _ if error.is_some_and(|e| e.action == u.id) => olo_kit::words::tr("Try Again").to_owned(),
                            _ => undo_label(u),
                        };
                        let arp = matches!(network::step(&u.fix.steps), Some(network::Repair::RestoreArp(_)));
                        let title = if arp && let Some([local, peer]) = saved.and_then(crate::applied::Applied::adapter_names) {
                            olo_kit::tr!("Updated ARP settings for {} and {}", local, peer)
                        } else {
                            curled(&u.title)
                        };
                        let mut text = div().flex().flex_col().gap(px(m::TIGHT)).child(StringView::new(title).wrap(true).color(ink.text));
                        if let Some(a) = saved {
                            text = text.child(StringView::new(a.line_for(&u.fix.steps, Some(r))).wrap(true).color(ink.dim));
                        }
                        if let Some(e) = error {
                            text = text.child(StringView::new(failure(&e.reason)).wrap(true).color(style::c(p.failure)));
                        }
                        let button = Button::new(label)
                            .id(format!("fix-{}", u.id))
                            .enabled(outcome != Some(&Outcome::Fixing))
                            .on_click(cx.listener(move |d: &mut Doctor, _: &ClickEvent, cx| d.fix(std::slice::from_ref(&id), cx)));
                        let marker = if failed.is_some() { failed_mark() } else { mark(fine_ink) };
                        lines = lines.child(row(marker, text, Some(button.into_element())));
                    }
                    for t in plain {
                        lines = lines.child(row(mark(fine_ink), StringView::new(curled(t)).wrap(true).color(ink.text).into_element(), None));
                    }
                    list = list.child(lines);
                }
            }
            // What's as it should be: folded away while something is
            // found (it's the long part), open while nothing is.
            if !r.fine.is_empty() {
                let open = self.show_fine.unwrap_or(r.findings.is_empty());
                list = list.child(latch(olo_kit::tr!("As It Should Be ({})", r.fine.len()), "as-it-should-be", open, |d, open| d.show_fine = Some(open), cx));
                if open {
                    let mut lines = card(None).gap(px(m::STACK));
                    for f in &r.fine {
                        let mut text = div().flex().flex_col().gap(px(m::TIGHT)).child(StringView::new(curled(&f.title)).wrap(true).color(ink.text));
                        if !f.detail.is_empty() {
                            text = text.child(StringView::new(r.shown_detail(&f.title).unwrap_or_else(|| curled(&f.detail))).wrap(true).color(ink.dim));
                        }
                        // What's applied can be undone.
                        let side = r.undo.iter().find(|u| u.title == f.title).map(|u| {
                            let outcome = self.outcomes.get(&u.id);
                            let id = u.id.clone();
                            let label = match outcome {
                                Some(Outcome::Fixing) => olo_kit::words::tr("Undoing…").to_owned(),
                                Some(Outcome::Failed(_)) => olo_kit::words::tr("Try Again").to_owned(),
                                _ => undo_label(u),
                            };
                            let mut side = div().flex().flex_col().items_end().gap(px(m::TIGHT)).child(
                                Button::new(label)
                                    .id(format!("fix-{}", u.id))
                                    .enabled(outcome != Some(&Outcome::Fixing))
                                    .on_click(cx.listener(move |d: &mut Doctor, _: &ClickEvent, cx| d.fix(std::slice::from_ref(&id), cx))),
                            );
                            if let Some(Outcome::Failed(e)) = outcome {
                                side = side.child(StringView::new(failure(e)).color(style::c(p.failure)));
                            }
                            side
                        });
                        lines = lines.child(row(mark(fine_ink), text, side));
                    }
                    list = list.child(lines);
                }
            }
            // Last, folded and quiet: what the person said to ignore (its
            // tag grey), each still fixable (its own button) or to be
            // shown again.
            let remaining = || r.ignored.iter().filter(|f| self.network.target.as_ref() != Some(&f.id));
            let count = remaining().count();
            if count != 0 {
                let open = self.show_ignored;
                list = list.child(latch(olo_kit::tr!("Ignored ({})", count), "ignored", open, |d, open| d.show_ignored = open, cx));
                if open {
                    let mut lines = card(None).gap(px(m::STACK));
                    // (The tags in a column as wide as the widest, so the
                    // titles line up.)
                    let font = style::ui_font(olo_kit::FontWeight::BOLD);
                    let tags = r.ignored.iter().map(|f| style::tag_width(olo_kit::words::tr(f.severity.label()), style::DETAIL_SIZE, &font)).fold(0.0, f32::max);
                    let least = tags + m::MARK_GAP + link_button_width(olo_kit::words::tr("Stop Ignoring"));
                    for f in remaining() {
                        let outcome = self.outcomes.get(&f.id);
                        let mut text = div().flex().flex_col().gap(px(m::TIGHT)).child(StringView::new(r.shown_detail(&f.title).unwrap_or_else(|| curled(&f.title))).wrap(true).color(ink.dim));
                        match outcome {
                            Some(Outcome::Fixing) => {
                                text = text.child(StringView::new(self.progress.get(&f.id).cloned().unwrap_or_else(|| olo_kit::words::tr(words(Some(f.severity)).0).to_owned())).wrap(true).color(ink.dim))
                            }
                            Some(Outcome::Failed(e)) => text = text.child(StringView::new(failure(e)).wrap(true).color(style::c(p.failure))),
                            Some(Outcome::IgnoreFailed(e)) => text = text.child(ignore_error(e)),
                            _ => {}
                        }
                        // (Back among the rest with a link, as Ignore set
                        // it aside.)
                        let id = f.id.clone();
                        text = text.child(
                            div().flex().child(
                                LinkButton::new("Stop Ignoring")
                                    .id(format!("unignore-{}", f.id))
                                    .enabled(outcome != Some(&Outcome::Fixing))
                                    .on_click(cx.listener(move |d: &mut Doctor, _: &ClickEvent, cx| d.ignore(&id, false, cx))),
                            ),
                        );
                        let side = f.fix.as_ref().map(|fix| fix_button(f, fix, outcome, cx));
                        let tag = div().w(px(tags)).flex_shrink_0().child(Tag::new(f.severity.label()).beside_paragraph(style::PLAIN_SIZE));
                        // Keep Stop Ignoring whole when the fix moves below the title.
                        let main = row(tag, text, None).flex_1().flex_basis(px(least)).min_w_0();
                        lines = lines.child(finding_actions().child(main).children(side));
                    }
                    list = list.child(lines);
                }
            }
        }
        div().size_full().flex().flex_col().child(bar).child(
            div()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .gap(px(m::SPACING))
                .p(px(m::WINDOW_INSET))
                .child(header)
                .child(div().flex_1().min_h_0().child(ScrollView::new(&self.scroll).background(style::card_paper(&p).0).child(list)))
                .child(footer),
        )
    }
}

/// Save a fix or forget a completed Undo. On failure, return the
/// receipt for the steps the person can still undo.
fn keep_applied(id: &str, entry: Option<crate::applied::Applied>, ran: &helper::Ran, fixed: bool) -> std::io::Result<Option<crate::applied::Applied>> {
    let Some(mut entry) = entry else { return Ok(None) };
    // An undo of ours, done: forgotten. (One that failed stays, to try
    // again.)
    if crate::applied::of(id).is_some() {
        return if fixed { crate::applied::remove(&entry).map(|()| None) } else { Ok(Some(entry)) };
    }
    // A finding's fix (not a suggestion's own undo button): kept, with
    // what undoes the steps that ran, all of them or the first of them.
    entry.at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    entry.undo.clone_from(&ran.undo);
    entry.kept.clone_from(&ran.kept);
    if fixed { crate::applied::add(entry).map(|()| None) } else { crate::applied::add_recorded(entry) }
}

#[cfg(test)]
pub(crate) fn shown(report: &Report, language: &str) -> String {
    let mut lint = olo_kit::lint::Lint::new();
    olo_kit::words::set(language);
    let report = report.clone();
    let (_, nodes) = lint.trees(&WindowOptions::new(TITLE, 850.0, 1400.0), move |_| Doctor { report: Some(report.clone()), ..Doctor::default() }).remove(0);
    nodes.into_iter().filter_map(|n| n.name).collect::<Vec<_>>().join("\n")
}

/// The program.
pub fn run() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--helper") => helper::serve(),
        Some("--network") if args.get(1).is_some_and(|arg| arg == "--help") => {
            println!("{}", network::HELP);
            return;
        }
        Some("--notify") => return notify::run(),
        Some("--watch") => notify::watch(),
        Some("--deskbar-stopped") => return notify::deskbar_stopped(),
        Some("--report") => {
            println!("{}", serde_json::to_string_pretty(&checks::look()).unwrap_or_default());
            return;
        }
        Some("--fix" | "--apply") => std::process::exit(fix_from_the_command_line(&args[1..])),
        Some("--fans") => std::process::exit(crate::fans::from_the_command_line(&args[1..])),
        Some("--scheduler") => std::process::exit(crate::scheduler::from_the_command_line(&args[1..])),
        Some("--keep-core") => std::process::exit(crate::kept_core::from_the_command_line(&args[1..])),
        Some("--remote-desktop-before-sign-in") => std::process::exit(crate::remote_desktop::from_the_command_line(&args[1..])),
        Some("--kernel") => std::process::exit(crate::kernel::from_the_command_line(&args[1..])),
        Some(flag @ ("--ignore" | "--unignore")) => std::process::exit(ignore_from_the_command_line(flag == "--ignore", &args[1..])),
        Some("--crashes") => return crate::crashes::print(args.get(1).is_some_and(|a| a == "--json")),
        Some("--pqc-audit") => {
            let audit = if crate::demo::on() { crate::pqc::demo_audit() } else { crate::pqc::audit(&checks::Roots::real()) };
            println!("{}", serde_json::to_string_pretty(&audit).unwrap_or_default());
            return;
        }
        Some("--pqc-wizard") => {
            olo_kit::run("olo.doctor.pqc", move |_app| {
                crate::applied::install();
                let _ = crate::pqc_wizard::PqcWizard::open(None);
            });
            return;
        }
        _ => {}
    }
    let target = network::target(&args).unwrap_or_else(|message| {
        eprintln!("{message}");
        std::process::exit(2);
    });
    if instance::forward(APP_ID, &args) {
        return;
    }
    olo_kit::run(APP_ID, move |app| {
        crate::applied::install();
        instance::listen(APP_ID, olo_kit::proxy());
        let saved: Saved = olo_kit::restored_state().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        let window = olo_kit::open_window(WindowOptions::new(TITLE, 600.0, 580.0).min_size(MIN_WIDTH, MIN_HEIGHT).keep_size(TITLE), move |cx| {
            let mut doctor = Doctor {
                network: saved.network,
                fixed: saved.fixed,
                show_fine: saved.show_fine,
                show_fixed: saved.show_fixed.unwrap_or(true),
                show_ignored: saved.show_ignored,
                chosen: saved.chosen,
                ..Doctor::default()
            };
            if let Some(id) = target {
                doctor.focus_network(id, cx);
            }
            doctor.scan(cx);
            doctor
        });
        // Opened again: look again, and come forward.
        olo_kit::message_handler(app, move |message, _| {
            if let Some(launch) = message.downcast_ref::<Launch>()
                && let Ok(target) = network::target(&launch.args)
            {
                olo_kit::raise(Some(&window));
                window.messenger().send(target.map_or(Msg::Again, Msg::Network));
            }
        });
    });
}

fn fix_reply(rx: &std::sync::mpsc::Receiver<Option<FromHelper>>, expected: u64, mut progress: impl FnMut(String)) -> Result<helper::Ran, &'static str> {
    loop {
        match rx.recv() {
            Ok(Some(FromHelper::Done { id, results, .. })) if id == expected && results.is_empty() => return Err("the root helper returned no results"),
            Ok(Some(FromHelper::Done { id, results, undo, kept })) if id == expected => return Ok(helper::Ran { results, undo, kept }),
            Ok(Some(FromHelper::Done { .. })) => return Err("the root helper returned a result for a different fix"),
            Ok(Some(FromHelper::Progress { id, text })) if id == expected => progress(text),
            Ok(Some(_)) => continue,
            _ => return Err("the root helper stopped"),
        }
    }
}

/// `olo-doctor --fix [all | suggestions | ID…]` (`--apply` the same):
/// what the window's buttons do, from a terminal or an agent. No IDs:
/// the findings that have a fix, and what can be undone, listed, each
/// with its kind; `all` is what the window checks to begin with (every
/// finding's fix but the suggestions', never an undo), `suggestions`
/// every suggestion (Choose Suggestions, then the button).
/// Steps that need root go through the helper and pkexec as the window's
/// do (polkit asks for the password); under sudo, everything runs here,
/// the scan being the sudo user's. Exit status 0 when everything asked
/// for was fixed.
fn fix_from_the_command_line(ids: &[String]) -> i32 {
    if matches!(ids, [flag] if flag == "--help") {
        println!("{}", network::HELP);
        return 0;
    }
    let Ok((ids, confirmation)) = network::arguments(ids) else {
        eprintln!("{}", network::HELP);
        return 2;
    };
    let program = PROGRAM;
    let report = checks::look();
    // (id, title, fix, its kind: None for an undo)
    type Item<'a> = (&'a str, &'a str, &'a Fix, Option<Severity>);
    let fixable: Vec<Item> = report
        .findings
        .iter()
        .filter_map(|f| Some((f.id.as_str(), f.title.as_str(), f.fix.as_ref()?, Some(f.severity))))
        .chain(report.undo.iter().map(|u| (u.id.as_str(), u.title.as_str(), &u.fix, None)))
        .collect();
    // (What's ignored is fixed only when named: listed apart, never in "all".)
    let ignored: Vec<Item> = report.ignored.iter().filter_map(|f| Some((f.id.as_str(), f.title.as_str(), f.fix.as_ref()?, Some(f.severity)))).collect();
    let kind = |s: Option<Severity>| s.map_or("undo", |s| s.label());
    if ids.is_empty() {
        if fixable.is_empty() {
            println!("Nothing to fix.");
        }
        for (id, title, fix, s) in &fixable {
            println!("{id}  [{}] {title} ({}{})", kind(*s), fix.label, if fix.root { ", as root" } else { "" });
        }
        for (id, title, fix, s) in &ignored {
            println!("{id}  [{}] {title} ({}{}; ignored)", kind(*s), fix.label, if fix.root { ", as root" } else { "" });
        }
        return 0;
    }
    let all = ids.iter().any(|i| i == "all");
    let suggestions = ids.iter().any(|i| i == "suggestions");
    let in_all = |s: Option<Severity>| match s {
        None => false,
        Some(Severity::Suggestion) => suggestions,
        Some(_) => all,
    };
    let chosen: Vec<Item> = fixable
        .iter()
        .copied()
        .filter(|(id, _, fix, s)| (fix.batchable() && in_all(*s)) || ids.iter().any(|i| i == id))
        .chain(ignored.iter().copied().filter(|(id, ..)| ids.iter().any(|i| i == id)))
        .collect();
    // One asked for that isn't there (mistyped, an option it doesn't
    // take): nothing is done.
    let unknown: Vec<&String> = ids.iter().filter(|i| *i != "all" && *i != "suggestions" && !chosen.iter().any(|(c, ..)| c == i)).collect();
    if !unknown.is_empty() {
        for id in unknown {
            eprintln!("{program}: {id}: no such finding with a fix now");
        }
        eprintln!("{program}: nothing was done");
        return 1;
    }
    let repair = chosen.iter().find_map(|(_, _, fix, _)| network::step(&fix.steps));
    if (repair.is_some() && ids.len() != 1) || confirmation != repair.and_then(network::Repair::required_flag) {
        eprintln!("{program}: nothing was done.\n{}", network::HELP);
        return 2;
    }
    // SAFETY: geteuid has no preconditions.
    let root = unsafe { libc::geteuid() } == 0;
    let mut helper: Option<(Helper, std::sync::mpsc::Receiver<Option<FromHelper>>)> = None;
    let mut failed = false;
    for (n, (id, title, fix, _)) in chosen.iter().enumerate() {
        println!("{title}: {}", fix.label);
        let ran = if crate::demo::on() {
            helper::Ran { results: crate::demo::fix(id, &mut |_| {}), ..Default::default() }
        } else if let Err(e) = crate::applied::prepare(std::path::Path::new("/"), id, report.applied.get(*id).map(|a| a.at)) {
            helper::Ran { results: vec![Err(e)], ..Default::default() }
        } else if !fix.root || root {
            helper::run_steps_keeping(&fix.steps, &mut |text| println!("  {text}"))
        } else {
            if helper.is_none() {
                let way = if std::env::var_os("OLO_DOCTOR_HELPER").is_some() { helper::way() } else { helper::Way::Pkexec };
                let (tx, rx) = std::sync::mpsc::channel();
                match Helper::start(way, move |m| _ = tx.send(m)) {
                    Ok(h) => {
                        // Ready once the password is given.
                        if !matches!(rx.recv(), Ok(Some(FromHelper::Ready))) {
                            eprintln!("{program}: {}", h.why_gone());
                            return 1;
                        }
                        helper = Some((h, rx));
                    }
                    Err(e) => {
                        eprintln!("{program}: can't run as root: {e}");
                        return 1;
                    }
                }
            }
            let (h, rx) = helper.as_ref().unwrap();
            let request = n as u64;
            h.send(&ToHelper::Run { id: request, steps: fix.steps.clone() });
            match fix_reply(rx, request, |text| println!("  {text}")) {
                Ok(ran) => ran,
                Err(e) => {
                    eprintln!("{program}: {e}");
                    return 1;
                }
            }
        };
        // Kept with what undoes it (`olo-doctor --fix applied:ID`), as
        // the window keeps it; an undo done is forgotten.
        if !crate::demo::on() {
            let done = !ran.results.is_empty() && ran.results.iter().all(Result::is_ok);
            if let Err(e) = keep_applied(id, crate::applied::Applied::selected(&report, id), &ran, done) {
                eprintln!("{program}: what undoes it couldn't be kept: {e}");
                if repair.is_some() {
                    failed = true;
                }
            }
            if done && let Some(check) = network::Check::from(&report, id) {
                let (message, _) = check.result(&olo_system::network::health::scan());
                println!("  {message}");
            }
            if done && let Some(follow) = checks::after_fix(id) {
                follow();
            }
            for k in &ran.kept {
                println!("  (Can't be undone: {k})");
            }
        }
        let results = ran.results;
        for (step, r) in fix.steps.iter().zip(&results) {
            match r {
                Ok(()) => println!("  {}: done", step.describe()),
                Err(e) => {
                    println!("  {}: {e}", step.describe());
                    failed = true;
                }
            }
        }
        // (The demo's, which has no steps.)
        for e in results.iter().skip(fix.steps.len()).filter_map(|r| r.as_ref().err()) {
            println!("  {e}");
            failed = true;
        }
    }
    i32::from(failed)
}

/// `olo-doctor --ignore ID…` (`--unignore`): what the window's Ignore
/// and Stop Ignoring do, for agents and scripts. No
/// IDs: what's ignored, listed. Each ID is kept whether or not it's found
/// now (a finding can come and go).
fn ignore_from_the_command_line(on: bool, ids: &[String]) -> i32 {
    if ids.is_empty() {
        for id in crate::ignored::all() {
            println!("{id}");
        }
        return 0;
    }
    for id in ids {
        if let Err(e) = crate::ignored::set(id, on) {
            eprintln!("{PROGRAM}: {id}: {e}");
            return 1;
        }
        println!("{id}: {}", if on { "ignored" } else { "no longer ignored" });
    }
    // (The tray's bag as it now says.)
    checks::look();
    0
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn mount_menu() -> std::sync::mpsc::Receiver<()> {
        let main = olo_kit::open_window(WindowOptions::new(TITLE, 600.0, 580.0), |_| Doctor::default());
        let (closing, closed) = std::sync::mpsc::channel();
        main.looper().on_end(move || {
            let _ = closing.send(());
        });
        olo_kit::lint::drawn(&main, |_| assert!(olo_kit::menu::app_quits()));
        closed
    }

    /// Exercise the report, an actual launch into an already open Doctor
    /// and the same Ignore file a second launch will see.
    #[test]
    fn network_launch_opens_only_the_requested_finding_and_respects_ignore() {
        use olo_kit::lint;
        let home = crate::test_dir::new("doctor-net-");
        if lint::own_program_with("app::tests::network_launch_opens_only_the_requested_finding_and_respects_ignore", |child| {
            child.env_clear().env("HOME", home.path()).env("TMPDIR", home.path()).env("XDG_RUNTIME_DIR", home.path()).env("OLO_DOCTOR_DEMO", "network").env("TZ", "UTC");
        })
        .is_some()
        {
            return;
        }
        let _lint = lint::Lint::new();
        olo_kit::words::set("en");
        let report = checks::look();
        assert_eq!(report.findings.len(), 2);
        let dns = report.findings.iter().find(|f| f.title == "DNS problem").unwrap();
        assert!(dns.fix.is_none());
        let id = dns.id.clone();
        let conflict = report.findings.iter().find(|f| f.id != id).unwrap();
        assert!(conflict.detail.contains("02:00:00:00:01:09") && conflict.detail.contains("02:00:00:00:00:09"));
        assert!(conflict.detail.contains("arp_ignore") && conflict.detail.contains("arp_announce"));
        let json = serde_json::to_value(&report).unwrap();
        let evidence = json["network"].as_array().unwrap().iter().find(|p| p["id"] == conflict.id).unwrap();
        assert_eq!(evidence["issue"], "SelfConflict");
        assert_eq!(evidence["peer"]["current_mac"], "02:00:00:00:01:09");
        assert_eq!(evidence["action"], "LimitArp");
        assert_eq!(evidence["times_ms"][0], 1_797_500_000_015u64);
        assert!(report.fixable().next().is_none(), "no automatic changes");
        assert_eq!(notify::waiting(&report), 0, "Deskbar follows these events directly");
        let window = olo_kit::open_window(WindowOptions::new(TITLE, 640., 710.), move |_| Doctor { report: Some(report), ..Doctor::default() });
        let launch = |id: &str| {
            let target = network::target(&["--network".into(), id.into()]).unwrap().unwrap();
            window.messenger().send(Msg::Network(target.clone()));
            lint::until_drawn(&window, "the new network finding", move |d, _| d.network.target.as_ref() == Some(&target) && !d.scanning);
            lint::nodes(&window).into_iter().filter(|n| !n.offscreen).filter_map(|n| n.name).collect::<Vec<_>>().join("\n")
        };
        let shown = launch(&id);
        assert!(shown.contains("Network") && shown.contains("192.0.2.10/24") && !shown.contains("198.18.0.8/23"), "{shown}");
        // The same event keeps its milliseconds when the clock changes.
        for (h24, expected) in [(false, "9:33:21.230 AM"), (true, "09:33:21.230")] {
            window.update(move |_, cx| {
                olo_kit::clock::set_twenty_four_hour(h24);
                cx.refresh();
            });
            lint::settle(&window);
            let event = lint::nodes(&window).into_iter().filter_map(|n| n.name).find(|n| n.starts_with("NetworkManager event:")).unwrap();
            assert!(event.contains("2026") && event.contains(expected), "{event}");
        }
        let ignore = id.clone();
        window.update(move |d, cx| d.ignore(&ignore, true, cx));
        lint::until_drawn(&window, "the ignored diagnosis", |d, _| d.report.as_ref().is_some_and(|r| r.ignored.len() == 1));
        let shown = launch(&id);
        assert!(shown.contains("Stop Ignoring") && shown.contains("192.0.2.10/24"), "{shown}");
        assert!(crate::ignored::all().contains(&id));
        let missing = launch("network-000000000000000000000009");
        assert!(missing.contains("This network problem is no longer listed.") && !missing.contains("192.0.2.10/24"), "{missing}");
        // After an ARP change, the same card can offer a separate
        // reconnect. A stale failure must not disguise it as a retry.
        window.update(|d, cx| {
            let report = d.report.as_ref().unwrap();
            let mut snapshot = report.network.as_deref().unwrap().clone();
            let problem = &mut snapshot.problems[0];
            let id = problem.id.clone();
            d.network.check = Some(Box::new(network::Check::from(report, &id).unwrap()));
            d.outcomes.insert(id.clone(), Outcome::Failed("The network repair was canceled.".into()));
            problem.action = Some(olo_system::network::health::Action::Renew);
            let mut next = Report::default();
            network::append(&mut next, snapshot);
            d.focus_network(id, cx);
            d.scanned(next, cx);
        });
        lint::settle(&window);
        let actions = lint::nodes(&window).into_iter().filter(|n| n.role == "Button" && !n.offscreen).filter_map(|n| n.name).collect::<Vec<_>>();
        assert!(actions.iter().any(|a| a == "Reconnect…") && !actions.iter().any(|a| a == "Try Again"), "{actions:?}");
        window.close();
    }

    /// Return and Escape in a renewal alert must never interrupt a remote
    /// connection. The CLI takes a separate, explicit confirmation.
    #[test]
    fn network_reconnect_requires_an_explicit_choice() {
        use olo_kit::lint;
        let home = crate::test_dir::new("doctor-renew-");
        if lint::own_program_with("app::tests::network_reconnect_requires_an_explicit_choice", |child| {
            child.env_clear().env("HOME", home.path()).env("TMPDIR", home.path()).env("XDG_RUNTIME_DIR", home.path()).env("OLO_DOCTOR_DEMO", "network-renew");
        })
        .is_some()
        {
            return;
        }
        let _lint = lint::Lint::new();
        olo_kit::words::set("en");
        let report = checks::look();
        let id = report.findings[0].id.clone();
        // A horizontal third on the smallest screen. The inline actions
        // must be visible without scrolling to the next part of the card.
        let window = olo_kit::open_window(WindowOptions::new(TITLE, 1270., 236.), move |_| Doctor { report: Some(report), ..Doctor::default() });
        for key in ["enter", "escape", "stale"] {
            lint::settle(&window);
            let buttons = lint::nodes(&window);
            let b = buttons.iter().find(|n| n.role == "Button" && n.name.as_deref() == Some("Reconnect…") && !n.offscreen && n.enabled).expect("Reconnect on the visible diagnosis row");
            let point = olo_kit::point(px(b.x + b.width * 0.5), px(b.y + b.height * 0.5));
            lint::drawn(&window, move |cx| cx.headless_click(point)).recv_timeout(lint::DRAWN_GUARD).unwrap();
            lint::until_drawn(&window, "the reconnect warning", |d, _| d.network.confirming.is_some());
            let alert = lint::drawn(&window, |cx| cx.update_main_view(|d: &mut Doctor, cx| d.network.confirming.unwrap().handle(cx)).unwrap());
            lint::settle(&alert);
            let message = lint::nodes(&alert).into_iter().filter_map(|n| n.name).collect::<Vec<_>>().join(" ");
            assert!(message.contains("lan-demo") && message.contains("transfers") && message.contains("remote sessions"), "{message}");
            if key == "stale" {
                // The same adapter has since acquired a different lease.
                lint::drawn(&window, |cx| {
                    cx.update_main_view(|d: &mut Doctor, cx| {
                        let mut snapshot = d.report.as_ref().unwrap().network.as_deref().unwrap().clone();
                        snapshot.problems[0].incident = "network-000000000000000000000099".into();
                        let mut next = Report::default();
                        network::append(&mut next, snapshot);
                        d.scanned(next, cx);
                    })
                    .unwrap();
                });
                let nodes = lint::nodes(&alert);
                let b = nodes.iter().find(|n| n.role == "Button" && n.name.as_deref() == Some("Reconnect")).unwrap();
                let at = olo_kit::point(px(b.x + b.width * 0.5), px(b.y + b.height * 0.5));
                lint::drawn(&alert, move |cx| cx.headless_click(at)).recv_timeout(lint::DRAWN_GUARD).unwrap();
            } else {
                lint::drawn(&alert, move |cx| cx.headless_key(key)).recv_timeout(lint::DRAWN_GUARD).unwrap();
            }
            lint::until_drawn(&window, "the canceled renewal", |d, _| d.network.confirming.is_none());
            if key == "stale" {
                assert!(lint::nodes(&window).iter().any(|n| n.name.as_deref().is_some_and(|text| text.starts_with("The network changed."))));
            }
            assert!(lint::drawn(&window, |cx| cx.update_main_view(|d: &mut Doctor, _| !d.busy()).unwrap()));
        }
        window.close();
        let yes = "--confirm-reconnect".to_owned();
        assert_eq!(fix_from_the_command_line(&["all".into()]), 0);
        for args in [vec![id.clone()], vec![id.clone(), "--confirm-disconnect".into()], vec!["all".into(), yes.clone()], vec![id.clone(), id.clone(), yes.clone()]] {
            assert_ne!(fix_from_the_command_line(&args), 0);
        }
        assert!(checks::look().action(&id).is_some());
        assert_eq!(fix_from_the_command_line(&[id.clone(), yes]), 0);
        assert!(checks::look().find(&id).is_none());
    }

    #[test]
    fn fixed_translates_the_available_undo_and_preserves_paths_in_the_receipt() {
        use crate::applied::Applied;
        use olo_kit::lint;

        let home = crate::test_dir::new("doctor-fixed-");
        if lint::own_program_with("app::tests::fixed_translates_the_available_undo_and_preserves_paths_in_the_receipt", |child| {
            child.env_clear().env("HOME", home.path()).env("TMPDIR", home.path()).env("XDG_RUNTIME_DIR", home.path()).env("OLO_DOCTOR_HELPER", "off");
            child.env("OLO_LANGUAGE", "de").env("OLO_DATA", concat!(env!("CARGO_MANIFEST_DIR"), "/../../data"));
        })
        .is_some()
        {
            return;
        }
        let _lint = lint::Lint::new();
        olo_kit::words::set("de");
        let file = "/etc/udev/rules.d/Olo's {0}.rules";
        let old = "/sys/bus/pci/devices/0000:11:00.0/usb7/power/control";
        let entry = Applied {
            id: "usb2:thunderbolt5:0000:11:00.0".into(),
            title: "A USB 2 device in a Thunderbolt 5 port may go unseen".into(),
            label: "Keep It Awake".into(),
            root: true,
            at: 1_797_500_000,
            undo: vec![Step::WriteSysfs { path: old.into(), value: "auto".into() }, Step::RemoveFile { path: file.into() }],
            kept: vec![format!("What {file} held couldn't be kept.")],
            network_adapters: None,
        };
        let mut report = Report::default();
        entry.clone().show_in(&mut report);
        report.undo[0].fix.steps = crate::port::undo_steps(home.path(), &entry.id, &entry.undo).unwrap();
        let window = olo_kit::open_window(WindowOptions::new(TITLE, 417., 769.), move |_| Doctor { report: Some(report), show_fixed: true, ..Doctor::default() });
        lint::settle(&window);
        let nodes = lint::nodes(&window);
        let shown = nodes.iter().filter(|n| n.role == "Label" && !n.offscreen).filter_map(|n| n.name.as_deref()).collect::<Vec<_>>().join(" ");
        assert!(shown.contains("Aktiv halten") && !shown.contains("Keep It Awake") && !shown.contains("Undo:"), "{shown}");
        assert!(shown.contains(&olo_kit::tr!("Undo removes {}.", file)) && shown.contains(&olo_kit::tr!("Doctor couldn’t save the previous contents of {}.", file)), "{shown}");
        assert!(!shown.contains(old));
        let labels = || nodes.iter().filter(|n| n.role == "Label" && !n.offscreen);
        let title = labels().find(|n| n.name.as_deref().is_some_and(|s| s.contains("Thunderbolt 5"))).unwrap();
        let note = labels().find(|n| n.name.as_deref().is_some_and(|s| s.contains(file))).unwrap();
        assert!((note.y - title.y - title.height).round() >= m::TIGHT, "{title:?} {note:?}");
        assert_eq!(entry.undo[1].describe(), format!("Removing {file}"));
        window.close();
    }

    #[test]
    fn network_undo_identifies_the_selected_adapters_even_on_the_same_day() {
        network_undo_pairs("app::tests::network_undo_identifies_the_selected_adapters_even_on_the_same_day", false);
    }

    #[test]
    fn network_undo_distinguishes_two_repairs_with_the_same_names_and_time() {
        network_undo_pairs("app::tests::network_undo_distinguishes_two_repairs_with_the_same_names_and_time", true);
    }

    fn network_undo_pairs(test: &str, same: bool) {
        use crate::applied::{self, Applied};
        use olo_kit::lint;
        let home = crate::test_dir::new("doctor-pairs-");
        if lint::own_program_with(test, |child| {
            child
                .env_clear()
                .env("HOME", home.path())
                .env("TMPDIR", home.path())
                .env("XDG_RUNTIME_DIR", home.path())
                .env("OLO_DOCTOR_APPLIED", home.path().join("applied.json"))
                .env("OLO_DOCTOR_DEMO", "network")
                .env("OLO_DOCTOR_HELPER", "off");
        })
        .is_some()
        {
            return;
        }
        let _lint = lint::Lint::new();
        olo_kit::words::set("en");
        let first = ("dock-laboratory", "wifi-laboratory");
        let pairs = [first, if same { first } else { ("lan's2", "radio-two") }];
        for (i, (local, peer)) in pairs.iter().enumerate() {
            let mut snapshot = *checks::look().network.unwrap();
            let problem = &mut snapshot.problems[0];
            let id = format!("network-{:024x}", if same { 0 } else { i });
            problem.id.clone_from(&id);
            problem.local.as_mut().unwrap().interface = (*local).into();
            problem.peer.as_mut().unwrap().interface = (*peer).into();
            let mut report = Report::default();
            network::append(&mut report, snapshot);
            // Synthetic receipts never reach a helper. Exercise the same
            // history writer and reader as two repairs after a reload.
            let receipt = serde_json::from_value(serde_json::json!({"generation": vec![i as u8; 32]})).unwrap();
            let mut entry = Applied::selected(&report, &id).unwrap();
            entry.at = 1_797_500_000;
            entry.undo = vec![Step::Network(Box::new(network::Repair::RestoreArp(receipt)))];
            applied::add(entry).unwrap();
        }
        let saved = applied::all();
        assert_eq!(saved.len(), pairs.len());
        let mut report = Report::default();
        for entry in &saved {
            entry.clone().show_in(&mut report);
        }
        for (item, (local, peer)) in report.undo.iter().zip(pairs) {
            assert!(item.title.contains(local) && item.title.contains(peer), "{}", item.title);
        }
        let window = olo_kit::open_window(WindowOptions::new(TITLE, 417., 769.), move |_| Doctor { report: Some(report), show_fixed: true, ..Doctor::default() });
        for (i, (local, peer)) in pairs.into_iter().enumerate() {
            lint::settle(&window);
            let nodes = lint::nodes(&window);
            let visible = nodes.iter().filter(|n| !n.offscreen).filter_map(|n| n.name.as_deref()).collect::<Vec<_>>().join(" ");
            assert!(visible.contains(local) && visible.contains(peer), "{visible}");
            // Both the title and its Undo note wrap in a vertical third.
            let labels = || nodes.iter().filter(|n| n.role == "Label" && !n.offscreen);
            let title = labels().filter(|n| n.name.as_deref().is_some_and(|s| s.contains(local))).nth(if same { i } else { 0 }).unwrap();
            let note = labels().find(|n| n.y > title.y && n.name.as_deref().is_some_and(|s| s.contains("2026"))).unwrap();
            assert!(note.y - title.y - title.height >= m::TIGHT - 1., "{title:?} {note:?}");
            let order = format!("{} of 2", i + 1);
            assert_eq!(note.name.as_deref().unwrap().contains(&order), same, "{note:?}");
            let button = nodes.iter().filter(|n| n.role == "Button" && n.name.as_deref() == Some("Undo") && !n.offscreen).nth(i).unwrap();
            let at = olo_kit::point(px(button.x + button.width * 0.5), px(button.y + button.height * 0.5));
            lint::drawn(&window, move |cx| cx.headless_click(at)).recv_timeout(lint::DRAWN_GUARD).unwrap();
            lint::until_drawn(&window, "the selected ARP repair", |d, _| d.network.confirming.is_some());
            let alert = lint::drawn(&window, |cx| cx.update_main_view(|d: &mut Doctor, cx| d.network.confirming.unwrap().handle(cx)).unwrap());
            lint::settle(&alert);
            let text = lint::nodes(&alert).into_iter().filter_map(|n| n.name).collect::<Vec<_>>().join(" ");
            assert!(text.contains(local) && text.contains(peer), "{text}");
            assert_eq!(text.contains(&order), same, "{text}");
            let other = if same { format!("{} of 2", 2 - i) } else { pairs[1 - i].0.to_owned() };
            assert!(!text.contains(&other), "{text}");
            lint::drawn(&alert, |cx| cx.headless_key("escape")).recv_timeout(lint::DRAWN_GUARD).unwrap();
            lint::until_drawn(&window, "the canceled undo", |d, _| d.network.confirming.is_none());
        }
        if same {
            // One second apart within the same minute, the saved times
            // distinguish the repairs without adding a count.
            window.update(|d, cx| {
                let report = d.report.as_mut().unwrap();
                report.applied.get_mut(&report.undo[1].id).unwrap().at += 1;
                cx.invalidate();
            });
            lint::settle(&window);
            let notes: Vec<_> = lint::nodes(&window).into_iter().filter_map(|n| n.name).filter(|s| s.contains("2026")).collect();
            assert_eq!(notes.len(), 2, "{notes:?}");
            assert_ne!(notes[0], notes[1]);
            assert!(notes.iter().all(|s| !s.contains(" of 2")), "{notes:?}");
        }
        window.close();
        assert_eq!(applied::all(), saved);
    }

    #[test]
    fn network_manager_undo_requires_its_own_disconnect_warning() {
        let home = crate::test_dir::new("doctor-started-");
        if olo_kit::lint::own_program_with("app::tests::network_manager_undo_requires_its_own_disconnect_warning", |child| {
            child.env_clear().env("HOME", home.path()).env("TMPDIR", home.path()).env("XDG_RUNTIME_DIR", home.path()).env("OLO_DOCTOR_DEMO", "network-started");
        })
        .is_some()
        {
            return;
        }
        let report = checks::look();
        assert_eq!(report.undo[0].title, "Started NetworkManager");
        let id = report.undo[0].id.clone();
        assert_ne!(fix_from_the_command_line(std::slice::from_ref(&id)), 0);
        assert_ne!(fix_from_the_command_line(&[id.clone(), "--confirm-reconnect".into()]), 0);
        assert!(checks::look().action(&id).is_some());
        assert_eq!(fix_from_the_command_line(&[id.clone(), "--confirm-disconnect".into()]), 0);
        let report = checks::look();
        assert!(report.action(&id).is_none());
        assert_eq!(report.findings[0].title, "NetworkManager is unavailable");
    }

    #[test]
    fn fixed_keeps_a_partial_repair_error_and_retries_only_a_failed_undo() {
        fixed_error("app::tests::fixed_keeps_a_partial_repair_error_and_retries_only_a_failed_undo", false);
    }

    #[test]
    fn a_replacement_receipt_never_inherits_a_failed_undo() {
        fixed_error("app::tests::a_replacement_receipt_never_inherits_a_failed_undo", true);
    }

    fn fixed_error(test: &str, replace: bool) {
        use crate::applied;
        use olo_kit::lint;
        let home = crate::test_dir::new("doctor-partial-");
        if lint::own_program_with(test, |child| {
            child
                .env_clear()
                .env("HOME", home.path())
                .env("TMPDIR", home.path())
                .env("XDG_RUNTIME_DIR", home.path())
                .env("DBUS_SESSION_BUS_ADDRESS", format!("unix:path={}/no-bus", home.path().display()))
                .env("OLO_DOCTOR_APPLIED", home.path().join("applied.json"));
        })
        .is_some()
        {
            return;
        }
        let _lint = lint::Lint::new();
        olo_kit::words::set("en");
        let file = home.path().join("setting");
        std::fs::write(&file, "before").unwrap();
        // The first write succeeds. The second needs the file to be a directory.
        let mut item = finding("setting", Severity::Advice);
        let write = |path| Step::WriteFile { path, content: "after".into(), mode: 0o600 };
        item.fix.as_mut().unwrap().steps = vec![write(file.clone()), write(file.join("next"))];
        let report = Report { findings: vec![item], ..Report::default() };
        let window = olo_kit::open_window(WindowOptions::new(TITLE, 417., 769.), move |_| Doctor { report: Some(report), scanning: true, ..Default::default() });
        // Supply each scan from the private history. Keep the automatic
        // scan queued so Doctor never checks the host.
        let scan = || {
            let report = applied::with_history(Report::default);
            window.update(move |d, cx| {
                d.rescan = false;
                d.scanned(report, cx);
                d.scanning = true;
            });
            lint::settle(&window);
            lint::nodes(&window)
        };
        let changed = || {
            lint::until_drawn(&window, "the saved change", |d, _| d.rescan && !d.busy());
            scan()
        };
        let action = |label: &str, error: Option<&str>| {
            let nodes = scan();
            let visible = || nodes.iter().filter(|n| !n.offscreen);
            let summary = if error.is_some() { "1 problem." } else { "Nothing to fix." };
            assert!(visible().any(|n| n.name.as_deref() == Some(summary)), "{summary}");
            let failures = visible().filter_map(|n| n.name.as_deref()).filter(|s| s.starts_with("Writing ")).collect::<Vec<_>>();
            match error {
                Some(part) => assert!(failures.len() == 1 && failures[0].contains(part), "{failures:?}"),
                None => assert!(failures.is_empty(), "{failures:?}"),
            }
            let button = visible().find(|n| n.role == "Button" && n.enabled && n.name.as_deref() == Some(label)).unwrap();
            let at = olo_kit::point(px(button.x + button.width * 0.5), px(button.y + button.height * 0.5));
            lint::drawn(&window, move |cx| cx.headless_click(at)).recv_timeout(lint::DRAWN_GUARD).unwrap();
            changed()
        };
        window.update(|d, cx| d.fix(&["setting".into()], cx));
        changed();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "after");
        let saved = applied::all();
        assert_eq!(saved.len(), 1);
        // Undo cannot restore a file over a directory.
        let backup = home.path().join("backup");
        std::fs::rename(&file, &backup).unwrap();
        std::fs::create_dir(&file).unwrap();
        action("Undo", Some("setting/next"));
        assert_eq!(applied::all(), saved);
        std::fs::remove_dir(&file).unwrap();
        std::fs::rename(backup, &file).unwrap();
        if replace {
            // Another fix with the same ID, title and second can put
            // back a different value.
            let mut newer = saved[0].clone();
            newer.undo = vec![Step::WriteFile { path: file.clone(), content: "newer".into(), mode: 0o600 }];
            applied::add(newer).unwrap();
        }
        let nodes = if replace { action("Undo", None) } else { action("Try Again", Some("setting:")) };
        assert_eq!(std::fs::read_to_string(file).unwrap(), if replace { "newer" } else { "before" });
        assert!(applied::all().is_empty());
        assert!(nodes.iter().any(|n| !n.offscreen && n.name.as_deref() == Some("Nothing to fix.")));
        assert!(!nodes.iter().filter_map(|n| n.name.as_deref()).any(|s| s.starts_with("Writing ") || s == "Try Again" || s == "Undo"));
        window.close();
    }

    #[test]
    fn completing_an_undo_keeps_a_newer_fix_with_the_same_id() {
        use crate::applied::{Applied, add, all, with_history};
        use olo_kit::lint;
        let home = crate::test_dir::new("doctor-undo-");
        if lint::own_program_with("app::tests::completing_an_undo_keeps_a_newer_fix_with_the_same_id", |child| {
            child.env_clear().env("HOME", home.path()).env("TMPDIR", home.path()).env("XDG_RUNTIME_DIR", home.path()).env("OLO_DOCTOR_APPLIED", home.path().join("applied.json"));
        })
        .is_some()
        {
            return;
        }
        let _lint = lint::Lint::new();
        let file = home.path().join("setting");
        let entry = |text: &str| Applied {
            id: "setting".into(),
            title: "Setting".into(),
            label: "Fix".into(),
            at: 1,
            root: false,
            undo: vec![Step::WriteFile { path: file.clone(), content: text.into(), mode: 0o600 }],
            kept: Vec::new(),
            network_adapters: None,
        };
        add(entry("first")).unwrap();
        let report = with_history(Report::default);
        let window = olo_kit::open_window(WindowOptions::new(TITLE, 600., 580.), |_| Doctor { report: Some(report), scanning: true, ..Default::default() });
        let replacement = entry("second");
        window.update(move |d, cx| {
            d.fix(&["applied:setting".into()], cx);
            add(replacement).unwrap();
            d.report = Some(with_history(Report::default));
        });
        lint::until_drawn(&window, "the undo reply", |d, _| d.rescan && !d.busy());
        window.close();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "first");
        assert_eq!(all(), [entry("second")]);
    }

    #[test]
    fn doctor_remains_responsive_while_keeping_an_undo() {
        use olo_kit::lint;
        let Some(lock) = crate::applied::tests::Held::in_child("app::tests::doctor_remains_responsive_while_keeping_an_undo") else { return };
        let _lint = lint::Lint::new();
        let window = olo_kit::open_window(WindowOptions::new(TITLE, 600.0, 580.0), |_| {
            let report = Report { findings: vec![finding("test", Severity::Advice)], ..Report::default() };
            // A scan already in progress turns the next one into a request
            // to rescan. No check of the host runs here.
            Doctor { report: Some(report), scanning: true, ..Doctor::default() }
        });
        let looper = lint::drawn(&window, |_| std::thread::current().id());
        window.update(|d, cx| {
            assert!(d.history.dispatch_with("test", d.report.as_ref()));
            d.outcomes.insert("test".into(), Outcome::Fixing);
            d.running.insert(1, "test".into());
            // Check Again can return a new title for the same id while
            // the helper is still working on the previous fix.
            d.report.as_mut().unwrap().findings[0].title = "replacement".into();
            d.heard(Some(FromHelper::Done { id: 1, results: vec![Ok(())], undo: vec![], kept: vec!["record".into()] }), cx);
        });
        lock.check(looper, || {
            assert!(lint::drawn(&window, |cx| cx.update_main_view(|d: &mut Doctor, _| d.busy() && !d.rescan).unwrap()));
        });
        lint::until_drawn(&window, "history saved before the next check", |d, _| d.rescan && !d.busy());
        window.close();
        crate::applied::tests::check_upgrade_resumes();
        let saved = crate::applied::all();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].id, "test");
        assert_eq!(saved[0].title, "test");
        assert_eq!(saved[0].kept, ["record"]);
    }

    #[test]
    fn close_waits_for_a_local_fix_to_reply() {
        close_during_batch("app::tests::close_waits_for_a_local_fix_to_reply", false);
    }

    #[test]
    fn the_first_history_reply_cannot_abandon_the_second_fix() {
        close_during_batch("app::tests::the_first_history_reply_cannot_abandon_the_second_fix", true);
    }

    fn close_during_batch(test: &str, pair: bool) {
        use olo_kit::lint;
        let Some(lock) = crate::applied::tests::Held::in_child(test) else { return };
        let _lint = lint::Lint::new();
        let window = olo_kit::open_window(WindowOptions::new(TITLE, 600.0, 580.0), |_| {
            let report = Report { findings: vec![finding("one", Severity::Advice), finding("two", Severity::Advice)], ..Report::default() };
            Doctor { report: Some(report), scanning: true, ..Doctor::default() }
        });
        let (ended, closed) = std::sync::mpsc::channel();
        window.looper().on_end(move || _ = ended.send(()));
        let looper = lint::drawn(&window, |_| std::thread::current().id());
        let ran = |id: &str| Msg::Ran(id.into(), helper::Ran { results: vec![Ok(())], kept: vec![id.into()], ..Default::default() });
        window.update(move |d, _| {
            for id in ["one", "two"].into_iter().take(if pair { 2 } else { 1 }) {
                assert!(d.history.dispatch_with(id, d.report.as_ref()));
                d.outcomes.insert(id.into(), Outcome::Fixing);
            }
        });
        if !pair {
            window.with(|cx| cx.request_close());
            lint::until_drawn(&window, "the window waiting for Ran", |d, _| d.busy());
        }
        window.messenger().send(ran("one"));
        lock.check(looper, || {
            if pair {
                window.with(|cx| cx.request_close());
            }
            lint::until_drawn(&window, "the window waiting for history", |d, _| d.busy());
        });
        if pair {
            lint::until_drawn(&window, "the first undo recorded", |d, _| d.outcomes.get("one") == Some(&Outcome::Fixed));
            window.messenger().send(ran("two"));
        }
        closed.recv_timeout(lint::HANG_GUARD).expect("the last undo should finish Close");
        crate::applied::tests::check_upgrade_resumes();
        let saved = crate::applied::all();
        assert_eq!(saved.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(), if pair { &["one", "two"][..] } else { &["one"][..] });
    }

    #[test]
    fn an_unencodable_request_never_enters_running() {
        failed_request("app::tests::an_unencodable_request_never_enters_running", true);
    }

    #[test]
    fn a_broken_helper_pipe_releases_the_upgrade() {
        failed_request("app::tests::a_broken_helper_pipe_releases_the_upgrade", false);
    }

    fn failed_request(test: &str, invalid: bool) {
        use olo_kit::lint;
        use std::os::unix::ffi::OsStringExt;
        if lint::own_program(test).is_some() {
            return;
        }
        let _lint = lint::Lint::new();
        let (tx, rx) = std::sync::mpsc::channel();
        let window = olo_kit::open_window(WindowOptions::new(TITLE, 600.0, 580.0), move |_| {
            let helper = Helper::broken_pipe(move |reply| _ = tx.send(reply));
            Doctor { helper: Some(helper), helper_ready: true, scanning: true, ..Doctor::default() }
        });
        window.update(move |d, cx| {
            assert!(d.history.dispatch("test"));
            d.outcomes.insert("test".into(), Outcome::Fixing);
            crate::applied::tests::request_upgrade();
            let steps = if invalid { vec![Step::CopyFile { from: std::ffi::OsString::from_vec(vec![0xff]).into(), to: "unused".into(), mode: 0o600 }] } else { vec![] };
            d.as_root("test".into(), steps, cx);
        });
        if invalid {
            assert!(lint::drawn(&window, |cx| cx.update_main_view(|d: &mut Doctor, _| d.running.is_empty()).unwrap()), "the unsent request is still running");
        } else {
            let reply = rx.recv_timeout(lint::HANG_GUARD).expect("a write failure must answer the waiting run");
            assert!(matches!(&reply, Some(FromHelper::Done { id: 1, results, .. }) if matches!(&results[..], [Err(_)])));
            window.messenger().send(Msg::Helper(reply));
        }
        lint::until_drawn(&window, "failed request retired", |d, _| d.running.is_empty() && matches!(d.outcomes.get("test"), Some(Outcome::Failed(_))));
        crate::applied::tests::check_upgrade_resumes();
        window.close();
    }

    #[test]
    fn a_failed_helper_start_is_distinct_from_a_canceled_password_prompt() {
        use olo_kit::lint;
        let home = crate::test_dir::new("doctor-auth-");
        if lint::own_program_with("app::tests::a_failed_helper_start_is_distinct_from_a_canceled_password_prompt", |child| {
            child.env_clear().env("HOME", home.path()).env("TMPDIR", home.path()).env("XDG_RUNTIME_DIR", home.path()).env("OLO_LANGUAGE", "en");
        })
        .is_some()
        {
            return;
        }
        let _lint = lint::Lint::new();
        let window = olo_kit::open_window(WindowOptions::new(TITLE, 600.0, 580.0), |_| Doctor { scanning: true, ..Doctor::default() });
        for (code, explanation) in [(127, "Olo Doctor couldn’t start the administrator helper."), (126, "The request was canceled.")] {
            window.update(move |d, cx| {
                let to = cx.messenger();
                d.helper = Some(Helper::pkexec_exit(code, move |m| _ = to.send(Msg::Helper(m))));
                for id in ["first", "second"] {
                    assert!(d.history.dispatch(id));
                    d.outcomes.insert(id.into(), Outcome::Fixing);
                    d.as_root(id.into(), vec![], cx);
                }
            });
            lint::until_drawn(&window, "both fixes answered", |d, _| !d.busy());
            let results = lint::drawn(&window, |cx| cx.update_main_view(|d: &mut Doctor, _| d.outcomes.clone()).unwrap());
            for id in ["first", "second"] {
                assert_eq!(results.get(id), Some(&Outcome::Failed(explanation.into())), "pkexec exit {code}, fix {id}");
            }
        }
        window.close();
    }

    #[test]
    fn a_fix_reports_only_its_own_progress() {
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(Some(FromHelper::Progress { id: 7, text: "earlier".into() })).unwrap();
        tx.send(Some(FromHelper::Progress { id: 8, text: "current".into() })).unwrap();
        tx.send(Some(FromHelper::Done { id: 8, results: vec![Ok(())], undo: vec![], kept: vec!["saved".into()] })).unwrap();
        tx.send(Some(FromHelper::Done { id: 9, results: vec![], undo: vec![], kept: vec![] })).unwrap();
        drop(tx);
        let mut shown = Vec::new();
        let ran = fix_reply(&rx, 8, |text| shown.push(text)).unwrap();
        assert_eq!(shown, ["current"]);
        assert_eq!(ran.results, [Ok(())]);
        assert_eq!(ran.kept, ["saved"]);
        assert!(fix_reply(&rx, 9, |_| {}).is_err(), "a reply without results reported success");
    }

    #[test]
    fn a_reply_for_a_different_fix_stops_the_request() {
        let (tx, rx) = std::sync::mpsc::channel();
        for id in [7, 8] {
            tx.send(Some(FromHelper::Done { id, results: vec![Ok(())], undo: vec![], kept: vec![] })).unwrap();
        }
        drop(tx);
        assert!(fix_reply(&rx, 8, |_| {}).is_err());
        assert!(matches!(rx.try_recv(), Ok(Some(FromHelper::Done { id: 8, .. }))));
    }

    /// A fix under way says what it is doing; that it waits where
    /// another is ahead of it; after a while how long it has been at
    /// it; and, as the administrator, at last that it may never end.
    #[test]
    fn a_fix_under_way_says_how_it_goes() {
        let secs = Duration::from_secs;
        // Nothing told yet: its own word, or that it waits.
        assert_eq!(status("Fixing…", None, false, None), "Fixing…");
        assert_eq!(status("Fixing…", None, true, None), "Waiting for another fix to finish…");
        // What it told, alone until it has been a while.
        assert_eq!(status("Fixing…", Some("Writing /etc/olo/x"), false, Some(secs(3))), "Writing /etc/olo/x");
        assert_eq!(status("Fixing…", Some("Writing /etc/olo/x"), true, Some(secs(14))), "Writing /etc/olo/x");
        assert_eq!(status("Fixing…", Some("Installing kernel"), false, Some(secs(43))), "Installing kernel (40 s)");
        assert_eq!(status("Fixing…", Some("Installing kernel"), false, Some(secs(60 * 14 + 7))), "Installing kernel (14 min)");
        // That it may never end: of one as the administrator, after
        // three minutes, and not of one as this user (a download).
        assert_eq!(still(Some(secs(179)), true), None);
        assert_eq!(still(Some(secs(400)), false), None);
        assert_eq!(still(None, true), None);
        let long = still(Some(secs(60 * 14 + 7)), true).unwrap();
        assert!(long.starts_with("Still going after 14 min. Other fixes wait") && long.ends_with("restarting the computer stops it."), "{long}");
        assert_eq!([how_long(secs(17)), how_long(secs(59)), how_long(secs(60)), how_long(secs(125)), how_long(secs(3600))], ["15 s", "55 s", "1 min", "2 min", "60 min"]);
    }

    fn finding(id: &str, severity: Severity) -> Finding {
        Finding { id: id.into(), severity, title: id.into(), detail: String::new(), fix: Some(Fix { label: "Fix".into(), root: false, steps: vec![] }) }
    }

    #[test]
    fn the_window_translates_failed_steps_and_keeps_paths_commands_and_service_replies() {
        use olo_kit::lint;
        let home = crate::test_dir::new("doctor-failure-");
        if lint::own_program_with("app::tests::the_window_translates_failed_steps_and_keeps_paths_commands_and_service_replies", |child| {
            child.env_clear().env("HOME", home.path()).env("TMPDIR", home.path()).env("XDG_RUNTIME_DIR", home.path());
            child.env("OLO_LANGUAGE", "de").env("OLO_DATA", concat!(env!("CARGO_MANIFEST_DIR"), "/../../data"));
        })
        .is_some()
        {
            return;
        }
        let _lint = lint::Lint::new();
        olo_kit::words::set("de");
        let file = "/work/Olo's {0}: cache/kache/config.toml";
        let write = Step::kache_settings(std::path::Path::new(file), None, Some(String::new()));
        let restart = Step::UserUnit { name: "kache.service".into(), action: crate::fix::UnitAction::Restart };
        let reply = "D-Bus: couldn't open {0}";
        let failures = [
            ("write", format!("{}: Permission denied (os error 13)", write.describe())),
            ("refused", format!("{}: {reply}", restart.describe())),
            ("failed", format!("{}: kache.service failed to start (journalctl --user -u kache.service says why)", restart.describe())),
        ];
        let mut report = Report::default();
        let mut outcomes = BTreeMap::new();
        for (id, error) in failures {
            report.findings.push(finding(id, Severity::Advice));
            outcomes.insert(id.to_owned(), Outcome::Failed(error));
        }
        let window = olo_kit::open_window(WindowOptions::new(TITLE, 620., 740.), move |_| Doctor { report: Some(report), outcomes, ..Default::default() });
        lint::settle(&window);
        let nodes = lint::nodes(&window);
        let labels = nodes.iter().filter(|n| n.role == "Label" && !n.offscreen).filter_map(|n| n.name.as_deref()).collect::<Vec<_>>();
        for sentence in [
            format!("„{file}“ konnte nicht gesichert werden: Sie haben keine Berechtigung"),
            format!("kache.service konnte nicht neu gestartet werden. {reply}"),
            "kache.service konnte nicht gestartet werden. Mit „journalctl --user -u kache.service“ erfahren Sie, warum.".into(),
        ] {
            assert!(labels.contains(&sentence.as_str()), "{labels:?}");
        }
        assert_eq!(restart.describe(), "Restarting kache.service");
        window.close();
    }

    #[test]
    fn an_ignore_error_never_offers_the_driver_install_as_a_retry() {
        use olo_kit::lint;

        let home = crate::test_dir::new("doctor-ignore-");
        if lint::own_program_with("app::tests::an_ignore_error_never_offers_the_driver_install_as_a_retry", |child| {
            child.env_clear().env("HOME", home.path()).env("TMPDIR", home.path()).env("XDG_RUNTIME_DIR", home.path()).env("OLO_DOCTOR_DEMO", "1");
        })
        .is_some()
        {
            return;
        }
        let _lint = lint::Lint::new();
        let path = crate::ignored::path();
        assert_eq!(path, std::env::temp_dir().join(".config/olo/doctor-ignored.json"));
        std::fs::create_dir_all(&path).unwrap();
        let mut report = Report::default();
        checks::fedora_video(&mut report, Some((true, Vec::new())));
        let window = olo_kit::open_window(WindowOptions::new(TITLE, 600.0, 580.0), |_| Doctor { report: Some(report), show_ignored: true, ..Doctor::default() });
        let ignore = |on| {
            window.update(move |d, cx| d.ignore("video:intel", on, cx));
            lint::settle(&window);
            let nodes = lint::nodes(&window);
            let buttons = nodes.iter().filter(|n| n.role == "Button" && !n.offscreen).filter_map(|n| n.name.as_deref()).collect::<Vec<_>>();
            assert!(buttons.contains(&"Install the Full Video Driver") && !buttons.contains(&"Try Again"), "{buttons:?}");
            let ignored = buttons.contains(&"Stop Ignoring");
            let error = nodes.iter().any(|n| !n.offscreen && n.name.as_deref().is_some_and(|name| name.contains("doctor-ignored.json")));
            assert_eq!(error, on != ignored);
            ignored
        };
        assert!(!ignore(true));
        std::fs::remove_dir(&path).unwrap();
        let damaged = br#"{"doctor":["other"]"#;
        std::fs::write(&path, damaged).unwrap();
        assert!(!ignore(true));
        assert_eq!(std::fs::read(&path).unwrap(), damaged);
        std::fs::remove_file(&path).unwrap();
        assert!(ignore(true));
        assert!(crate::ignored::all().contains("video:intel"));
        std::fs::write(&path, damaged).unwrap();
        assert!(ignore(false));
        assert_eq!(std::fs::read(&path).unwrap(), damaged);
        window.close();
    }

    #[test]
    fn translated_actions_fit_a_third_of_the_screen_even_when_ignored() {
        use olo_kit::lint;

        crate::test_language::in_language("de", || {
            let mut lint = lint::Lint::new();
            // Both the title and its explanation wrap in a German vertical third.
            let healthy = lint.window(&WindowOptions::new(TITLE, 407., 753.), |_| {
                let mut report = Report::default();
                report.fine.push(checks::Fine { title: "No other desktop's daemons run in this session".into(), detail: "Nothing fights Olo for the keys or the power settings.".into() });
                Doctor { report: Some(report), ..Doctor::default() }
            });
            assert!(!healthy.iter().any(|f| f.kind == "crowded"), "{healthy:?}");
            for lang in ["de", "es", "fr", "nl"] {
                olo_kit::words::set(lang);
                let mut report = Report::default();
                checks::fedora_video(&mut report, Some((true, Vec::new())));
                let mut temp = finding("tmp:memory", Severity::Advice);
                temp.title = "Temporary files take memory".into();
                temp.fix.as_mut().unwrap().label = "Keep Temporary Files on Disk".into();
                report.ignored.push(temp);
                let window = olo_kit::open_window(WindowOptions::new(TITLE, MIN_WIDTH, 740.0), move |_| Doctor { report: Some(report), show_ignored: true, ..Doctor::default() });
                for scale in [1.0, 1.25, 1.5, 1.75, 2.0] {
                    window.with(move |cx| cx.set_headless_scale(scale));
                    lint::until_drawn(&window, "Doctor at its new scale", move |_, cx| cx.scale_factor() == scale);
                    lint::settle(&window);
                    let nodes = lint::nodes(&window);
                    let card = nodes.iter().find(|n| n.role == "Group").unwrap();
                    // Layout snaps each edge to a device pixel. At 1.25×,
                    // an 86 point link can span either 107 or 108 pixels.
                    let tolerance = 0.01 / scale;
                    let full_width = |actual: f32, wanted: f32| {
                        let pixels = wanted * scale;
                        let measured = actual * scale;
                        (measured - pixels.floor()).abs() < 0.01 || (measured - pixels.ceil()).abs() < 0.01
                    };
                    let button = |key| {
                        let label = olo_kit::words::tr(key);
                        let b = nodes.iter().find(|n| n.role == "Button" && n.name.as_deref() == Some(label) && !n.offscreen).unwrap_or_else(|| panic!("{lang} {scale}×: missing {label}"));
                        assert!(b.x >= card.x + m::CARD_INSET - tolerance && b.x + b.width <= card.x + card.width - m::CARD_INSET + tolerance, "{lang} {scale}×: {b:?}");
                        b
                    };
                    for (link, action) in [("Ignore", "Install the Full Video Driver"), ("Stop Ignoring", "Keep Temporary Files on Disk")] {
                        let (ignore, fix) = (button(link), button(action));
                        // Agents get the full name even when the button shortens its label.
                        let small = (fix.height - m::SMALL_BUTTON_HEIGHT).abs() < tolerance;
                        assert!(full_width(ignore.width, link_button_width(olo_kit::words::tr(link))), "{lang} {scale}×: {ignore:?}");
                        assert!(full_width(fix.width, button_width(action, small)), "{lang} {scale}×: {fix:?}");
                        assert!(ignore.x + ignore.width <= fix.x || ignore.y + ignore.height <= fix.y, "{lang} {scale}×: {ignore:?} {fix:?}");
                    }
                }
                window.close();
            }
        });
    }

    #[test]
    fn chinese_filters_select_only_the_kind_they_name() {
        use olo_kit::{MenuItem, lint, menu, point, words::tr};

        const WAIT: Duration = Duration::from_secs(5);
        crate::test_language::in_language("zh-Hans", || {
            let _lint = lint::Lint::new();
            for lang in ["zh-Hans", "zh-Hant"] {
                olo_kit::words::set(lang);
                let (recommended, suggested) = (tr("Recommendations"), tr("Suggestions"));
                assert_ne!(recommended, suggested, "{lang}");
                assert_ne!(recommended, "Recommendations");
                assert_ne!(suggested, "Suggestions");
                assert_ne!(tr("Recommended"), tr("Suggestion"), "{lang}");
                for (severity, label) in [(Severity::Advice, recommended), (Severity::Suggestion, suggested)] {
                    assert!(counted(1, severity, false).contains(label));
                }
                let menu = fix_menu(&SHOWN.map(|i| (KINDS[i], 1, 1)), true);
                for item in &menu.items {
                    if let MenuItem::Action(a) = item
                        && let Some(Choice::Kind(i)) = Choice::of_command(&a.command)
                    {
                        assert!(a.label.contains(tr(KINDS[i].many)), "{lang}: {}", a.label);
                    }
                }
                // Chinese links fit even at Doctor's minimum width. Give the
                // window less room here to exercise the folded menu too.
                for (width, narrow) in [(700.0, false), (220.0, true)] {
                    let window = olo_kit::open_window(WindowOptions::new(TITLE, width, 700.0), |_| {
                        let findings = vec![finding("A", Severity::Advice), finding("B", Severity::Suggestion)];
                        Doctor { report: Some(Report { findings, ..Report::default() }), ..Doctor::default() }
                    });
                    let id = window.id();
                    // Start with suggestions so each click changes both checkboxes.
                    for (label, selected) in [(suggested, "B"), (recommended, "A")] {
                        assert!(olo_kit::wait_for_window_picture(window.id(), WAIT));
                        let nodes = lint::nodes(&window);
                        let name = if narrow { tr("Choose") } else { label };
                        let button = nodes.iter().find(|n| n.role == "Button" && n.name.as_deref() == Some(name)).unwrap_or_else(|| panic!("{lang} {width}: no {name}"));
                        let at = point(px(button.x + button.width / 2.0), px(button.y + button.height / 2.0));
                        let clicked = olo_kit::ask_windows(WAIT, move |cx| (cx.window_id() == id).then(|| cx.headless_click(at)));
                        assert_eq!(clicked.len(), 1);
                        assert!(olo_kit::wait_for_display_input(WAIT));
                        if narrow {
                            let picked = olo_kit::ask_windows(WAIT, move |cx| {
                                let menu = menu::shown(cx)?;
                                menu.items.iter().find_map(|item| match item {
                                    MenuItem::Action(a) if a.label == label => Some(menu::choose_shown(cx, &a.command)),
                                    _ => None,
                                })
                            });
                            assert_eq!(picked, [true], "{lang}: no {label} in Choose");
                        }
                        assert!(olo_kit::wait_for_window_picture(window.id(), WAIT));
                        let nodes = lint::nodes(&window);
                        assert!(nodes.iter().any(|n| n.role == "Button" && n.name.as_deref().is_some_and(|s| s.contains('1') && s.contains(label))));
                        for id in ["A", "B"] {
                            let check = nodes.iter().find(|n| n.role == "CheckBox" && n.name.as_deref() == Some(id)).unwrap();
                            assert_eq!(check.checked, Some(id == selected), "{lang} {width}: {label} on {id}");
                        }
                    }
                    window.close();
                }
            }
        });
    }

    /// The summary counts each kind; a critical one alone says what it is.
    #[test]
    fn the_summary_counts_each_kind() {
        let summary = |findings: Vec<Finding>| Doctor { report: Some(Report { findings, ..Report::default() }), ..Doctor::default() }.summary().0;
        assert_eq!(summary(vec![finding("a", Severity::Critical)]), "1 critical problem.");
        assert_eq!(
            summary(vec![
                finding("a", Severity::Critical),
                finding("b", Severity::Problem),
                finding("c", Severity::Problem),
                finding("d", Severity::Advice),
                finding("e", Severity::Suggestion),
                finding("f", Severity::Suggestion)
            ]),
            "1 critical, 2 problems, 1 recommendation and 2 suggestions."
        );
        assert_eq!(summary(vec![finding("e", Severity::Suggestion)]), "1 suggestion.");
        assert_eq!(summary(vec![]), "Nothing to fix.");

        // A failed Undo can leave both the original finding and its
        // receipt. It did not run another check.
        let mut report = Report {
            findings: vec![finding("setting", Severity::Advice)],
            fine: vec![checks::Fine { title: "Running".into(), detail: String::new() }],
            ignored: vec![finding("other", Severity::Suggestion)],
            ..Report::default()
        };
        let mut receipt = crate::applied::Applied::selected(&report, "setting").unwrap();
        receipt.undo.push(Step::WriteFile { path: "/setting".into(), content: "before".into(), mode: 0o600 });
        receipt.clone().show_in(&mut report);
        let action = report.undo[0].id.clone();
        let mut doctor = Doctor { report: Some(report), ..Doctor::default() };
        doctor.fixed_failures.insert(action.clone(), FixedFailure { receipt, action, reason: "Write failed".into() });
        assert_eq!(doctor.summary(), ("1 recommendation.".into(), "3 checked · 1 passed · 1 ignored".into()));
        doctor.report.as_mut().unwrap().findings.clear();
        assert_eq!(doctor.summary(), ("1 problem.".into(), "2 checked · 1 passed · 1 ignored".into()));
    }

    /// What's fixed (`--fix all`, checked to begin with) leaves the
    /// suggestions to be chosen; a merged report lists what's most
    /// pressing first.
    #[test]
    fn fix_all_leaves_suggestions_and_the_worst_comes_first() {
        let mut r = Report { findings: vec![finding("tool:just", Severity::Suggestion), finding("rtkit", Severity::Problem)], ..Report::default() };
        r.merge(Report { findings: vec![finding("advice", Severity::Advice), finding("backup", Severity::Critical)], ..Report::default() });
        r.sort();
        assert_eq!(r.findings.iter().map(|f| f.id.as_str()).collect::<Vec<_>>(), ["backup", "rtkit", "advice", "tool:just"]);
        assert_eq!(r.fixable().map(|f| f.id.as_str()).collect::<Vec<_>>(), ["backup", "rtkit", "advice"]);
        assert_eq!(r.applicable().map(|f| f.id.as_str()).collect::<Vec<_>>(), ["tool:just"]);
        assert_eq!(r.problems(), 2);
    }

    /// The button names what it fixes as the summary does: problems
    /// (the critical with them), recommendations, or both together as
    /// many as they are, never recommendations called problems.
    #[test]
    fn the_button_names_what_it_fixes() {
        let kinds = |severities: &[Severity]| -> Vec<(&'static Kind, usize)> { KINDS.iter().map(|&k| (k, severities.iter().filter(|s| kind_of(&finding("x", **s)) == k).count())).collect() };
        assert_eq!(chosen::label(&kinds(&[Severity::Critical, Severity::Problem, Severity::Problem])), "Fix 3 Problems");
        assert_eq!(chosen::label(&kinds(&[Severity::Advice; 7])), "Fix 7 Recommendations");
        assert_eq!(chosen::label(&kinds(&[Severity::Advice])), "Fix 1 Recommendation");
        let mixed = [[Severity::Problem; 3].as_slice(), &[Severity::Advice; 7]].concat();
        assert_eq!(chosen::label(&kinds(&mixed)), "Fix 10");
        let all = [mixed.as_slice(), &[Severity::Suggestion; 2]].concat();
        assert_eq!(chosen::label(&kinds(&all)), "Fix 10 and Apply 2");
        // `choose-kind-1` (a command and a control agents use) is still
        // the suggestions', while the window shows the kinds most
        // pressing first: Problems, Recommendations, Suggestions, each
        // choosing its own (by kind, not by where a constant is kept).
        assert_eq!(Choice::of_command("choose-kind-1"), Some(Choice::Kind(1)));
        assert_eq!((*KINDS[0], *KINDS[1], *KINDS[2]), (PROBLEMS, SUGGESTED, RECOMMENDED));
        let shown: Vec<Kind> = SHOWN.iter().map(|&i| *KINDS[i]).collect();
        assert_eq!(shown, [PROBLEMS, RECOMMENDED, SUGGESTED]);
        for (at, kind) in shown.iter().enumerate() {
            let Choice::Kind(i) = as_command(Choice::Kind(at)) else { panic!("a kind") };
            assert_eq!(*KINDS[i], *kind, "the link shown {at} chooses its own kind");
        }
        assert_eq!(as_command(Choice::All), Choice::All);
        // The menu's items, as shown, each by its kind's command.
        let counts = SHOWN.map(|i| (KINDS[i], 1, 1));
        let menu = fix_menu(&counts, true);
        let commands: Vec<_> = menu
            .items
            .iter()
            .filter_map(|item| match item {
                olo_kit::MenuItem::Action(a) if a.command.starts_with("choose-kind-") => Some((a.english.as_ref(), a.command.as_ref())),
                _ => None,
            })
            .collect();
        assert_eq!(commands, [("Choose Problems", "choose-kind-0"), ("Choose Recommendations", "choose-kind-2"), ("Choose Suggestions", "choose-kind-1")]);
    }

    /// The footer on one row where it can be: in a third (317 points,
    /// 207 beside Check Again) Choose ▾ and "Fix 10" sized to what it
    /// says; wider, the links over the row, the button as wide as the
    /// widest it can say; wider still, all on one row.
    #[test]
    fn the_footer_keeps_one_row() {
        // ("Fix 10", 80 points, and its ring's room each side.)
        let act = 80.0 + 2.0 * DEFAULT_RING;
        let third = footer_fit(317.0, 207.0, 330.0, 54.0, act);
        assert_eq!(third, FooterFit { links_over: false, links_beside: false, menu: true, under: false });
        // (Its own width: at 560 all of it on one row, the links beside.)
        assert_eq!(footer_fit(560.0, 450.0, 330.0, 54.0, act), FooterFit { links_over: false, links_beside: true, menu: false, under: false });
        assert_eq!(footer_fit(450.0, 340.0, 330.0, 54.0, act), FooterFit { links_over: true, links_beside: false, menu: false, under: false });
        assert_eq!(footer_fit(900.0, 790.0, 330.0, 54.0, act), FooterFit { links_over: false, links_beside: true, menu: false, under: false });
        // Narrower than even that: a row of its own, under Check Again.
        assert!(footer_fit(220.0, 110.0, 330.0, 54.0, act).under);
    }

    /// A footer just wide enough for Check Again, a gap, Choose ▾, a gap
    /// and its button lays out within its width: the button ends at its
    /// right edge, not a gap past it (Astra's review, 2026-11-29).
    #[test]
    fn the_footer_at_its_least_one_row_fits_its_width() {
        use olo_kit::{Cx, IntoElement as _, ParentElement as _, Styled as _, View, WindowOptions, div, lint::Lint};
        struct Footered {
            room: f32,
        }
        impl View for Footered {
            type Message = ();
            fn body(&mut self, _: &mut Cx<Self>) -> Element {
                // (Many to choose, so the links go over the row.)
                let counts = [(KINDS[0], 30, 30), (KINDS[2], 40, 40), (KINDS[1], 50, 50)];
                div().p(px(16.0)).child(div().w(px(self.room)).child(footer(&counts, true, self.room, Button::new("Check Again").id("check-again"), |_, _| {}, |_, _| {}))).into_element()
            }
        }
        let counts: [chosen::Count<'static>; 3] = [(KINDS[0], 30, 30), (KINDS[2], 40, 40), (KINDS[1], 50, 50)];
        let checked: Vec<(&Kind, usize)> = counts.iter().map(|&(k, n, _)| (k, n)).collect();
        let act = button_width(&chosen::label(&checked), false) + 2.0 * DEFAULT_RING;
        let menu_w = link_button_width(olo_kit::words::tr("Choose")) + MENU_MARK_ROOM;
        let room = button_width("Check Again", false) + m::SPACING + menu_w + m::SPACING + act;
        let fit = footer_fit(room, room - button_width("Check Again", false) - m::SPACING, chosen::choose_width(&counts), menu_w, act);
        assert!(fit.menu && !fit.under, "the case asked for: {fit:?}");
        let mut lint = Lint::new();
        let (_, nodes) = lint.trees(&WindowOptions::new("Footer", room + 32.0, 160.0), move |_| Footered { room }).remove(0);
        let button = nodes.iter().find(|n| n.role == "Button" && n.name.as_deref().is_some_and(|l| l.starts_with(olo_kit::words::tr("Fix")))).unwrap_or_else(|| panic!("the button: {nodes:#?}"));
        let right = button.x + button.width + DEFAULT_RING;
        assert!(right <= 16.0 + room + 0.5, "the button ends at {right}, the footer at {}", 16.0 + room);
    }

    /// What the window shows has its apostrophes curled; a quoted word
    /// and a catalog's words are left as they are.
    #[test]
    fn words_are_shown_curled() {
        assert_eq!(curled("Olo's threads can't be realtime"), "Olo’s threads can’t be realtime");
        assert_eq!(curled("the readers' group"), "the readers’ group");
        assert_eq!(curled("set 'rtkit' up"), "set 'rtkit' up");
        assert_eq!(curled("nothing to curl"), "nothing to curl");
    }
}

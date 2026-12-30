//! The controls on the screen while a person records
//! (`olo-screenshot --controls`, which `--toggle-record` starts once its
//! status is there): a small bar at the top of the screen, as CleanShot X's,
//! with the record light, how long it has recorded (pauses left out),
//! and Pause (Resume), Mark, Restart, Discard and Stop. It is a layer
//! surface in `CONTROLS_NAMESPACE`, which app_server leaves out of every
//! capture: on the screen, never in the recording or a share. Never takes
//! the keyboard (what's recorded keeps it); an agent has the same through
//! `olo-screenshot --pause`, `--mark`, `--discard`, `--stop`.
//!
//! It follows the recorder's status file (`olo_protocol::recording`,
//! watched, and polled only if a watch fails): paused or
//! going, and its clock (`recorded_ms` as of `as_of`), which ticks here once
//! a second while it records and not at all while paused. It goes when the
//! recording does.

use std::{path::PathBuf, time::Duration};

use olo_kit::{
    Bounds, BoxShadow, ClickEvent, Corners, Cx, Element, FontWeight, LayerKeyboard, LayerShellLayer, ParentElement as _, Styled as _, View, WindowOptions, canvas, div, hsla, metrics as m, point, px,
    size, style, theme,
    widgets::{Button, DEFAULT_RING, SMALL_BUTTON_HEIGHT, StringView, button_width},
};
use olo_protocol::recording::{CONTROLS_NAMESPACE, Going};

use olo_system::process::Id;

use crate::{
    args,
    recording::{self, Did, look_within, recorder_of},
};

const APP_ID: &str = "olo.screenshot-controls";
/// From the top of the screen to the bar.
const MARGIN: f32 = 8.0;
/// Room round the bar for its shadow (points; less above, where the
/// light comes from).
const SHADOW: f32 = 10.0;
/// The record light's square.
const LIGHT: f32 = 14.0;

enum Msg {
    /// The status file changed.
    Changed,
    /// The recorder exited, possibly without removing its status file.
    Ended,
    /// The thread waiting on the recorder's pidfd couldn't start or wait.
    CheckExit,
    /// The action that the bar was busy with, if it was, finished: the
    /// status says the rest. Or it failed, and the recording goes on.
    Done { busy: Option<Busy>, goes_on: bool, settings_changed: bool },
    /// The clock's tick (the one numbered so: an older one is dropped).
    Tick(u64),
    /// The status file to be read though nothing said that it changed (the
    /// one numbered so).
    Look(u64),
}

/// What the person asked for, while the recorder does it.
#[derive(Clone, Copy, PartialEq)]
enum Busy {
    Stopping,
    Discarding,
    Restarting,
}

struct Controls {
    /// The recording they are of, as it was last read. They are never
    /// another's, which has its own.
    going: Going,
    ended: bool,
    check_exit: bool,
    retry_read: bool,
    busy: Option<Busy>,
    settings_changed: bool,
    /// The bar's size as last laid out (points), to fit the window to it.
    size: (f32, f32),
    /// The clock's tick that counts (one asked for since isn't waited
    /// for twice).
    tick: u64,
    /// The status file, and what tells of its changes.
    path: PathBuf,
    watch: Option<olo_kit::watch::Watch>,
    /// The look at it that counts, as `tick`.
    look: u64,
}

/// `m:ss`, or `h:mm:ss` past an hour.
fn clock(ms: u64) -> String {
    let s = ms / 1000;
    if s >= 3600 { format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60) } else { format!("{}:{:02}", s / 60, s % 60) }
}

/// The widest the clock gets (its digits are tabular): room kept for it,
/// so the bar doesn't change size as it counts.
fn widest(ms: u64) -> &'static str {
    if ms >= 36_000_000 {
        "00:00:00"
    } else if ms >= 3_600_000 {
        "0:00:00"
    } else {
        "00:00"
    }
}

impl Controls {
    /// The clock's next tick (on the second, as it counts), while it
    /// records; none while paused or counting down.
    fn schedule(&mut self, cx: &mut Cx<Self>) {
        self.tick += 1;
        if !self.going.recording || self.going.paused {
            return;
        }
        let next = 1000 - self.going.recorded_now() % 1000;
        cx.after(Duration::from_millis(next + 5), Msg::Tick(self.tick));
    }

    /// The status looked at again after a moment, where nothing would tell of
    /// a change to it.
    fn look_again(&mut self, cx: &mut Cx<Self>) {
        self.look += 1;
        let watch = if self.check_exit || self.retry_read { None } else { self.watch.as_ref() };
        if let Some(within) = look_within(watch, &self.path) {
            cx.after(within, Msg::Look(self.look));
        }
    }

    /// The recording as its status has it now.
    fn follow(&mut self, cx: &mut Cx<Self>) {
        if !self.ended {
            // A read error says nothing about whether the recorder ended.
            // Keep its buttons and report the error once while we retry.
            let status = recording::read_status();
            if let Err(e) = &status
                && !self.retry_read
            {
                recording::warn(e);
            }
            self.retry_read = status.is_err();
            self.look_again(cx);
            let Ok(status) = status else { return };
            if let Some(g) = status.filter(|now| recorder_of(now) == recorder_of(&self.going)) {
                if self.tick == 0 || self.going != g {
                    self.going = g;
                    self.schedule(cx);
                    cx.invalidate();
                }
                return;
            }
        }
        // Restart runs in this process. Let it start the next recorder.
        if self.busy != Some(Busy::Restarting) {
            olo_kit::quit();
        }
    }

    /// Run `act` (it waits for the recorder) off the window's looper. It is
    /// told which recorder: another recording may have begun by the time it
    /// looks, and that one isn't these controls'.
    fn act(&mut self, busy: Option<Busy>, act: fn(Option<Id>) -> Did, cx: &mut Cx<Self>) {
        if self.busy.is_some() {
            return;
        }
        if busy.is_some() {
            self.settings_changed = false;
        }
        self.busy = busy;
        cx.invalidate();
        let of = recorder_of(&self.going);
        let done = move || {
            let did = act(Some(of));
            let goes_on = did.as_ref().is_err_and(|e| !e.ending);
            let settings_changed = did.as_ref().is_err_and(recording::Failed::settings_changed);
            recording::say(did);
            (goes_on, settings_changed)
        };
        cx.work(done, move |(goes_on, settings_changed)| Msg::Done { busy, goes_on, settings_changed });
    }

    fn finished(&mut self, busy: Option<Busy>, goes_on: bool, settings_changed: bool) {
        if busy.is_some() && goes_on {
            self.busy = None;
            self.settings_changed = busy == Some(Busy::Restarting) && settings_changed;
        } else if busy == Some(Busy::Restarting) {
            // The next recorder started or failed. The first may still be
            // discarding its output.
            self.busy = Some(Busy::Discarding);
        }
    }
}

impl View for Controls {
    type Message = Msg;

    fn message(&mut self, m: Msg, cx: &mut Cx<Self>) {
        match m {
            Msg::Changed => self.follow(cx),
            Msg::CheckExit => {
                self.check_exit = true;
                self.look_again(cx);
            }
            Msg::Ended => {
                self.ended = true;
                self.follow(cx);
            }
            Msg::Look(n) if n == self.look => self.follow(cx),
            Msg::Look(_) => {}
            Msg::Done { busy, goes_on, settings_changed } => {
                self.finished(busy, goes_on, settings_changed);
                cx.invalidate();
                self.follow(cx);
            }
            Msg::Tick(n) if n == self.tick => {
                self.schedule(cx);
                cx.invalidate();
            }
            Msg::Tick(_) => {}
        }
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let (recording, paused, busy) = (self.going.recording, self.going.paused, self.busy);
        let ms = self.going.recorded_now();
        let time_text = match busy {
            Some(Busy::Stopping) => olo_kit::words::tr("Saving…").to_owned(),
            Some(Busy::Discarding) => olo_kit::words::tr("Discarding…").to_owned(),
            Some(Busy::Restarting) => olo_kit::words::tr("Restarting…").to_owned(),
            None if recording => clock(ms),
            None => olo_kit::words::tr("Starting…").to_owned(),
        };
        // Room for the clock at its widest (its digits are tabular): it
        // doesn't move the buttons as it counts. What's being done (or
        // the countdown) takes the whole row instead, the buttons gone.
        let font = style::ui_font(FontWeight::NORMAL);
        let time_w = (f32::from(style::text_width(widest(ms), style::PLAIN_SIZE, font)) / 2.0).ceil() * 2.0;
        let saying = busy.is_some() || !recording;
        let pause = if paused { "Resume" } else { "Pause" };
        // The bar's size: its parts side by side, `TIGHT` apart and from
        // its edges, as a tool bar's (Pause and Resume given the same
        // room); the window round it has room for its shadow.
        let pause_w = button_width("Pause", true).max(button_width("Resume", true));
        let rest = ["Mark", "Restart", "Discard", "Stop"];
        let buttons: f32 = pause_w + rest.iter().map(|l| button_width(l, true)).sum::<f32>();
        let bar_w = m::TIGHT + LIGHT + m::TIGHT + time_w + m::TIGHT + buttons + 2.0 * DEFAULT_RING + m::TIGHT * rest.len() as f32 + m::TIGHT;
        let row_h = SMALL_BUTTON_HEIGHT + 2.0 * m::TIGHT;
        let bar_h = row_h + if self.settings_changed { SMALL_BUTTON_HEIGHT + m::TIGHT } else { 0. };
        let (w, h) = (bar_w + 2.0 * SHADOW, bar_h + 2.0 * SHADOW);
        if (w, h) != self.size {
            self.size = (w, h);
            cx.resize_window(size(px(w), px(h)));
        }
        let on = |busy: Option<Busy>, act: fn(Option<Id>) -> Did| cx.listener(move |c: &mut Controls, _: &ClickEvent, cx| c.act(busy, act, cx));
        let toggle_pause: fn(Option<Id>) -> Did = if paused { |of| recording::pause(false, of) } else { |of| recording::pause(true, of) };
        let back = canvas(move |g, b| {
            let p = theme::palette();
            let bar = Bounds::new(b.origin + point(px(SHADOW), px(SHADOW * 0.6)), size(px(bar_w), px(bar_h)));
            g.paint_shadows(bar, Corners::default(), &[BoxShadow { color: hsla(0.0, 0.0, 0.0, 0.3), offset: point(px(0.0), px(2.0)), blur_radius: px(SHADOW * 0.75), spread_radius: px(0.0) }]);
            style::fill_rect(g, bar, style::c(p.panel_background));
            style::raised(g, bar, &p);
            style::frame_rect(g, bar, style::tint(p.panel_background, 1.6));
            let light = Bounds::new(point(bar.left() + px(m::TIGHT), bar.top() + (px(row_h) - px(LIGHT)) / 2.0), size(px(LIGHT), px(LIGHT)));
            style::recording_light(g, light, &p, paused);
            olo_kit::agent::record(
                g,
                olo_kit::agent::Node { role: "Image", name: Some(if paused { "Recording, paused" } else { "Recording" }.into()), bounds: light, enabled: true, ..Default::default() },
            );
        })
        .paint_key(style::key((paused, bar_w.to_bits(), bar_h.to_bits())))
        .absolute()
        .left(px(0.0))
        .top(px(0.0))
        .size_full();
        let mut row = div().absolute().left(px(SHADOW)).top(px(SHADOW * 0.6)).w(px(bar_w)).h(px(row_h)).flex().items_center().pl(px(m::TIGHT + LIGHT + m::TIGHT)).gap(px(m::TIGHT));
        if saying {
            row = row.child(StringView::new(time_text));
        } else {
            row = row
                .child(div().w(px(time_w)).child(StringView::new(time_text)))
                .child(Button::new(pause).id("pause").small().beside(style::PLAIN_SIZE).min_width(pause_w).on_click(on(None, toggle_pause)))
                .child(Button::new("Mark").small().beside(style::PLAIN_SIZE).on_click(on(None, |of| recording::mark("", of))))
                .child(Button::new("Restart").small().beside(style::PLAIN_SIZE).on_click(on(Some(Busy::Restarting), recording::restart)))
                .child(Button::new("Discard").small().beside(style::PLAIN_SIZE).on_click(on(Some(Busy::Discarding), recording::discard)))
                .child(Button::new("Stop").small().beside(style::PLAIN_SIZE).default(true).on_click(on(Some(Busy::Stopping), recording::stop)));
        }
        // The bar hangs from the top of the display. Extend it below
        // the buttons so Stop stays under the pointer.
        let mut bar = div().size_full().relative().child(back).child(row);
        if self.settings_changed {
            let notice = if paused { "Settings changed. Recording is still paused." } else { "Settings changed. Recording continues." };
            bar = bar.child(
                div()
                    .absolute()
                    .left(px(SHADOW + m::TIGHT))
                    .right(px(SHADOW + m::TIGHT + DEFAULT_RING))
                    .top(px(SHADOW * 0.6 + row_h))
                    .h(px(SMALL_BUTTON_HEIGHT))
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(StringView::new(notice))
                    .child(Button::new("×").small().beside(style::PLAIN_SIZE).tip("Dismiss").on_click(cx.listener(|c: &mut Self, _, cx| {
                        c.settings_changed = false;
                        cx.invalidate();
                    }))),
            );
        }
        bar
    }
}

/// `--controls [PID@START]`: shown while the recording on this display
/// goes, or that recorder's and no other: it starts them once its status is
/// there, and may have ended before they look.
pub fn run(args: &[String]) -> std::process::ExitCode {
    let Ok(of) = args::value(args, "--controls").map(str::parse::<Id>).transpose() else {
        recording::warn("--controls takes the recorder they are of, as PID@START, or nothing");
        return std::process::ExitCode::from(2);
    };
    let path = olo_protocol::recording::path_for(&olo_protocol::recording::this_display());
    let (first, recorder) = match recording::current(of) {
        Ok(Some(pair)) => pair,
        Ok(None) => return std::process::ExitCode::SUCCESS,
        Err(e) => {
            recording::warn(e);
            return std::process::ExitCode::FAILURE;
        }
    };
    // Earlier menu recorders sent PID and wall-clock start separately.
    if let [flag, _, started] = args
        && flag == "--controls"
        && of.is_some_and(|id| !id.is_known())
        && started.parse::<u64>().ok() != Some(first.started)
    {
        return std::process::ExitCode::SUCCESS;
    }
    olo_kit::run(APP_ID, move |_| {
        // On the display being recorded (a window's: the one it's on),
        // not wherever a surface that names none is put (the main one).
        let on = first.output.clone();
        let options = WindowOptions::new("Recording", 420.0, SMALL_BUTTON_HEIGHT + 2.0 * m::TIGHT)
            .no_panel()
            .layer(CONTROLS_NAMESPACE, LayerShellLayer::Overlay, (true, false, false, false))
            .layer_options(move |l| {
                l.output = on;
                // (The bar `MARGIN` from the top: its shadow's room above it.)
                l.margin = ((MARGIN - SHADOW * 0.6).round() as i32, 0, 0, 0);
                l.keyboard = LayerKeyboard::None;
            });
        olo_kit::open_window(options, move |cx| {
            let to = cx.messenger();
            let watch = olo_kit::watch::watch([path.clone()], move |_| {
                to.send(Msg::Changed);
            });
            // A killed recorder leaves its status file and can still appear
            // in /proc until its parent reaps it. Its pidfd reports the exit.
            let to = cx.messenger();
            let watcher = std::thread::Builder::new().name("recording-exit".into()).spawn(move || {
                to.send(match recorder.ended_within(Duration::MAX) {
                    Ok(true) => Msg::Ended,
                    _ => Msg::CheckExit,
                });
            });
            let mut c = Controls { going: first, ended: false, check_exit: watcher.is_err(), retry_read: false, busy: None, settings_changed: false, size: (0.0, 0.0), tick: 0, path, watch, look: 0 };
            // (Read again: it may have changed before it was watched.)
            c.follow(cx);
            c
        });
    });
    std::process::ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refused_restart_leaves_stop_and_pause_available() {
        let going =
            Going { pid: 42, start: 1234, path: "example.mp4".into(), started: 100, what: "display".into(), paused: false, recording: true, recorded_ms: 920, as_of: 0, args: vec![], output: None };
        let mut bar = Controls {
            going,
            ended: false,
            check_exit: false,
            retry_read: false,
            busy: Some(Busy::Restarting),
            settings_changed: false,
            size: (0., 0.),
            tick: 0,
            path: PathBuf::new(),
            watch: None,
            look: 0,
        };
        bar.finished(Some(Busy::Restarting), true, true);
        assert!(bar.busy.is_none() && bar.settings_changed && bar.going.recording);
        bar.busy = Some(Busy::Stopping);
        bar.finished(Some(Busy::Stopping), true, false);
        assert!(bar.busy.is_none() && !bar.settings_changed);
    }

    #[test]
    fn the_clock_reads_as_a_stopwatch() {
        assert_eq!(clock(0), "0:00");
        assert_eq!(clock(61_999), "1:01");
        assert_eq!(clock(3_725_000), "1:02:05");
        assert_eq!(widest(59_000), "00:00");
        assert_eq!(widest(3_600_000), "0:00:00");
    }
}

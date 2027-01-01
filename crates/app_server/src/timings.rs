//! How app_server keeps up (`Request::Timings`), for tools/dev/perf-fuzz:
//! each display's frames, the slowest thing it did (a request, an input
//! event, clients' requests, the tick), and how late the event loop runs. Asking starts a heartbeat every few milliseconds:
//! a beat comes late by however long something held the loop (a slow
//! handler, a blocking call, a long frame), so nothing has to be timed
//! one by one to be caught. It stops a minute after the last ask, so
//! nothing wakes app_server for it otherwise.

use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

use olo_protocol::{FrameTimings, PhaseTimings, Timings as Answer};
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};

use crate::state::{AnvilState, Backend};

/// How often the heartbeat beats, while watched.
const BEAT: Duration = Duration::from_millis(4);
/// How long it keeps beating after an ask.
const WATCH: Duration = Duration::from_secs(60);
/// A part of the loop this long is noted always (`held`), to say what
/// made input late.
const HELD: Duration = Duration::from_millis(20);
/// Input this late is said in the log, with what held the loop.
const LATE: Duration = Duration::from_millis(100);

/// What the computer was short of over the last ten seconds, as the
/// kernel counts it (`/proc/pressure`: the share of that time in which
/// something waited for memory, for a disk or for a processor; for
/// memory and disks, also the share in which everything did): said with
/// input that came late, so the log says whether app_server was slow or
/// the computer was (a build at full tilt, memory being swapped).
pub(crate) fn pressure() -> String {
    let read = |what: &str| std::fs::read_to_string(format!("/proc/pressure/{what}")).ok().map(|t| pressure_of(&t));
    let said: Vec<String> = [("memory", "memory"), ("io", "disks"), ("cpu", "processors")]
        .into_iter()
        .filter_map(|(file, name)| {
            let (some, full) = read(file)?;
            match (some >= 1.0, full >= 1.0) {
                (true, true) => Some(format!("{name} {some:.0}% (everything {full:.0}%)")),
                (true, false) => Some(format!("{name} {some:.0}%")),
                _ => None,
            }
        })
        .collect();
    if said.is_empty() { "nothing was waited for over the last 10 s (memory, disks, processors)".to_owned() } else { format!("waited for over the last 10 s: {}", said.join(", ")) }
}

/// A `/proc/pressure` file's ten-second averages: of some task waiting,
/// and of all of them (0 where the kernel doesn't say).
fn pressure_of(text: &str) -> (f32, f32) {
    let avg10 = |line: &str| text.lines().find(|l| l.starts_with(line)).and_then(|l| l.split_whitespace().find_map(|f| f.strip_prefix("avg10="))).and_then(|v| v.parse().ok()).unwrap_or(0.0);
    (avg10("some"), avg10("full"))
}

#[derive(Debug, Default)]
pub struct Timings {
    /// Until when someone is watching (the heartbeat runs till then).
    watched_until: Option<Instant>,
    /// The heartbeat's timer is in the loop.
    beating: bool,
    frames: BTreeMap<String, FrameTimings>,
    beats: u32,
    latest_beat: Duration,
    slowest: Option<(String, Duration)>,
    phases: BTreeMap<&'static str, PhaseTimings>,
    /// The parts of what's being done now (`within`), by kind: how long
    /// each kind took in all and how many there were (which requests of
    /// a dispatch of clients' requests held the loop).
    inner: BTreeMap<String, (Duration, u32)>,
    /// Long operations since the last input, with their end time on
    /// the input clock. An older, longer operation may have finished
    /// before the event even happened.
    held: std::collections::VecDeque<(String, Duration, u64)>,
    /// When late input was last said (a stall's queued events are all
    /// late: the first says it).
    late_said: Option<Instant>,
}

impl Timings {
    fn watching(&self) -> bool {
        self.watched_until.is_some_and(|t| Instant::now() < t)
    }

    /// One frame of `output` drawn, in `took`.
    pub fn frame(&mut self, output: &str, took: Duration) {
        self.note_held(took, || format!("drawing {output}"));
        if !self.watching() {
            return;
        }
        let f = self.frames.entry(output.to_owned()).or_insert_with(|| FrameTimings { output: output.to_owned(), ..Default::default() });
        let us = took.as_micros() as u64;
        f.frames += 1;
        f.slowest_us = f.slowest_us.max(us);
        f.total_us += us;
    }

    /// Part `name` of the loop done, since `start` (`Answer::phases`).
    pub fn phase(&mut self, name: &'static str, start: Instant) {
        self.add(name, start.elapsed());
    }

    /// Part `name` of the loop done, in `took`.
    pub fn add(&mut self, name: &'static str, took: Duration) {
        self.note_held(took, || name.to_owned());
        if !self.watching() {
            return;
        }
        let us = took.as_micros() as u64;
        let p = self.phases.entry(name).or_insert_with(|| PhaseTimings { name: name.to_owned(), ..Default::default() });
        p.count += 1;
        p.total_us += us;
        p.slowest_us = p.slowest_us.max(us);
    }

    /// Something done (a request, an input event, clients' requests, the
    /// tick), `what` it was, since `start`.
    pub fn handled(&mut self, what: impl FnOnce() -> String, start: Instant) {
        let now = Instant::now();
        let took = now.saturating_duration_since(start);
        let held = took >= HELD;
        let slowest = self.watched_until.is_some_and(|t| now < t) && self.slowest.as_ref().is_none_or(|(_, t)| took > *t);
        if held || slowest {
            let what = what();
            if held {
                self.note_held(took, || what.clone());
            }
            if slowest {
                self.slowest = Some((what, took));
            }
        }
    }

    fn note_held(&mut self, took: Duration, what: impl FnOnce() -> String) {
        if took < HELD {
            return;
        }
        // A later hold at least as long covers as much of every
        // pending input delay. Bound the history during long idle spells.
        while self.held.back().is_some_and(|(_, earlier, _)| *earlier <= took) {
            self.held.pop_back();
        }
        if self.held.len() == 64 {
            self.held.pop_front();
        }
        let end = smithay::utils::Clock::<smithay::utils::Monotonic>::new().now().as_micros();
        self.held.push_back((what(), took, end));
    }

    /// The warning for an event stamped and handled at these monotonic
    /// times, if due. Attribute only time while this event was waiting.
    pub fn input(&mut self, stamped: u64, handled: u64) -> Option<LateInput> {
        let late = Duration::from_micros(handled.saturating_sub(stamped));
        if late < LATE || late > Duration::from_secs(60) {
            self.held.clear();
            return None;
        }
        let pending = self.held.drain(..);
        let now = Instant::now();
        if self.late_said.is_some_and(|t| now.duration_since(t) < Duration::from_secs(2)) {
            return None;
        }
        self.late_said = Some(now);
        let held = pending
            .map(|(what, took, end)| (what, took.min(Duration::from_micros(end.min(handled).saturating_sub(stamped)))))
            .filter(|(_, overlap)| *overlap >= HELD)
            .max_by_key(|(_, overlap)| *overlap);
        Some(LateInput { late, held })
    }
}

/// How long input took to arrive and how much of that delay overlapped work in this loop.
#[derive(Debug)]
pub struct LateInput {
    late: Duration,
    held: Option<(String, Duration)>,
}

impl LateInput {
    pub fn say(self, kind: &str) {
        let Self { late, held } = self;
        let ms = |d: Duration| d.as_secs_f64() * 1000.0;
        // (What the computer was short of meanwhile, read now, on the way
        // to a warning: a look held a second and more wasn't app_server's
        // own work every time, and the log couldn't say whose it was.)
        let under = pressure();
        match held {
            Some((what, took)) if took * 2 >= late => tracing::warn!("input ({kind}) came {:.0} ms late: the loop was held by {what} ({:.0} ms); {under}", ms(late), ms(took)),
            Some((what, took)) => {
                tracing::warn!(
                    "input ({kind}) came {:.0} ms late; the loop's longest part meanwhile was {what} ({:.0} ms): app_server wasn't run, or the event came late to it; {under}",
                    ms(late),
                    ms(took)
                )
            }
            None => {
                tracing::warn!(
                    "input ({kind}) came {:.0} ms late, with no recorded hold of {} ms during that delay: app_server wasn't run, or the event came late to it; {under}",
                    ms(late),
                    HELD.as_millis()
                )
            }
        }
    }
}

impl Timings {
    /// A part of something being done (a commit within clients'
    /// requests), the kind `what` it was, since `start`: the kind that
    /// took longest in all names it ([`Timings::handled_naming_parts`]).
    pub fn within(&mut self, what: impl FnOnce() -> String, start: Instant) {
        if !self.watching() {
            return;
        }
        let took = start.elapsed();
        let e = self.inner.entry(what()).or_default();
        e.0 += took;
        e.1 += 1;
    }

    /// [`Timings::handled`], naming the kind of part noted `within` it
    /// that took longest in all, when that was most of it ("clients'
    /// requests: a new window ×7 (12.0 ms)").
    pub fn handled_naming_parts(&mut self, what: &str, start: Instant) {
        let inner = std::mem::take(&mut self.inner);
        if !self.watching() {
            return;
        }
        let took = start.elapsed();
        let most = inner.into_iter().max_by_key(|(_, (t, _))| *t);
        self.handled(
            || match most {
                Some((part, (t, n))) if t * 2 > took => {
                    let times = if n > 1 { format!(" ×{n}") } else { String::new() };
                    format!("{what}: {part}{times} ({:.1} ms)", t.as_secs_f64() * 1000.0)
                }
                _ => what.to_owned(),
            },
            start,
        );
    }

    /// Keep counting for a minute, without the heartbeat (capturing
    /// drops: what held the loop, `take_slowest`).
    pub fn watch_quietly(&mut self) {
        if !self.watching() {
            self.slowest = None;
        }
        self.watched_until = Some(Instant::now() + WATCH);
    }

    /// The slowest thing done since the last take (`handled`).
    pub fn take_slowest(&mut self) -> Option<(String, Duration)> {
        self.slowest.take()
    }

    fn take(&mut self) -> Answer {
        let answer = Answer {
            outputs: std::mem::take(&mut self.frames).into_values().collect(),
            beats: self.beats,
            latest_beat_us: self.latest_beat.as_micros() as u64,
            slowest: self.slowest.take().map(|(what, t)| (what, t.as_micros() as u64)),
            phases: std::mem::take(&mut self.phases).into_values().collect(),
            // (What the person felt is the state's to tell: `ipc`.)
            felt: Vec::new(),
        };
        self.beats = 0;
        self.latest_beat = Duration::ZERO;
        answer
    }
}

impl<B: Backend + 'static> AnvilState<B> {
    /// `Request::Timings`: what was counted since the last ask; and keep
    /// counting (the first ask starts the heartbeat).
    pub fn take_timings(&mut self, quiet: bool) -> Answer {
        // (What was drawn since the last tick too. The next can wait for
        // `TICK`.)
        for (name, took) in crate::render::take_parts() {
            self.timings.add(name, took);
        }
        if !self.timings.watching() {
            // Nothing counted while nobody watched.
            self.timings = Timings { beating: self.timings.beating, ..Default::default() };
        }
        self.timings.watched_until = Some(Instant::now() + WATCH);
        if !self.timings.beating && !quiet {
            self.timings.beating = true;
            let _ = self.handle.insert_source(Timer::from_duration(BEAT), |due, _, state| {
                let t = &mut state.timings;
                if !t.watching() {
                    t.beating = false;
                    return TimeoutAction::Drop;
                }
                t.beats += 1;
                t.latest_beat = t.latest_beat.max(Instant::now().saturating_duration_since(due));
                TimeoutAction::ToDuration(BEAT)
            });
        }
        self.timings.take()
    }
}

#[cfg(test)]
mod tests {
    use olo_protocol::{Reply, Request};

    use super::*;

    #[test]
    fn a_late_event_excludes_a_frame_that_finished_before_the_event() {
        let mut t = Timings::default();
        t.frame("panel", Duration::from_millis(200));
        let end = smithay::utils::Clock::<smithay::utils::Monotonic>::new().now().as_micros();
        let delay = t.input(end + 5_000_000, end + 5_110_000).unwrap();
        assert!(delay.held.is_none());

        let mut t = Timings::default();
        t.frame("panel", Duration::from_millis(200));
        let end = smithay::utils::Clock::<smithay::utils::Monotonic>::new().now().as_micros();
        let delay = t.input(end.saturating_sub(59_000_000), end).unwrap();
        assert_eq!(delay.held.map(|(_, took)| took), Some(Duration::from_millis(200)));
    }

    /// A share's picture is drawn after the tick of its turn, and the next
    /// tick can wait. An ask in between must count that picture.
    #[test]
    fn an_answer_counts_what_was_drawn_since_the_last_tick() {
        crate::test_panels::isolated("timings::tests::an_answer_counts_what_was_drawn_since_the_last_tick", || {
            let mut rig = crate::test_panels::Rig::start();
            let (conn, _peer) = crate::ipc::Conn::test_pair();
            let mut draws = || {
                let Some(Reply::Timings { timings }) = rig.state.handle_ipc(Request::Timings { quiet: true }, &conn) else { panic!("no timings") };
                timings.phases.iter().find(|p| p.name == "draws").map_or(0, |p| p.count)
            };
            // (Counting begins with the first ask.)
            draws();
            crate::render::add_part("draws", Duration::ZERO);
            assert_eq!([draws(), draws()], [1, 0]);
        });
    }

    /// The kernel's pressure files read: the ten-second averages of some
    /// task waiting and of all of them; a file with no `full` line (the
    /// processors' on older kernels) is 0 there.
    #[test]
    fn pressure_read() {
        let memory = "some avg10=43.21 avg60=12.00 avg300=3.10 total=1291937611\nfull avg10=12.50 avg60=4.00 avg300=1.00 total=819337426\n";
        assert_eq!(pressure_of(memory), (43.21, 12.5));
        assert_eq!(pressure_of("some avg10=0.15 avg60=0.57 avg300=2.97 total=24025628159\n"), (0.15, 0.0));
        assert_eq!(pressure_of(""), (0.0, 0.0));
        // What's said names only what was waited for.
        let said = pressure();
        assert!(said.starts_with("waited for over the last 10 s: ") || said.starts_with("nothing was waited for"), "{said}");
    }
}

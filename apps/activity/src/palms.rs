//! What the palm model makes of the touchpad's touches, live, for the
//! Touchpad card: Olo's touch filter (a libinput plugin) gives nothing
//! back but its log, so while the Inputs section shows, Activity follows
//! the pad's contacts as app_server reads them (`TouchContacts`, read
//! only while someone asks) and judges them as the filter does: the same
//! model (`olo_palm`, which the plugin agrees with), the same size rule.
//! Nothing runs while the section is hidden.

use std::{
    collections::{HashMap, VecDeque},
    os::unix::net::UnixStream,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use olo_protocol::{
    Client, ClientError, Event, EventKind, Reply, Request,
    touchpad::{PalmModel, TouchFilter},
};

const MINUTE: Duration = Duration::from_secs(60);

/// A lift is reported at once. Until then, group the model timings
/// into one report per second so a quiet pad needs no per-frame timer.
#[derive(Debug)]
pub struct Report {
    worker: std::thread::ThreadId,
    at: Instant,
    touches: u64,
    palms: u64,
    by_size: u64,
    times: Vec<u64>,
    model: bool,
}

/// A minute of the model's judging.
#[derive(Default)]
pub struct PalmStats {
    reports: VecDeque<Report>,
    /// Touches judged, and how many were palms (by their size alone
    /// among them).
    pub touches: u64,
    pub palms: u64,
    pub by_size: u64,
    /// The model's time a report (µs): typically, and the longest.
    pub us_p50: u64,
    pub us_max: u64,
    /// The model in use: none (size alone), or the person's / Olo's.
    pub model: bool,
}

impl PalmStats {
    pub fn add(&mut self, report: Report) {
        if self.reports.back().is_some_and(|old| old.worker != report.worker) {
            self.reports.clear();
        }
        self.discard_expired(report.at);
        self.model = report.model;
        if report.touches > 0 || !report.times.is_empty() {
            self.reports.push_back(report);
        }
        self.count();
    }

    /// Remove expired samples and return the next time the card can change.
    pub fn expire(&mut self, now: Instant) -> Option<Instant> {
        if self.discard_expired(now) {
            self.count();
        }
        self.reports.front().map(|report| report.at + MINUTE)
    }

    fn discard_expired(&mut self, now: Instant) -> bool {
        let before = self.reports.len();
        while self.reports.front().is_some_and(|report| report.at + MINUTE <= now) {
            self.reports.pop_front();
        }
        before != self.reports.len()
    }

    fn count(&mut self) {
        self.touches = self.reports.iter().map(|r| r.touches).sum();
        self.palms = self.reports.iter().map(|r| r.palms).sum();
        self.by_size = self.reports.iter().map(|r| r.by_size).sum();
        let mut times: Vec<u64> = self.reports.iter().flat_map(|r| r.times.iter().copied()).collect();
        self.us_max = times.iter().copied().max().unwrap_or(0);
        let middle = times.len() / 2;
        self.us_p50 = if times.is_empty() { 0 } else { *times.select_nth_unstable(middle).1 };
    }
}

/// The model the filter uses (app_server's `touch_filter::model_in_use`).
fn model_in_use(f: &TouchFilter, kind: olo_palm::Kind) -> Option<PalmModel> {
    f.use_palm_model.then(|| kind.model(f.palm_model.as_ref()))
}

/// Only the active Inputs worker can install or release its socket.
#[derive(Default, Clone)]
pub struct Watch(Arc<Mutex<Option<Subscription>>>);

struct Subscription {
    worker: std::thread::ThreadId,
    stop: Option<UnixStream>,
}

impl Drop for Subscription {
    fn drop(&mut self) {
        if let Some(stream) = self.stop.take() {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    }
}

impl Watch {
    /// Start (`on`) or stop following the touches.
    pub fn want(&self, on: bool, send: impl Fn(Report) + Send + 'static) {
        if on {
            let _ = self.start(Client::connect_until, send);
        } else {
            self.0.lock().unwrap_or_else(|e| e.into_inner()).take();
        }
    }

    /// A report may still be on its way when the person leaves Inputs.
    pub fn accepts(&self, report: &Report) -> bool {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|watch| watch.worker == report.worker)
    }

    fn start(&self, connect: impl FnOnce(Instant) -> Result<Client, ClientError> + Send + 'static, send: impl Fn(Report) + Send + 'static) -> Option<std::thread::JoinHandle<()>> {
        let mut open = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if open.is_some() {
            return None;
        }
        let owner = Arc::downgrade(&self.0);
        let worker = std::thread::Builder::new()
            .name("activity-palms".into())
            .spawn(move || {
                let id = std::thread::current().id();
                let ours = |watch: &Subscription| watch.worker == id;
                if let Ok(client) = connect(Instant::now() + Duration::from_secs(3))
                    && let Ok(stop) = client.closer()
                {
                    {
                        let Some(slot) = owner.upgrade() else { return };
                        let mut open = slot.lock().unwrap_or_else(|e| e.into_inner());
                        let Some(active) = open.as_mut().filter(|s| ours(s)) else { return };
                        active.stop = Some(stop);
                    }
                    follow(client, |stats| {
                        let active = owner.upgrade().is_some_and(|slot| slot.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(ours));
                        if active {
                            send(stats);
                        }
                    });
                }
                if let Some(slot) = owner.upgrade() {
                    slot.lock().unwrap_or_else(|e| e.into_inner()).take_if(|s| ours(s));
                }
            })
            .ok()?;
        *open = Some(Subscription { worker: worker.thread().id(), stop: None });
        Some(worker)
    }
}

fn follow(mut client: Client, send: impl Fn(Report)) {
    let filter = match client.request(&Request::GetSettings) {
        Ok(Reply::Settings { settings }) => settings.touchpad.filter,
        Ok(_) | Err(ClientError::Server(_)) => TouchFilter::default(),
        Err(_) => return,
    };
    match client.subscribe_to(&[EventKind::TouchContacts]) {
        Ok(()) => {}
        Err(ClientError::Server(_)) if client.subscribe().is_ok() => {}
        Err(_) => return,
    }
    // A quiet pad can stay idle for longer than setup's deadline.
    if client.clear_deadline().is_err() {
        return;
    }
    // (Each kind of pad its own model: known once the pad says what it is.)
    let mut model: Option<(olo_palm::Kind, Option<PalmModel>)> = None;
    let events = client.into_subscribed_events();
    let mut tracker = olo_palm::Tracker::default();
    // Each touch on the glass: whether it's been taken for a palm.
    let mut touching: HashMap<i32, (bool, bool)> = HashMap::new();
    let mut times = Vec::new();
    let mut last_sent = Instant::now() - Duration::from_secs(2);
    for event in events {
        let Ok(event) = event else { break };
        let Event::TouchContacts { pad, time_us, contacts, since_key_us, .. } = event else { continue };
        let started = Instant::now();
        tracker.since_key_us = since_key_us;
        let kind = olo_palm::Kind::of(&pad);
        if model.as_ref().map(|(k, _)| *k) != Some(kind) {
            model = Some((kind, model_in_use(&filter, kind)));
        }
        let model = model.as_ref().and_then(|(_, m)| m.as_ref());
        let frame = tracker.frame(&pad, time_us, &contacts);
        for (id, f, age_ms) in &frame {
            let e = touching.entry(*id).or_insert((false, false));
            if e.0 {
                continue;
            }
            let size = contacts.iter().find(|c| c.id == *id).map_or(0, |c| c.major.max(c.minor));
            if kind.sized() && filter.palm_size > 0 && size >= filter.palm_size as i32 {
                *e = (true, true);
            } else if let Some(m) = model
                && *age_ms >= m.min_age_ms
                && *age_ms <= m.decide_ms
                && olo_palm::score(m, f) > m.threshold
            {
                *e = (true, false);
            }
        }
        let took = started.elapsed().as_micros() as u64;
        let now = Instant::now();
        // Lifted: counted.
        let (mut touches, mut palms, mut by_size) = (0, 0, 0);
        touching.retain(|id, (palm, sized)| {
            let on = contacts.iter().any(|c| c.id == *id);
            if !on {
                touches += 1;
                palms += u64::from(*palm);
                by_size += u64::from(*sized);
            }
            on
        });
        if now - last_sent >= MINUTE {
            times.clear();
        }
        if model.is_some() {
            times.push(took);
        }
        // (Said as a touch lifts, else at most once a second.)
        if touches > 0 || now - last_sent >= Duration::from_secs(1) {
            last_sent = now;
            send(Report { worker: std::thread::current().id(), at: now, touches, palms, by_size, times: std::mem::take(&mut times), model: model.is_some() });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead as _, BufReader, Write as _},
        sync::mpsc,
        thread::{self, JoinHandle},
    };

    const GUARD: Duration = Duration::from_secs(10);

    struct Display(BufReader<UnixStream>);

    impl Display {
        fn request(&mut self) -> Request {
            let mut line = String::new();
            self.0.read_line(&mut line).unwrap();
            serde_json::from_str(&line).unwrap()
        }

        fn reply(&mut self, reply: Reply) {
            writeln!(self.0.get_mut(), "{}", serde_json::to_string(&reply).unwrap()).unwrap();
        }

        fn subscribe(&mut self) {
            self.reply(Reply::Settings { settings: Default::default() });
            assert!(matches!(self.request(), Request::SubscribeTo { events } if events == [EventKind::TouchContacts]));
            self.reply(Reply::Ok);
            self.reply(Reply::Event { event: Event::TouchContacts { pad: olo_protocol::touchpad::PadAxes::macbook(), time_us: 1, contacts: vec![], since_key_us: u64::MAX, button: false } });
        }

        fn expect_closed(&mut self) {
            self.0.get_mut().set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let mut line = String::new();
            assert_eq!(self.0.read_line(&mut line).expect("leaving Inputs kept the display connection open"), 0);
        }
    }

    fn inputs(watch: &Watch, send: impl Fn(Report) + Send + 'static) -> (Display, mpsc::Receiver<JoinHandle<()>>) {
        let (server, socket) = UnixStream::pair().unwrap();
        server.set_read_timeout(Some(GUARD)).unwrap();
        server.set_write_timeout(Some(GUARD)).unwrap();
        let (returned, started) = mpsc::channel();
        let ui = watch.clone();
        thread::spawn(move || {
            let connect = move |deadline| Ok(Client::from_connected_until(socket, deadline)?);
            let _ = returned.send(ui.start(connect, send).expect("the new Inputs watch did not start"));
        });
        let mut display = Display(BufReader::new(server));
        assert!(matches!(display.request(), Request::GetSettings));
        (display, started)
    }

    fn stopped(worker: JoinHandle<()>) {
        let (finished, done) = mpsc::channel();
        thread::spawn(move || {
            let _ = finished.send(worker.join());
        });
        done.recv_timeout(GUARD).expect("the old Inputs worker did not stop").unwrap();
    }

    #[test]
    fn the_last_minute_of_touches_expires_while_the_pad_is_quiet() {
        use olo_protocol::touchpad::{PadAxes, TouchContact};

        let watch = Watch::default();
        let (sent, reports) = mpsc::channel();
        let (mut display, worker) = inputs(&watch, move |report| sent.send(report).unwrap());
        display.subscribe();
        let deadline = Instant::now() + GUARD;
        let lifted = || loop {
            let report = reports.recv_timeout(deadline.saturating_duration_since(Instant::now())).expect("the display reported a lift");
            if report.touches != 0 {
                break report;
            }
        };
        let finger = TouchContact { id: 1, x: 100, y: 3200, major: 510, minor: 420, pressure: 80, ..Default::default() };
        let palm = TouchContact { id: 2, x: 4000, major: 2600, minor: 1300, ..finger };
        for (time_us, contacts) in [(10_000, vec![finger, palm]), (20_000, vec![palm]), (30_000, vec![])] {
            display.reply(Reply::Event { event: Event::TouchContacts { pad: PadAxes::macbook(), time_us, contacts, since_key_us: u64::MAX, button: false } });
        }
        let (mut first, mut last) = (lifted(), lifted());
        let start = Instant::now();
        first.at = start;
        last.at = start + Duration::from_secs(20);
        let mut stats = PalmStats::default();
        stats.add(first);
        stats.add(last);
        assert_eq!(stats.expire(start + Duration::from_secs(59)), Some(start + MINUTE));
        assert_eq!((stats.touches, stats.by_size), (2, 1));
        assert_eq!(stats.expire(start + MINUTE), Some(start + Duration::from_secs(80)));
        assert_eq!((stats.touches, stats.palms, stats.by_size), (1, 1, 1));
        assert_eq!(stats.expire(start + Duration::from_secs(80)), None);
        assert_eq!((stats.touches, stats.palms, stats.by_size, stats.us_p50, stats.us_max), (0, 0, 0, 0, 0));
        watch.want(false, |_| {});
        display.expect_closed();
        stopped(worker.recv_timeout(GUARD).unwrap());
    }

    #[test]
    fn inputs_can_close_while_the_display_is_still_reading_settings() {
        let watch = Watch::default();
        let (mut display, started) = inputs(&watch, |_| panic!("no contacts yet"));
        let worker = started.recv_timeout(Duration::from_secs(2)).expect("opening Inputs waited for the settings reply");
        watch.want(false, |_| {});
        display.expect_closed();
        stopped(worker);
    }

    #[test]
    fn a_stalled_subscription_releases_inputs_for_the_next_visit() {
        let watch = Watch::default();
        let (mut display, started) = inputs(&watch, |_| panic!("no subscription yet"));
        display.reply(Reply::Settings { settings: Default::default() });
        assert!(matches!(display.request(), Request::SubscribeTo { .. }));
        stopped(started.recv_timeout(GUARD).unwrap());
        display.expect_closed();
        let (mut next, worker) = inputs(&watch, |_| {});
        watch.want(false, |_| {});
        next.expect_closed();
        stopped(worker.recv_timeout(GUARD).unwrap());
    }

    #[test]
    fn returning_to_inputs_keeps_the_new_watch_until_the_section_closes() {
        let watch = Watch::default();
        let (sent, first) = mpsc::channel();
        let (resume, held) = mpsc::channel();
        let (mut previous, old) = inputs(&watch, move |_| {
            sent.send(()).unwrap();
            held.recv_timeout(GUARD).expect("the first report stayed blocked");
        });
        previous.subscribe();
        first.recv_timeout(GUARD).expect("no first report");
        watch.want(false, |_| {});
        previous.expect_closed();

        let (sent, second) = mpsc::channel();
        let (mut current, new) = inputs(&watch, move |stats| sent.send(stats).unwrap());
        current.subscribe();
        second.recv_timeout(GUARD).expect("no replacement report");
        resume.send(()).unwrap();
        stopped(old.recv_timeout(GUARD).unwrap());
        watch.want(false, |_| {});
        current.expect_closed();
        stopped(new.recv_timeout(GUARD).unwrap());
    }
}

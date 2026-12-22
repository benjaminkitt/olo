//! `olo-voice`: the voice processing service, and its command line.
//!
//! - `olo-voice --service`: run it (olo-session does, in a real session).
//! - `olo-voice --status [--json]`: what it's doing and its settings.
//! - `olo-voice --set KEY=VALUE…`: change a setting: `enabled`, `echo`,
//!   `normalize` (on/off), `mode` (calls/recording), `noise`
//!   (off/moderate/strong/full), `model` (deepfilternet3/low-delay).

mod engine;

use std::process::ExitCode;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use olo_protocol::voice::{Boosts, Mode, Model, NODE, Noise, Settings, State};
use olo_system::audio::{self, Devices, Kind};

fn main() -> ExitCode {
    olo_crash::install();
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt().with_env_filter(filter).with_writer(std::io::stderr).try_init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--service") => service(),
        Some("--status") => {
            let (state, settings) = (State::load(), Settings::load());
            if args.iter().any(|a| a == "--json") {
                let v = serde_json::json!({ "state": state, "settings": settings });
                println!("{v}");
            } else {
                print_status(&state, &settings);
            }
            ExitCode::SUCCESS
        }
        Some("--set") => match set(&args[1..]) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("olo-voice: {e}");
                ExitCode::from(2)
            }
        },
        _ => {
            eprintln!(
                "usage: olo-voice --service | --status [--json] | --set KEY=VALUE… (enabled, echo, normalize: on/off; mode: calls/recording; noise: off/moderate/strong/full; model: deepfilternet3/low-delay)"
            );
            ExitCode::from(2)
        }
    }
}

fn print_status(state: &State, settings: &Settings) {
    let on = |b: bool| if b { "on" } else { "off" };
    println!("voice processing: {}", on(settings.enabled));
    println!(
        "  mode: {}, noise: {} ({}), echo cancellation: {}, level: {}",
        settings.mode.label(),
        settings.noise.label(),
        settings.model.label(),
        on(settings.echo_cancellation),
        on(settings.normalize)
    );
    if state.pid == 0 {
        println!("  service: not running");
        return;
    }
    if let Some(e) = &state.error {
        println!("  error: {e}");
    }
    if let Some(m) = &state.microphone {
        println!("  listening to: {} ({m})", state.microphone_label.as_deref().unwrap_or(m));
    }
    println!(
        "  {}; echo cancelling now: {}; adds {} ms; a frame takes {} µs; dropouts: {}",
        if state.active { "recording" } else { "idle" },
        on(state.echo_cancelling),
        state.latency_ms,
        state.frame_us,
        state.dropouts
    );
}

fn set(pairs: &[String]) -> Result<(), String> {
    let mut s = Settings::load();
    for pair in pairs {
        let (k, v) = pair.split_once('=').ok_or_else(|| format!("{pair}: KEY=VALUE"))?;
        let flag = || match v {
            "on" | "true" | "yes" | "1" => Ok(true),
            "off" | "false" | "no" | "0" => Ok(false),
            _ => Err(format!("{k}: on or off")),
        };
        match k {
            "enabled" => s.enabled = flag()?,
            "echo" => s.echo_cancellation = flag()?,
            "normalize" => s.normalize = flag()?,
            "mode" => s.mode = Mode::ALL.into_iter().find(|m| m.label().eq_ignore_ascii_case(v)).ok_or("mode: calls or recording")?,
            "noise" => {
                s.noise = match v {
                    "voice-only" | "full" => Noise::Full,
                    _ => Noise::ALL.into_iter().find(|n| n.label().eq_ignore_ascii_case(v)).ok_or("noise: off, moderate, strong or full")?,
                }
            }
            "model" => {
                s.model = match v {
                    "ll" | "deepfilternet3-ll" => Model::LowDelay,
                    _ => Model::ALL.into_iter().find(|m| m.word() == v || m.label().eq_ignore_ascii_case(v)).ok_or("model: deepfilternet3 or low-delay")?,
                }
            }
            _ => return Err(format!("{k}: enabled, echo, normalize, mode, noise or model")),
        }
    }
    s.save().map_err(|e| e.to_string())
}

enum Event {
    Devices(Option<Devices>),
    Settings,
    Engine(u64),
    EngineExited(u64, String),
    Quit,
}

struct RunningEngine {
    id: u64,
    engine: engine::Engine,
    config: engine::Config,
    last_frames: (u64, u64),
    reset_volume: bool,
    /// After a reset whose write failed: when it is next tried, and the
    /// pause that led there.
    reset_retry: Option<(Instant, Duration)>,
}

/// The pause before a reset whose write failed is tried again, and before
/// a mute the service has not read back is written again ([`Mutes`]). It
/// doubles at each failure, up to the longest. The first is also how long
/// an unmute has to show, and a write of the service's that was never read
/// back to come to show.
const RESET_RETRY: (Duration, Duration) = (Duration::from_secs(2), Duration::from_secs(32));

fn service() -> ExitCode {
    // Olo's audio tier, before any thread starts (they inherit it,
    // PipeWire's too; its own are made realtime besides).
    if let Err(e) = olo_system::priority::raise_self(olo_protocol::performance::AUDIO_NICE) {
        tracing::info!("voice: can't raise its priority: {e}");
    }
    // (Its sound thread is realtime while anything records: no page of
    // it waited for.)
    olo_system::realtime::keep_in_memory("the voice service");
    let (tx, rx) = mpsc::channel();
    on_signals(tx.clone());
    std::thread::Builder::new()
        .name("devices".into())
        .spawn({
            let tx = tx.clone();
            move || audio::watch_devices_raw(move |d| _ = tx.send(Event::Devices(d)))
        })
        .expect("thread");
    let _watch = olo_kit_base::watch::watch([Settings::path(), Boosts::path()], {
        let tx = std::sync::Mutex::new(tx.clone());
        move |_| _ = tx.lock().unwrap().send(Event::Settings)
    });

    let (mut settings, mut boosts) = (Settings::load(), Boosts::load());
    let mut devices: Option<Devices> = None;
    // The microphone chosen before a restart or an upgrade (the state file
    // outlives its process), and how loud a voice came in from it.
    let before = std::fs::read_to_string(State::path()).ok().and_then(|t| serde_json::from_str::<State>(&t).ok()).unwrap_or_default();
    let mut microphone = before.microphone;
    // How loud a voice came in from each microphone heard (dB).
    let mut heard: std::collections::BTreeMap<String, f32> = microphone.clone().zip(before.speech_db).into_iter().collect();
    let mut engine: Option<RunningEngine> = None;
    let mut next_engine = 0;
    let mut retry_at: Option<Instant> = None;
    let mut state = State { pid: std::process::id(), ..State::default() };
    let mut mutes = Mutes::default();
    // The output the microphone can hear, as the device list last had it.
    // With the microphone and its label it is the route a running engine
    // keeps while the list is away.
    let mut speakers: Option<String> = None;

    loop {
        // Until the first of: an engine to start again, a reset or a mute
        // to write again, and (while something records) the figures to say.
        let reset_at = engine.as_ref().and_then(|e| e.reset_retry).map(|(at, _)| at);
        let mute_at = mutes.wake_at(devices.as_ref().filter(|_| state.running), microphone.as_deref());
        let wait = [retry_at, reset_at, mute_at].into_iter().flatten().map(|t| t.saturating_duration_since(Instant::now())).chain(state.active.then_some(Duration::from_secs(2))).min();
        let event = match wait {
            Some(wait) => match rx.recv_timeout(wait) {
                Ok(event) => Some(event),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => Some(Event::Quit),
            },
            None => Some(rx.recv().unwrap_or(Event::Quit)),
        };
        match event {
            Some(Event::Devices(d)) => {
                if devices.is_none() || d.is_none() {
                    retry_at = None;
                    // (A list that is back says anew whether the sound
                    // server takes a write.)
                    if let Some(e) = &mut engine {
                        e.reset_retry = None;
                    }
                }
                devices = d;
            }
            Some(Event::Settings) => (settings, boosts) = (Settings::load(), Boosts::load()),
            Some(Event::Engine(id)) if engine.as_ref().is_some_and(|e| e.id == id) => {}
            Some(Event::EngineExited(id, error)) if engine.as_ref().is_some_and(|e| e.id == id) => {
                engine = None;
                mutes.stopped();
                state.error = Some(error);
                // The Pulse connection can outlive this engine. Leave time
                // for its devices to change before using the same list again.
                retry_at = Some(Instant::now() + Duration::from_secs(3));
            }
            Some(Event::Engine(_) | Event::EngineExited(..)) => continue,
            None => {}
            Some(Event::Quit) => break,
        }

        let default_in = devices.as_ref().and_then(|d| d.default_device(Kind::Input)).map(|x| x.name.clone());
        if let Some(d) = &devices {
            let real = |n: &str| n != NODE && d.inputs.iter().any(|i| i.name == n);
            // The person (or something) chose a microphone: that's the one.
            if let Some(def) = default_in.as_deref().filter(|n| real(n)) {
                microphone = Some(def.to_owned());
            }
            if !microphone.as_deref().is_some_and(real) {
                microphone = d.inputs.iter().find(|i| i.name != NODE).map(|i| i.name.clone());
            }
            state.microphone_label = microphone.as_ref().and_then(|m| d.inputs.iter().find(|i| &i.name == m)).map(|i| i.description.clone());
            state.microphone = microphone.clone();
            speakers = d.default_device(Kind::Output).filter(|o| !o.private).map(|o| o.name.clone());
        }
        state.boost_db = state.microphone.as_deref().map_or(0.0, |m| boosts.of(m));

        if !settings.enabled || (devices.is_some() && microphone.is_none()) {
            give_back(engine.take(), &default_in, &microphone);
            mutes.stopped();
            retry_at = None;
            state.error = settings.enabled.then(|| "no microphone".into());
        } else if let Some(microphone) = microphone.as_ref().filter(|_| devices.is_some() || engine.is_some()) {
            // (Without a device list an engine is not started, but one that
            // runs takes a change of settings or boost on the route it has.
            // It waited for the list, which the Pulse server's loss keeps
            // away for seconds, or for good while PipeWire itself is well.)
            let want = engine::Config {
                microphone: microphone.clone(),
                label: state.microphone_label.clone().unwrap_or_default(),
                speakers: speakers.clone().filter(|_| settings.echo_cancellation),
                settings,
                boost_db: state.boost_db,
            };
            match &mut engine {
                None if retry_at.is_none_or(|t| Instant::now() >= t) => {
                    retry_at = None;
                    let id = next_engine;
                    next_engine += 1;
                    let tx = tx.clone();
                    let started = engine::Engine::start(want.clone(), move |notice| {
                        let event = match notice {
                            engine::Notice::Changed => Event::Engine(id),
                            engine::Notice::Exited(error) => Event::EngineExited(id, error),
                        };
                        let _ = tx.send(event);
                    });
                    engine = Some(RunningEngine { id, engine: started, config: want, last_frames: (0, 0), reset_volume: false, reset_retry: None });
                }
                Some(e) if e.config != want => {
                    e.engine.reconfigure(want.clone());
                    e.config = want;
                }
                _ => {}
            }
        } else if engine.is_none() {
            retry_at = None;
            state.error = Some("no sound server".into());
        }

        if let Some(RunningEngine { engine, config, last_frames, reset_volume: reset_pending, reset_retry, .. }) = &mut engine {
            use std::sync::atomic::Ordering::Relaxed;
            state.running = engine.stats.ready.load(Relaxed);
            // (Asked for, and while something records, the speakers' monitor
            // linked too.)
            state.echo_cancelling = state.running && config.speakers.is_some() && !engine.stats.echo_lost.load(Relaxed);
            state.error = None;
            let was = state.active;
            state.active = engine.stats.active.load(Relaxed);
            *reset_pending = !state.active && (was || *reset_pending);
            let listed = devices.as_ref().filter(|_| state.running);
            if let Some(d) = listed {
                // Ours, once it's there, is where recordings come from.
                if d.inputs.iter().any(|i| i.name == NODE)
                    && default_in.as_deref() != Some(NODE)
                    && let Err(e) = audio::set_default(Kind::Input, NODE)
                {
                    tracing::warn!("voice: can't make the processed microphone the default: {e}");
                }
            }
            let mut read = || audio::devices_raw().map_err(|e| tracing::warn!("voice: can't read the devices' mutes: {e}")).ok();
            let mut write = |name: &str, muted: bool| audio::set_device_muted(Kind::Input, name, muted).map_err(|e| tracing::warn!("voice: {name}'s mute: {e}")).is_ok();
            // Just made: to 100%, by the reset below. (With no list too,
            // which `Mutes` has to know of.)
            if let Some(m) = &microphone
                && mutes.pass(listed, m, &mut Instant::now, &mut read, &mut write)
            {
                *reset_pending = true;
            }
            // The reset, kept until it is written. Not under a recording,
            // asked of the engine now: the calls above each took a moment
            // of the sound server, and an app that began to record
            // meanwhile has set its gain (a recording seen at the next pass
            // ends the reset, above). A source not in the list yet is tried
            // when the list has it. A write that failed is tried again by
            // itself after a pause: the list says nothing more of a source
            // nothing changes, and the reset stayed until the next
            // recording, which began at the last app's gain.
            let due = *reset_pending && !engine.stats.active.load(Relaxed);
            match listed.filter(|d| due && d.inputs.iter().any(|i| i.name == NODE)) {
                Some(d) if reset_retry.is_none_or(|(at, _)| Instant::now() >= at) => match reset_volume(d, || engine.stats.active.load(Relaxed)) {
                    Reset::Written => (*reset_pending, *reset_retry) = (false, None),
                    // (The next pass sees the recording, which ends the reset.)
                    Reset::Recording => *reset_retry = None,
                    Reset::Failed => {
                        let pause = reset_retry.map_or(RESET_RETRY.0, |(_, pause)| (pause * 2).min(RESET_RETRY.1));
                        *reset_retry = Some((Instant::now() + pause, pause));
                    }
                },
                Some(_) => {}
                None => *reset_retry = None,
            }
            state.dropouts = engine.stats.dropouts.load(Relaxed);
            state.latency_ms = (engine.stats.latency_samples.load(Relaxed) as u64 * 1000 / 48_000) as u32;
            let now = (engine.stats.frames.load(Relaxed), engine.stats.frame_ns.load(Relaxed));
            if now.0 > last_frames.0 {
                state.frame_us = ((now.1 - last_frames.1) / (now.0 - last_frames.0) / 1000) as u32;
            }
            *last_frames = now;
            if let Some(m) = &microphone
                && let Some(db) = engine.stats.speech_db(m)
            {
                heard.insert(m.clone(), db);
            }
        } else {
            state.running = false;
            state.active = false;
            state.echo_cancelling = false;
            state.latency_ms = 0;
            state.frame_us = 0;
            state.dropouts = 0;
        }
        state.speech_db = microphone.as_ref().and_then(|m| heard.get(m)).copied();
        let _ = state.save();
    }

    // Leaving: the microphone goes back to being the default itself.
    let default_in = devices.as_ref().and_then(|d| d.default_device(Kind::Input)).map(|x| x.name.clone());
    give_back(engine.take(), &default_in, &microphone);
    let _ = std::fs::remove_file(State::path());
    ExitCode::SUCCESS
}

/// A device the service wrote and has not read back settled since.
#[derive(Debug, Clone, Copy)]
struct Guard {
    /// What the service last wrote to the device.
    wanted: bool,
    /// The sound server took that write. One it did not take is confirmed
    /// by no read: it is written again.
    taken: bool,
    /// The write before that one was never read back and may still come to
    /// show. A read proves nothing of the device until the pause is over.
    doubt: bool,
    /// The pause's end, counted from the write's return: when a mute not
    /// read back is written again, when an unmute not read back counts for
    /// a mute, and when a device in doubt is read again.
    until: Instant,
    pause: Duration,
}

/// Whether the source and `microphone` are muted, as `d` has them.
fn muted(d: &Devices, microphone: &str) -> Option<[bool; 2]> {
    let of = |name: &str| d.inputs.iter().find(|i| i.name == name).map(|i| i.volume.muted);
    Some([of(NODE)?, of(microphone)?])
}

/// The processed source's mute is its microphone's, both ways (Ben,
/// 2026-11-09: "it just kept telling me that the device was muted and i
/// couldn't change that but in olo prefs it said it was not muted"): Olo
/// shows the microphone in the source's place, so a mute of the source's
/// own (an app's, the microphone key's) was out of sight and out of reach.
///
/// Its volume isn't: that's the app recording's own, for its automatic
/// gain control, applied after the processing as PipeWire applies any
/// source's (and put back to 100% once nothing records: `reset_volume`).
/// It was the microphone's too, and the engine made up what PipeWire took
/// off, so an app's gain control (Chrome's, every WebRTC call's) never
/// heard its change take effect: on a call on 2026-11-09 it stepped the
/// microphone down 6% every few seconds, 71% to 29%, its floor, as WebRTC
/// does when it hears clipping, while the level stage made the loss up
/// again digitally, noise and all.
///
/// A decision is not done when it is written. The write can fail, and
/// when the sound server takes it, a device list in hand was still read
/// before it. Taken at its word, such a list said the source was not
/// muted, which read as someone unmuting it, and the service unmuted the
/// microphone a person had just muted. So:
///
/// - The watcher's list is only a hint. It can be seconds old (its query
///   makes four requests of the sound server). When it shows a mute
///   changed, the service reads the devices itself and decides on that
///   read, which began after every write of its own had returned.
/// - A device the service wrote has a [`Guard`] until a read shows it as
///   written. Until then nothing is read from it: only a device with no
///   guard that reads otherwise than decided was changed by someone. A
///   guard is kept by the device's name, when another microphone is chosen
///   and when the engine stops, so a microphone taken up again is not
///   trusted while a write to it is unsettled: both are muted.
/// - A write the server did not take confirms nothing. A mute is written
///   again after a pause ([`RESET_RETRY`]), whatever the read shows.
/// - An unmute is written once, in the pass that decides it, and by no
///   timer: a write that failed may have reached the device all the same,
///   and a second one could undo a mute made since. Not taken, both are
///   muted in that pass. Not read back by a read begun after its pause,
///   both are muted then.
/// - A decision that turns while a write for the last one is unsettled
///   (the microphone unmuted and muted again at once) writes that device
///   again and puts it in doubt: it may read as now decided and, a moment
///   later, as the late write left it. It is confirmed only by a read
///   begun after its pause.
/// - The service reads again by itself when a guard's pause is over, and
///   after a pause while its read and the watcher's list do not agree or
///   a read failed. A list that comes to agree ends that pause. With no
///   guard and the two agreeing it reads nothing and wakes for nothing.
/// - A list with both devices after a gap counts as new, even when it is
///   the one from before. The service reads at once if its mutes are not
///   those it last read, if the microphone is not decided yet, or if a
///   retry is due. A settled pair that comes back unchanged brings no read.
/// - A read that lacks the source or the microphone decides nothing, but it
///   can end the other's guard. What was last read is forgotten then, so
///   the next change of the list brings a read.
/// - What was decided for a microphone ends when another is chosen, read
///   or not. The first taken up again is followed anew.
///
/// In doubt the microphone stays muted.
#[derive(Debug, Default)]
struct Mutes {
    /// The microphone followed, and whether it and the source are to be
    /// muted: `None` until a read of that microphone has decided it.
    followed: Option<(String, Option<bool>)>,
    guards: std::collections::BTreeMap<String, Guard>,
    /// What the service last read of the source and that microphone. A list
    /// that shows the same brings no read: it would decide nothing new.
    /// `None` after a read that lacked one of them.
    read: Option<[bool; 2]>,
    /// The microphone and the watcher's mutes of the last pass. The same
    /// again bring no read before its time: the service makes a pass at
    /// every event, and every two seconds while something records. `None`
    /// after a pass with no list, or one that lacks either: whatever was
    /// changed meanwhile, the next list is news.
    asked: Option<(String, [bool; 2])>,
    /// When the service reads again by itself: a guard's pause over, or the
    /// time below.
    again: Option<Instant>,
    /// Why the last read settled nothing, and the pause after it.
    unsettled: Option<(Unsettled, Duration)>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Unsettled {
    /// The read failed, or lacked the source or the microphone.
    Failed,
    /// The watcher's list did not agree with it. (It may have caught a
    /// state the watcher never reports, changed back before it looked.)
    Disagrees,
}

impl Mutes {
    /// A pass of the service with the watcher's list `hint`, if there is
    /// one. Whether the source is followed for the first time: just made,
    /// it is then put to 100% as after a recording, and so not under an app
    /// that records from it already, which has set its gain.
    ///
    /// `now` is the clock. It is read before the service's own read, which
    /// is what a pause is over for or not, and again when each write has
    /// returned, where the next pause starts: a sound server slow to answer
    /// does not use a pause up. `read` reads the devices, and `write` mutes
    /// or unmutes one by name and says whether the sound server took it.
    fn pass(&mut self, hint: Option<&Devices>, microphone: &str, now: &mut dyn FnMut() -> Instant, read: &mut dyn FnMut() -> Option<Devices>, write: &mut dyn FnMut(&str, bool) -> bool) -> bool {
        // Another microphone: what was decided for the last one ends here,
        // before anything can fail. Kept until a read of the new one, it
        // outlived every read that failed, and the source unmuted for the
        // new microphone unmuted the last one when that was chosen again.
        // (The source is still the one followed: it was not just made.)
        if let Some(followed) = self.followed.as_mut().filter(|(followed, _)| followed != microphone) {
            *followed = (microphone.to_owned(), None);
            self.read = None;
        }
        let Some(hinted) = hint.and_then(|d| muted(d, microphone)) else {
            // (What is decided waits as it is, its pauses too.)
            self.asked = None;
            return false;
        };
        let before = now();
        let was = self.followed.as_ref().and_then(|(_, muted)| *muted);
        // Read: when its time has come, or for a microphone not followed
        // yet or mutes other than the service last read, if the watcher's
        // list is news since the last pass. (Since the last pass, not the
        // last read: a list that went back to what was read and changed
        // again is news.)
        let due = self.again.is_some_and(|at| before >= at);
        let news = self.asked.as_ref().is_none_or(|(asked, mutes)| asked != microphone || *mutes != hinted);
        if news {
            self.asked = Some((microphone.to_owned(), hinted));
        }
        let pair = [NODE, microphone];
        if !due && !(news && (was.is_none() || self.read != Some(hinted))) {
            // The list has come to what the service read: only the guards
            // are left to wait for. (None of their times is past: `again`
            // was the earliest of them all, and it is not due.)
            if self.read == Some(hinted) && matches!(self.unsettled, Some((Unsettled::Disagrees, _))) {
                self.unsettled = None;
                self.again = self.pauses(pair).min();
            }
            return false;
        }
        let devices = read();
        if let Some(d) = &devices {
            // A guard goes when the device reads as written: of a write
            // the sound server took, and after the pause if it is in
            // doubt. A device that is away keeps its guard through the
            // pause, and the two followed keep theirs until they are back.
            self.guards.retain(|name, guard| match d.inputs.iter().find(|i| &i.name == name) {
                Some(input) => !(guard.taken && guard.wanted == input.volume.muted && (!guard.doubt || before >= guard.until)),
                None => name == NODE || name == microphone || before < guard.until,
            });
        }
        let Some(listed) = devices.as_ref().and_then(|d| muted(d, microphone)) else {
            // A guard's pause that ends sooner keeps its time, also when it
            // ended during this read, which began too early for it. (One
            // over before the read waits for the retry: the service would
            // read again without end.)
            let retry = now() + self.unsettle(Unsettled::Failed);
            self.again = self.pauses(pair).filter(|until| *until > before).chain([retry]).min();
            // (A read that lacked one of them may have ended the other's
            // guard, and a change of that one is then someone's.)
            if devices.is_some() {
                self.read = None;
            }
            return false;
        };
        let guarded = pair.map(|name| self.guards.contains_key(name));
        let mut muted = match was {
            // The source just made (WirePlumber puts nothing of its own
            // back: `state.restore-props`), or another microphone: the
            // microphone's own mute, unless a write to it is unsettled.
            None => guarded[1] || listed[1],
            // One of them was changed by someone: the source (an app's
            // mute, the microphone key) and the microphone takes it, or the
            // microphone (Olo's controls show it) and the source does.
            Some(muted) if (0..2).any(|i| !guarded[i] && listed[i] != muted) => !muted,
            Some(false) if pair.iter().any(|name| self.guards.get(*name).is_some_and(|guard| before >= guard.until)) => {
                tracing::warn!("voice: {microphone} and the source did not read back unmuted: muted");
                true
            }
            Some(muted) => muted,
        };
        let read = [(NODE, listed[0]), (microphone, listed[1])];
        if !self.write(read, muted, was != Some(muted), before, now, write) && !muted {
            // (An unmute the sound server did not take.)
            muted = true;
            self.write(read, muted, true, before, now, write);
        }
        if was != Some(muted) {
            tracing::info!("voice: the source and {microphone}: {}", if muted { "muted" } else { "not muted" });
        }
        let first = self.followed.is_none();
        self.followed = Some((microphone.to_owned(), Some(muted)));
        self.read = Some(listed);
        let retry = if hinted == listed {
            self.unsettled = None;
            None
        } else {
            Some(now() + self.unsettle(Unsettled::Disagrees))
        };
        self.again = self.pauses(pair).chain(retry).min();
        first
    }

    /// When the pauses of the pair's guards end.
    fn pauses(&self, pair: [&str; 2]) -> impl Iterator<Item = Instant> {
        pair.into_iter().filter_map(|name| self.guards.get(name)).map(|guard| guard.until)
    }

    /// The pause after a read that settled nothing: twice the last one
    /// while the reason stays the same.
    fn unsettle(&mut self, why: Unsettled) -> Duration {
        let pause = self.unsettled.filter(|(was, _)| *was == why).map_or(RESET_RETRY.0, |(_, pause)| (pause * 2).min(RESET_RETRY.1));
        self.unsettled = Some((why, pause));
        pause
    }

    /// `muted` written to each of the pair that needs it, the pair as it
    /// was `read`: whether the sound server took every write. With the
    /// decision `turned`, a device with a guard is written again whatever
    /// was read of it, and is in doubt. Otherwise a guard whose pause is
    /// over is written again, and a device with no guard is written when it
    /// reads otherwise.
    fn write(&mut self, read: [(&str, bool); 2], muted: bool, turned: bool, before: Instant, now: &mut dyn FnMut() -> Instant, write: &mut dyn FnMut(&str, bool) -> bool) -> bool {
        let mut all = true;
        for (name, listed) in read {
            let guard = self.guards.get(name).copied();
            match guard {
                Some(guard) if !turned && before < guard.until => continue,
                None if listed == muted => continue,
                _ => {}
            }
            let taken = write(name, muted);
            all &= taken;
            // (Written again and not taken, or after a write that was
            // taken and did not show: twice the pause.)
            let again = guard.filter(|guard| !turned && (guard.taken || !taken));
            let pause = again.map_or(RESET_RETRY.0, |guard| (guard.pause * 2).min(RESET_RETRY.1));
            self.guards.insert(name.to_owned(), Guard { wanted: muted, taken, doubt: guard.is_some_and(|guard| turned || guard.doubt), until: now() + pause, pause });
        }
        all
    }

    /// The engine stopped, and its source went with it. A write to a
    /// microphone that is unsettled stays so.
    fn stopped(&mut self) {
        self.guards.remove(NODE);
        (self.followed, self.read, self.asked, self.again, self.unsettled) = (None, None, None, None, None);
    }

    /// When the service wakes itself to read the mutes again, and only
    /// while [`Mutes::pass`] would read: with a device list that has the
    /// source and the microphone. Otherwise the time waits, and one already
    /// past would wake the service without end.
    fn wake_at(&self, hint: Option<&Devices>, microphone: Option<&str>) -> Option<Instant> {
        muted(hint?, microphone?)?;
        self.again
    }
}

/// The source's volume back to 100%, as it's made and once nothing records
/// from it (PipeWire pauses it a few seconds after: its suspend timeout):
/// what an app's gain control left it at isn't the next recording's.
///
/// Written whatever level the list says. The list is read 30 ms after the
/// sound server's news of a change, so at a recording's end it often still
/// had 100% for a source its app had just turned down: compared with that,
/// nothing was written, and the next recording began at that app's gain.
///
/// `recording` is asked once the sound server is reached, right before the
/// write: reaching it takes a moment, and an app that began to record in
/// it has set its gain.
fn reset_volume(d: &Devices, recording: impl FnOnce() -> bool) -> Reset {
    let Some(source) = d.inputs.iter().find(|i| i.name == NODE) else { return Reset::Failed };
    match audio::set_device_volume_unless(Kind::Input, NODE, 1.0, source.channels, recording) {
        Ok(true) => {
            if (source.volume.level - 1.0).abs() >= 0.005 {
                tracing::info!("voice: the source back to 100% from {}%", (source.volume.level * 100.0).round());
            }
            Reset::Written
        }
        Ok(false) => Reset::Recording,
        Err(e) => {
            tracing::warn!("voice: the source's volume: {e}");
            Reset::Failed
        }
    }
}

/// How a reset of the source's volume went ([`reset_volume`]).
enum Reset {
    Written,
    /// Not written: something began to record from the source meanwhile.
    Recording,
    Failed,
}

/// Stop processing; if ours was the default, the microphone is again.
fn give_back(engine: Option<RunningEngine>, default_in: &Option<String>, microphone: &Option<String>) {
    if default_in.as_deref() == Some(NODE)
        && let Some(m) = microphone
    {
        let _ = audio::set_default(Kind::Input, m);
    }
    drop(engine);
}

/// SIGTERM and SIGINT: leave tidily (the microphone given back). SIGURG,
/// after an upgrade (olo-session sends it to the programs it replaced):
/// start again as the new version.
fn on_signals(tx: mpsc::Sender<Event>) {
    static FD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);
    extern "C" fn on_signal(sig: libc::c_int) {
        let fd = FD.load(std::sync::atomic::Ordering::Relaxed);
        if fd >= 0 {
            let b = sig as u8;
            // SAFETY: write(2) is async-signal-safe.
            unsafe { libc::write(fd, [b].as_ptr().cast(), 1) };
        }
    }
    let mut fds = [0; 2];
    // SAFETY: a pipe and signal handlers that only write to it.
    unsafe {
        if libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) != 0 {
            return;
        }
        FD.store(fds[1], std::sync::atomic::Ordering::Relaxed);
        for sig in [libc::SIGURG, libc::SIGTERM, libc::SIGINT] {
            libc::signal(sig, on_signal as *const () as libc::sighandler_t);
        }
    }
    let read = fds[0];
    std::thread::Builder::new()
        .name("signals".into())
        .spawn(move || {
            loop {
                let mut b = [0u8; 1];
                // SAFETY: reading one byte into our buffer.
                if unsafe { libc::read(read, b.as_mut_ptr().cast(), 1) } != 1 {
                    return;
                }
                if b[0] as i32 != libc::SIGURG {
                    let _ = tx.send(Event::Quit);
                    continue;
                }
                let exe = std::fs::read_link("/proc/self/exe").unwrap_or_default();
                let Some(path) = exe.to_str().and_then(|p| p.strip_suffix(" (deleted)")) else { continue };
                tracing::info!("voice: upgraded: starting again as the new version");
                let e = olo_kit_base::exec_self(std::process::Command::new(path).args(std::env::args_os().skip(1)));
                tracing::warn!("voice: couldn't start the new version: {e}");
            }
        })
        .expect("thread");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(source: bool, mic: bool) -> Devices {
        let input = |name: &str, muted| audio::Device {
            name: name.into(),
            description: String::new(),
            volume: audio::Volume { level: 1.0, muted },
            channels: 1,
            is_default: false,
            bluetooth: None,
            private: false,
        };
        Devices { inputs: vec![input(NODE, source), input("mic", mic), input("airpods", false), input("headset", true)], ..Devices::default() }
    }

    /// A device list that lacks the input `name`.
    fn without(name: &str, mut list: Devices) -> Devices {
        list.inputs.retain(|i| i.name != name);
        list
    }

    /// A pass of the service: the watcher's list has the source and "mic"
    /// muted as `hint` says, and the service's own read, if it makes one,
    /// gives `read` (`None`: it fails). What the pass wrote, the source or
    /// a microphone muted or not, the sound server taking it or not.
    fn pass(mutes: &mut Mutes, microphone: &str, hint: (bool, bool), read: Option<(bool, bool)>, at: Instant, taken: bool) -> Vec<(String, bool)> {
        given(mutes, microphone, Some(&list(hint.0, hint.1)), read.map(|(source, mic)| list(source, mic)), at, taken).1
    }

    /// The same with any lists, or none. Also whether the pass said that
    /// the source was just made.
    fn given(mutes: &mut Mutes, microphone: &str, hint: Option<&Devices>, read: Option<Devices>, at: Instant, taken: bool) -> (bool, Vec<(String, bool)>) {
        let mut written = Vec::new();
        let made = mutes.pass(hint, microphone, &mut || at, &mut || read.clone(), &mut |name, muted| {
            written.push((if name == NODE { "source" } else { name }.to_owned(), muted));
            taken
        });
        (made, written)
    }

    /// A pass in which the watcher's list and the service's read agree.
    fn both(mutes: &mut Mutes, microphone: &str, listed: (bool, bool), at: Instant, taken: bool) -> Vec<(String, bool)> {
        pass(mutes, microphone, listed, Some(listed), at, taken)
    }

    /// A pass that must neither read the devices nor write to one.
    fn rests(mutes: &mut Mutes, hint: &Devices, at: Instant) {
        mutes.pass(Some(hint), "mic", &mut || at, &mut || panic!("the devices read"), &mut |name, muted| panic!("{name} written {muted}"));
    }

    fn wakes(mutes: &Mutes, hint: (bool, bool)) -> Option<Instant> {
        mutes.wake_at(Some(&list(hint.0, hint.1)), Some("mic"))
    }

    /// Reads for the list `hint` that fail from `t` on, each when the pause
    /// after the last one is over, until the pause is the longest: when that
    /// one ends.
    fn failing(mutes: &mut Mutes, hint: (bool, bool), t: Instant) -> Instant {
        let mut at = t;
        for pause in [2, 4, 8, 16, 32].map(Duration::from_secs) {
            assert_eq!(pass(mutes, "mic", hint, None, at, true), NOTHING);
            assert_eq!(wakes(mutes, hint), Some(at + pause), "the pause of {pause:?}");
            at += pause;
        }
        at
    }

    fn wrote(name: &str, muted: bool) -> Vec<(String, bool)> {
        vec![(name.to_owned(), muted)]
    }

    fn muted_both() -> Vec<(String, bool)> {
        vec![("source".to_owned(), true), ("mic".to_owned(), true)]
    }

    const NOTHING: Vec<(String, bool)> = Vec::new();
    const PAUSE: Duration = RESET_RETRY.0;

    /// The microphone's, unless the source was muted or unmuted since they
    /// were the same; WirePlumber's or a stale state never wins at the
    /// start. Volume isn't followed: an app's gain control is its own. At
    /// rest the service neither reads the devices nor wakes for them.
    #[test]
    fn the_source_and_its_microphone_are_muted_as_one() {
        let (t, mut m) = (Instant::now(), Mutes::default());
        // New: the microphone's, whatever the source came up as.
        assert_eq!(both(&mut m, "mic", (true, false), t, true), wrote("source", false));
        assert_eq!(both(&mut m, "mic", (false, false), t, true), NOTHING);
        // Muted on the source (an app, the microphone key): the microphone too.
        assert_eq!(both(&mut m, "mic", (true, false), t, true), wrote("mic", true));
        assert_eq!(both(&mut m, "mic", (true, true), t, true), NOTHING);
        // Unmuted on the microphone (Preferences, Deskbar): the source too.
        assert_eq!(both(&mut m, "mic", (true, false), t, true), wrote("source", false));
        assert_eq!(both(&mut m, "mic", (false, false), t, true), NOTHING);
        // Both as left: no wake, and a list that changes neither mute (a
        // volume moved) has the service read nothing.
        assert_eq!(wakes(&m, (false, false)), None);
        rests(&mut m, &list(false, false), t + RESET_RETRY.1);
        // Another microphone: its own. (The list has it not muted.)
        assert_eq!(both(&mut m, "mic", (true, true), t, true), NOTHING);
        assert_eq!(both(&mut m, "airpods", (true, true), t, true), wrote("source", false));
    }

    /// A person muted the microphone, and the source's mute did not reach
    /// the sound server. At the next pass the source still read as not
    /// muted, which was taken for someone unmuting it: the microphone was
    /// unmuted. So it was for a microphone muted when it is first followed.
    #[test]
    fn a_mute_whose_write_failed_is_not_taken_for_an_unmute() {
        for new in [false, true] {
            let (t, mut m) = (Instant::now(), Mutes::default());
            if !new {
                assert_eq!(both(&mut m, "mic", (false, false), t, true), NOTHING);
            }
            assert_eq!(both(&mut m, "mic", (false, true), t, false), wrote("source", true), "newly followed: {new}");
            rests(&mut m, &list(false, true), t);
            // After the pause it is written again, and then after twice that.
            assert_eq!(wakes(&m, (false, true)), Some(t + PAUSE));
            assert_eq!(both(&mut m, "mic", (false, true), t + PAUSE, false), wrote("source", true));
            rests(&mut m, &list(false, true), t + PAUSE * 2);
            assert_eq!(both(&mut m, "mic", (false, true), t + PAUSE * 3, true), wrote("source", true));
            assert_eq!(both(&mut m, "mic", (true, true), t + PAUSE * 3, true), NOTHING);
            assert_eq!(wakes(&m, (true, true)), None);
        }
    }

    /// The other way: the source muted by the microphone key or an app, and
    /// its microphone's mute not taken, or not showing yet. The
    /// microphone's old state was taken for the person unmuting it, and the
    /// source was unmuted.
    #[test]
    fn a_source_muted_stays_muted_until_its_microphone_is() {
        for taken in [false, true] {
            let (t, mut m) = (Instant::now(), Mutes::default());
            assert_eq!(both(&mut m, "mic", (false, false), t, true), NOTHING);
            assert_eq!(both(&mut m, "mic", (true, false), t, taken), wrote("mic", true));
            rests(&mut m, &list(true, false), t);
            assert_eq!(both(&mut m, "mic", (true, false), t + PAUSE, true), wrote("mic", true), "the write taken: {taken}");
            assert_eq!(both(&mut m, "mic", (true, true), t + PAUSE, true), NOTHING);
            assert_eq!(wakes(&m, (true, true)), None);
        }
    }

    /// An unmute was written again after the pause when its first write had
    /// failed. That write may have reached the device all the same, and
    /// someone who muted again meanwhile was unmuted. An unmute is written
    /// once. Not taken, or not read back when the pause is over, it ends
    /// muted.
    #[test]
    fn an_unmute_is_written_once() {
        // Not taken: both muted in the same pass, the source too, which the
        // unmute may have reached.
        let (t, mut m) = (Instant::now(), Mutes::default());
        assert_eq!(both(&mut m, "mic", (true, true), t, true), NOTHING);
        assert_eq!(both(&mut m, "mic", (true, false), t, false), [wrote("source", false), muted_both()].concat());
        rests(&mut m, &list(true, false), t);
        // (The mutes were not taken either: they are written again.)
        assert_eq!(both(&mut m, "mic", (true, false), t + PAUSE, true), muted_both());
        assert_eq!(both(&mut m, "mic", (true, true), t + PAUSE, true), NOTHING);
        assert_eq!(both(&mut m, "mic", (true, true), t + PAUSE * 2, true), NOTHING);
        assert_eq!(wakes(&m, (true, true)), None);

        // Taken, and not read back when the pause is over: both muted then.
        let (t, mut m) = (Instant::now(), Mutes::default());
        assert_eq!(both(&mut m, "mic", (true, true), t, true), NOTHING);
        assert_eq!(both(&mut m, "mic", (true, false), t, true), wrote("source", false));
        // (A list with no source, for a moment, leaves the pause as it is.)
        rests(&mut m, &without(NODE, list(true, false)), t + PAUSE);
        let over = t + PAUSE;
        assert_eq!(both(&mut m, "mic", (true, false), over, true), muted_both());
        // The unmute shows after all, late: it is the service's own, not
        // someone unmuting the source, and the microphone stays muted.
        assert_eq!(both(&mut m, "mic", (false, true), over, true), NOTHING);
        assert_eq!(both(&mut m, "mic", (true, true), over, true), NOTHING);
        assert_eq!(both(&mut m, "mic", (true, true), over + PAUSE, true), NOTHING);
        assert_eq!(wakes(&m, (true, true)), None);
        // From then on the source unmuted is someone's again.
        assert_eq!(both(&mut m, "mic", (false, true), over + PAUSE, true), wrote("mic", false));
    }

    /// A person unmuted the microphone and muted it again at once. The
    /// source still read as muted, so it counted as settled. Then the
    /// service's own unmute of the source showed, which was taken for
    /// someone unmuting it: the microphone was unmuted.
    #[test]
    fn an_unmute_still_to_show_is_not_taken_for_someone_elses() {
        let (t, mut m) = (Instant::now(), Mutes::default());
        assert_eq!(both(&mut m, "mic", (true, true), t, true), NOTHING);
        assert_eq!(both(&mut m, "mic", (true, false), t, true), wrote("source", false));
        // Muted again: the source is muted again too, whatever it reads as.
        assert_eq!(both(&mut m, "mic", (true, true), t, true), wrote("source", true));
        assert_eq!(both(&mut m, "mic", (false, true), t, true), NOTHING);
        assert_eq!(both(&mut m, "mic", (true, true), t, true), NOTHING);
        assert_eq!(both(&mut m, "mic", (true, true), t + PAUSE, true), NOTHING);
        assert_eq!(wakes(&m, (true, true)), None);
    }

    /// The same, and the mute that put the source right again was not
    /// taken. When the pause was over the source read as muted (its unmute
    /// had not shown yet), which confirmed a write that never happened.
    /// Then the unmute showed, and the microphone was unmuted.
    #[test]
    fn a_mute_not_taken_is_confirmed_by_no_read() {
        let (t, mut m) = (Instant::now(), Mutes::default());
        assert_eq!(both(&mut m, "mic", (true, true), t, true), NOTHING);
        assert_eq!(both(&mut m, "mic", (true, false), t, true), wrote("source", false));
        assert_eq!(both(&mut m, "mic", (true, true), t, false), wrote("source", true));
        // The watcher's list is as it was, so the service reads for itself
        // when the pause is over, and writes the mute again.
        assert_eq!(wakes(&m, (true, true)), Some(t + PAUSE));
        assert_eq!(both(&mut m, "mic", (true, true), t + PAUSE, true), wrote("source", true));
        let late = t + PAUSE + Duration::from_millis(500);
        assert_eq!(both(&mut m, "mic", (false, true), late, true), NOTHING);
        assert_eq!(both(&mut m, "mic", (true, true), late, true), NOTHING);
        assert_eq!(both(&mut m, "mic", (true, true), t + PAUSE * 2, true), NOTHING);
        assert_eq!(wakes(&m, (true, true)), None);
    }

    /// A write to a microphone that is not settled is remembered by the
    /// microphone's name. Another microphone chosen and the first taken up
    /// again, it counted as never written: its late unmute was taken for
    /// the person's, and the source was unmuted.
    #[test]
    fn a_microphone_taken_up_again_keeps_what_was_not_settled() {
        let (t, mut m) = (Instant::now(), Mutes::default());
        assert_eq!(both(&mut m, "mic", (true, true), t, true), NOTHING);
        // The source unmuted and muted again at once, and the microphone's
        // second write, its mute, not taken.
        assert_eq!(both(&mut m, "mic", (false, true), t, true), wrote("mic", false));
        assert_eq!(both(&mut m, "mic", (true, true), t, false), wrote("mic", true));
        // To a muted headset, and back.
        assert_eq!(both(&mut m, "headset", (true, true), t, true), NOTHING);
        assert_eq!(both(&mut m, "mic", (true, true), t, true), wrote("mic", true));
        // The first unmute shows now.
        assert_eq!(both(&mut m, "mic", (true, false), t, true), NOTHING);
        assert_eq!(both(&mut m, "mic", (true, true), t + PAUSE, true), NOTHING);
        assert_eq!(wakes(&m, (true, true)), None);

        // The same with the microphone out of the devices for a moment
        // while the headset is used: within its pause that forgets nothing.
        let (t, mut m) = (Instant::now(), Mutes::default());
        assert_eq!(both(&mut m, "mic", (false, false), t, true), NOTHING);
        assert_eq!(both(&mut m, "mic", (true, false), t, false), wrote("mic", true));
        let mut read = || Some(without("mic", list(true, false)));
        assert!(!m.pass(Some(&list(true, false)), "headset", &mut || t, &mut read, &mut |name, muted| panic!("{name} written {muted}")));
        assert_eq!(both(&mut m, "mic", (true, false), t, true), wrote("mic", true));
        // Gone for longer than its pause, it is a microphone like any
        // other when it comes back: its own mute is the source's.
        let (t, mut m) = (Instant::now(), Mutes::default());
        assert_eq!(both(&mut m, "mic", (false, false), t, true), NOTHING);
        assert_eq!(both(&mut m, "mic", (true, false), t, false), wrote("mic", true));
        let mut read = || Some(without("mic", list(true, false)));
        assert!(!m.pass(Some(&list(true, false)), "headset", &mut || t + PAUSE, &mut read, &mut |name, muted| panic!("{name} written {muted}")));
        assert_eq!(both(&mut m, "mic", (true, false), t + PAUSE, true), wrote("source", false));
    }

    /// What was decided for a microphone outlived the choice of another
    /// one while no read of that one succeeded. An app unmuted the source
    /// for the other microphone, and when the first was chosen again that
    /// was taken for someone unmuting it: a muted microphone was unmuted.
    #[test]
    fn a_change_of_microphone_ends_what_was_decided() {
        let other = list(false, true);
        let no_read = (Some(other.clone()), None);
        let not_read = (Some(other.clone()), Some(without("airpods", other.clone())));
        let no_source = (Some(without(NODE, other.clone())), None);
        for (case, (hint, read)) in [("its read failed", no_read), ("its read lacked it", not_read), ("the list lacked the source", no_source), ("no list", (None, None))] {
            let (t, mut m) = (Instant::now(), Mutes::default());
            assert_eq!(both(&mut m, "mic", (true, true), t, true), NOTHING);
            assert_eq!(given(&mut m, "airpods", hint.as_ref(), read, t, true), (false, NOTHING), "{case}");
            // (Not a source just made either, which would have its volume
            // put back under the app that set it.)
            assert_eq!(given(&mut m, "mic", Some(&list(false, true)), Some(list(false, true)), t, true), (false, wrote("source", true)), "{case}");
        }
    }

    /// The volume of a source just made is put to 100% once, in the pass
    /// that first follows it. A read that failed first does not lose that,
    /// nor does another microphone chosen before one succeeded.
    #[test]
    fn a_source_just_made_is_said_once_it_is_followed() {
        let (t, mut m) = (Instant::now(), Mutes::default());
        let devices = list(false, false);
        assert_eq!(given(&mut m, "mic", Some(&devices), None, t, true), (false, NOTHING));
        assert_eq!(given(&mut m, "airpods", Some(&devices), None, t, true), (false, NOTHING));
        assert_eq!(given(&mut m, "mic", Some(&devices), Some(devices.clone()), t, true), (true, NOTHING));
        assert_eq!(given(&mut m, "airpods", Some(&devices), Some(devices.clone()), t, true), (false, NOTHING));
    }

    /// A read that failed put off the time of a mute that was to be written
    /// again before: from 2 seconds to nearly 4, and to 32 after more reads
    /// that failed.
    #[test]
    fn a_read_that_failed_puts_off_no_mute() {
        let (t, mut m) = (Instant::now(), Mutes::default());
        assert_eq!(both(&mut m, "mic", (false, false), t, true), NOTHING);
        assert_eq!(both(&mut m, "mic", (true, false), t, false), wrote("mic", true));
        // The list changes and changes back, and the read between fails.
        assert_eq!(pass(&mut m, "mic", (false, false), None, t + Duration::from_millis(1900), true), NOTHING);
        rests(&mut m, &list(true, false), t + Duration::from_millis(1950));
        assert_eq!(wakes(&m, (true, false)), Some(t + PAUSE));
        // The read at that time fails too. The next has its pause: a time
        // already past would have the service read without end.
        assert_eq!(pass(&mut m, "mic", (true, false), None, t + PAUSE, true), NOTHING);
        assert_eq!(wakes(&m, (true, false)), Some(t + PAUSE * 3));
        assert_eq!(both(&mut m, "mic", (true, false), t + PAUSE * 3, true), wrote("mic", true));

        // A slow read, begun before that time and back after it, was too
        // early for the mute: the next is due at once. Failing too, that one
        // has its pause.
        let changed = list(false, false);
        for (case, read) in [("it failed", None), ("it lacked the source", Some(without(NODE, changed.clone())))] {
            let (t, mut m) = (Instant::now(), Mutes::default());
            assert_eq!(both(&mut m, "mic", (false, false), t, true), NOTHING);
            assert_eq!(both(&mut m, "mic", (true, false), t, false), wrote("mic", true));
            let clock = std::cell::Cell::new(t + Duration::from_millis(1900));
            let mut slow = || {
                clock.set(t + Duration::from_millis(2100));
                read.clone()
            };
            m.pass(Some(&changed), "mic", &mut || clock.get(), &mut slow, &mut |name, muted| panic!("{name} written {muted}"));
            assert_eq!(wakes(&m, (false, false)), Some(t + PAUSE), "{case}");
            assert_eq!(given(&mut m, "mic", Some(&changed), read.clone(), clock.get(), true), (false, NOTHING));
            assert_eq!(wakes(&m, (false, false)), Some(clock.get() + PAUSE * 2), "{case}");
        }
    }

    /// Reads had failed until the pause was the longest, and then the
    /// device list went away and came back as it was. It counted as the one
    /// the service had read for, and the source muted by the microphone key
    /// did not mute its microphone until the pause was over.
    #[test]
    fn a_list_back_after_a_gap_is_read_for_at_once() {
        for (case, gap) in [("no list", None), ("no source", Some(without(NODE, list(true, false)))), ("no microphone", Some(without("mic", list(true, false))))] {
            let (t, mut m) = (Instant::now(), Mutes::default());
            assert_eq!(both(&mut m, "mic", (false, false), t, true), NOTHING);
            let end = failing(&mut m, (true, false), t);
            // (Meanwhile nothing is read, and nothing wakes the service.)
            assert_eq!(given(&mut m, "mic", gap.as_ref(), Some(list(true, false)), end - PAUSE * 2, true), (false, NOTHING), "{case}");
            assert_eq!(m.wake_at(gap.as_ref(), Some("mic")), None, "{case}");
            assert_eq!(both(&mut m, "mic", (true, false), end - PAUSE, true), wrote("mic", true), "{case}");
        }
    }

    /// A read that lacked the microphone showed the source as the service had
    /// written it, which settled that write. The source muted by the
    /// microphone key right after gave the list the service had read before,
    /// so it did not read again, and the person was heard until the pause
    /// was over. After a read that lacked the source, a microphone the
    /// person had unmuted stayed muted in the source as long.
    #[test]
    fn a_read_that_lacks_a_device_does_not_hide_the_next_change() {
        let (t, mut m) = (Instant::now(), Mutes::default());
        assert_eq!(both(&mut m, "mic", (true, true), t, true), NOTHING);
        assert_eq!(both(&mut m, "mic", (true, false), t, true), wrote("source", false));
        let shown = list(false, false);
        assert_eq!(given(&mut m, "mic", Some(&shown), Some(without("mic", shown.clone())), t, true), (false, NOTHING));
        let microphone_missed = both(&mut m, "mic", (true, false), t, true);

        let (t, mut m) = (Instant::now(), Mutes::default());
        assert_eq!(both(&mut m, "mic", (false, false), t, true), NOTHING);
        assert_eq!(both(&mut m, "mic", (true, false), t, true), wrote("mic", true));
        let shown = list(true, true);
        assert_eq!(given(&mut m, "mic", Some(&shown), Some(without(NODE, shown.clone())), t, true), (false, NOTHING));
        let source_missed = both(&mut m, "mic", (true, false), t, true);

        assert_eq!([microphone_missed, source_missed], [wrote("mic", true), wrote("source", false)], "after a read without the microphone, and after one without the source");
    }

    /// An engine that stopped forgot a microphone's mute the sound server
    /// had not taken. The next engine's source took the microphone's old
    /// state: not muted, after the microphone key had muted the source.
    #[test]
    fn an_engine_started_again_keeps_a_mute_not_settled() {
        let (t, mut m) = (Instant::now(), Mutes::default());
        assert_eq!(both(&mut m, "mic", (false, false), t, true), NOTHING);
        assert_eq!(both(&mut m, "mic", (true, false), t, false), wrote("mic", true));
        m.stopped();
        assert_eq!(wakes(&m, (false, false)), None);
        assert_eq!(both(&mut m, "mic", (false, false), t, true), muted_both());
    }

    /// A pause counts from a write's return, and is over only for a read
    /// begun after its end. A sound server that took 2.5 seconds over the
    /// unmute left none of it, and a read begun before the end and answered
    /// after it counted too: both muted the microphone a person had just
    /// unmuted.
    #[test]
    fn a_slow_sound_server_does_not_use_up_the_pause() {
        let (t, mut m) = (Instant::now(), Mutes::default());
        assert_eq!(both(&mut m, "mic", (true, true), t, true), NOTHING);
        let clock = std::cell::Cell::new(t);
        let slow = Duration::from_millis(2500);
        let mut written = NOTHING;
        m.pass(Some(&list(true, false)), "mic", &mut || clock.get(), &mut || Some(list(true, false)), &mut |name, muted| {
            written.push((name.to_owned(), muted));
            clock.set(clock.get() + slow);
            true
        });
        assert_eq!(written, wrote(NODE, false));
        let over = clock.get() + PAUSE;
        assert_eq!(wakes(&m, (true, false)), Some(over));
        rests(&mut m, &list(true, false), over - Duration::from_millis(10));
        // (Another list brings a read, begun before the pause's end.)
        clock.set(over - Duration::from_millis(10));
        let mut read = || {
            clock.set(clock.get() + slow);
            Some(list(true, false))
        };
        m.pass(Some(&list(true, true)), "mic", &mut || clock.get(), &mut read, &mut |name, muted| panic!("{name} written {muted}"));
        assert_eq!(both(&mut m, "mic", (true, false), clock.get(), true), muted_both());
    }

    /// The service's own read can catch a state the watcher never reports,
    /// changed back before the watcher looked. While its read and the
    /// watcher's list do not agree, and when a read fails, it reads again
    /// after a pause, twice as long each time.
    #[test]
    fn a_read_the_watcher_does_not_bear_out_is_made_again() {
        for read in [Some((false, false)), None] {
            let (t, mut m) = (Instant::now(), Mutes::default());
            assert_eq!(both(&mut m, "mic", (false, false), t, true), NOTHING);
            assert_eq!(pass(&mut m, "mic", (false, true), read, t, true), NOTHING);
            assert_eq!(wakes(&m, (false, true)), Some(t + PAUSE), "read: {read:?}");
            // (The service's passes meanwhile, one at every event, read nothing.)
            rests(&mut m, &list(false, true), t + PAUSE / 2);
            assert_eq!(pass(&mut m, "mic", (false, true), read, t + PAUSE, true), NOTHING);
            assert_eq!(wakes(&m, (false, true)), Some(t + PAUSE * 3), "read: {read:?}");
            // The microphone is muted after all: the source follows.
            assert_eq!(both(&mut m, "mic", (false, true), t + PAUSE * 3, true), wrote("source", true));
            assert_eq!(both(&mut m, "mic", (true, true), t + PAUSE * 3, true), NOTHING);
            assert_eq!(wakes(&m, (true, true)), None);
        }
    }

    /// The service's read missed a mute, or failed, and the watcher's list
    /// went back to what the service had read. A person who then muted the
    /// microphone again was not heard until the pause was over, up to 32
    /// seconds after reads that failed: the list counted as the one the
    /// service had already read for. A list that is back at what was read
    /// also ends the pause of a read it did not agree with.
    #[test]
    fn a_list_that_changes_back_and_again_is_read_for_again() {
        let followed = [Some((false, false)), None].map(|read| {
            let (t, mut m) = (Instant::now(), Mutes::default());
            assert_eq!(both(&mut m, "mic", (false, false), t, true), NOTHING);
            assert_eq!(pass(&mut m, "mic", (false, true), read, t, true), NOTHING);
            rests(&mut m, &list(false, false), t);
            // (The read that failed is still made again.)
            assert_eq!(wakes(&m, (false, false)), read.is_none().then_some(t + PAUSE), "read: {read:?}");
            let later = t + PAUSE / 2;
            if read.is_some() {
                // The next one it does not agree with has a first pause.
                assert_eq!(pass(&mut m, "mic", (false, true), read, later, true), NOTHING);
                assert_eq!(wakes(&m, (false, true)), Some(later + PAUSE));
                rests(&mut m, &list(false, false), later);
            }
            both(&mut m, "mic", (false, true), later, true)
        });
        assert_eq!(followed, [wrote("source", true), wrote("source", true)], "after a read that missed the mute, and after one that failed");
    }

    /// The pause after reads that failed is not the one for a read that the
    /// watcher's list does not agree with: what the service decided on such
    /// a read stood for up to 32 seconds.
    #[test]
    fn a_read_after_ones_that_failed_is_checked_soon() {
        let (t, mut m) = (Instant::now(), Mutes::default());
        assert_eq!(both(&mut m, "mic", (false, false), t, true), NOTHING);
        let at = failing(&mut m, (false, true), t);
        assert_eq!(pass(&mut m, "mic", (false, true), Some((false, false)), at, true), NOTHING);
        assert_eq!(wakes(&m, (false, true)), Some(at + PAUSE));
    }

    /// The service wakes itself for the mutes only when it can read them.
    /// Woken for a time already past with no device list, no microphone, or
    /// the source or the microphone out of the list, it would do nothing,
    /// the time would stay, and it would wake again at once, without end.
    #[test]
    fn nothing_wakes_the_service_for_mutes_it_cannot_read() {
        let (t, mut m) = (Instant::now(), Mutes::default());
        assert_eq!(both(&mut m, "mic", (false, true), t, false), wrote("source", true));
        let all = list(false, true);
        assert_eq!(m.wake_at(Some(&all), Some("mic")), Some(t + PAUSE));
        assert_eq!(m.wake_at(None, Some("mic")), None);
        assert_eq!(m.wake_at(Some(&all), None), None);
        assert_eq!(m.wake_at(Some(&without(NODE, all.clone())), Some("mic")), None);
        assert_eq!(m.wake_at(Some(&without("mic", all.clone())), Some("mic")), None);
        rests(&mut m, &without(NODE, all), t + PAUSE);
    }
}

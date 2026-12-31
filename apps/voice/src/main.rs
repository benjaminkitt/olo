//! `olo-voice`: the voice processing service, and its command line.
//!
//! - `olo-voice --service`: run it (olo-session does, in a real session).
//! - `olo-voice --status [--json]`: what it's doing and its settings.
//! - `olo-voice --set KEY=VALUE…`: change a setting: `enabled`, `echo`,
//!   `normalize` (on/off), `mode` (calls/recording), `noise`
//!   (off/moderate/strong/full), `model` (deepfilternet3/low-delay).

mod engine;

use std::collections::{BTreeSet, btree_map::Entry};
use std::process::ExitCode;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use olo_protocol::voice::{Boosts, Mode, Model, NODE, Noise, Settings, State};
use olo_system::audio::{self, Devices, Kind};

fn main() -> ExitCode {
    olo_crash::install();
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt().with_env_filter(filter).with_writer(std::io::stderr).try_init();
    let Ok(args) = std::env::args_os().skip(1).map(|a| a.into_string()).collect::<Result<Vec<_>, _>>() else {
        eprintln!("olo-voice: arguments must be valid UTF-8");
        return ExitCode::from(2);
    };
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

const NOISE_WARNING: &str = "Noise suppression is unavailable. The microphone still works.";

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
    if state.noise_unavailable {
        println!("  warning: {NOISE_WARNING}");
    }
    if let Some(m) = &state.microphone {
        println!("  listening to: {} ({m})", state.microphone_label.as_deref().unwrap_or(m));
    }
    println!(
        "  {}; echo canceling now: {}; adds {} ms; a frame takes {} µs; dropouts: {}",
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
    /// The program's file was replaced: start again as the new version.
    Upgrade,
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
    /// The same after a write of the default ([`take_default`]).
    default_retry: Option<(Instant, Duration)>,
}

/// The pause before a reset whose write failed is tried again, before the
/// source is made the default again ([`take_default`]), and before a mute
/// the service has not read back is written again ([`Mutes`]). It doubles
/// at each failure, up to the longest. The first is also how long an
/// unmute has to show, and a write of the service's that was never read
/// back to come to show.
const RESET_RETRY: (Duration, Duration) = (Duration::from_secs(2), Duration::from_secs(32));

/// How long the service, asked to quit, waits for its microphone's mute
/// ([`Mutes`]). olo-session gives its programs 3 seconds in all.
const QUIT_WITHIN: Duration = Duration::from_millis(2500);

/// The pause before a mute is written again meanwhile, each time.
const QUIT_RETRY: Duration = Duration::from_millis(500);

/// When a service asked to quit is ended by its signal thread, because its
/// loop still waits for a sound server that does not answer: before
/// olo-session ends it (`shutdown` in crates/session/src/lib.rs, 3 seconds).
const ENDED_AFTER: Duration = Duration::from_millis(2750);
const _: () = assert!(QUIT_WITHIN.as_millis() < ENDED_AFTER.as_millis() && ENDED_AFTER.as_millis() < 3000);

/// Keep one notice for as long as suppression is unavailable. Neither
/// the language lookup nor the notification service can delay a mute.
fn noise_warning() -> mpsc::Sender<()> {
    use olo_kit_base::{
        notify::{Note, NoteEvent, Notifier},
        words,
    };

    let (showing, closed) = mpsc::channel();
    if let Err(e) = std::thread::Builder::new().name("voice-warning".into()).spawn(move || {
        words::start(&olo_kit_base::settings::current().map(|s| s.language).unwrap_or_default());
        let title = words::tr("Voice Processing");
        let note = Note::new(title).body(words::tr(NOISE_WARNING)).icon("sound").shows(["sound"]);
        if closed.try_recv() != Err(mpsc::TryRecvError::Empty) {
            return;
        }
        let notes = Notifier::with_events(title, "olo-preferences", |event| {
            if let NoteEvent::Action { key, .. } = event
                && key == "default"
            {
                let _ = olo_kit_base::open::spawn(&["olo-preferences".into(), "sound".into()]);
            }
        });
        let id = notes.show(None, note);
        let _ = closed.recv();
        notes.close(id);
    }) {
        tracing::warn!("voice: couldn't show the noise suppression warning: {e}");
    }
    showing
}

fn follow_microphone(d: &Devices, default_in: Option<&str>, microphone: &mut Option<String>, state: &mut State, stopping: bool) {
    // A jack can stay listed after the plug is removed. A microphone
    // with no port or no jack detection is still a candidate.
    let inputs = || d.inputs.iter().filter(|i| i.name != NODE && !i.input_unavailable);
    let named = |name: &str| inputs().find(|i| i.name == name);
    let current = microphone.as_deref().and_then(named);
    // A running engine that is leaving only needs to settle the mute
    // of the microphone it already has.
    let next = if stopping {
        current
    } else {
        // The server may leave an empty jack as the default after
        // wireless headphones disconnect.
        default_in.and_then(named).or(current).or_else(|| inputs().next())
    };
    if microphone.as_deref() != next.map(|i| i.name.as_str()) {
        *microphone = next.map(|i| i.name.clone());
    }
    state.microphone_label = next.map(|i| i.description.clone());
    state.microphone.clone_from(microphone);
}

fn service() -> ExitCode {
    use std::sync::atomic::Ordering::Relaxed;

    let (tx, rx) = mpsc::channel();
    // First: every other thread has to inherit what this blocks.
    signals::watch(tx.clone());
    // (In the file again before anything here waits for an answer.)
    let mut names = Names::load();
    let mut mutes = Mutes::after(&names.all, Instant::now());
    // Olo's audio tier, before the threads that need it start (they inherit
    // it, PipeWire's too; its own are made realtime besides).
    if let Err(e) = olo_system::priority::raise_self(olo_protocol::performance::AUDIO_NICE) {
        tracing::info!("voice: can't raise its priority: {e}");
    }
    // (Its sound thread is realtime while anything records: no page of
    // it waited for.)
    olo_system::realtime::keep_in_memory("the voice service");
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
    let mut warning = None;
    // The default input, as the device list last had it.
    let mut default_in: Option<String>;
    // Asked to start again as the new version, and whether olo-session was
    // told that this waits; asked to quit, and by when.
    let (mut upgrade, mut upgrade_waits) = (false, false);
    let mut quit_by: Option<Instant> = None;
    // The output the microphone can hear, as the device list last had it.
    // With the microphone and its label it is the route a running engine
    // keeps while the list is away.
    let mut speakers: Option<String> = None;

    loop {
        // Until the first of: an engine to start again, a reset, the
        // default or a mute to write again, the time to quit by, and (while
        // something records) the figures to say.
        let reset_at = engine.as_ref().and_then(|e| e.reset_retry).map(|(at, _)| at);
        let default_at = engine.as_ref().and_then(|e| e.default_retry).map(|(at, _)| at);
        let mute_at = mutes.wake_at(devices.as_ref(), state.running, microphone.as_deref());
        let wait =
            [retry_at, reset_at, default_at, mute_at, quit_by].into_iter().flatten().map(|t| t.saturating_duration_since(Instant::now())).chain(state.active.then_some(Duration::from_secs(2))).min();
        let event = match wait {
            Some(wait) => match rx.recv_timeout(wait) {
                Ok(event) => Some(event),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => Some(Event::Quit),
            },
            None => Some(rx.recv().unwrap_or(Event::Quit)),
        };
        let reread = matches!(event, Some(Event::Settings));
        let mut stop = false;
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
                // (Each list says anew what the default is.)
                if let Some(e) = &mut engine {
                    e.default_retry = None;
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
            Some(Event::Upgrade) => upgrade = true,
            Some(Event::Quit) => stop = true,
        }
        if stop || signals::stop_asked() {
            quit(&mut quit_by, &mut mutes);
        }
        // Turned off, or to start again or quit: the source goes once its
        // microphone's mute is settled (`Mutes`). No engine is started
        // meanwhile, and one that runs goes on.
        let leaving = !settings.enabled || upgrade || quit_by.is_some();
        mutes.leave(leaving, Instant::now());

        default_in = devices.as_ref().and_then(|d| d.default_device(Kind::Input)).map(|x| x.name.clone());
        if let Some(d) = &devices {
            follow_microphone(d, default_in.as_deref(), &mut microphone, &mut state, leaving && engine.is_some());
            speakers = d.default_device(Kind::Output).filter(|o| !o.private).map(|o| o.name.clone());
        }
        state.boost_db = state.microphone.as_deref().map_or(0.0, |m| boosts.of(m));
        // (None, once the names the last service left are read.)
        mutes.join(&names.late(), microphone.as_deref(), Instant::now());

        if devices.is_some() && microphone.is_none() {
            give_back(engine.take(), &default_in, &microphone);
            mutes.unplugged();
            retry_at = None;
            state.error = settings.enabled.then(|| "no microphone".into());
        } else if let Some(microphone) = microphone.as_ref().filter(|_| engine.is_some() || (devices.is_some() && !leaving)) {
            // (Without a device list an engine is not started, but one that
            // runs takes a change of settings or boost on the route it has.
            // It waited for the list, which the Pulse server's loss keeps
            // away for seconds, or for good while PipeWire itself is well.)
            let want = engine::Config {
                microphone: microphone.clone(),
                label: state.microphone_label.clone().unwrap_or_default(),
                speakers: speakers.clone().filter(|_| settings.echo_cancellation),
                // (Turned off, one that waits to go has nothing to change.)
                settings: Settings { enabled: true, ..settings },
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
                    engine = Some(RunningEngine { id, engine: started, config: want, last_frames: (0, 0), reset_volume: false, reset_retry: None, default_retry: None });
                }
                // Retry a missing model when settings are applied again
                // or the next recording starts. No timer while idle.
                Some(e) if e.config != want || (!leaving && state.noise_unavailable && (reread || (!state.active && e.engine.stats.active.load(Relaxed)))) => {
                    e.engine.reconfigure(want.clone());
                    e.config = want;
                }
                _ => {}
            }
        } else if engine.is_none() {
            retry_at = None;
            state.error = (!leaving).then(|| "no sound server".into());
        }

        let mut read = || audio::devices_raw().map_err(|e| tracing::warn!("voice: can't read the devices' mutes: {e}")).ok();
        let mut write = |name: &str, muted: bool| {
            if muted && name != NODE {
                names.add(name);
            }
            audio::set_device_muted(Kind::Input, name, muted).map_err(|e| tracing::warn!("voice: {name}'s mute: {e}")).is_ok()
        };
        if let Some(RunningEngine { engine, config, reset_volume: reset_pending, reset_retry, default_retry, .. }) = &mut engine {
            state.running = engine.stats.ready.load(Relaxed);
            // (Asked for, and while something records, the speakers' monitor
            // linked too.)
            state.echo_cancelling = state.running && config.speakers.is_some() && !engine.stats.echo_lost.load(Relaxed);
            state.error = None;
            // Take the stop before checking for a new reader. A later
            // stop wakes us and stays pending until the next pass.
            let ended = engine.stats.recording_ended.swap(false, std::sync::atomic::Ordering::Acquire);
            state.active = engine.stats.active.load(Relaxed);
            *reset_pending = !state.active && (ended || *reset_pending);
            let listed = devices.as_ref().filter(|_| state.running);
            // Ours, once it's there, is where recordings come from. (Not
            // for a service asked to quit, which gives the default back: a
            // call to a slow sound server can take all the time it has, and
            // a mute it has not read yet would be lost. It can be asked to at
            // any time, so each of these two sees to that first.)
            let look = || {
                if signals::stop_asked() {
                    return None;
                }
                audio::devices_raw().map_err(|e| tracing::warn!("voice: can't read which microphone is the default: {e}")).ok()
            };
            let write_default = || {
                if signals::stop_asked() {
                    return;
                }
                if let Err(e) = audio::set_default(Kind::Input, NODE) {
                    tracing::warn!("voice: can't make the processed microphone the default: {e}");
                }
            };
            take_default(listed.filter(|_| !leaving), default_retry, &mut Instant::now, look, write_default);
            // (Asked to quit during those calls: the mute is read now.)
            if signals::stop_asked() {
                quit(&mut quit_by, &mut mutes);
            }
            // Just made: to 100%, by the reset below. (With no list too,
            // which `Mutes` has to know of.)
            if let Some(m) = &microphone
                && mutes.pass(devices.as_ref(), state.running, m, &mut Instant::now, &mut read, &mut write)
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
            // recording, which began at the last app's gain. No reset once
            // asked to quit: the source goes, and its mute needs the time.
            let due = *reset_pending && !engine.stats.active.load(Relaxed) && !signals::stop_asked();
            match listed.filter(|d| due && d.inputs.iter().any(|i| i.name == NODE)) {
                Some(d) if reset_retry.is_none_or(|(at, _)| Instant::now() >= at) => match reset_volume(d, || engine.stats.active.load(Relaxed)) {
                    Reset::Written => (*reset_pending, *reset_retry) = (false, None),
                    // (The next pass sees the recording, which ends the reset.)
                    Reset::Recording => *reset_retry = None,
                    Reset::Failed => *reset_retry = Some(later(*reset_retry, Instant::now())),
                },
                Some(_) => {}
                None => *reset_retry = None,
            }
        } else {
            state.running = false;
            if let Some(m) = &microphone {
                mutes.pass(devices.as_ref(), false, m, &mut Instant::now, &mut read, &mut write);
            }
        }
        names.keep(&mutes);
        let settled = mutes.settled(devices.as_ref(), state.running, microphone.as_deref());
        if !settings.enabled && (settled || engine.is_none()) {
            give_back(engine.take(), &default_in, &microphone);
            mutes.stopped();
        }

        if let Some(RunningEngine { engine, last_frames, .. }) = &mut engine {
            state.noise_unavailable = state.running && settings.enabled && settings.noise != Noise::Off && engine.stats.noise_unavailable.load(Relaxed);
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
            state.noise_unavailable = false;
            state.active = false;
            state.echo_cancelling = false;
            state.latency_ms = 0;
            state.frame_us = 0;
            state.dropouts = 0;
        }
        state.speech_db = microphone.as_ref().and_then(|m| heard.get(m)).copied();
        let _ = state.save();
        if state.noise_unavailable && !leaving {
            warning.get_or_insert_with(noise_warning);
        } else {
            warning = None;
        }

        if let Some(by) = quit_by {
            if !settled && Instant::now() < by {
                continue;
            }
            if !settled {
                tracing::warn!("voice: quitting with the microphone's mute not settled");
            }
            break;
        }
        if upgrade && !settled && engine.is_some() {
            if !std::mem::replace(&mut upgrade_waits, true) {
                tracing::info!("voice: upgraded: the new version waits for the microphone's mute");
                olo_kit_base::restore::mark_waiting(true);
            }
        } else if std::mem::take(&mut upgrade) {
            // (With no engine nothing is kept muted by waiting: the new
            // version knows what is not settled.)
            if std::mem::take(&mut upgrade_waits) {
                olo_kit_base::restore::mark_waiting(false);
            }
            let unsettled = names.handed();
            let failed = signals::unless_stopped(|| {
                tracing::info!("voice: upgraded: starting again as the new version");
                olo_kit_base::restore::exec_new_version_with(&[(UNSETTLED, unsettled)])
            });
            if let Some(e) = failed {
                tracing::warn!("voice: couldn't start the new version: {e}");
            }
            // (It stays: the read it was to leave by counts no more.)
            mutes.leave(!settings.enabled, Instant::now());
            if let Some(e) = &engine {
                // Apply a choice deferred while the upgrade waited.
                let _ = tx.send(Event::Engine(e.id));
            } else {
                retry_at = Some(Instant::now());
            }
        }
    }

    // Leaving: the microphone goes back to being the default itself.
    if upgrade_waits {
        olo_kit_base::restore::mark_waiting(false);
    }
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
    /// show, until then: a read begun sooner proves nothing of the device.
    /// ([`RESET_RETRY`]'s first pause from the return of the first write
    /// since that the server took, however soon the service is to quit.)
    doubt: Option<Instant>,
    /// The pause's end, counted from the write's return: when a mute not
    /// read back is written again, when an unmute not read back counts for
    /// a mute, and when a device in doubt is read again.
    until: Instant,
    pause: Duration,
}

/// Whether the source and `microphone` are muted, as `d` has them.
fn muted(d: &Devices, microphone: &str) -> Option<[bool; 2]> {
    Some([listed(d, NODE)?, listed(d, microphone)?])
}

/// Whether the input `name` is muted, as `d` has it.
fn listed(d: &Devices, name: &str) -> Option<bool> {
    d.inputs.iter().find(|i| i.name == name).map(|i| i.volume.muted)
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
///   guard is kept by the device's name, when another microphone is chosen,
///   and when the engine stops, so a microphone taken up again is not
///   trusted while a write to it is unsettled: both are muted. A mute's is
///   kept while the microphone is unplugged too, and for the service that
///   starts next ([`Names`]).
/// - A write the server did not take confirms nothing. A mute is written
///   again after a pause ([`RESET_RETRY`]), whatever the read shows.
/// - An unmute is written once, in the pass that decides it, and by no
///   timer: a write that failed may have reached the device all the same,
///   and a second one could undo a mute made since. Not taken, both are
///   muted in that pass. Not read back by a read begun after its pause,
///   which a quit does not shorten, both are muted then.
/// - A decision that turns while a write for the last one is unsettled
///   (the microphone unmuted and muted again at once) writes that device
///   again and puts it in doubt: it may read as now decided and, a moment
///   later, as the late write left it. It is confirmed only by a read
///   begun two seconds after its write, also when the service is to quit.
///   So is a mute the last service left unsettled: whatever it wrote
///   before that can still come to show.
/// - Of two mutes the microphone's is written first. Its name is then kept
///   ([`Names`]) before a call the sound server may not answer.
/// - The service reads again by itself when a guard's pause is over, and
///   after a pause while its read and the watcher's list do not agree or
///   a read failed. A list that comes to agree ends that pause. With no
///   guard and the two agreeing it reads nothing and wakes for nothing.
/// - A list with both devices after a gap counts as new, even when it is
///   the one from before. The service reads at once if its mutes are not
///   those it last read, if the microphone is not decided yet, or if a
///   retry is due. A settled pair that comes back unchanged brings no read.
/// - A read that lacks the source or the microphone decides nothing, but it
///   can end the other's guard, and one with the microphone alone has its
///   unsettled mute written again. What was last read is forgotten then, so
///   the next change of the list brings a read.
/// - What was decided for a microphone ends when another is chosen, read
///   or not. The first taken up again is followed anew.
/// - With no source (its engine ended by itself, or voice processing is
///   off) the service still writes the microphone's unsettled mute, after
///   the same pauses, until a read shows it.
/// - A microphone back after there was none has its unmute's guard only
///   within its pause, as one that was away beside another.
/// - The source goes only once its microphone is settled. Until then the
///   source alone is muted, and with it gone apps record from the
///   microphone, whether or not the service makes that the default:
///   WirePlumber does. Turned off, asked to quit or to start again as a new
///   version, the service reads the devices once more, with no device list
///   too, and keeps its source until no write to the microphone is
///   unsettled. It does not wait for a microphone that read lacks, nor,
///   with no list and nothing unsettled, for a sound server that did not
///   answer it. To quit it waits [`QUIT_WITHIN`] at most.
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
    /// Whether the service is to leave, and what it has read since.
    leaving: Option<Leaving>,
    /// It is to quit, which leaves little time: a shorter pause.
    quitting: bool,
    /// No microphone was left at the last look.
    away: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Leaving {
    /// Nothing yet: the source can have been muted since the last read.
    Asked,
    /// Nothing: the sound server did not answer.
    Failed,
    /// The source and the microphone.
    Read,
    /// A list without the microphone.
    Gone,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Unsettled {
    /// The read failed, or lacked the source or the microphone.
    Failed,
    /// The watcher's list did not agree with it. (It may have caught a
    /// state the watcher never reports, changed back before it looked.)
    Disagrees,
}

/// The names of the microphones whose mute is not settled ([`Mutes`]), for
/// the service that starts next, in a file of its own beside its state. The
/// file is there only while it has a name to keep.
struct Names {
    path: std::path::PathBuf,
    all: BTreeSet<String>,
    /// Those the file has: not all of them while it cannot be written. None
    /// while that is not known: it is then written, or removed, whatever is
    /// in it.
    kept: Option<BTreeSet<String>>,
    /// While the file may have names the last service left and it cannot be
    /// read: the microphones this service has decided for since. The file is
    /// not touched until it is read.
    unread: Option<BTreeSet<String>>,
}

/// The same, handed to the new version at an upgrade, as `(all, unread)`: the
/// file may not have taken the names (a full disk).
const UNSETTLED: &str = "OLO_VOICE_UNSETTLED_MUTES";

impl Names {
    /// Those the last service left: what it handed over, or else the
    /// file's. (A name in the file alone was settled since, and could not
    /// be removed, unless the last service had not read the file either.)
    fn load() -> Names {
        let path = State::path().with_file_name("olo-voice-mutes.json");
        let handed = std::env::var(UNSETTLED).ok().and_then(|handed| serde_json::from_str(&handed).ok());
        let (all, unread) = handed.unwrap_or_else(|| (BTreeSet::new(), Some(BTreeSet::new())));
        let mut names = Names { path, all, kept: None, unread };
        names.late();
        names.write();
        names
    }

    fn read(&self) -> std::io::Result<Option<BTreeSet<String>>> {
        use std::os::unix::fs::OpenOptionsExt;

        // A pipe must not hold up a mute or the service's shutdown.
        let file = std::fs::File::options().read(true).custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY | libc::O_NOFOLLOW).open(&self.path)?;
        if !file.metadata()?.is_file() {
            return Err(std::io::Error::other("expected a regular file"));
        }
        match serde_json::from_reader(std::io::BufReader::new(file)) {
            Ok(names) => Ok(Some(names)),
            Err(e) if e.is_io() => Err(e.into()),
            Err(e) => {
                // A damaged list has no names to keep.
                tracing::warn!("voice: {}: {e}", self.path.display());
                Ok(None)
            }
        }
    }

    /// Those of the last service that are new to this one: the file's, at
    /// the first pass that can read it. Not a microphone decided for by
    /// then: the person has seen how it was and could change it, so what
    /// the file says of it is out of date.
    fn late(&mut self) -> BTreeSet<String> {
        let Some(decided) = &self.unread else { return BTreeSet::new() };
        self.kept = match self.read() {
            Ok(names) => names,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(BTreeSet::new()),
            Err(e) => {
                tracing::warn!("voice: {}: {e}", self.path.display());
                return BTreeSet::new();
            }
        };
        let late = &self.kept.clone().unwrap_or_default() - decided;
        self.all.extend(late.iter().cloned());
        self.unread = None;
        self.write();
        late
    }

    /// At a pass's end.
    fn keep(&mut self, mutes: &Mutes) {
        self.all = mutes.names();
        if let Some(decided) = &mut self.unread {
            decided.extend(mutes.decided().map(str::to_owned));
        }
        self.write();
    }

    /// `name` too, before its mute is written: the service can be ended
    /// while it waits for the sound server's answer.
    fn add(&mut self, name: &str) {
        self.all.insert(name.to_owned());
        self.write();
    }

    /// For the new version ([`UNSETTLED`]).
    fn handed(&self) -> String {
        serde_json::to_string(&(&self.all, &self.unread)).unwrap_or_default()
    }

    fn write(&mut self) {
        if self.unread.is_some() || self.kept.as_ref() == Some(&self.all) {
            return;
        }
        let written = if self.all.is_empty() {
            std::fs::remove_file(&self.path).or_else(|e| if e.kind() == std::io::ErrorKind::NotFound { Ok(()) } else { Err(e) })
        } else {
            serde_json::to_vec(&self.all).map_err(Into::into).and_then(|bytes| olo_kit_base::store::write_private(&self.path, &bytes))
        };
        match written {
            Ok(()) => self.kept = Some(self.all.clone()),
            // (Tried again at the next pass.)
            Err(e) => tracing::warn!("voice: {}: {e}", self.path.display()),
        }
    }
}

impl Mutes {
    /// Those of a service that starts, with the microphones the last one
    /// left with a write that was not settled.
    fn after(names: &BTreeSet<String>, now: Instant) -> Mutes {
        let mut mutes = Mutes::default();
        mutes.join(names, None, now);
        mutes
    }

    /// The microphones of the last service too: with a mute the sound server
    /// did not take, as far as this one knows, and in doubt. One this service
    /// has written since stays as it is. The `microphone` in use is read and
    /// muted at once, however long reads that failed have put the next off.
    fn join(&mut self, names: &BTreeSet<String>, microphone: Option<&str>, now: Instant) {
        let guard = Guard { wanted: true, taken: false, doubt: Some(now), until: now, pause: RESET_RETRY.0 };
        for name in names {
            if let Entry::Vacant(new) = self.guards.entry(name.clone()) {
                new.insert(guard);
                if microphone == Some(name.as_str()) {
                    self.again = Some(now);
                }
            }
        }
    }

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
    /// With no `source` running, one in the list is an old one. With one,
    /// a service that is to leave reads whatever the list has.
    fn pass(
        &mut self,
        hint: Option<&Devices>,
        source: bool,
        microphone: &str,
        now: &mut dyn FnMut() -> Instant,
        read: &mut dyn FnMut() -> Option<Devices>,
        write: &mut dyn FnMut(&str, bool) -> bool,
    ) -> bool {
        // Another microphone: what was decided for the last one ends here,
        // before anything can fail. Kept until a read of the new one, it
        // outlived every read that failed, and the source unmuted for the
        // new microphone unmuted the last one when that was chosen again.
        // (The source is still the one followed: it was not just made.)
        if let Some(followed) = self.followed.as_mut().filter(|(followed, _)| followed != microphone) {
            *followed = (microphone.to_owned(), None);
            self.read = None;
        }
        let before = now();
        if std::mem::take(&mut self.away) {
            self.guards.retain(|_, guard| guard.wanted || before < guard.until);
        }
        let hinted = hint.filter(|_| source).and_then(|d| muted(d, microphone));
        let asked = hinted.map(|mutes| (microphone.to_owned(), mutes));
        let news = asked.is_some() && asked != self.asked;
        self.asked = asked;
        if hinted.is_none() && !(source && self.leaving.is_some()) {
            // (What is decided waits as it is, its pauses too.)
            self.alone(hint, microphone, now, read, write);
            return false;
        }
        let was = self.followed.as_ref().and_then(|(_, muted)| *muted);
        // Read: when its time has come, or for a microphone not followed
        // yet or mutes other than the service last read, if the watcher's
        // list is news since the last pass. (Since the last pass, not the
        // last read: a list that went back to what was read and changed
        // again is news.)
        let due = self.again.is_some_and(|at| before >= at);
        let pair = [NODE, microphone];
        if !due && !(news && (was.is_none() || self.read != hinted)) {
            // The list has come to what the service read: only the guards
            // are left to wait for. (None of their times is past: `again`
            // was the earliest of them all, and it is not due.)
            if hinted.is_some() && self.read == hinted && matches!(self.unsettled, Some((Unsettled::Disagrees, _))) {
                self.unsettled = None;
                self.again = self.pauses(pair).min();
            }
            return false;
        }
        let devices = read();
        if let Some(d) = &devices {
            self.confirm(d, microphone, before);
        }
        let Some(listed) = devices.as_ref().and_then(|d| muted(d, microphone)) else {
            // (A read that lacked one of them may have ended the other's
            // guard, and a change of that one is then someone's.)
            if let Some(d) = &devices {
                self.read = None;
                self.write_alone(d, microphone, before, now, write);
            } else {
                self.left(Leaving::Failed);
            }
            // A guard's pause that ends sooner keeps its time, also when it
            // ended during this read, which began too early for it. (One
            // over before the read waits for the retry: the service would
            // read again without end.)
            let retry = now() + self.unsettle(Unsettled::Failed);
            self.again = self.pauses(pair).filter(|until| *until > before).chain([retry]).min();
            return false;
        };
        self.left(Leaving::Read);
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
        if !self.write(&read, muted, was != Some(muted), before, now, write) && !muted {
            // (An unmute the sound server did not take.)
            muted = true;
            self.write(&read, muted, true, before, now, write);
        }
        if was != Some(muted) {
            tracing::info!("voice: the source and {microphone}: {}", if muted { "muted" } else { "not muted" });
        }
        let first = self.followed.is_none();
        self.followed = Some((microphone.to_owned(), Some(muted)));
        self.read = Some(listed);
        let retry = if hinted.is_none_or(|hinted| hinted == listed) {
            self.unsettled = None;
            None
        } else {
            Some(now() + self.unsettle(Unsettled::Disagrees))
        };
        self.again = self.pauses(pair).chain(retry).min();
        first
    }

    /// With no source in the list: the microphone's own unsettled write,
    /// if it has one, once its pause is over. It waits for a list with the
    /// microphone, but to quit there is no time to.
    fn alone(&mut self, hint: Option<&Devices>, microphone: &str, now: &mut dyn FnMut() -> Instant, read: &mut dyn FnMut() -> Option<Devices>, write: &mut dyn FnMut(&str, bool) -> bool) {
        let before = now();
        let Some(guard) = self.guards.get(microphone).copied().filter(|guard| before >= guard.until) else { return };
        if !hint.map_or(self.quitting, |d| listed(d, microphone).is_some()) {
            return;
        }
        // (Read anew when the source is back.)
        self.read = None;
        let devices = read();
        if let Some(d) = &devices {
            self.confirm(d, microphone, before);
        }
        match devices.filter(|d| listed(d, microphone).is_some()) {
            Some(d) => self.write_alone(&d, microphone, before, now, write),
            // (The read failed, or lacked it: the guard waits on.)
            None => {
                let pause = (guard.pause * 2).min(self.pause().1);
                self.guards.insert(microphone.to_owned(), Guard { until: now() + pause, pause, ..guard });
            }
        }
    }

    /// The microphone muted again, without its source: if its write is still
    /// unsettled after the read `d`, begun at `before`, and its pause was
    /// over then. An unmute that did not show ends as a mute, as ever.
    fn write_alone(&mut self, d: &Devices, microphone: &str, before: Instant, now: &mut dyn FnMut() -> Instant, write: &mut dyn FnMut(&str, bool) -> bool) {
        let Some(muted) = listed(d, microphone) else { return };
        if let Some(guard) = self.guards.get(microphone).copied().filter(|guard| before >= guard.until) {
            self.write(&[(microphone, muted)], true, !guard.wanted, before, now, write);
        }
    }

    /// What a read begun at `before` shows of the writes. A guard goes when
    /// its device reads as written: of a write the sound server took, and
    /// once the one before can show no more if it is in doubt. A device that
    /// is away keeps the guard of a mute until it is back, and that of an
    /// unmute through its pause (the two followed keep theirs).
    fn confirm(&mut self, d: &Devices, microphone: &str, before: Instant) {
        self.guards.retain(|name, guard| match listed(d, name) {
            Some(muted) => !(guard.taken && guard.wanted == muted && guard.doubt.is_none_or(|over| before >= over)),
            None => guard.wanted || name == NODE || name == microphone || before < guard.until,
        });
        if listed(d, microphone).is_none() {
            self.left(Leaving::Gone);
        }
    }

    /// What the service, if it is to leave, has read since it was.
    fn left(&mut self, read: Leaving) {
        self.leaving = self.leaving.map(|_| read);
    }

    /// Whether the service is to leave: turned off, or asked to quit or to
    /// start again. Turned on again first, it stays.
    fn leave(&mut self, leaving: bool, now: Instant) {
        if !leaving {
            self.leaving = None;
        } else if self.leaving.is_none() {
            (self.leaving, self.again) = (Some(Leaving::Asked), Some(now));
        }
    }

    /// Asked to quit: a mute the sound server did not take is written again
    /// at once, and from then on after a short pause.
    fn quit(&mut self, now: Instant) {
        self.quitting = true;
        (self.leaving, self.again) = (Some(Leaving::Asked), Some(now));
        for guard in self.guards.values_mut().filter(|guard| guard.wanted) {
            guard.until = guard.until.min(if guard.taken { now + QUIT_RETRY } else { now });
        }
    }

    /// Whether the source can go: no write to its microphone is unsettled,
    /// nor any to come for a mute not read yet, or the microphone is away. A
    /// read that failed is made again only while there is a device list.
    fn settled(&self, hint: Option<&Devices>, source: bool, microphone: Option<&str>) -> bool {
        let Some(microphone) = microphone.filter(|_| self.leaving != Some(Leaving::Gone)) else { return true };
        let to_read = match self.leaving {
            Some(Leaving::Asked) => source,
            Some(Leaving::Failed) => source && hint.is_some(),
            _ => false,
        };
        !to_read && !self.guards.contains_key(microphone)
    }

    /// The microphone the source is as, once that is decided.
    fn decided(&self) -> Option<&str> {
        self.followed.as_ref().filter(|(_, muted)| muted.is_some()).map(|(name, _)| name.as_str())
    }

    /// The microphones with a mute that is not settled.
    fn names(&self) -> BTreeSet<String> {
        self.guards.iter().filter(|(name, guard)| *name != NODE && guard.wanted).map(|(name, _)| name.clone()).collect()
    }

    /// The first pause and the longest, of a mute and of a read that settled
    /// nothing.
    fn pause(&self) -> (Duration, Duration) {
        if self.quitting { (QUIT_RETRY, QUIT_RETRY) } else { RESET_RETRY }
    }

    /// When the pauses of the pair's guards end.
    fn pauses(&self, pair: [&str; 2]) -> impl Iterator<Item = Instant> {
        pair.into_iter().filter_map(|name| self.guards.get(name)).map(|guard| guard.until)
    }

    /// The pause after a read that settled nothing: twice the last one
    /// while the reason stays the same.
    fn unsettle(&mut self, why: Unsettled) -> Duration {
        let (first, longest) = self.pause();
        let pause = self.unsettled.filter(|(was, _)| *was == why).map_or(first, |(_, pause)| (pause * 2).min(longest));
        self.unsettled = Some((why, pause));
        pause
    }

    /// `muted` written to each device that needs it, of those as they were
    /// `read`: whether the sound server took every write. With the
    /// decision `turned`, a device with a guard is written again whatever
    /// was read of it, and is in doubt. Otherwise a guard whose pause is
    /// over is written again, and a device with no guard is written when it
    /// reads otherwise. Of two mutes the microphone's comes first.
    fn write(&mut self, read: &[(&str, bool)], muted: bool, turned: bool, before: Instant, now: &mut dyn FnMut() -> Instant, write: &mut dyn FnMut(&str, bool) -> bool) -> bool {
        let mut all = true;
        // (To quit there is less time for a mute's next try, and as long as
        // ever for an unmute to show.)
        let (first, longest) = if muted { self.pause() } else { RESET_RETRY };
        let mut read = read.to_vec();
        read.sort_by_key(|(name, _)| (*name == NODE) == muted);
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
            let pause = again.map_or(first, |guard| (guard.pause * 2).min(longest));
            let at = now();
            let doubt = match guard {
                Some(guard) if turned || (guard.doubt.is_some() && !guard.taken) => Some(at + RESET_RETRY.0),
                guard => guard.and_then(|guard| guard.doubt),
            };
            // (Read again no later than a doubt is over: to quit, there may
            // be no time for another pause.)
            let until = doubt.filter(|over| taken && *over > at).map_or(at + pause, |over| over.min(at + pause));
            self.guards.insert(name.to_owned(), Guard { wanted: muted, taken, doubt, until, pause });
        }
        all
    }

    /// The engine stopped, and its source went with it. A write to a
    /// microphone that is unsettled stays so.
    fn stopped(&mut self) {
        self.guards.remove(NODE);
        (self.followed, self.read, self.asked, self.again, self.unsettled) = (None, None, None, None, None);
    }

    /// No microphone is left. One that comes back has its mutes to settle,
    /// and an unmute whose pause is not over ([`Mutes::pass`]).
    fn unplugged(&mut self) {
        self.stopped();
        self.away = true;
    }

    /// When the service wakes itself to read the mutes again, and only
    /// while [`Mutes::pass`] would read: with a device list that has the
    /// source and the microphone, or the microphone alone with a write that
    /// is not settled, and with any or none for a service that is to leave.
    /// Otherwise the time waits, and one already past would wake the service
    /// without end.
    fn wake_at(&self, hint: Option<&Devices>, source: bool, microphone: Option<&str>) -> Option<Instant> {
        let microphone = microphone?;
        if source && (self.leaving.is_some() || hint.is_some_and(|d| muted(d, microphone).is_some())) {
            return self.again;
        }
        if !hint.map_or(self.quitting, |d| listed(d, microphone).is_some()) {
            return None;
        }
        self.guards.get(microphone).map(|guard| guard.until)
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

/// Asked to quit: the microphone's mute is read again. It has
/// [`QUIT_WITHIN`] to be settled, from the first call of this.
fn quit(by: &mut Option<Instant>, mutes: &mut Mutes) {
    if by.is_none() {
        let now = Instant::now();
        *by = Some(now + QUIT_WITHIN);
        mutes.quit(now);
    }
}

/// When to try again what was tried `now`, and the pause that leads there,
/// after the `last` one.
fn later(last: Option<(Instant, Duration)>, now: Instant) -> (Instant, Duration) {
    let pause = last.map_or(RESET_RETRY.0, |(_, pause)| (pause * 2).min(RESET_RETRY.1));
    (now + pause, pause)
}

/// Makes the service's source the default input, while the device list
/// (`listed`) has it and names another. One write is not enough: it can
/// fail, and the microphone can be chosen again just after it, which leaves
/// the list as it was, so that the watcher gives no new one. `retry` is when
/// it is tried again. There is none once the list names the source, or
/// while nothing can be said of it.
///
/// The list can be old by then: the watcher takes a moment to give one, and
/// a write over a microphone chosen in it would lose the choice. So the
/// service looks first, and writes only where the default is still the one
/// listed. For any other a list is on its way.
fn take_default(listed: Option<&Devices>, retry: &mut Option<(Instant, Duration)>, now: &mut impl FnMut() -> Instant, look: impl FnOnce() -> Option<Devices>, write: impl FnOnce()) {
    let default = |d: &Devices| d.default_device(Kind::Input).map(|i| i.name.clone());
    let Some(listed) = listed.filter(|d| d.inputs.iter().any(|i| i.name == NODE)).map(default).filter(|name| name.as_deref() != Some(NODE)) else {
        *retry = None;
        return;
    };
    if retry.is_some_and(|(at, _)| now() < at) {
        return;
    }
    if retry.is_none() || look().is_some_and(|d| default(&d) == listed) {
        write();
    }
    *retry = Some(later(*retry, now()));
}

/// How a reset of the source's volume went ([`reset_volume`]).
enum Reset {
    Written,
    /// Not written: something began to record from the source meanwhile.
    Recording,
    Failed,
}

/// Stop processing; the microphone is the default again, unless the person
/// chose another since, which stays. (Asked of the sound server: the list
/// can be older than that choice. It can be older than the service's own
/// write too, and so can the answer, so the microphone is made the default
/// where the answer names it already.)
fn give_back(engine: Option<RunningEngine>, default_in: &Option<String>, microphone: &Option<String>) {
    restore_default(
        engine.is_some(),
        default_in.as_deref(),
        microphone.as_deref(),
        || audio::devices_raw().ok(),
        |m| {
            let _ = audio::set_default(Kind::Input, m);
        },
    );
    drop(engine);
}

fn restore_default(running: bool, default_in: Option<&str>, microphone: Option<&str>, look: impl FnOnce() -> Option<Devices>, write: impl FnOnce(&str)) {
    if (running || default_in == Some(NODE))
        && let Some(m) = microphone
        && look().is_some_and(|d| d.inputs.iter().any(|i| i.name == m && !i.input_unavailable) && d.default_device(Kind::Input).is_none_or(|i| i.name == NODE || i.name == m))
    {
        write(m);
    }
}

/// SIGTERM and SIGINT: leave tidily (the microphone given back). SIGURG,
/// after an upgrade (olo-session sends it to the programs it replaced):
/// start again as the new version. Both are the service's loop to do, once
/// its microphone is settled. One that waits for a sound server that does
/// not answer is ended here, before olo-session does.
///
/// None of them has a handler, which could hold a stop in a thread that an
/// exec ends. They are blocked in every thread: the kernel holds one until
/// the thread here reads it, under a lock the exec takes too.
mod signals {
    use std::io::Read as _;
    use std::os::fd::{AsRawFd as _, FromRawFd as _};
    use std::sync::{Mutex, MutexGuard, PoisonError};

    use super::{ENDED_AFTER, Event, mpsc};

    /// Whether a stop was read. Signals are read, and the new version
    /// started, only with this held.
    static STOP: Mutex<bool> = Mutex::new(false);

    fn stop() -> MutexGuard<'static, bool> {
        STOP.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn ours() -> libc::sigset_t {
        // SAFETY: the set is emptied before anything is added to it.
        unsafe {
            let mut set = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGURG] {
                libc::sigaddset(&mut set, sig);
            }
            set
        }
    }

    /// What the calling thread blocks, and those it starts from now on.
    /// Comes back with what it was.
    fn mask(how: libc::c_int, set: &libc::sigset_t) -> libc::sigset_t {
        let mut before = ours();
        // SAFETY: two whole sets.
        unsafe { libc::pthread_sigmask(how, set, &mut before) };
        before
    }

    /// A stop that was `read`, or that waits to be.
    fn asked(read: bool) -> bool {
        // SAFETY: sigpending fills the set, which is empty if it cannot.
        let pending = unsafe {
            let mut set = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::sigpending(&mut set);
            set
        };
        // SAFETY: a whole set.
        read || [libc::SIGTERM, libc::SIGINT].iter().any(|sig| unsafe { libc::sigismember(&pending, *sig) } == 1)
    }

    /// Whether the service was asked to stop.
    pub fn stop_asked() -> bool {
        asked(*stop())
    }

    /// `exec`, which comes back only if it failed, unless the service was
    /// asked to stop. The new version starts with no signal blocked. A stop
    /// asked for from here on ends the process, whichever version it is.
    pub fn unless_stopped<T>(exec: impl FnOnce() -> T) -> Option<T> {
        let stop = stop();
        if asked(*stop) {
            return None;
        }
        let before = mask(libc::SIG_UNBLOCK, &ours());
        let failed = exec();
        mask(libc::SIG_SETMASK, &before);
        Some(failed)
    }

    /// Before any other thread is started.
    pub fn watch(tx: mpsc::Sender<Event>) {
        mask(libc::SIG_BLOCK, &ours());
        // SAFETY: a whole set. The descriptor is new, and this file's own.
        let mut signals = unsafe {
            let fd = libc::signalfd(-1, &ours(), libc::SFD_CLOEXEC | libc::SFD_NONBLOCK);
            if fd < 0 {
                tracing::warn!("voice: can't wait for signals: {}", std::io::Error::last_os_error());
                mask(libc::SIG_UNBLOCK, &ours());
                return;
            }
            std::fs::File::from_raw_fd(fd)
        };
        std::thread::Builder::new()
            .name("signals".into())
            .spawn(move || {
                loop {
                    let mut ready = libc::pollfd { fd: signals.as_raw_fd(), events: libc::POLLIN, revents: 0 };
                    // SAFETY: one descriptor, which is open.
                    unsafe { libc::poll(&mut ready, 1, -1) };
                    let mut upgraded = false;
                    let stopped = {
                        let mut stop = stop();
                        // (All there are: a stop beside an upgrade too.)
                        let mut info = [0u8; size_of::<libc::signalfd_siginfo>()];
                        while signals.read_exact(&mut info).is_ok() {
                            // (It begins with the signal's number.)
                            let urgent = info.starts_with(&libc::SIGURG.to_ne_bytes());
                            upgraded |= urgent;
                            *stop |= !urgent;
                        }
                        *stop
                    };
                    if stopped {
                        let _ = tx.send(Event::Quit);
                        std::thread::sleep(ENDED_AFTER);
                        // (No word of it in the log: whoever reads that may
                        // not answer either.)
                        // SAFETY: ends the process. (Not `exit`, which would
                        // run PipeWire's own end while its thread waits.)
                        unsafe { libc::_exit(0) };
                    }
                    // (A path that is not UTF-8 could not be started again:
                    // olo-session ends the old version later.)
                    if upgraded && std::fs::read_link("/proc/self/exe").is_ok_and(|exe| exe.to_str().is_some_and(|exe| exe.ends_with(" (deleted)"))) {
                        let _ = tx.send(Event::Upgrade);
                    }
                }
            })
            .expect("thread");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pipe_cannot_supply_or_hold_up_unsettled_mutes() {
        use std::os::unix::fs::FileTypeExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("olo-voice-mutes.json");
        let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: name is a nul-terminated path in this test's directory.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let pipe = std::fs::OpenOptions::new().read(true).write(true).open(&path).unwrap();
        let mut names = Names { path: path.clone(), all: BTreeSet::new(), kept: None, unread: Some(BTreeSet::new()) };
        let (tx, rx) = mpsc::channel();
        let read = std::thread::spawn(move || {
            let late = names.late();
            tx.send((late, names)).unwrap();
        });
        let result = rx.recv_timeout(Duration::from_secs(3));
        assert!(path.symlink_metadata().unwrap().file_type().is_fifo());
        std::fs::remove_file(&path).unwrap();
        drop(pipe);
        read.join().unwrap();
        let (late, mut names) = result.expect("the service waited for the pipe to close");
        assert!(late.is_empty());
        names.add("desk");
        assert!(!path.exists());
        std::fs::write(&path, br#"["headset"]"#).unwrap();
        assert_eq!(names.late(), BTreeSet::from(["headset".into()]));
        assert_eq!(std::fs::read(path).unwrap(), br#"["desk","headset"]"#);
    }

    #[test]
    fn microphone_ports_skip_an_empty_jack_without_switching_back_on_replug() {
        let mut devices = list(false, true);
        devices.inputs.swap(1, 3);
        devices.inputs[0].is_default = true;
        devices.inputs[1].input_unavailable = true;
        devices.inputs[3].description = "Built-in".into();
        let mut state = State::default();
        let mut current = Some("airpods".to_owned());
        follow_microphone(&devices, Some(NODE), &mut current, &mut state, false);
        assert_eq!(state.microphone.as_deref(), Some("airpods"));
        devices = without("airpods", devices);
        follow_microphone(&devices, Some(NODE), &mut current, &mut state, false);
        assert_eq!(state.microphone.as_deref(), Some("mic"));
        assert_eq!(state.microphone_label.as_deref(), Some("Built-in"));
        let mut mutes = Mutes::default();
        let (_, writes) = given(&mut mutes, current.as_deref().unwrap(), Some(&devices), Some(devices.clone()), Instant::now(), true);
        assert_eq!(writes, wrote("source", true), "the built-in microphone must stay muted");

        devices.inputs[1].input_unavailable = false;
        follow_microphone(&devices, Some(NODE), &mut current, &mut state, false);
        assert_eq!(state.microphone.as_deref(), Some("mic"));
        follow_microphone(&devices, Some("headset"), &mut current, &mut state, false);
        assert_eq!(state.microphone.as_deref(), Some("headset"));
        devices.inputs[1].input_unavailable = true;
        follow_microphone(&devices, Some(NODE), &mut current, &mut state, false);
        assert_eq!(state.microphone.as_deref(), Some("mic"));
    }

    #[test]
    fn microphone_ports_leave_no_capture_when_the_only_jack_is_empty() {
        let mut devices = without("airpods", without("mic", list(false, true)));
        devices.inputs[1].input_unavailable = true;
        let mut current = Some("headset".to_owned());
        let mut state = State { microphone_label: Some("Headset".into()), ..State::default() };
        follow_microphone(&devices, Some(NODE), &mut current, &mut state, false);
        assert!(current.is_none() && state.microphone.is_none() && state.microphone_label.is_none());
        devices.inputs[1].input_unavailable = false;
        follow_microphone(&devices, None, &mut current, &mut state, false);
        assert_eq!(state.microphone.as_deref(), Some("headset"));
    }

    #[test]
    fn microphone_ports_skip_the_unplugged_default_when_a_wireless_mic_disconnects() {
        let mut devices = list(false, true);
        devices.inputs.swap(1, 3);
        devices.inputs[1].input_unavailable = true;
        devices.inputs[1].is_default = true;
        devices.inputs[3].description = "Built-in".into();
        let mut current = Some("airpods".to_owned());
        let mut state = State::default();
        let mut update = |d: &Devices| {
            let default = d.default_device(Kind::Input).map(|i| i.name.as_str());
            follow_microphone(d, default, &mut current, &mut state, false);
            (state.microphone.clone(), state.microphone_label.clone())
        };
        assert_eq!(update(&devices).0.as_deref(), Some("airpods"));
        let disconnected = without("airpods", devices.clone());
        let built_in = (Some("mic".into()), Some("Built-in".into()));
        assert_eq!(update(&disconnected), built_in);
        // Reconnecting can leave the empty jack selected in the sound server.
        assert_eq!(update(&devices), built_in);
        assert_eq!(update(&without("mic", disconnected)), (None, None));
        devices.inputs[1].input_unavailable = false;
        assert_eq!(update(&devices).0.as_deref(), Some("headset"));
    }

    #[test]
    fn microphone_ports_never_open_another_input_to_stop_the_engine() {
        let mut devices = list(false, false);
        let mut current = Some("airpods".to_owned());
        let mut state = State::default();
        follow_microphone(&devices, Some("mic"), &mut current, &mut state, true);
        assert_eq!(state.microphone.as_deref(), Some("airpods"), "settle the recording already in progress");
        devices.inputs[2].input_unavailable = true;
        follow_microphone(&devices, Some(NODE), &mut current, &mut state, true);
        assert!(current.is_none() && state.microphone.is_none(), "an empty jack cannot start a new capture during shutdown");
    }

    #[test]
    fn microphone_ports_do_not_hand_back_a_disconnected_input() {
        let mut devices = list(false, false);
        devices.inputs[0].is_default = true;
        let handed_back = |d: &Devices| {
            let mut selected = None;
            restore_default(true, Some(NODE), Some("mic"), || Some(d.clone()), |name| selected = Some(name.to_owned()));
            selected
        };
        assert_eq!(handed_back(&devices).as_deref(), Some("mic"));
        devices.inputs[1].input_unavailable = true;
        assert_eq!(handed_back(&devices), None);
        devices.inputs[1].input_unavailable = false;
        assert_eq!(handed_back(&without("mic", devices.clone())), None);
        devices.inputs[0].is_default = false;
        devices.inputs[2].is_default = true;
        assert_eq!(handed_back(&devices), None, "the new choice must stay");
        restore_default(false, Some("airpods"), Some("mic"), || panic!("an idle service does not own the default"), |_| panic!("replaced the default"));
    }

    fn list(source: bool, mic: bool) -> Devices {
        let input = |name: &str, muted| audio::Device {
            name: name.into(),
            description: String::new(),
            volume: audio::Volume { level: 1.0, muted },
            channels: 1,
            is_default: false,
            input_unavailable: false,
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
        with(mutes, true, microphone, hint, read, at, taken)
    }

    /// The same with the service's `source` running or not.
    fn with(mutes: &mut Mutes, source: bool, microphone: &str, hint: Option<&Devices>, read: Option<Devices>, at: Instant, taken: bool) -> (bool, Vec<(String, bool)>) {
        let mut written = Vec::new();
        let made = mutes.pass(hint, source, microphone, &mut || at, &mut || read.clone(), &mut |name, muted| {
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
        mutes.pass(Some(hint), true, "mic", &mut || at, &mut || panic!("the devices read"), &mut |name, muted| panic!("{name} written {muted}"));
    }

    fn wakes(mutes: &Mutes, hint: (bool, bool)) -> Option<Instant> {
        mutes.wake_at(Some(&list(hint.0, hint.1)), true, Some("mic"))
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
        vec![("mic".to_owned(), true), ("source".to_owned(), true)]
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
        assert!(!m.pass(Some(&list(true, false)), true, "headset", &mut || t, &mut read, &mut |name, muted| panic!("{name} written {muted}")));
        assert_eq!(both(&mut m, "mic", (true, false), t, true), wrote("mic", true));
        // Unplugged for longer than its pause, it still has its mute to be
        // written when it is back, by a service started again too.
        for started_again in [false, true] {
            let (t, mut m) = (Instant::now(), Mutes::default());
            assert_eq!(both(&mut m, "mic", (false, false), t, true), NOTHING);
            assert_eq!(both(&mut m, "mic", (true, false), t, false), wrote("mic", true));
            assert_eq!(given(&mut m, "headset", Some(&list(true, false)), Some(without("mic", list(true, false))), t + PAUSE, true).1, NOTHING);
            if started_again {
                m = Mutes::after(&m.names(), t + PAUSE);
            }
            assert_eq!(both(&mut m, "mic", (false, false), t + PAUSE, true), muted_both(), "started again: {started_again}");
        }
        // An unmute ends there: its own mute is the source's.
        let (t, mut m) = (Instant::now(), Mutes::default());
        assert_eq!(both(&mut m, "mic", (true, true), t, true), NOTHING);
        assert_eq!(both(&mut m, "mic", (false, true), t, true), wrote("mic", false));
        assert!(m.names().is_empty(), "an unmute kept for the next service");
        assert_eq!(given(&mut m, "airpods", Some(&list(false, true)), Some(without("mic", list(false, true))), t + PAUSE, true).1, NOTHING);
        assert_eq!(both(&mut m, "mic", (false, true), t + PAUSE, true), wrote("source", true));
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
        // has its pause. One with the microphone alone has its mute written.
        let changed = list(false, false);
        for (case, read, written, pause) in [("it failed", None, NOTHING, PAUSE * 2), ("it lacked the source", Some(without(NODE, changed.clone())), wrote("mic", true), PAUSE)] {
            let (t, mut m) = (Instant::now(), Mutes::default());
            assert_eq!(both(&mut m, "mic", (false, false), t, true), NOTHING);
            assert_eq!(both(&mut m, "mic", (true, false), t, false), wrote("mic", true));
            let clock = std::cell::Cell::new(t + Duration::from_millis(1900));
            let mut slow = || {
                clock.set(t + Duration::from_millis(2100));
                read.clone()
            };
            m.pass(Some(&changed), true, "mic", &mut || clock.get(), &mut slow, &mut |name, muted| panic!("{name} written {muted}"));
            assert_eq!(wakes(&m, (false, false)), Some(t + PAUSE), "{case}");
            assert_eq!(given(&mut m, "mic", Some(&changed), read.clone(), clock.get(), true), (false, written));
            assert_eq!(wakes(&m, (false, false)), Some(clock.get() + pause), "{case}");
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
            assert_eq!(m.wake_at(gap.as_ref(), true, Some("mic")), None, "{case}");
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

    /// The engine ended by itself, or was turned off, with the microphone's
    /// mute not taken. Nothing wrote that mute until a source was there
    /// again, and turned off, never: apps recorded from the microphone.
    /// Written again after the same pauses, it wakes the service for no
    /// time already past, and for none once it shows.
    #[test]
    fn a_microphones_mute_is_written_again_with_no_source() {
        let (t, mut m) = (Instant::now(), Mutes::default());
        assert_eq!(both(&mut m, "mic", (false, false), t, true), NOTHING);
        assert_eq!(both(&mut m, "mic", (true, false), t, false), wrote("mic", true));
        m.stopped();
        // (The list can still have the source that went.)
        for left in [without(NODE, list(true, false)), list(true, false)] {
            assert_eq!(m.wake_at(Some(&left), false, Some("mic")), Some(t + PAUSE));
            assert_eq!(with(&mut m, false, "mic", Some(&left), None, t, true).1, NOTHING);
        }
        let left = without(NODE, list(true, false));
        for (after, read, taken, written, wake) in [
            (1, Some(false), false, wrote("mic", true), Some(3)),
            // A read that fails.
            (3, None, true, NOTHING, Some(7)),
            (7, Some(false), true, wrote("mic", true), Some(8)),
            (8, Some(true), true, NOTHING, None),
        ] {
            let read = read.map(|mic| without(NODE, list(true, mic)));
            assert_eq!(with(&mut m, false, "mic", Some(&left), read, t + PAUSE * after, taken).1, written, "after {after} pauses");
            assert_eq!(m.wake_at(Some(&left), false, Some("mic")), wake.map(|at| t + PAUSE * at), "after {after} pauses");
        }
    }

    /// Turned off, quitting or upgraded, the service took its source away
    /// with the microphone's mute not written yet, not taken or not even
    /// read, and apps recorded from the microphone. It leaves after a read
    /// begun since it was asked to, with no write to the microphone left
    /// unsettled. A microphone that is unplugged holds nothing up.
    #[test]
    fn the_source_goes_once_its_microphone_is_settled() {
        let (still, muted) = (list(false, false), list(true, false));
        let lacks = |name: &str| Some(without(name, muted.clone()));
        // The source was muted right before, which the watcher's list does
        // not have yet. What the read gave, the write of the microphone's
        // mute taken or not, and whether the service can leave.
        for (case, read, taken, leaves) in [
            ("nothing to settle", Some(still.clone()), true, true),
            ("its mute just written", Some(muted.clone()), true, false),
            ("its mute not taken", Some(muted.clone()), false, false),
            ("the read failed", None, true, false),
            ("the read lacked the source", lacks(NODE), true, false),
            ("the read lacked the microphone", lacks("mic"), true, true),
        ] {
            let (t, mut m) = (Instant::now(), Mutes::default());
            assert_eq!(both(&mut m, "mic", (false, false), t, true), NOTHING);
            m.leave(true, t);
            assert!(!m.settled(Some(&still), true, Some("mic")), "{case}: before a read");
            given(&mut m, "mic", Some(&still), read, t, taken);
            assert_eq!(m.settled(Some(&still), true, Some("mic")), leaves, "{case}");
            if !leaves {
                // Read again, written if need be, and read back.
                both(&mut m, "mic", (true, false), t + PAUSE, true);
                both(&mut m, "mic", (true, true), t + PAUSE, true);
                assert!(m.settled(Some(&list(true, true)), true, Some("mic")), "{case}: then settled");
            }
        }

        // With no device list it reads all the same, also when the source
        // is not among the devices yet.
        let (t, mut m) = (Instant::now(), Mutes::default());
        assert_eq!(both(&mut m, "mic", (false, false), t, true), NOTHING);
        m.leave(true, t);
        for (after, read, written, leaves) in [(0, lacks(NODE), NOTHING, false), (1, Some(muted.clone()), wrote("mic", true), false), (2, Some(list(true, true)), NOTHING, true)] {
            assert!(!m.settled(None, true, Some("mic")), "after {after} pauses, before the read");
            assert_eq!(m.wake_at(None, true, Some("mic")), Some(t + PAUSE * after));
            assert_eq!(given(&mut m, "mic", None, read, t + PAUSE * after, true).1, written);
            assert_eq!(m.settled(None, true, Some("mic")), leaves, "after {after} pauses");
        }

        // When that read fails too, the sound server is away: only a write
        // to the microphone holds the service up, and it is made again.
        for taken in [None, Some(false)] {
            let (t, mut m) = (Instant::now(), Mutes::default());
            assert_eq!(both(&mut m, "mic", (false, false), t, true), NOTHING);
            if let Some(taken) = taken {
                assert_eq!(both(&mut m, "mic", (true, false), t, taken), wrote("mic", true));
            }
            m.leave(true, t);
            assert!(!m.settled(None, true, Some("mic")), "before a read");
            assert_eq!(given(&mut m, "mic", None, None, t, true).1, NOTHING);
            assert_eq!(m.settled(None, true, Some("mic")), taken.is_none());
            assert!(!m.settled(Some(&still), true, Some("mic")), "the list back, and nothing read");
            assert_eq!(m.wake_at(None, true, Some("mic")), Some(t + PAUSE));
            assert_eq!(given(&mut m, "mic", None, Some(muted.clone()), t + PAUSE, false).1, wrote("mic", true));
            // Unplugged, it holds nothing up, and its mute is kept.
            given(&mut m, "mic", Some(&muted), lacks("mic"), t + PAUSE * 8, true);
            assert!(m.settled(Some(&muted), true, Some("mic")));
            assert!(m.names().contains("mic"));
        }
    }

    /// Asked to quit, the service has 2.5 seconds: a mute that was to wait
    /// 2 to 32 seconds is written at once, and again every half second.
    #[test]
    fn a_service_that_quits_writes_its_mute_at_once() {
        let (t, mut m) = (Instant::now(), Mutes::default());
        assert_eq!(both(&mut m, "mic", (false, false), t, true), NOTHING);
        assert_eq!(both(&mut m, "mic", (true, false), t, false), wrote("mic", true));
        m.quit(t);
        for i in 0..4 {
            let at = t + QUIT_RETRY * i;
            assert_eq!(both(&mut m, "mic", (true, false), at, false), wrote("mic", true));
            assert_eq!(wakes(&m, (true, false)), Some(at + QUIT_RETRY));
            assert!(!m.settled(Some(&list(true, false)), true, Some("mic")));
        }
    }

    /// A person unmuted the source and muted it again right before the
    /// service was asked to quit, or right after. Half a second later the
    /// microphone still read as muted, which counted as settled. The service
    /// left, and then its first unmute showed, on the microphone alone.
    #[test]
    fn a_service_that_quits_waits_for_an_unmute_still_to_show() {
        for quits_first in [false, true] {
            let (t, mut m) = (Instant::now(), Mutes::default());
            assert_eq!(both(&mut m, "mic", (true, true), t, true), NOTHING);
            if quits_first {
                m.quit(t);
            }
            assert_eq!(both(&mut m, "mic", (false, true), t, true), wrote("mic", false));
            assert_eq!(both(&mut m, "mic", (true, true), t, true), wrote("mic", true));
            if !quits_first {
                m.quit(t);
            }
            assert_eq!(both(&mut m, "mic", (true, true), t, true), NOTHING);
            // Woken by itself each time. The unmute shows at the second.
            let mut woken = Vec::new();
            while !m.settled(Some(&list(true, true)), true, Some("mic")) {
                let at = wakes(&m, (true, true)).unwrap();
                woken.push(at - t);
                both(&mut m, "mic", (true, woken.len() != 2), at, true);
            }
            assert_eq!(woken, [1, 2, 3, 4].map(|i| QUIT_RETRY * i), "quits first: {quits_first}");
        }
    }

    /// A person's unmute that took more than half a second to show, made
    /// while the service was quitting, was taken for lost: both were muted.
    #[test]
    fn an_unmute_made_while_the_service_quits_has_its_time_to_show() {
        let (t, mut m) = (Instant::now(), Mutes::default());
        assert_eq!(both(&mut m, "mic", (true, true), t, true), NOTHING);
        m.quit(t);
        assert_eq!(both(&mut m, "mic", (false, true), t, true), wrote("mic", false));
        let at = t + QUIT_RETRY;
        assert_eq!(both(&mut m, "mic", (false, true), at, true), NOTHING);
        assert_eq!(wakes(&m, (false, true)), Some(t + PAUSE));
        assert!(!m.settled(Some(&list(false, true)), true, Some("mic")));
        assert_eq!(both(&mut m, "mic", (false, false), at + QUIT_RETRY / 2, true), NOTHING);
        assert!(m.settled(Some(&list(false, false)), true, Some("mic")));
    }

    /// The sound server had the microphone and not the source, which the
    /// engine said was there. A service that was to leave read that again
    /// and again, and never wrote the microphone's mute.
    #[test]
    fn a_microphones_mute_is_written_again_while_the_source_is_not_read() {
        let secs = Duration::from_secs_f32;
        for (quits, expected) in [
            (true, [(secs(0.0), wrote("mic", true)), (secs(0.5), wrote("mic", true)), (secs(1.0), wrote("mic", true))]),
            (false, [(secs(0.0), NOTHING), (secs(2.0), wrote("mic", true)), (secs(6.0), wrote("mic", true))]),
        ] {
            let (t, mut m) = (Instant::now(), Mutes::default());
            assert_eq!(both(&mut m, "mic", (false, false), t, true), NOTHING);
            assert_eq!(both(&mut m, "mic", (true, false), t, false), wrote("mic", true));
            if quits {
                m.quit(t);
            } else {
                m.leave(true, t);
            }
            // The service wakes itself each time. The third write is taken.
            let written = [false, false, true].map(|taken| {
                let at = m.wake_at(None, true, Some("mic")).unwrap();
                let written = given(&mut m, "mic", None, Some(without(NODE, list(true, false))), at, taken).1;
                assert!(!m.settled(None, true, Some("mic")));
                (at - t, written)
            });
            assert_eq!(written, expected, "quits: {quits}");
            let at = m.wake_at(None, true, Some("mic")).unwrap();
            assert_eq!(given(&mut m, "mic", None, Some(list(true, true)), at, true).1, NOTHING);
            assert!(m.settled(None, true, Some("mic")));
        }
    }

    /// The last service's unmute of the microphone had not shown when it
    /// muted it again and ended. The next one wrote the mute, read it once
    /// and was sure of it, and when the unmute showed, took it for
    /// someone's: both were open.
    #[test]
    fn a_mute_of_the_last_service_is_in_doubt() {
        let t = Instant::now();
        let mut m = Mutes::after(&["mic".to_owned()].into(), t);
        // Before its source is there.
        let alone = without(NODE, list(false, false));
        assert_eq!(with(&mut m, false, "mic", Some(&alone), Some(alone.clone()), t, true).1, wrote("mic", true));
        let made = t + PAUSE / 4;
        assert_eq!(both(&mut m, "mic", (false, true), made, true), muted_both());
        assert_eq!(both(&mut m, "mic", (true, true), t + PAUSE / 2, true), NOTHING);
        // The unmute shows.
        assert_eq!(both(&mut m, "mic", (true, false), t + PAUSE * 3 / 4, true), NOTHING);
        assert!(m.names().contains("mic"));
        assert_eq!(wakes(&m, (true, false)), Some(made + PAUSE));
        assert_eq!(both(&mut m, "mic", (true, false), made + PAUSE, true), wrote("mic", true));
    }

    /// The names the last service left could be read at last, after reads
    /// of the devices had failed until the pause was the longest. The mute
    /// of the microphone in use waited for that pause to end, and the person
    /// was heard for up to 32 seconds more. Another microphone's leaves the
    /// pause as it is, and a read that fails now has its own.
    #[test]
    fn a_name_read_late_does_not_wait_for_the_next_read() {
        let names = |name: &str| BTreeSet::from([name.to_owned()]);
        for fails in [false, true] {
            let (t, mut m) = (Instant::now(), Mutes::default());
            let end = failing(&mut m, (false, false), t);
            let at = end - PAUSE * 8;
            m.join(&names("unplugged"), Some("mic"), at);
            rests(&mut m, &list(false, false), at);
            assert_eq!(wakes(&m, (false, false)), Some(end));
            m.join(&names("mic"), Some("mic"), at);
            if !fails {
                assert_eq!(both(&mut m, "mic", (false, false), at, true), muted_both());
                continue;
            }
            assert_eq!(pass(&mut m, "mic", (false, false), None, at, true), NOTHING);
            assert_eq!(wakes(&m, (false, false)), Some(at + RESET_RETRY.1));
            // (Known by now.)
            m.join(&names("mic"), Some("mic"), at + PAUSE);
            rests(&mut m, &list(false, false), at + PAUSE);
        }
    }

    /// The last microphone was unplugged right after its unmute was written,
    /// and that was forgotten at once. Back before the unmute showed, it was
    /// taken for muted, and the unmute then for someone's: the source was
    /// opened. Away for longer than the pause, it is a microphone like any
    /// other.
    #[test]
    fn an_unmute_is_not_forgotten_with_the_last_microphone() {
        let unplugged = |t| {
            let mut m = Mutes::default();
            assert_eq!(both(&mut m, "mic", (true, true), t, true), NOTHING);
            assert_eq!(both(&mut m, "mic", (false, true), t, true), wrote("mic", false));
            m.unplugged();
            m
        };
        let t = Instant::now();
        let (mut m, back) = (unplugged(t), t + PAUSE / 2);
        assert_eq!(both(&mut m, "mic", (false, true), back, true), muted_both());
        assert_eq!(both(&mut m, "mic", (true, false), back, true), NOTHING);
        assert_eq!(both(&mut m, "mic", (true, true), back + PAUSE, true), NOTHING);
        assert_eq!(wakes(&m, (true, true)), None);

        assert_eq!(both(&mut unplugged(t), "mic", (false, true), t + PAUSE, true), wrote("source", true));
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
        m.pass(Some(&list(true, false)), true, "mic", &mut || clock.get(), &mut || Some(list(true, false)), &mut |name, muted| {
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
        m.pass(Some(&list(true, true)), true, "mic", &mut || clock.get(), &mut read, &mut |name, muted| panic!("{name} written {muted}"));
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
        assert_eq!(m.wake_at(Some(&all), true, Some("mic")), Some(t + PAUSE));
        assert_eq!(m.wake_at(None, true, Some("mic")), None);
        assert_eq!(m.wake_at(Some(&all), true, None), None);
        assert_eq!(m.wake_at(Some(&without(NODE, all.clone())), true, Some("mic")), None);
        assert_eq!(m.wake_at(Some(&without("mic", all.clone())), true, Some("mic")), None);
        rests(&mut m, &without(NODE, all), t + PAUSE);
    }

    /// The source was made the default once, and apps went on with the
    /// microphone itself when that did not hold. Written again by a list
    /// that was old, it went over a microphone chosen since.
    #[test]
    fn the_default_is_written_again_until_the_list_names_the_source() {
        let naming = |default: &str| {
            let mut list = list(false, false);
            list.inputs.iter_mut().for_each(|i| i.is_default = i.name == default);
            list
        };
        // Whether the pass looked, whether it wrote, and when it is tried
        // again.
        let mut retry = None;
        let mut pass = |listed: Option<&Devices>, live: Option<Devices>, at: Instant| {
            let (mut looked, mut written) = (false, false);
            let look = || {
                looked = true;
                live
            };
            take_default(listed, &mut retry, &mut || at, look, || written = true);
            (looked, written, retry.map(|(at, _)| at))
        };
        let (mic, start) = (naming("mic"), Instant::now());
        // A new list is taken at its word.
        assert_eq!(pass(Some(&mic), None, start), (false, true, Some(start + PAUSE)));
        let mut at = start + PAUSE;
        // Later ones look: at another microphone, at the source (the list
        // that says so is not here, and may never come), in vain, and at
        // the one listed, which alone is written over.
        let looks = [(Some(naming("airpods")), false), (Some(naming(NODE)), false), (None, false), (Some(mic.clone()), true), (Some(mic.clone()), true)];
        for ((live, written), pause) in looks.into_iter().zip([2, 4, 8, 16, 16].map(|times| PAUSE * times)) {
            assert_eq!(pass(Some(&mic), live, at), (true, written, Some(at + pause)));
            assert_eq!(pass(Some(&mic), Some(mic.clone()), at + pause / 2), (false, false, Some(at + pause)));
            at += pause;
        }
        // Nothing to write, and nothing to wake for. The next time begins
        // with the first pause.
        for nothing in [Some(naming(NODE)), Some(without(NODE, mic.clone())), None] {
            assert_eq!(pass(nothing.as_ref(), None, at), (false, false, None));
            assert_eq!(pass(Some(&mic), None, at), (false, true, Some(at + PAUSE)));
        }
    }
}

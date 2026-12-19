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
}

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
    let mut followed: Option<Followed> = None;

    loop {
        let wait = retry_at.map(|t| t.saturating_duration_since(Instant::now())).or_else(|| state.active.then_some(Duration::from_secs(2)));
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
                }
                devices = d;
            }
            Some(Event::Settings) => (settings, boosts) = (Settings::load(), Boosts::load()),
            Some(Event::Engine(id)) if engine.as_ref().is_some_and(|e| e.id == id) => {}
            Some(Event::EngineExited(id, error)) if engine.as_ref().is_some_and(|e| e.id == id) => {
                engine = None;
                followed = None;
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
            state.boost_db = microphone.as_deref().map_or(0.0, |m| boosts.of(m));
        }

        if !settings.enabled || (devices.is_some() && microphone.is_none()) {
            give_back(engine.take(), &default_in, &microphone);
            followed = None;
            retry_at = None;
            state.error = settings.enabled.then(|| "no microphone".into());
        } else if let (Some(d), Some(microphone)) = (&devices, &microphone) {
            let speakers = d.default_device(Kind::Output).filter(|o| !o.private).map(|o| o.name.clone());
            let want = engine::Config {
                microphone: microphone.clone(),
                label: state.microphone_label.clone().unwrap_or_default(),
                speakers: speakers.filter(|_| settings.echo_cancellation),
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
                    engine = Some(RunningEngine { id, engine: started, config: want, last_frames: (0, 0), reset_volume: false });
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

        if let Some(RunningEngine { engine, config, last_frames, reset_volume: reset_pending, .. }) = &mut engine {
            use std::sync::atomic::Ordering::Relaxed;
            state.running = engine.stats.ready.load(Relaxed);
            state.echo_cancelling = state.running && config.speakers.is_some();
            state.error = None;
            let was = state.active;
            state.active = engine.stats.active.load(Relaxed);
            *reset_pending = !state.active && (was || *reset_pending);
            if state.running
                && let Some(d) = &devices
            {
                // Ours, once it's there, is where recordings come from.
                if d.inputs.iter().any(|i| i.name == NODE)
                    && default_in.as_deref() != Some(NODE)
                    && let Err(e) = audio::set_default(Kind::Input, NODE)
                {
                    tracing::warn!("voice: can't make the processed microphone the default: {e}");
                }
                if let Some(m) = &microphone {
                    follow(&mut followed, d, m);
                }
                if *reset_pending && !engine.stats.active.load(Relaxed) {
                    reset_volume(d);
                    *reset_pending = false;
                }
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

/// What the processed source and its microphone were last left as: the
/// microphone's name, and whether they're muted.
#[derive(Debug, Clone, PartialEq)]
struct Followed {
    microphone: String,
    muted: bool,
}

/// Whether the source and the microphone are both to be muted: as the
/// microphone is, unless the source was muted or unmuted since they were
/// last the same.
fn wanted(followed: Option<&Followed>, microphone: &str, source: bool, mic: bool) -> bool {
    match followed {
        // The source just made (WirePlumber puts nothing of its own back:
        // `state.restore-props`), or another microphone: the microphone's.
        Some(f) if f.microphone == microphone && source != f.muted => {
            // The source changed (an app's mute, the microphone key): the
            // microphone takes it.
            source
        }
        // The microphone changed (Olo's controls show it), or nothing.
        _ => mic,
    }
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
fn follow(followed: &mut Option<Followed>, d: &Devices, microphone: &str) {
    let (Some(source), Some(mic)) = (d.inputs.iter().find(|i| i.name == NODE), d.inputs.iter().find(|i| i.name == microphone)) else { return };
    // Just made: at 100% (PipeWire first says 0%).
    if followed.is_none() {
        reset_volume(d);
    }
    let muted = wanted(followed.as_ref(), microphone, source.volume.muted, mic.volume.muted);
    for (device, name) in [(source, NODE), (mic, microphone)] {
        if device.volume.muted != muted
            && let Err(e) = audio::set_device_muted(Kind::Input, name, muted)
        {
            tracing::warn!("voice: {name}'s mute: {e}");
        }
    }
    if followed.as_ref().is_none_or(|f| f.microphone != microphone || f.muted != muted) {
        tracing::info!("voice: the source and {microphone}: {}", if muted { "muted" } else { "not muted" });
    }
    *followed = Some(Followed { microphone: microphone.to_owned(), muted });
}

/// The source's volume back to 100%, as it's made and once nothing records
/// from it (PipeWire pauses it a few seconds after: its suspend timeout):
/// what an app's gain control left it at isn't the next recording's.
fn reset_volume(d: &Devices) {
    let Some(source) = d.inputs.iter().find(|i| i.name == NODE) else { return };
    if (source.volume.level - 1.0).abs() >= 0.005 {
        tracing::info!("voice: the source back to 100% from {}%", (source.volume.level * 100.0).round());
        if let Err(e) = audio::set_device_volume(Kind::Input, NODE, 1.0, source.channels) {
            tracing::warn!("voice: the source's volume: {e}");
        }
    }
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

    /// The microphone's, unless the source was muted or unmuted since they
    /// were the same; WirePlumber's or a stale state never wins at the
    /// start. Volume isn't followed: an app's gain control is its own.
    #[test]
    fn the_source_and_its_microphone_are_muted_as_one() {
        let kept = |muted| Followed { microphone: "mic".into(), muted };
        // New: the microphone's, whatever the source came up as.
        assert!(!wanted(None, "mic", true, false));
        // Muted on the source (an app, the microphone key): the microphone too.
        assert!(wanted(Some(&kept(false)), "mic", true, false));
        // Unmuted on the microphone (Preferences, Deskbar): the source too.
        assert!(!wanted(Some(&kept(true)), "mic", true, false));
        // Another microphone: its own.
        assert!(!wanted(Some(&kept(true)), "airpods", true, false));
        // Both as left: nothing changes.
        assert!(wanted(Some(&kept(true)), "mic", true, true));
    }
}

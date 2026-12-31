//! Sound: where sound goes and comes from, and how loud. Talks to the
//! sound server natively (`olo_system::audio`): a watcher thread keeps
//! the device list current, a worker thread applies changes, newest wins,
//! so dragging a slider never waits on the server.

use std::{
    sync::{
        Arc, OnceLock,
        mpsc::{Sender, channel},
    },
    time::Instant,
};

use olo_kit::{
    Cx, ParentElement as _, SharedString, Styled as _, div, px,
    widgets::{Button, CheckBox, EmptyState, MenuField, Slider},
};
use olo_sync::Mutex;
use olo_system::audio::{self, DeviceListError, Devices, Kind};

use crate::{Msg, PanelView, form::Ui, panel};
use olo_protocol::voice;

/// None until the sound server watcher reports its first result.
type Shared = Arc<Mutex<Option<audio::DeviceList>>>;

pub(super) enum Change {
    Default(Kind, String),
    Volume(Kind, String, f32, usize),
    Mute(Kind, String, bool),
    Voice(voice::Settings),
    Trial(crate::voice_try::Save),
    /// A microphone's boost (its node name, dB).
    Boost(String, f32),
    /// A Bluetooth device's card to a profile that plays (its sound was off).
    CardProfile(String, String),
}

struct Link {
    devices: Shared,
    /// The voice service's state, settings and microphones' boosts,
    /// followed.
    voice: Arc<Mutex<Voice>>,
    tx: Sender<Change>,
}

/// Take the microphone's name, label and boost together when Record
/// is pressed. Try It can stay open while the input changes.
pub(super) fn trial_input(state: &voice::State, boosts: &voice::Boosts, devices: Option<&Devices>) -> crate::voice_try::Microphone {
    let (name, label) = if let Some(id) = state.microphone.as_deref().filter(|id| !id.is_empty()) {
        let matching = devices.and_then(|d| d.inputs.iter().find(|m| m.name == id));
        let label = state.microphone_label.as_deref().filter(|s| !s.trim().is_empty() && *s != id).or_else(|| matching.map(|m| m.description.as_str()));
        (id, label)
    } else if let Some(mic) = devices.and_then(|d| d.default_device(Kind::Input)) {
        (mic.name.as_str(), Some(mic.description.as_str()))
    } else {
        return Default::default();
    };
    let label = label.filter(|s| !s.trim().is_empty() && *s != name).map(str::to_owned);
    crate::voice_try::Microphone { name: Some(name.to_owned()), label, boost_db: boosts.of(name) }
}

/// What the voice processing box shows: the service's state, the
/// settings, each microphone's boost.
type Voice = (voice::State, voice::Settings, voice::Boosts);

fn load_voice() -> Voice {
    (voice::State::load(), voice::Settings::load(), voice::Boosts::load())
}

/// Test data for the voice processing box: listening to a microphone
/// named as long as they come, cancelling echo, a quiet one (its boost
/// suggested, the longest note).
fn test_voice() -> Voice {
    let state = voice::State {
        pid: 1,
        running: true,
        microphone: Some("mic".into()),
        microphone_label: Some("MacBook Pro Microphone (Built-in Audio Analog Stereo)".into()),
        echo_cancelling: true,
        latency_ms: 40,
        speech_db: Some(-41.0),
        ..voice::State::default()
    };
    (state, voice::Settings::default(), voice::Boosts::default())
}

/// Test data: speakers, a headset and a microphone named as they come.
fn test_devices() -> Devices {
    let device = |name: &str, description: &str, level, is_default| audio::Device {
        name: name.into(),
        description: description.into(),
        volume: audio::Volume { level, muted: false },
        channels: 2,
        is_default,
        input_unavailable: false,
        bluetooth: None,
        private: false,
    };
    Devices {
        outputs: vec![
            device("speakers", "MacBook Pro Speakers (Built-in Audio Analog Stereo)", 0.55, false),
            device("headset", "Jabra Evolve2 85 Wireless Headset (USB Audio, Digital Stereo IEC958)", 0.7, false),
            // As the AirPods panel's test pair: their output, default here
            // so their part of the panel is laid out too.
            audio::Device {
                is_default: true,
                bluetooth: Some(audio::Bluetooth { address: "02:00:00:00:A1:01".into(), codec: "msbc".into(), profile: "headset-head-unit".into() }),
                ..device("airpods", "Travel AirPods Pro (2nd generation) for the Office", 0.4, false)
            },
        ],
        inputs: vec![device("mic", "MacBook Pro Microphone Array (Built-in Audio Analog Stereo)", 0.8, true)],
        no_output: false,
        // Connected, its sound off: said, with the way to turn it on.
        unplayable: vec![audio::Unplayable {
            card: "bluez_card.02_00_00_00_A1_04".into(),
            description: "Studio Buds+ in the Second Bedroom".into(),
            address: "02:00:00:00:A1:04".into(),
            why: audio::Silence::Off,
            profile: Some("a2dp-sink".into()),
        }],
    }
}

/// The sound server's watcher and the worker that changes it (one for
/// the app), telling the windows through `proxy` when anything changes.
fn link(proxy: olo_kit::Proxy) -> &'static Link {
    static LINK: OnceLock<Link> = OnceLock::new();
    LINK.get_or_init(|| {
        let devices: Shared = Default::default();
        // Tests (the layout lint): devices as long-named as real ones,
        // and no sound server.
        if cfg!(test) {
            *devices.lock().unwrap() = Some(Ok(test_devices()));
            return Link { devices, voice: Arc::new(Mutex::new(test_voice())), tx: channel().0 };
        }
        let voice = Arc::new(Mutex::new(load_voice()));
        let read = {
            let (voice, proxy) = (voice.clone(), proxy.clone());
            move |_: &[std::path::PathBuf]| {
                let now = load_voice();
                let mut v = voice.lock().unwrap();
                if *v != now {
                    let changed = v.0.microphone != now.0.microphone || v.1 != now.1 || v.2 != now.2;
                    let settings = now.1;
                    *v = now;
                    drop(v);
                    if changed {
                        crate::voice_try::input_changed(Some(settings));
                    }
                    proxy.send(Msg::Redraw);
                }
            }
        };
        if let Some(w) = olo_kit::watch::watch([voice::State::path(), voice::Settings::path(), voice::Boosts::path()], read) {
            // The app's, for as long as it runs.
            std::mem::forget(w);
        }
        let shared = devices.clone();
        std::thread::Builder::new()
            .name("sound-watch".into())
            .spawn(move || {
                audio::watch_device_list(|d| {
                    fn selected(list: &audio::DeviceList) -> Option<&str> {
                        list.as_ref().ok()?.default_device(Kind::Input).map(|d| d.name.as_str())
                    }
                    let mut current = shared.lock().unwrap();
                    let changed = current.as_ref().and_then(selected) != selected(&d);
                    *current = Some(d);
                    drop(current);
                    if changed {
                        crate::voice_try::input_changed(None);
                    }
                    proxy.send(Msg::Redraw);
                })
            })
            .expect("thread");
        let (tx, rx) = channel::<Change>();
        std::thread::Builder::new()
            .name("sound-apply".into())
            .spawn(move || {
                while let Ok(mut change) = rx.recv() {
                    // A slider drag queues many volumes: only the newest matters.
                    while let Ok(next) = rx.try_recv() {
                        let same = matches!((&change, &next),
                            (Change::Volume(k1, n1, ..), Change::Volume(k2, n2, ..)) if k1 == k2 && n1 == n2);
                        if !same {
                            apply(change);
                        }
                        change = next;
                    }
                    apply(change);
                }
            })
            .expect("thread");
        Link { devices, voice, tx }
    })
}

fn apply(change: Change) {
    let r = match &change {
        Change::Default(Kind::Output, name) if name == audio::NO_OUTPUT => audio::set_no_output(),
        Change::Default(kind, name) => audio::set_default(*kind, name),
        Change::Volume(kind, name, level, channels) => audio::set_device_volume(*kind, name, *level, *channels),
        Change::Mute(kind, name, mute) => audio::set_device_muted(*kind, name, *mute),
        Change::CardProfile(card, profile) => audio::set_card_profile(card, profile),
        Change::Trial(save) => {
            save.apply();
            Ok(())
        }
        Change::Voice(settings) => {
            if let Err(e) = settings.save() {
                tracing::warn!("sound: voice settings: {e}");
            }
            Ok(())
        }
        Change::Boost(microphone, db) => {
            let mut boosts = voice::Boosts::load();
            boosts.set(microphone, *db);
            if let Err(e) = boosts.save() {
                tracing::warn!("sound: microphone boost: {e}");
            }
            Ok(())
        }
    };
    if let Err(e) = r {
        tracing::warn!("sound: {e}");
    }
}

pub struct State {
    tab: usize,
    /// Drop the previous output's reply, even if it arrives after the switch.
    music: Option<(String, String, crate::airpods::MusicReply)>,
    /// The level being dragged, so the server's (slightly older) echoes
    /// don't make the knob jump: (kind, device, level, when).
    dragging: Option<(Kind, String, f32, Instant)>,
    link: &'static Link,
}

const TABS: [&str; 3] = ["Devices", "Voice", "Startup"];

impl State {
    pub fn tab_name(&self) -> &'static str {
        TABS[self.tab]
    }

    pub fn new(_cx: &mut Cx<PanelView>) -> State {
        State { tab: 0, music: None, dragging: None, link: link(olo_kit::proxy()) }
    }
}

fn state_of(v: &mut PanelView) -> Option<&mut State> {
    match &mut v.state {
        panel::State::Sound(st) => Some(st),
        _ => None,
    }
}

pub fn ui(ui: &mut Ui, st: &mut State) {
    let devices = st.link.devices.lock().unwrap().clone();
    if let Some((name, address, _)) = &st.music {
        let output = devices.as_ref().and_then(|list| list.as_ref().ok()).and_then(|d| d.default_device(Kind::Output));
        if !output.is_some_and(|d| &d.name == name && d.bluetooth.as_ref().is_some_and(|bt| bt.address.eq_ignore_ascii_case(address) && calls_profile(bt))) {
            st.music = None;
        }
    }
    if st.dragging.as_ref().is_some_and(|(.., at)| at.elapsed() > crate::form::HELD) {
        st.dragging = None;
    }
    ui.small_notes(true);
    let items = ui.collect(|ui| {
        if st.tab == 2 {
            startup(ui, st.link);
            return;
        }
        let devices = match devices {
            None => return ui.add(EmptyState::new("Looking for sound devices…").icon("sound")),
            Some(Err(error)) => {
                let message = match error {
                    DeviceListError::NoServer => "No sound server is running.",
                    DeviceListError::AccessDenied => "Access to sound devices was denied.",
                    DeviceListError::Unavailable => "Couldn’t read the list of sound devices.",
                };
                return ui.add(EmptyState::new(message).icon("sound"));
            }
            Some(Ok(d)) => d,
        };
        if st.tab == 0 {
            section(ui, st, &devices, Kind::Output);
            section(ui, st, &devices, Kind::Input);
        } else {
            voice_section(ui, st, &devices);
        }
    });
    let pick = ui.on_view(|v, i: &usize, cx| {
        if let Some(st) = state_of(v) {
            st.tab = *i;
            cx.notify();
        }
    });
    let tabs = olo_kit::widgets::TabView::new("sound-tabs", TABS.map(SharedString::from), st.tab).on_select(pick);
    crate::windows::tabbed(ui, tabs, items, ui.width());
}

fn startup(ui: &mut Ui, link: &'static Link) {
    // The server can resolve a changing default. With no outputs, or None
    // selected, there is nowhere to play. Recheck if the list changed after drawing.
    let can_play = move || matches!(&*link.devices.lock().unwrap(), Some(Ok(d)) if !d.no_output && !d.outputs.is_empty());
    let (on, chime) = (ui.s.startup_sound, ui.s.startup_chime);
    ui.check("Play a sound when Olo starts", on, |s, v| s.startup_sound = v);
    // Which, and a listen to it (Ben, 2026-11-06: "make sure that
    // in the sound prefs i can also preview the olo chime sound").
    let choices: Vec<(olo_protocol::StartupChime, &str)> = olo_protocol::StartupChime::ALL.iter().map(|c| (*c, c.name())).collect();
    ui.enabled_if(on, |ui| {
        ui.row(|ui| {
            ui.choose("startup-chime", &choices, &chime, |f| f.label("Sound:"), |s, v| s.startup_chime = v);
            ui.enabled_if(can_play(), |ui| {
                ui.button("Play", move |_, _| {
                    if can_play() {
                        play_startup(chime);
                    }
                });
            });
        });
    });
    // (Ben, 2026-11-16: not when muted, and "at the same volume
    // regardless of what the user volume is set at": said, since
    // Play goes by it too.)
    ui.note("It plays at a quarter of full volume, whatever yours is set to, and not while the sound is muted.");
}

/// Voice processing (the voice service): on or off, what for, how much
/// noise to take out, echo and level; and what it's doing now.
fn voice_section(ui: &mut Ui, st: &mut State, devices: &Devices) {
    let (state, settings, boosts) = st.link.voice.lock().unwrap().clone();
    let tx = st.link.tx.clone();
    let boost_tx = tx.clone();
    let save = move |s: voice::Settings| _ = tx.send(Change::Voice(s));
    let width = crate::windows::page_width(ui.width());
    let divider = crate::form::divider_for(&["Tuned for:", "Background noise:", "Noise model:", "Microphone boost:"]).max(130.0);
    if settings.enabled && settings.noise != voice::Noise::Off && state.noise_unavailable {
        ui.problem_note(olo_kit::words::tr("Noise suppression is unavailable. The microphone still works."));
    } else {
        ui.note(voice_note(&state, &settings, devices));
    }
    ui.ruled_section("Voice Processing", |ui| {
        let s2 = save.clone();
        ui.add_mark(CheckBox::new("Clean up the microphone’s sound", settings.enabled).on_toggle(move |on, _| s2(voice::Settings { enabled: *on, ..settings })));
        let modes: Vec<SharedString> = voice::Mode::ALL.iter().map(|m| SharedString::from(m.label())).collect();
        let at = voice::Mode::ALL.iter().position(|m| *m == settings.mode).unwrap_or(0);
        let s2 = save.clone();
        ui.add(
            MenuField::new("voice-mode", modes, at)
                .label("Tuned for:")
                .divider(divider)
                .width(width)
                .enabled(settings.enabled)
                .on_change(move |i, _| s2(voice::Settings { mode: voice::Mode::ALL[*i], ..settings })),
        );
        let levels: Vec<SharedString> = voice::Noise::ALL.iter().map(|n| SharedString::from(n.label())).collect();
        let at = voice::Noise::ALL.iter().position(|n| *n == settings.noise).unwrap_or(0);
        let s2 = save.clone();
        ui.add(
            MenuField::new("voice-noise", levels, at)
                .label("Background noise:")
                .divider(divider)
                .width(width)
                .enabled(settings.enabled)
                .on_change(move |i, _| s2(voice::Settings { noise: voice::Noise::ALL[*i], ..settings })),
        );
        // Which model takes it out: the voice 20 ms sooner with the
        // low-delay one.
        let models: Vec<SharedString> = voice::Model::ALL.iter().map(|m| SharedString::from(m.label())).collect();
        let at = voice::Model::ALL.iter().position(|m| *m == settings.model).unwrap_or(0);
        let s2 = save.clone();
        ui.add(
            MenuField::new("voice-model", models, at)
                .label("Noise model:")
                .divider(divider)
                .width(width)
                .enabled(settings.enabled && settings.noise != voice::Noise::Off)
                .on_change(move |i, _| s2(voice::Settings { model: voice::Model::ALL[*i], ..settings })),
        );
        let s2 = save.clone();
        ui.add_mark(
            CheckBox::new("Cancel echo from the speakers", settings.echo_cancellation).enabled(settings.enabled).on_toggle(move |on, _| s2(voice::Settings { echo_cancellation: *on, ..settings })),
        );
        // The microphone's boost (each its own), by steps, and the one
        // its voice was measured to want, to take at once.
        if let Some(mic) = state.microphone.clone() {
            let boost = boosts.of(&mic);
            let steps = (voice::BOOST_MAX_DB / voice::BOOST_STEP_DB) as usize;
            let names: Vec<SharedString> = (0..=steps).map(|i| SharedString::from(boost_label(i as f32 * voice::BOOST_STEP_DB))).collect();
            let at = ((boost / voice::BOOST_STEP_DB).round() as usize).min(steps);
            let suggested = state.speech_db.map(voice::suggested_boost).filter(|s| *s != boost);
            let (tx, mic2) = (boost_tx.clone(), mic.clone());
            let mut row = div().flex().flex_row().flex_wrap().items_center().gap(px(olo_kit::metrics::SPACING)).child(
                MenuField::new("voice-boost", names, at)
                    .label("Microphone boost:")
                    .divider(divider)
                    .enabled(settings.enabled)
                    .on_change(move |i, _| _ = tx.send(Change::Boost(mic2.clone(), *i as f32 * voice::BOOST_STEP_DB))),
            );
            if let Some(db) = suggested {
                let tx = boost_tx.clone();
                row = row.child(div().flex_1()).child(Button::new("Use Suggested").enabled(settings.enabled).on_click(move |_, _| _ = tx.send(Change::Boost(mic.clone(), db))));
            }
            ui.add(row);
            ui.note(boost_note(state.speech_db, boost));
        }
        let s2 = save.clone();
        ui.add_mark(CheckBox::new("Even out the voice’s level", settings.normalize).enabled(settings.enabled).on_toggle(move |on, _| s2(voice::Settings { normalize: *on, ..settings })));
        let link = st.link;
        let current = move || {
            let voice = link.voice.lock().unwrap();
            let devices = link.devices.lock().unwrap();
            trial_input(&voice.0, &voice.2, devices.as_ref().and_then(|d| d.as_ref().ok()))
        };
        ui.button("Try It…", move |_, cx| crate::voice_try::open(settings, current, link.tx.clone(), cx));
    });
}

/// A boost, as its menu says it.
fn boost_label(db: f32) -> String {
    if db <= 0.0 { olo_kit::words::tr("None").into() } else { format!("+{db:.0} dB") }
}

/// How loud the microphone's voice comes in, and what its boost does
/// with that, in a line.
fn boost_note(speech_db: Option<f32>, boost: f32) -> String {
    let Some(at) = speech_db else {
        return olo_kit::words::tr("How loud this microphone is gets measured as you talk on a call, or with Try It.").into();
    };
    let suggested = voice::suggested_boost(at);
    let aim = voice::AIM_DB;
    if suggested == boost && boost == 0.0 {
        olo_kit::tr!("Your voice comes in at {} dB: loud enough as it is.", format!("{:.0}", at))
    } else if suggested == boost {
        olo_kit::tr!("Your voice comes in at {} dB, boosted to {} dB.", format!("{:.0}", at), format!("{:.0}", at + boost))
    } else if suggested == 0.0 {
        olo_kit::tr!("Your voice comes in at {} dB: loud enough without a boost.", format!("{:.0}", at))
    } else {
        olo_kit::tr!("Your voice comes in at {} dB: {} brings it to the {} dB aimed for.", format!("{:.0}", at), boost_label(suggested), format!("{:.0}", aim))
    }
}

/// What the voice service is doing, in a line.
fn voice_note(state: &voice::State, settings: &voice::Settings, devices: &Devices) -> String {
    if !settings.enabled {
        return olo_kit::words::tr("Apps get the microphone’s sound as it is.").into();
    }
    if state.pid == 0 {
        return olo_kit::words::tr("The voice service isn’t running.").into();
    }
    if let Some(e) = &state.error {
        return olo_kit::tr!("Not working: {}.", e);
    }
    // (Which microphone, the Input box above says.)
    let echo = if !settings.echo_cancellation {
        ""
    } else if state.echo_cancelling {
        ", echo canceled"
    } else if devices.default_device(Kind::Output).is_some_and(|o| o.private) {
        ", no echo with headphones"
    } else {
        ""
    };
    olo_kit::tr!("Cleaning up the microphone’s sound: {} ms behind{}.", state.latency_ms, echo)
}

/// The AirPods behind a sound device, if it is theirs.
fn airpods_of(ui: &mut Ui, dev: &audio::Device) -> Option<olo_protocol::airpods::AirPods> {
    let bt = dev.bluetooth.as_ref()?;
    let (state, _) = crate::airpods::current(ui.cx);
    state.by_address(&bt.address).cloned()
}

fn calls_profile(bt: &audio::Bluetooth) -> bool {
    bt.profile.starts_with("headset-head-unit") || bt.profile.starts_with("headset_head_unit")
}

/// Under the output menu, for AirPods: how their sound is carried (music
/// quality, or call quality while their microphone is used), their noise
/// control, and the way to all their settings.
fn airpods_output(ui: &mut Ui, st: &State, dev: &audio::Device) {
    use olo_protocol::airpods::{Change, ListeningMode, Request};
    let Some(a) = airpods_of(ui, dev) else { return };
    let Some(bt) = &dev.bluetooth else { return };
    let calls = calls_profile(bt);
    if bt.high_quality() || calls {
        let codec = if bt.codec.is_empty() { olo_kit::words::tr("Unknown").to_owned() } else { bt.codec_name() };
        ui.note(if calls { olo_kit::tr!("{} · {} · call quality while the microphone is used", a.model, codec) } else { olo_kit::tr!("{} · {} · music quality", a.model, codec) });
    }
    let address = Some(a.address.clone());
    // (Under what it's about, on a line of its own: beside the noise
    // control and AirPods Preferences… there was no room, and the menu was
    // squeezed to nothing, its label over the button.)
    if calls {
        let name = dev.name.clone();
        let pair = a.address.clone();
        let request = ui.on_click_view(move |v, cx| {
            if let Some(st) = state_of(v) {
                st.music = Some((name.clone(), pair.clone(), crate::airpods::use_music(pair.clone(), cx.messenger())));
                cx.notify();
            }
        });
        let reply = st.music.as_ref().map(|(_, _, reply)| reply);
        ui.add(div().flex().flex_row().child(Button::new("Use Music Quality").enabled(reply.is_none_or(|r| r.get().is_some())).on_click(request)));
        if let Some(Err(problem)) = reply.and_then(|r| r.get()) {
            ui.problem_note(*problem);
        }
    }
    let mut row = div().flex().flex_row().flex_wrap().items_center().gap(px(olo_kit::metrics::SPACING));
    if a.abilities.noise_control && a.linked {
        let modes: Vec<ListeningMode> = ListeningMode::ALL.into_iter().filter(|m| *m != ListeningMode::Adaptive || a.abilities.adaptive).collect();
        let names: Vec<SharedString> = modes.iter().map(|m| SharedString::from(m.label())).collect();
        let at = a.settings.listening_mode.and_then(|m| modes.iter().position(|x| *x == m)).unwrap_or(0);
        let address = address.clone();
        row = row.child(MenuField::new("sound-noise-control", names, at).label("Noise control:").on_change(move |i, cx| {
            crate::airpods::ask(cx, Request::Set { address: address.clone(), change: Change::ListeningMode(modes[*i]) });
        }));
    }
    row = row.child(div().flex_1()).child(Button::new("AirPods Preferences…").on_click(move |_, _cx| {
        crate::prefs().open("airpods");
    }));
    ui.add(row);
}

/// In the input section while AirPods are connected: where to record from.
fn airpods_input(ui: &mut Ui, divider: f32) {
    use olo_protocol::airpods::MicrophoneChoice;
    let (state, settings) = crate::airpods::current(ui.cx);
    if state.connected().is_none() {
        return;
    }
    let choices = [(MicrophoneChoice::Computer, "This Computer’s Microphones"), (MicrophoneChoice::AirPods, "AirPods (High Quality)"), (MicrophoneChoice::AirPodsHeadset, "AirPods (Call Quality)")];
    let at = choices.iter().position(|(c, _)| *c == settings.microphone).unwrap_or(0);
    let names: Vec<SharedString> = choices.iter().map(|(_, n)| SharedString::from(*n)).collect();
    let note = match settings.microphone {
        MicrophoneChoice::Computer | MicrophoneChoice::AirPods => "AirPods keep playing at music quality while you record.",
        MicrophoneChoice::AirPodsHeadset => "AirPods play at call quality while their microphone is used.",
    };
    ui.add(MenuField::new("sound-airpods-mic", names, at).label("With AirPods:").divider(divider).width(crate::windows::page_width(ui.width())).on_change(move |i, cx| {
        let mut s = settings.clone();
        s.microphone = choices[*i].0;
        crate::airpods::save_settings(cx, s);
    }));
    ui.note(note);
}

fn section(ui: &mut Ui, st: &mut State, devices: &Devices, kind: Kind) {
    let (title, list, none, menu_label) = match kind {
        Kind::Output => ("Output", &devices.outputs, "No output devices.", "Play sound through:"),
        Kind::Input => ("Input", &devices.inputs, "No input devices.", "Record from:"),
    };
    let tx = st.link.tx.clone();
    let dragging = st.dragging.clone();
    let width = crate::windows::page_width(ui.width());
    let divider = crate::form::divider_for(&["Play sound through:", "Record from:", "With AirPods:"]).max(130.0);
    ui.ruled_section(title, |ui| {
        if list.is_empty() && kind == Kind::Input {
            ui.note(none);
            return;
        }
        // Sound goes to a device, or (output) to None: never forced onto
        // the only one there is (a speaker in another room).
        let none_first = kind == Kind::Output;
        let mut names: Vec<SharedString> = list.iter().map(|d| SharedString::from(d.description.clone())).collect();
        let mut names_of: Vec<String> = list.iter().map(|d| d.name.clone()).collect();
        if none_first {
            names.insert(0, "None".into());
            names_of.insert(0, audio::NO_OUTPUT.to_owned());
        }
        if kind == Kind::Input {
            airpods_input(ui, divider);
        }
        // The default and the devices arrive in separate replies.
        // Until they agree, leave the field unselected so a click on
        // the first device still asks the server to select it.
        let current = if none_first && (devices.no_output || list.is_empty()) { 0 } else { list.iter().position(|d| d.is_default).map_or(names.len(), |i| i + usize::from(none_first)) };
        let tx2 = tx.clone();
        ui.add(MenuField::new(format!("sound-device-{title}"), names, current).empty("Unavailable").label(menu_label).divider(divider).width(width).on_change(move |i, _| {
            if *i != current {
                let _ = tx2.send(Change::Default(kind, names_of[*i].clone()));
            }
        }));
        // Bluetooth devices connected with nothing playing through them:
        // named, with why, and their sound turned on where it can be.
        if kind == Kind::Output {
            for u in &devices.unplayable {
                ui.note(match u.why {
                    audio::Silence::Off => olo_kit::tr!("{} is connected, but sound is turned off.", u.description),
                    audio::Silence::NoWay => olo_kit::tr!("{} is connected, but Bluetooth audio is unavailable.", u.description),
                    audio::Silence::NotStarted => olo_kit::tr!("{} is connected, but audio playback didn’t start.", u.description),
                });
                if let Some(profile) = u.profile.clone() {
                    let (tx3, card) = (tx.clone(), u.card.clone());
                    let id = format!("sound-play-{card}");
                    ui.add(olo_kit::widgets::Button::new("Play Sound Through It").id(id).on_click(move |_, _| _ = tx3.send(Change::CardProfile(card.clone(), profile.clone()))));
                }
            }
        }
        if none_first && current == 0 {
            ui.note(if list.is_empty() { none } else { "Sound plays nowhere until you choose a device." });
            return;
        }
        let Some(dev) = list.get(current - usize::from(none_first)).cloned() else { return };
        let level = match &dragging {
            Some((k, n, l, _)) if *k == kind && *n == dev.name => *l,
            _ => dev.volume.level,
        };
        let label = if kind == Kind::Output { "Volume" } else { "Input level" };
        let (name, channels, tx2) = (dev.name.clone(), dev.channels, tx.clone());
        let on = ui.on_view(move |v, level: &f32, cx| {
            if let Some(st) = state_of(v) {
                st.dragging = Some((kind, name.clone(), *level, Instant::now()));
            }
            let _ = tx2.send(Change::Volume(kind, name.clone(), *level, channels));
            crate::form::again_once_let_go(cx);
            cx.notify();
        });
        let reading = olo_kit_base::numbers::percent(f64::from(level * 100.0), 0);
        ui.add(Slider::new(format!("volume-{title}"), level, 0.0..=1.0).step(0.01).label(label).value_text(reading).enabled(!dev.volume.muted).on_change(on));
        let name = dev.name.clone();
        // (An id of its own: the output's and the input's Mute, one id,
        // lost their clicks.)
        ui.add_mark(CheckBox::new(if kind == Kind::Output { "Mute output" } else { "Mute input" }, dev.volume.muted).id(format!("mute-{title}")).on_toggle(move |muted, _| {
            let _ = tx.send(Change::Mute(kind, name.clone(), *muted));
        }));
        if kind == Kind::Output {
            airpods_output(ui, st, &dev);
        }
    });
}

/// Olo's start-up sound played now: `olo-notifications --startup-sound`
/// (beside this program), which makes it, plays it and goes.
fn play_startup(chime: olo_protocol::StartupChime) {
    if cfg!(test) {
        return;
    }
    let Ok(exe) = std::env::current_exe() else { return };
    let notifications = std::path::PathBuf::from(exe.to_string_lossy().trim_end_matches(" (deleted)")).with_file_name("olo-notifications");
    let mut cmd = std::process::Command::new(&notifications);
    cmd.arg("--startup-sound").arg(chime.id()).stdin(std::process::Stdio::null());
    if let Err(e) = cmd.spawn().map(olo_xdg::reap_child) {
        tracing::warn!("{}: {e}", notifications.display());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_sound_defaults_never_target_the_first_device() {
        use olo_kit::{WindowOptions, lint, menu};

        crate::test_language::in_language("en", || {
            let _lint = lint::Lint::new();
            crate::set_for_tests(crate::lint::fresh_prefs());
            let mut devices = test_devices();
            for d in devices.outputs.iter_mut().chain(&mut devices.inputs) {
                d.is_default = false;
            }
            let shared = Arc::new(Mutex::new(Some(Ok(devices.clone()))));
            let (tx, changes) = channel();
            let link = Box::leak(Box::new(Link { devices: shared.clone(), voice: Arc::new(Mutex::new(test_voice())), tx }));
            let panel = panel::Panel::Sound;
            let (w, h) = PanelView::design(panel);
            let window = olo_kit::open_window(WindowOptions::new(panel.window_title(), w, h).fits_content(), move |cx| {
                let mut view = PanelView::new(panel, Default::default(), cx);
                state_of(&mut view).unwrap().link = link;
                view
            });
            // The server named a default absent from its device list.
            // The first remaining device is still an explicit choice.
            let nodes = lint::drawn(&window, |cx| cx.agent_nodes());
            assert_eq!(nodes.iter().filter(|n| n.role == "ComboBox" && n.value.as_ref().is_some_and(|v| v.as_str() == "Unavailable")).count(), 2);
            assert!(!nodes.iter().any(|n| n.role == "Slider" || n.name.as_ref().is_some_and(|name| name.starts_with("Mute "))));
            for (field, choice, kind, name) in [("Play sound through", "1", Kind::Output, "speakers"), ("Record from", "0", Kind::Input, "mic")] {
                crate::lint::click(&window, "ComboBox", field);
                assert!(lint::drawn(&window, move |cx| menu::choose_shown(cx, choice)));
                assert!(matches!(changes.recv_timeout(std::time::Duration::from_secs(5)), Ok(Change::Default(k, n)) if k == kind && n == name));
            }
            devices.outputs[0].is_default = true;
            devices.inputs[0].is_default = true;
            *shared.lock().unwrap() = Some(Ok(devices));
            window.update(|_, cx| cx.notify());
            let restored = lint::drawn(&window, |cx| cx.agent_nodes());
            assert_eq!(restored.iter().filter(|n| n.role == "Slider").count(), 2);
            window.close();
        });
    }

    #[test]
    fn startup_preview_needs_an_output_and_respects_none() {
        use olo_kit::{WindowOptions, lint};

        crate::test_language::in_language("en", || {
            let _lint = lint::Lint::new();
            crate::set_for_tests(crate::lint::fresh_prefs());
            let shared: Shared = Default::default();
            let link = Box::leak(Box::new(Link { devices: shared.clone(), voice: Arc::new(Mutex::new(test_voice())), tx: channel().0 }));
            let panel = panel::Panel::Sound;
            let (w, h) = PanelView::design(panel);
            let window = olo_kit::open_window(WindowOptions::new(panel.window_title(), w, h).fits_content(), move |cx| {
                let mut view = PanelView::new(panel, Default::default(), cx);
                state_of(&mut view).unwrap().link = link;
                view
            });
            for (error, message) in [
                (DeviceListError::AccessDenied, "Access to sound devices was denied."),
                (DeviceListError::Unavailable, "Couldn’t read the list of sound devices."),
                (DeviceListError::NoServer, "No sound server is running."),
            ] {
                *shared.lock().unwrap() = Some(Err(error));
                window.update(|_, cx| cx.notify());
                let nodes = lint::drawn(&window, |cx| cx.agent_nodes());
                assert!(nodes.iter().any(|n| n.role == "Label" && n.name.as_ref().is_some_and(|s| s.as_str() == message)), "{nodes:?}");
            }
            crate::lint::click(&window, "Tab", "Startup");
            let preview = |devices| {
                *shared.lock().unwrap() = Some(devices);
                window.update(|_, cx| cx.notify());
                let nodes = lint::drawn(&window, |cx| cx.agent_nodes());
                assert!(nodes.iter().any(|n| n.role == "ComboBox" && n.enabled), "the chime can still be chosen");
                nodes.iter().find(|n| n.role == "Button" && n.name.as_ref().is_some_and(|name| name.as_str() == "Play")).unwrap().enabled
            };
            assert!(!preview(Err(DeviceListError::NoServer)));
            let mut devices = test_devices();
            for output in &mut devices.outputs {
                output.is_default = false;
            }
            assert!(preview(Ok(devices.clone())), "the default can arrive after the list");
            devices.no_output = true;
            assert!(!preview(Ok(devices.clone())), "None was selected");
            devices.no_output = false;
            devices.outputs.clear();
            assert!(!preview(Ok(devices)), "only a microphone is connected");
            assert!(preview(Ok(test_devices())), "the speakers returned");
            window.close();
        });
    }

    #[test]
    fn the_volume_sliders_use_the_panels_percent_spacing() {
        use olo_kit::{WindowOptions, lint};

        let home = tempfile::tempdir().unwrap();
        if lint::own_program_with(std::thread::current().name().unwrap(), |child| {
            child.env_clear().env("HOME", home.path()).env("XDG_RUNTIME_DIR", home.path()).env("OLO_LANGUAGE", "de");
            child.env("OLO_DATA", olo_xdg::data_dirs().iter().find(|d| d.join("words/de.txt").is_file()).expect("the German catalog"));
        })
        .is_some()
        {
            return;
        }
        let _lint = lint::Lint::new();
        crate::set_for_tests(crate::lint::fresh_prefs());
        let panel = panel::Panel::Sound;
        let (w, h) = PanelView::design(panel);
        let options = WindowOptions::new(panel.window_title(), w, h).fits_content();
        let window = olo_kit::open_window(options, move |cx| PanelView::new(panel, Default::default(), cx));
        let nodes = lint::drawn(&window, |cx| cx.agent_nodes());
        let levels: Vec<_> = nodes.iter().filter(|n| n.role == "Slider").filter_map(|n| n.value.as_ref().map(SharedString::as_str)).collect();
        for (why, expected, can_play) in [
            (audio::Silence::Off, "Open ist verbunden, aber der Ton ist ausgeschaltet.", true),
            (audio::Silence::NoWay, "Open ist verbunden, aber Bluetooth-Audio ist nicht verfügbar.", false),
            (audio::Silence::NotStarted, "Open ist verbunden, aber die Audiowiedergabe wurde nicht gestartet.", true),
        ] {
            let mut devices = test_devices();
            let silent = &mut devices.unplayable[0];
            silent.description = "Open".into();
            silent.why = why;
            if !can_play {
                silent.profile = None;
            }
            *link(olo_kit::proxy()).devices.lock().unwrap() = Some(Ok(devices));
            window.update(|_, cx| cx.notify());
            let shown = lint::drawn(&window, |cx| cx.agent_nodes());
            let has = |role: &str, text: &str| shown.iter().any(|n| n.role == role && n.name.as_ref().is_some_and(|s| s.as_str() == text));
            assert!(has("Label", expected), "missing {expected:?} in {shown:?}");
            assert_eq!(has("Button", "Ton darüber abspielen"), can_play);
        }
        crate::lint::click(&window, "Tab", "Voice");
        let voice = lint::drawn(&window, |cx| cx.agent_nodes());
        // A failed model leaves the microphone and the requested noise
        // level in place. Only the status changes when it recovers.
        for unavailable in [true, false] {
            link(olo_kit::proxy()).voice.lock().unwrap().0.noise_unavailable = unavailable;
            window.update(|_, cx| cx.notify());
            let warning = lint::drawn(&window, |cx| cx.agent_nodes().iter().any(|n| n.name.as_ref().is_some_and(|s| s.contains("Rauschunterdrückung ist nicht verfügbar"))));
            assert_eq!(warning, unavailable);
        }
        window.close();
        let boost = voice.iter().find(|n| n.role == "ComboBox" && n.name.as_ref().is_some_and(|s| s.as_str() == "Mikrofonverstärkung")).and_then(|n| n.value.as_ref().map(SharedString::as_str));
        assert_eq!((levels.as_slice(), boost), (["40\u{a0}%", "80\u{a0}%"].as_slice(), Some("Keine")));
    }

    #[test]
    fn sound_explains_a_refused_music_switch_and_clears_it_on_retry() {
        use olo_kit::{WindowOptions, lint};
        use olo_protocol::airpods::{AirPodsState, Request};
        use std::{
            io::{BufRead as _, BufReader, Write as _},
            os::unix::net::UnixListener,
            time::Duration,
        };

        let home = tempfile::Builder::new().prefix("olo-music-").tempdir_in("/var/tmp").unwrap();
        if lint::own_program_with(std::thread::current().name().unwrap(), |child| {
            child.env_clear().env("HOME", home.path()).env("XDG_RUNTIME_DIR", home.path()).env("OLO_LANGUAGE", "en");
            child.env("OLO_AIRPODS_DIR", home.path()).env("OLO_TEST_AIRPODS", "1");
        })
        .is_some()
        {
            return;
        }
        let _lint = lint::Lint::new();
        let service = UnixListener::bind(AirPodsState::socket()).unwrap();
        let pair = crate::airpods::test_state();
        pair.save().unwrap();
        crate::set_for_tests(crate::lint::fresh_prefs());
        let panel = panel::Panel::Sound;
        let (w, h) = PanelView::design(panel);
        let window = olo_kit::open_window(WindowOptions::new(panel.window_title(), w, h).fits_content(), move |cx| PanelView::new(panel, Default::default(), cx));
        let button = "Use Music Quality";
        let error = "Couldn’t switch to music quality.";
        let until = |label: &'static str| {
            let deadline = Instant::now() + Duration::from_secs(4);
            loop {
                window.update(|_, cx| cx.notify());
                if lint::drawn(&window, move |cx| cx.agent_nodes().iter().any(|n| n.name.as_ref().is_some_and(|s| s.as_str() == label))) {
                    return;
                }
                assert!(Instant::now() < deadline, "Sound did not show {label}");
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        until(button);
        service.set_nonblocking(true).unwrap();
        for ok in [false, true] {
            crate::lint::click(&window, "Button", button);
            let deadline = Instant::now() + Duration::from_secs(4);
            let mut socket = loop {
                match service.accept() {
                    Ok((stream, _)) => break stream,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
                    Err(e) => panic!("no request for music quality: {e}"),
                }
            };
            socket.set_read_timeout(Some(Duration::from_secs(4))).unwrap();
            socket.set_write_timeout(Some(Duration::from_secs(4))).unwrap();
            let mut line = String::new();
            BufReader::new(&socket).read_line(&mut line).unwrap();
            let request = serde_json::from_str::<Request>(&line).unwrap();
            assert!(matches!(request, Request::Quality { address: Some(a), high: true } if a == pair.devices[0].address));
            if !ok {
                writeln!(socket, r#"{{"ok":false,"error":"unsupported profile"}}"#).unwrap();
                until(error);
            } else {
                writeln!(socket, r#"{{"ok":true}}"#).unwrap();
                lint::until_drawn(&window, "the Music button to become available again", move |_, cx| {
                    let nodes = olo_kit::agent::tree(cx).nodes;
                    nodes.iter().any(|n| n.name.as_deref() == Some(button) && n.enabled) && !nodes.iter().any(|n| n.name.as_deref() == Some(error))
                });
            }
        }
        window.close();
    }

    #[test]
    fn sound_only_offers_a_music_switch_for_a_known_call_profile() {
        use olo_kit::{WindowOptions, lint};

        crate::test_language::in_language("en", || {
            let _lint = lint::Lint::new();
            crate::set_for_tests(crate::lint::fresh_prefs());
            let panel = panel::Panel::Sound;
            let (w, h) = PanelView::design(panel);
            let window = olo_kit::open_window(WindowOptions::new(panel.window_title(), w, h).fits_content(), move |cx| PanelView::new(panel, Default::default(), cx));
            for (profile, calls, music) in [("", false, false), ("off", false, false), ("headset_head_unit", true, false), ("a2dp-sink", false, true)] {
                let mut devices = test_devices();
                let bt = devices.outputs.iter_mut().find(|d| d.is_default).unwrap().bluetooth.as_mut().unwrap();
                bt.profile = profile.into();
                bt.codec.clear();
                *link(olo_kit::proxy()).devices.lock().unwrap() = Some(Ok(devices));
                window.update(|_, cx| cx.notify());
                let names: Vec<_> = lint::drawn(&window, |cx| cx.agent_nodes()).into_iter().filter_map(|n| n.name).collect();
                assert_eq!(names.iter().any(|n| n.as_str() == "Use Music Quality"), calls, "{profile:?}");
                assert_eq!(names.iter().any(|n| n.contains(" · call quality")), calls);
                assert_eq!(names.iter().any(|n| n.contains(" · music quality")), music);
                assert!(!names.iter().any(|n| n.contains(" ·  · ")));
            }
            window.close();
        });
    }

    /// The boost's note: what to do to measure, what the boost suggested
    /// does, and nothing to do once it's right.
    #[test]
    fn the_boost_said() {
        assert!(boost_note(None, 0.0).contains("measured as you talk"));
        assert_eq!(boost_note(Some(-41.0), 0.0), "Your voice comes in at -41 dB: +15 dB brings it to the -26 dB aimed for.");
        assert_eq!(boost_note(Some(-41.0), 15.0), "Your voice comes in at -41 dB, boosted to -26 dB.");
        assert_eq!(boost_note(Some(-24.0), 0.0), "Your voice comes in at -24 dB: loud enough as it is.");
        assert_eq!(boost_note(Some(-24.0), 9.0), "Your voice comes in at -24 dB: loud enough without a boost.");
        assert_eq!((boost_label(0.0), boost_label(3.0)), ("None".to_owned(), "+3 dB".to_owned()));
    }
}

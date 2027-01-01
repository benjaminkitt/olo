//! Try Voice Processing (Preferences ▸ Sound ▸ Voice Processing ▸ Try
//! It…): a few seconds recorded from the microphone voice processing
//! cleans up, put through each setting worth comparing, as the live
//! service would (`olo_voice::trial`), and listed with what each adds:
//! its delay, its time a 10 ms frame (median and worst), what each stage
//! did to the sound, and what ran it (the processor's vector
//! instructions). Ben (2026-11-02, 2026-11-03): record a short sample,
//! show "in real time some kind of audio frequency graph/visualization
//! and what it's doing", report the delay, play it back "both with and
//! without the processing applied"; and "hearing how it sounds on the
//! different settings". Playing switches between the original and the
//! chosen setting's sound at the same place ([`olo_system::recording`]),
//! with a live spectrum of both (the kit's `Spectrum`); the one chosen
//! can be made the setting at once. How loud the voice came in is
//! measured from the recording (`olo_voice::SpeechLevel`): one too quiet
//! for the level Olo aims for is tried boosted too, by the amount that
//! brings it there (`voice::suggested_boost`: "Boosted +9 dB
//! (suggested)"), and a boost in use is tried without ("Not boosted") (Ben, 2026-11-16: "some inputs like airpods are not loud
//! enough on microphone input").
//!
//! Recording, trying and playing run off the UI thread; the recording
//! stays in memory and goes with the window. Echo cancellation isn't
//! tried: a recording has no speakers' sound beside it to take out.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use olo_kit::{
    Child, Cx, Element, FontWeight, InteractiveElement as _, IntoElement, Messenger, ParentElement as _, Styled as _, View, WindowCx, canvas, div, metrics as m, px, style, theme,
    widgets::{Button, Column, ColumnListView, LegendItem, ListModel, RadioButton, SCROLL_BAR, Spectrum, SpectrumSeries, StatusBar, StringView, legend, legend_height, list_height},
    words,
};
use olo_kit_base::numbers;
use olo_protocol::voice::{self, Settings};
use olo_sync::Mutex;
use olo_system::recording::{CaptureStart, Player, Recording};

/// How long a recording runs, at most (seconds).
pub const SECONDS: f32 = 6.0;
const SAMPLES: usize = (olo_system::recording::RATE as f32 * SECONDS) as usize;
/// The spectrum's bands.
const BANDS: usize = 48;

/// A setting tried: its name, the settings and the microphone's boost
/// (dB), and how it went once done.
pub struct Tried {
    pub name: String,
    pub settings: Settings,
    pub boost_db: f32,
    pub trial: Option<Result<olo_voice::Trial, String>>,
}

/// A setting worth comparing: its name, the settings, the boost (dB).
pub type Variant = (String, Settings, f32);

/// The settings worth comparing, from those in use (`now`, the
/// microphone boosted by `boost_db`): those, then each other noise level,
/// the level evened out or not, and the other mode; then the boost
/// `suggested` for the voice recorded (none if it's loud enough), and
/// none at all for a boosted one.
pub fn variants(now: Settings, boost_db: f32, suggested: Option<f32>) -> Vec<Variant> {
    let now = Settings { enabled: true, ..now };
    let mut out = vec![(olo_kit::words::tr("As set now").to_owned(), now, boost_db)];
    for n in voice::Noise::ALL.into_iter().filter(|n| *n != now.noise) {
        out.push((olo_kit::tr!("Background noise: {}", words::tr(n.label())), Settings { noise: n, ..now }, boost_db));
    }
    if now.noise != voice::Noise::Off {
        for model in voice::Model::ALL.into_iter().filter(|m| *m != now.model) {
            out.push((olo_kit::tr!("Noise model: {}", words::tr(model.label())), Settings { model, ..now }, boost_db));
        }
    }
    out.push((if now.normalize { olo_kit::words::tr("Level not evened out").into() } else { olo_kit::words::tr("Level evened out").into() }, Settings { normalize: !now.normalize, ..now }, boost_db));
    for mode in voice::Mode::ALL.into_iter().filter(|m| *m != now.mode) {
        let name = match mode {
            voice::Mode::Calls => words::tr("Tuned for calls"),
            voice::Mode::Recording => words::tr("Tuned for recording"),
        };
        out.push((name.to_owned(), Settings { mode, ..now }, boost_db));
    }
    if let Some(s) = suggested.filter(|s| *s != boost_db) {
        // (Short enough for the list's first column: "Microphone boosted
        // +15 dB (suggested)" was cut off there.)
        out.push((if s > 0.0 { olo_kit::tr!("Boosted {} dB (suggested)", format!("{:+.0}", s)) } else { olo_kit::words::tr("Not boosted (suggested)").into() }, now, s));
    }
    if boost_db > 0.0 && suggested != Some(0.0) {
        out.push((olo_kit::words::tr("Not boosted").into(), now, 0.0));
    }
    out
}

/// Where the window is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// Nothing recorded yet.
    Ready,
    Recording,
    /// Trying each setting on the recording.
    Trying,
    /// Every setting tried.
    Tried,
}

/// What the workers share with the window.
#[derive(Default)]
struct Shared {
    opening: Option<CaptureStart>,
    recording: Option<Recording>,
    original: Option<Arc<[f32]>>,
    tried: Vec<Tried>,
    error: Option<String>,
    silent_input: Option<String>,
    save_error: Option<String>,
    trying: bool,
    /// How loud the voice recorded came in (dB of full scale), if there
    /// was enough of it.
    speech_db: Option<f32>,
}

/// The input chosen for one recording. The sound server chooses its
/// default when Preferences has no microphone name.
#[derive(Clone, Default)]
pub(super) struct Microphone {
    pub name: Option<String>,
    pub label: Option<String>,
    pub boost_db: f32,
}

impl Microphone {
    fn silent(label: Option<&str>) -> String {
        match label {
            Some(label) => olo_kit::tr!("“{}” recorded only silence. Check that this is the right microphone and that it’s on.", label),
            None => words::tr("The recording is silent. Check that the microphone is on.").into(),
        }
    }
}

/// Play takes a snapshot. Only the rows which already succeeded have
/// tracks, with the original always at index zero.
struct Playback {
    rows: Vec<usize>,
    which: usize,
    /// None while the sound server opens this stream.
    player: Option<Player>,
}

type PlayerSlot = Arc<Mutex<Option<Playback>>>;

impl Playback {
    fn active(&self) -> bool {
        self.player.as_ref().is_none_or(|p| !p.finished())
    }

    fn choose(&mut self, row: usize, processed: bool) -> bool {
        self.which = if processed { self.rows.iter().position(|&i| i == row).map_or(0, |i| i + 1) } else { 0 };
        if let Some(p) = &self.player {
            p.choose(self.which);
        }
        self.which != 0
    }
}

type SoundQueue = std::sync::mpsc::Sender<crate::sound::Change>;

pub struct TryWindow {
    settings: Settings,
    tx: SoundQueue,
    saving: Option<SaveReply>,
    /// Only mark a row in use if both settings and boost are known.
    known: bool,
    /// The live boost, absent while another input is selected.
    active_boost: Option<f32>,
    input: Box<dyn Fn() -> Microphone>,
    microphone: Microphone,
    shared: Arc<Mutex<Shared>>,
    started: Option<Instant>,
    /// The window is closing or another recording has started.
    stop: Arc<AtomicBool>,
    /// Recording is to stop now (what came is tried).
    enough: Arc<AtomicBool>,
    player: PlayerSlot,
    /// Hearing the chosen setting's sound (else the original).
    processed: bool,
    list: ListModel,
    /// What moves while recording and playing (the spectrum, the status
    /// line): a view of its own, saying what it shows each frame then,
    /// while the rest says it again only when it changes (every frame of
    /// all of it was 1.8 ms).
    live: Child<LivePane>,
    /// The workers' news: the window says what it shows again.
    news: Messenger<()>,
}

/// The spectrum and the status line. It reads what the workers share
/// with the window itself; what's the window's own (when recording
/// began) it is told (`TryWindow::changed`).
pub struct LivePane {
    room: Room,
    shared: Arc<Mutex<Shared>>,
    player: PlayerSlot,
    list: ListModel,
    started: Option<Instant>,
    /// The spectra shown, smoothed: the original's and the processed's.
    shown: (Vec<f32>, Vec<f32>),
    /// Playing when last drawn (its end changes the buttons).
    was_playing: bool,
}

/// Playing came to its end (the live pane saw it): the buttons change.
struct PlayEnded;

/// Where it is: recording, trying, tried, or nothing yet.
fn phase_of(s: &Shared, started: Option<Instant>) -> Phase {
    if s.recording.is_some() || (started.is_some() && s.original.is_none() && s.error.is_none()) {
        Phase::Recording
    } else if s.trying {
        Phase::Trying
    } else if s.original.is_some() {
        Phase::Tried
    } else {
        Phase::Ready
    }
}

impl Drop for TryWindow {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.cancel_opening();
        self.stop_playing();
        let shared = self.shared.clone();
        // (Stopping is a round trip to the sound server: not on this
        // thread.)
        std::thread::spawn(move || {
            let recording = shared.lock().unwrap().recording.take();
            drop(recording);
        });
    }
}

// These windows are separate from the panels that Prefs redraws.
static WINDOWS: Mutex<Vec<olo_kit::WindowHandle<TryWindow>>> = Mutex::new(Vec::new());

fn follow(window: olo_kit::WindowHandle<TryWindow>) {
    let mut windows = WINDOWS.lock().unwrap();
    windows.retain(olo_kit::WindowHandle::is_open);
    windows.push(window);
}

/// Report what is in use without changing the microphone or boost
/// that produced the recording and its comparisons.
pub(super) fn input_changed(settings: Option<Settings>) {
    let mut windows = WINDOWS.lock().unwrap();
    windows.retain(olo_kit::WindowHandle::is_open);
    for window in &*windows {
        window.update(move |w, cx| {
            let mut changed = false;
            if let Some(settings) = settings
                && settings != w.settings
            {
                w.settings = settings;
                changed = true;
            }
            let current = (w.input)();
            let active = (w.microphone.name == current.name).then_some(current.boost_db);
            if active != w.active_boost || changed {
                w.active_boost = active;
                w.changed(cx);
            }
        });
    }
}

/// Ask for the current microphone on each recording.
pub(super) fn open(settings: Settings, input: impl Fn() -> Microphone + Send + 'static, tx: SoundQueue, _: &mut WindowCx) {
    let options = olo_kit::WindowOptions::new("Try Voice Processing", 760.0, 600.0);
    follow(olo_kit::open_window(options, move |cx| TryWindow::new(settings, input, tx, cx)));
}

impl TryWindow {
    fn new(settings: Settings, input: impl Fn() -> Microphone + 'static, tx: SoundQueue, cx: &mut Cx<Self>) -> TryWindow {
        let (shared, player): (Arc<Mutex<Shared>>, PlayerSlot) = Default::default();
        let list = ListModel::new(false);
        let live = {
            let (shared, player, list) = (shared.clone(), player.clone(), list.clone());
            cx.new_view(|cx| LivePane { room: Room::window(cx, &[]), shared, player, list, started: None, shown: (vec![-120.0; BANDS], vec![-120.0; BANDS]), was_playing: false })
        };
        cx.subscribe(&live, |w: &mut TryWindow, _: &PlayEnded, cx| w.changed(cx));
        TryWindow {
            settings,
            tx,
            saving: None,
            known: true,
            active_boost: None,
            input: Box::new(input),
            microphone: Microphone::default(),
            shared,
            started: None,
            stop: Default::default(),
            enough: Default::default(),
            player,
            processed: true,
            list,
            live,
            news: cx.messenger(),
        }
    }

    /// Something shown changed: every part says what it shows again.
    fn changed(&mut self, cx: &mut Cx<Self>) {
        cx.notify();
        let (started, player) = (self.started, self.player.clone());
        self.live.update(cx, |l, cx| {
            l.started = started;
            l.player = player;
            cx.notify();
        });
    }

    fn record(&mut self, cx: &mut Cx<Self>) {
        if self.saving.is_some() {
            return;
        }
        let take = self.begin(cx);
        std::thread::spawn(move || take.record());
    }

    /// A late reply from the last recording or player can only change
    /// its own copy. The spectrum and the controls both follow this one.
    fn begin(&mut self, cx: &mut Cx<Self>) -> Take {
        self.stop.store(true, Ordering::Relaxed);
        self.cancel_opening();
        self.stop_playing();
        self.saving = None;
        self.known = true;
        self.microphone = (self.input)();
        self.active_boost = Some(self.microphone.boost_db);
        self.shared = Arc::new(Mutex::new(Shared { opening: Some(CaptureStart::default()), ..Default::default() }));
        self.player = Default::default();
        self.stop = Default::default();
        self.enough = Default::default();
        self.started = Some(Instant::now());
        self.list.state_mut().remap_rows(|_| None);
        let shared = self.shared.clone();
        self.live.update(cx, |l, _| {
            l.shared = shared;
            l.was_playing = false;
            l.shown.0.fill(-120.0);
            l.shown.1.fill(-120.0);
        });
        self.changed(cx);
        Take { microphone: self.microphone.clone(), settings: self.settings, shared: self.shared.clone(), stop: self.stop.clone(), cut: self.enough.clone(), news: self.news.clone() }
    }

    fn cancel_opening(&self) -> bool {
        let opening = self.shared.lock().unwrap().opening.take();
        if let Some(start) = opening {
            start.cancel();
            return true;
        }
        false
    }

    /// A pending request has no samples. After acceptance, keep the
    /// recording up to the moment Stop was pressed.
    fn stop_recording(&mut self, cx: &mut Cx<Self>) {
        if self.cancel_opening() {
            self.started = None;
        } else {
            self.enough.store(true, Ordering::Relaxed);
        }
        self.changed(cx);
    }

    /// The setting chosen in the list.
    fn chosen(&self) -> usize {
        self.list.state().single().unwrap_or(0)
    }

    fn play(&mut self, cx: &mut Cx<Self>) {
        let Some(takes) = self.begin_playback(cx) else { return };
        let (slot, shared, news) = (self.player.clone(), self.shared.clone(), self.news.clone());
        std::thread::spawn(move || {
            let Some(which) = slot.lock().unwrap().as_ref().map(|p| p.which) else { return };
            let result = Player::start(takes, which, 0);
            {
                // Stop retires this slot. A delayed start cannot replace
                // its successor or publish an error over it.
                let mut s = shared.lock().unwrap();
                let mut slot = slot.lock().unwrap();
                let Some(current) = slot.as_mut() else { return };
                match result {
                    Ok(player) => {
                        // The selection may have changed during startup.
                        player.choose(current.which);
                        current.player = Some(player);
                    }
                    Err(e) => {
                        *slot = None;
                        s.error = Some(sound_error(&e));
                    }
                }
            }
            news.send(());
        });
    }

    fn begin_playback(&mut self, cx: &mut Cx<Self>) -> Option<Vec<Arc<[f32]>>> {
        let playing = self.player.lock().unwrap().as_ref().is_some_and(Playback::active);
        self.stop_playing();
        if playing {
            self.changed(cx);
            return None;
        }
        let mut playback = Playback { rows: Vec::new(), which: 0, player: None };
        let takes = {
            let s = self.shared.lock().unwrap();
            if s.error.is_some() {
                return None;
            }
            let mut takes = vec![s.original.clone()?];
            for (row, tried) in s.tried.iter().enumerate() {
                if let Some(Ok(t)) = &tried.trial {
                    playback.rows.push(row);
                    takes.push(Arc::from(t.out.as_slice()));
                }
            }
            takes
        };
        self.processed = playback.choose(self.chosen(), self.processed);
        self.player = Arc::new(Mutex::new(Some(playback)));
        self.changed(cx);
        Some(takes)
    }

    fn stop_playing(&self) {
        let old = self.player.lock().unwrap().take();
        if let Some(player) = old.and_then(|p| p.player) {
            std::thread::spawn(move || drop(player));
        }
    }

    /// A row that finishes after Play is available on the next Play.
    fn hear(&mut self, processed: bool, cx: &mut Cx<Self>) {
        let chosen = self.chosen();
        let ready = self.shared.lock().unwrap().tried.get(chosen).is_some_and(|t| matches!(t.trial, Some(Ok(_))));
        self.processed = if let Some(p) = self.player.lock().unwrap().as_mut().filter(|p| p.active()) { p.choose(chosen, processed) } else { processed && ready };
        self.changed(cx);
    }

    /// Use the selected settings, and only the boost for this microphone.
    fn use_chosen(&mut self, cx: &mut Cx<Self>) {
        // Recheck even if the click arrived before the input change.
        if self.saving.is_some() || self.active_boost.is_none() || (self.input)().name != self.microphone.name {
            return;
        }
        let chosen = self.chosen();
        let Some((settings, level)) = self.shared.lock().unwrap().tried.get(chosen).filter(|t| matches!(t.trial, Some(Ok(_)))).map(|t| (t.settings, t.boost_db)) else { return };
        let boost = (level != self.microphone.boost_db).then_some(level);
        let reply: SaveReply = Default::default();
        let save = Save { settings, microphone: self.microphone.name.clone(), boost, reply: reply.clone(), news: self.news.clone() };
        match self.tx.send(crate::sound::Change::Trial(save)) {
            Ok(()) => self.saving = Some(reply),
            Err(e) => self.shared.lock().unwrap().save_error = Some(olo_kit::tr!("couldn’t save the setting: {}", e)),
        }
        self.changed(cx);
    }
}

/// The Sound worker serializes writes from both windows. Send it only
/// the settings, without keeping the recording alive.
pub(super) struct Save {
    settings: Settings,
    microphone: Option<String>,
    boost: Option<f32>,
    reply: SaveReply,
    news: Messenger<()>,
}

type SaveReply = Arc<Mutex<Option<Applied>>>;

#[derive(Default)]
struct Applied {
    settings: Option<Settings>,
    boost: Option<f32>,
    error: Option<String>,
}

impl Save {
    pub(super) fn apply(&self) {
        let mut applied = Applied::default();
        let result = self.write(&mut applied);
        applied.error = result.err();
        *self.reply.lock().unwrap() = Some(applied);
        self.news.send(());
    }

    fn write(&self, applied: &mut Applied) -> Result<(), String> {
        // A missing file has defaults. Never replace unreadable settings
        // or the other microphones' boosts with defaults.
        fn read<T: serde::de::DeserializeOwned + Default>(path: std::path::PathBuf) -> std::io::Result<T> {
            match std::fs::read(path) {
                Ok(data) => serde_json::from_slice(&data).map_err(|_| std::io::ErrorKind::InvalidData.into()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
                Err(e) => Err(e),
            }
        }

        // Echo cancellation wasn't part of the trial. Keep its current
        // value, including any change since Try It opened.
        let setting_error = |e| olo_kit::tr!("couldn’t save the setting: {}", e);
        let current: Settings = read(Settings::path()).map_err(setting_error)?;
        applied.settings = Some(current);
        let settings = Settings { enabled: true, echo_cancellation: current.echo_cancellation, ..self.settings };
        if settings != current {
            settings.save().map_err(setting_error)?;
            applied.settings = Some(settings);
        }
        // A different noise setting may leave the boost alone. Read
        // it anyway, since Sound could have changed it in the meantime.
        if let Some(name) = &self.microphone {
            let boost_error = |e| olo_kit::tr!("couldn’t save the boost: {}", e);
            let mut boosts: voice::Boosts = read(voice::Boosts::path()).map_err(boost_error)?;
            let current = boosts.of(name);
            applied.boost = Some(current);
            if let Some(level) = self.boost
                && level != current
            {
                boosts.set(name, level);
                boosts.save().map_err(boost_error)?;
                applied.boost = Some(level);
            }
        }
        Ok(())
    }
}

/// A single recording and the settings tried on it, all on a worker.
struct Take {
    microphone: Microphone,
    settings: Settings,
    shared: Arc<Mutex<Shared>>,
    stop: Arc<AtomicBool>,
    cut: Arc<AtomicBool>,
    news: Messenger<()>,
}

impl Take {
    fn fail(&self, reason: String) {
        if !self.stop.load(Ordering::Relaxed) {
            self.shared.lock().unwrap().error = Some(reason);
            self.news.send(());
        }
    }

    fn record(self) {
        if self.stop.load(Ordering::Relaxed) {
            return;
        }
        let Some(start) = self.shared.lock().unwrap().opening.clone() else { return };
        let opened = Recording::start_with(&start, self.microphone.name.as_deref());
        {
            // Stop and acceptance compete for the same request. If Stop
            // got there first, drop any late stream here on the worker.
            let mut s = self.shared.lock().unwrap();
            if s.opening.take().is_none() || self.stop.load(Ordering::Relaxed) {
                return;
            }
            match opened {
                Ok(recording) => s.recording = Some(recording),
                Err(why) => {
                    s.error = Some(sound_error(&why));
                    self.news.send(());
                    return;
                }
            }
        }
        self.news.send(());
        // A source can stop sending samples without closing. Allow a
        // second for startup and delivery of the final fragment.
        let deadline = Instant::now() + std::time::Duration::from_secs_f32(SECONDS + 1.0);
        while !self.stop.load(Ordering::Relaxed) && !self.cut.load(Ordering::Relaxed) && Instant::now() < deadline {
            if !self.shared.lock().unwrap().recording.as_ref().is_some_and(|r| r.len() < SAMPLES && !r.interrupted()) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let Some(r) = self.shared.lock().unwrap().recording.take() else { return };
        if self.stop.load(Ordering::Relaxed) {
            return;
        }
        let cut = self.cut.load(Ordering::Relaxed);
        match r.finish_checked() {
            Err(why) => self.fail(sound_error(&why)),
            Ok(got) if !cut && got.len() < SAMPLES => self.fail(sound_error("the sound server did not answer")),
            Ok(got) => self.compare(got, olo_voice::trial),
        }
    }

    /// The same setting trials on any recording. Tests supply synthetic
    /// samples and model responses without opening a device.
    fn compare(self, mut got: Vec<f32>, trial: impl Fn(Settings, f32, &[f32]) -> Result<olo_voice::Trial, String>) {
        if self.stop.load(Ordering::Relaxed) {
            return;
        }
        got.truncate(SAMPLES);
        if got.len() < olo_system::recording::RATE as usize / 2 {
            self.fail(words::tr("Nothing came from the microphone.").into());
            return;
        }
        // Muted inputs can deliver every frame on time, all zero.
        if got.iter().all(|&sample| sample == 0.0) {
            self.shared.lock().unwrap().silent_input = self.microphone.label.clone();
            self.fail(Microphone::silent(self.microphone.label.as_deref()));
            return;
        }
        let original: Arc<[f32]> = got.into();
        let mut heard = olo_voice::SpeechLevel::default();
        for f in original.as_chunks::<{ olo_voice::FRAME }>().0 {
            heard.add(f);
        }
        let speech_db = heard.speech_db();
        let suggested = speech_db.map(voice::suggested_boost).filter(|_| self.microphone.name.is_some());
        let variants = variants(self.settings, self.microphone.boost_db, suggested);
        {
            let mut s = self.shared.lock().unwrap();
            s.original = Some(original.clone());
            s.speech_db = speech_db;
            s.tried = variants.iter().map(|(name, settings, boost_db)| Tried { name: name.clone(), settings: *settings, boost_db: *boost_db, trial: None }).collect();
            s.trying = true;
        }
        self.news.send(());
        // Warm up what the settings share before timing the first one.
        let _ = trial(self.settings, 1.0, &original[..original.len().min(4800)]);
        for (i, (_, settings, boost_db)) in variants.into_iter().enumerate() {
            if self.stop.load(Ordering::Relaxed) {
                return;
            }
            let result = trial(settings, voice::gain(boost_db), &original);
            if self.stop.load(Ordering::Relaxed) {
                return;
            }
            if let Err(reason) = &result {
                // Only the bundled model's setup error, never the recording
                // or the microphone's name.
                tracing::warn!("voice processing trial failed for {} ({}): {reason}", settings.model.word(), settings.noise.label());
            }
            self.shared.lock().unwrap().tried[i].trial = Some(result);
            self.news.send(());
        }
        self.shared.lock().unwrap().trying = false;
        self.news.send(());
    }
}

/// Translate the sound client's own messages. Keep the system's
/// explanation intact and leave server identifiers out of the dialog.
fn sound_error(why: &str) -> String {
    if why == "no sound server" {
        return words::tr("No sound server is running.").into();
    }
    if let Some(e) = why.strip_prefix("can't reach the sound server: ") {
        return olo_kit::tr!("{}: {}", words::tr("can’t reach the sound server"), words::of_text(e));
    }
    if let Some(e) = why.strip_prefix("can't play: ") {
        return olo_kit::tr!("Failed: {}", e);
    }
    let why = match why {
        "can't record: Server error: No such entity" => "the microphone was disconnected",
        _ => why.strip_prefix("can't record: ").unwrap_or(why),
    };
    let detail = if why.starts_with("the sound server opened the microphone “") || why.starts_with("the sound server didn't say which microphone it opened for “") {
        words::tr("the sound server could not confirm the microphone").into()
    } else {
        words::of_text(why)
    };
    olo_kit::tr!("The microphone can’t be recorded ({}).", detail)
}

/// A duration in ms, to a tenth under 10.
fn ms(d: std::time::Duration) -> String {
    let v = d.as_secs_f64() * 1000.0;
    format!("{} ms", numbers::fixed(v, usize::from(v < 10.0)))
}

fn db(v: f64) -> String {
    if v.abs() < 0.05 { "—".into() } else { format!("{}{} dB", if v > 0.0 { "+" } else { "" }, numbers::fixed(v, 1)) }
}

impl LivePane {
    /// The spectra now: of what's coming in while recording, of the
    /// original and the processed where they're playing.
    fn spectra(&mut self) -> bool {
        let (original, processed) = {
            let s = self.shared.lock().unwrap();
            if let Some(r) = &s.recording {
                (Some(olo_voice::spectrum(&r.tail(olo_voice::SPECTRUM_WINDOW), BANDS)), None)
            } else if let Some(playback) = self.player.lock().unwrap().as_ref()
                && let Some(p) = playback.player.as_ref().filter(|p| !p.finished())
            {
                let at = p.position();
                let o = s.original.as_ref().map(|o| olo_voice::spectrum(&o[..at.min(o.len())], BANDS));
                let chosen = self.list.state().single().unwrap_or(0);
                let pr = s
                    .tried
                    .get(chosen)
                    .filter(|_| playback.rows.contains(&chosen))
                    .and_then(|t| t.trial.as_ref())
                    .and_then(|t| t.as_ref().ok())
                    .map(|t| olo_voice::spectrum(&t.out[..at.min(t.out.len())], BANDS));
                (o, pr)
            } else {
                (None, None)
            }
        };
        let live = original.is_some();
        // Smoothed, so a voice reads as a shape, not a flicker.
        let ease = |shown: &mut Vec<f32>, now: Option<Vec<f32>>| {
            let now = now.unwrap_or_else(|| vec![-120.0; BANDS]);
            for (s, n) in shown.iter_mut().zip(now) {
                *s = if n > *s { 0.5 * *s + 0.5 * n } else { 0.85 * *s + 0.15 * n };
            }
        };
        ease(&mut self.shown.0, original);
        ease(&mut self.shown.1, processed);
        live || self.shown.0.iter().chain(&self.shown.1).any(|v| *v > -100.0)
    }
}

const INTRO: &str = "Record a few seconds as you talk on a call, with the room as it is; then hear and see what each setting does to it. The recording stays in memory and goes when you close this.";

/// A short, wide tile has room beside the settings list. A quarter
/// keeps the spectrum above it and puts the notes on the buttons.
#[derive(Clone, Copy, PartialEq)]
struct Room {
    beside: bool,
    notes: bool,
    live_width: f32,
    height: f32,
}

impl Room {
    fn window(cx: &WindowCx, columns: &[Column]) -> Self {
        const SIDE_MIN: f32 = 800.0;
        const GRAPH_SHARE: f32 = 0.42;
        let size = cx.viewport_size();
        let width = (f32::from(size.width) - 2.0 * m::WINDOW_INSET).max(1.0);
        let height = f32::from(size.height);
        let beside = height < 480.0 && width >= SIDE_MIN;
        let notes = height >= if width >= 680.0 { 560.0 } else { 680.0 };
        let live_width = if beside {
            // Reserve six points per spectrum band inside the two-point
            // frame. The setting names and headings can use the rest.
            let available = width - crate::form::COLUMN_GAP;
            let graph_min = BANDS as f32 * m::TIGHT + 4.0;
            let table = columns.iter().map(|c| c.min_width).sum::<f32>() + SCROLL_BAR + list_height(0, 0.0, false);
            (available - table.ceil()).clamp(graph_min, available * GRAPH_SHARE)
        } else {
            width
        };
        Self { beside, notes, live_width, height }
    }
}

impl View for TryWindow {
    /// The workers' news.
    type Message = ();

    fn message(&mut self, _: (), cx: &mut Cx<Self>) {
        if let Some(applied) = self.saving.as_ref().and_then(|reply| reply.lock().unwrap().take()) {
            self.saving = None;
            self.known = applied.settings.is_some() && (self.microphone.name.is_none() || applied.boost.is_some());
            if let Some(settings) = applied.settings {
                self.settings = settings;
            }
            if let Some(level) = applied.boost {
                self.microphone.boost_db = level;
                if self.active_boost.is_some() {
                    self.active_boost = Some(level);
                }
            }
            self.shared.lock().unwrap().save_error = applied.error;
        }
        self.changed(cx);
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let p = theme::palette();
        let (list, buttons, note, room) = self.controls(cx);
        if self.live.read(cx).room != room {
            self.live.update(cx, |pane, cx| {
                pane.room = room;
                cx.notify();
            });
        }
        let mut col = div().flex().flex_col().gap(px(m::SPACING)).size_full().p(px(m::WINDOW_INSET));
        if room.notes {
            col = col.child(StringView::new(INTRO).wrap(true));
        }
        let main = div().flex().flex_1().min_h_0();
        let main = if room.beside {
            main.flex_row().gap(px(crate::form::COLUMN_GAP)).child(div().w(px(room.live_width)).flex_shrink_0().child(self.live.element()))
        } else {
            main.flex_col().gap(px(m::SPACING)).child(self.live.element())
        };
        col = col.child(main.child(div().flex_1().min_w_0().min_h_0().child(list))).child(buttons);
        if room.notes {
            col = col.child(StringView::new(note).dim(true).wrap(true));
        }
        div().size_full().bg(style::c(p.panel_background)).child(col)
    }
}

impl View for LivePane {
    type Message = ();

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let live = self.spectra();
        // (Each frame while something moves: recording, playing, the
        // spectrum settling.)
        if live {
            let again = cx.invalidator();
            cx.on_next_frame(move |_| again.invalidate());
        }
        let (playing, processed, at) = {
            let slot = self.player.lock().unwrap();
            let active = slot.as_ref().filter(|p| p.active());
            (active.is_some(), active.is_some_and(|p| p.which != 0), active.and_then(|p| p.player.as_ref()).map(Player::position))
        };
        let (phase, error, silent, recorded, rows, done, measured) = {
            let s = self.shared.lock().unwrap();
            let chosen = self.list.state().single().unwrap_or(0);
            let error = match s.tried.get(chosen).and_then(|t| t.trial.as_ref()) {
                Some(Err(reason)) => Some(olo_kit::tr!("Olo couldn’t try this setting. {}", reason)),
                _ => s.save_error.clone().or_else(|| s.error.clone()),
            };
            (
                phase_of(&s, self.started),
                error,
                s.silent_input.clone(),
                s.recording.as_ref().map(|r| r.len()).unwrap_or(0),
                s.tried.len(),
                s.tried.iter().filter(|t| t.trial.is_some()).count(),
                s.speech_db.is_some(),
            )
        };
        // Its end changes the buttons (Stop to Play): the window hears.
        if self.was_playing && !playing {
            cx.emit(PlayEnded);
        }
        self.was_playing = playing;
        let p = theme::palette();
        let (grey, blue) = (style::c(olo_theme::mix(p.document_text, p.document_background, 0.45)), style::c(p.navigation_base));
        let series = vec![SpectrumSeries::new("Original", grey, self.shown.0.clone()).fill(true), SpectrumSeries::new("Processed", blue, self.shown.1.clone())];
        // Which line is which.
        let room = self.room;
        let mut items = vec![
            LegendItem { color: grey, name: "Original".into(), value: "".into() },
            LegendItem { color: blue, name: olo_kit::words::tr("Processed: the setting chosen below").into(), value: "".into() },
        ];
        if room.beside || legend_height(room.live_width, &items) > legend_height(room.live_width, &items[..1]) {
            items[1].name = "Processed".into();
        }
        let tall = legend_height(room.live_width, &items);
        // What's going on, in a line.
        let rate = olo_system::recording::RATE as f32;
        let seconds = |samples: usize| numbers::fixed(f64::from(samples as f32 / rate), 1);
        let status: (String, Option<f32>) = match (phase, &error) {
            (_, Some(e)) => (e.clone(), None),
            (Phase::Ready, _) => (olo_kit::words::tr("Nothing recorded yet. Press Record and talk for a few seconds.").into(), None),
            (Phase::Recording, _) => (olo_kit::tr!("Recording: {} of {} seconds. Talk as you do on a call.", seconds(recorded), format!("{:.0}", SECONDS)), Some(recorded as f32 / rate / SECONDS)),
            (Phase::Trying, _) => (olo_kit::tr!("Trying each setting on it: {} of {}…", done, rows), Some(done as f32 / rows.max(1) as f32)),
            (Phase::Tried, _) => match at {
                // (Each said whole: "the original" is set apart in some languages.)
                Some(at) => {
                    let at = seconds(at);
                    (if processed { olo_kit::tr!("Playing the processed sound at {} s.", at) } else { olo_kit::tr!("Playing the original at {} s.", at) }, None)
                }
                None if !measured => (words::tr("Olo heard sound but couldn’t measure your voice. Try speaking for a few seconds.").into(), None),
                None => (olo_kit::words::tr("Choose a setting, then play the original or its sound: switching goes on from the same place.").into(), None),
            },
        };
        let mut pane = div().flex().flex_col().gap(px(m::SPACING)).w_full();
        let graph = div().w_full().child(Spectrum::new(series, olo_voice::SPECTRUM_LOW, olo_voice::SPECTRUM_HIGH).floor(-100.0));
        if room.beside {
            pane = pane.h_full();
        }
        if room.beside || room.height >= 330.0 {
            let graph = if room.beside {
                graph.flex_1().min_h_0()
            } else {
                let height = if room.notes { if room.live_width < 450.0 { 110.0 } else { 170.0 } } else { (room.height - 300.0).clamp(40.0, 170.0) };
                graph.h(px(height))
            };
            pane = pane.child(canvas(move |g, b| legend(g, b, &items)).w_full().h(px(tall)).flex_shrink_0()).child(graph);
        }
        let (text, progress) = status;
        let mut label = StringView::new(text.clone());
        let lines = if room.notes { 6 } else { 4 };
        if let Some(f) = progress {
            if label.lines_at(room.live_width) == 1 {
                return pane.child(StatusBar::new(f).label(text));
            }
            return pane.child(div().flex().flex_col().gap(px(m::TIGHT)).child(label.lines(lines)).child(StatusBar::new(f)));
        }
        // If even the wrapped warning would lose its advice, shorten
        // only the device name. Keep the full warning for agents and hover.
        let line = div().min_h(px(m::CONTROL_HEIGHT)).flex().items_center().flex_shrink_0();
        if let Some(input) = silent
            && label.lines_at(room.live_width) > lines
        {
            let name = style::fit_middle_with(cx.text_system(), style::one_line(&input).into_owned().into(), style::PLAIN_SIZE, &style::ui_font(FontWeight::NORMAL), px(room.live_width * 0.75));
            let shown = StringView::new(Microphone::silent(Some(&name))).color(crate::form::problem_ink()).lines(lines).unlabelled();
            return pane.child(olo_kit::tip::on(line.agent("Label", text.clone()).agent_clickable(false).child(shown), "silent-input", text));
        }
        if error.is_some() {
            label = label.color(crate::form::problem_ink());
        }
        pane.child(line.child(label.lines(lines)))
    }
}

impl TryWindow {
    /// The settings tried, the buttons and the note.
    fn controls(&mut self, cx: &mut Cx<Self>) -> (Element, Element, String, Room) {
        let list_model = self.list.clone();
        let chosen = self.chosen();
        let (in_use, boost) = (self.settings, self.active_boost.filter(|_| self.known));
        let same = |row: &Tried| Settings { echo_cancellation: in_use.echo_cancellation, enabled: true, ..row.settings } == in_use && Some(row.boost_db) == boost;
        // Only copy what the table displays. Resizing the window must
        // not copy six seconds of audio for every trial.
        let (phase, error, rows, speech_db, chosen_in_use, ready) = {
            let s = self.shared.lock().unwrap();
            let rows: Vec<_> = s
                .tried
                .iter()
                .map(|row| {
                    let ok = row.trial.as_ref().and_then(|t| t.as_ref().ok());
                    [
                        if same(row) { olo_kit::tr!("{} (in use)", row.name) } else { row.name.clone() },
                        ok.map(|t| ms(t.latency)).unwrap_or_else(|| if row.trial.is_some() { words::tr("Failed").into() } else { "…".into() }),
                        ok.map(|t| ms(t.frame_median)).unwrap_or_default(),
                        ok.map(|t| ms(t.frame_worst)).unwrap_or_default(),
                        ok.map(|t| db(t.measured.noise.change_db())).unwrap_or_default(),
                        ok.map(|t| db(t.measured.level.change_db() + row.boost_db as f64)).unwrap_or_default(),
                    ]
                })
                .collect();
            let row = s.tried.get(chosen);
            (phase_of(&s, self.started), s.error.is_some(), rows, s.speech_db, row.is_some_and(same), row.is_some_and(|t| matches!(t.trial, Some(Ok(_)))))
        };
        if !rows.is_empty() && list_model.state().single().is_none() {
            list_model.state_mut().select(0);
        }
        // Give spare room to the setting name before scrolling sideways.
        // The headings and values both change with the language.
        let font = style::ui_font(FontWeight::NORMAL);
        let columns: Vec<_> = [("Setting", 240.0), ("Delay", 72.0), ("10 ms frame", 96.0), ("Worst", 80.0), ("Noise", 92.0), ("Level", 92.0)]
            .into_iter()
            .enumerate()
            .map(|(i, (title, preferred))| {
                let mut col = Column::new(title, 0.0).no_sort().fits_title();
                for row in &rows {
                    let width = f32::from(style::text_width(row[i].clone(), style::PLAIN_SIZE, font.clone()));
                    col.width = col.width.max(width.ceil() + 2.0 * m::CELL_INSET + 1.0);
                }
                col.min_width = col.width;
                col.width = col.width.max(preferred);
                if i == 0 { col } else { col.right() }
            })
            .collect();
        let room = Room::window(cx, &columns);
        let list = ColumnListView::new(cx, "voice-tried", &list_model, columns, rows.len(), move |_: &Self, cell, g| {
            cell.text(g, rows[cell.row][cell.column].clone());
        })
        .fit_columns()
        .empty_text("Each setting tried shows here.")
        .on_select(cx.listener(|w: &mut TryWindow, _: &(), cx| {
            w.hear(w.processed, cx);
        }));
        // The buttons.
        let recording = phase == Phase::Recording;
        let can_play = matches!(phase, Phase::Tried | Phase::Trying) && !error;
        let (playing, can_process) = {
            let slot = self.player.lock().unwrap();
            let active = slot.as_ref().filter(|p| p.active());
            (active.is_some(), active.map_or(ready, |p| p.rows.contains(&chosen)))
        };
        let processed = self.processed && (can_process || !can_play);
        let chosen_done = self.active_boost.is_some() && ready && !chosen_in_use;
        fn act<E: ?Sized + 'static>(cx: &Cx<TryWindow>, f: fn(&mut TryWindow, &mut Cx<TryWindow>)) -> impl Fn(&E, &mut WindowCx) + 'static {
            cx.listener(move |w: &mut TryWindow, _: &E, cx| f(w, cx))
        }
        let heard = match speech_db {
            Some(at) => format!("{} ", olo_kit::tr!("Your voice came in at {} dB; voice processing aims for {} dB.", format!("{:.0}", at), format!("{:.0}", voice::AIM_DB))),
            None => String::new(),
        };
        let note = olo_kit::tr!("{}Run by {}. Echo cancellation isn’t tried: a recording has no speakers' sound beside it to take out.", heard, olo_voice::accelerated_by());
        let mut record = if recording {
            Button::new("Stop Recording").on_click(act(cx, TryWindow::stop_recording))
        } else {
            Button::new(if phase == Phase::Ready { "Record" } else { "Record Again" })
                .enabled(phase != Phase::Trying && self.saving.is_none())
                .default(phase == Phase::Ready)
                .on_click(act(cx, TryWindow::record))
        };
        let mut apply = Button::new("Use This Setting").enabled(chosen_done && self.saving.is_none()).on_click(act(cx, TryWindow::use_chosen));
        if !room.notes {
            record = record.agent_value(words::tr(INTRO));
            if phase == Phase::Ready && !error {
                record = record.tip(INTRO);
            }
            apply = apply.tip(note.clone()).agent_value(note.clone());
        }
        // Keep the two tracks together when the buttons wrap.
        let tracks = div()
            .flex()
            .flex_row()
            .flex_shrink_0()
            .gap(px(m::SPACING))
            .child(RadioButton::new("Original", !processed).height(m::CONTROL_HEIGHT).enabled(can_play).on_select(act(cx, |w, cx| w.hear(false, cx))))
            .child(RadioButton::new("Processed", processed).height(m::CONTROL_HEIGHT).enabled(can_play && can_process).on_select(act(cx, |w, cx| w.hear(true, cx))));
        let buttons = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(m::SPACING))
            .flex_shrink_0()
            .child(record)
            .child(Button::new(if playing { "Stop" } else { "Play" }).enabled(playing || can_play).on_click(act(cx, TryWindow::play)))
            .child(tracks)
            .child(div().flex().flex_auto().flex_shrink_0().justify_end().child(apply));
        (list.into_element(), buttons, note, room)
    }
}

#[cfg(test)]
#[derive(Clone, Copy)]
pub(crate) enum Example {
    Normal(Phase),
    Silent,
    Failed,
}

#[cfg(test)]
pub(crate) fn lint_states() -> Vec<(&'static str, Example)> {
    use Example::*;
    vec![
        ("nothing recorded", Normal(Phase::Ready)),
        ("recording", Normal(Phase::Recording)),
        ("trying", Normal(Phase::Trying)),
        ("tried", Normal(Phase::Tried)),
        ("silent input", Silent),
        ("failed setting", Failed),
    ]
}

#[cfg(test)]
fn example_trial(settings: Settings) -> olo_voice::Trial {
    olo_voice::Trial {
        settings,
        out: Vec::new(),
        latency: std::time::Duration::from_millis(30),
        frame_median: std::time::Duration::from_micros(320),
        frame_worst: std::time::Duration::from_micros(12_400),
        measured: Default::default(),
    }
}

#[cfg(test)]
impl TryWindow {
    /// The window with made-up figures (the longest each
    /// column shows) and a voice-like spectrum.
    pub(crate) fn for_lint(example: Example, cx: &mut Cx<Self>) -> TryWindow {
        let mut w = TryWindow::new(Settings::default(), Microphone::default, std::sync::mpsc::channel().0, cx);
        let phase = match example {
            Example::Normal(phase) => phase,
            Example::Failed => Phase::Tried,
            Example::Silent => {
                w.microphone.label = Some("Studio Microphone for the Conference Room (USB Audio Interface, Analog Stereo, Input Channel 1)".into());
                let mut s = w.shared.lock().unwrap();
                s.silent_input = w.microphone.label.clone();
                s.error = Some(Microphone::silent(s.silent_input.as_deref()));
                drop(s);
                return w;
            }
        };
        // (Boosted, and a voice heard that's quieter still: every row.)
        w.microphone.boost_db = 6.0;
        w.active_boost = Some(6.0);
        let voice: Vec<f32> = (0..BANDS).map(|b| -30.0 - (b as f32 - 10.0).abs() * 1.2).collect();
        let shown = (voice.clone(), voice.iter().map(|v| v - 8.0).collect());
        w.live.update(cx, |l, _| l.shown = shown);

        let mut s = w.shared.lock().unwrap();
        match phase {
            Phase::Ready => {}
            Phase::Recording => {
                w.started = Some(Instant::now());
            }
            Phase::Trying | Phase::Tried => {
                s.original = Some(Arc::from(vec![0.0f32; 4800]));
                s.speech_db = Some(-41.0);
                s.tried = variants(Settings::default(), 6.0, Some(voice::suggested_boost(-41.0)))
                    .into_iter()
                    .enumerate()
                    .map(|(i, (name, settings, boost_db))| Tried { name, settings, boost_db, trial: (phase == Phase::Tried || i < 3).then(|| Ok(example_trial(settings))) })
                    .collect();
                s.trying = phase == Phase::Trying;
                if matches!(example, Example::Failed) {
                    s.tried[0].trial = Some(Err("The noise model did not initialize. The input and output dimensions of its first layer do not match the requested frame size.".into()));
                }
            }
        }
        drop(s);
        let started = w.started;
        w.live.update(cx, |l, _| l.started = started);
        w
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use olo_kit::{WindowHandle, WindowOptions, lint};

    fn record(window: &WindowHandle<TryWindow>) -> Take {
        lint::drawn(window, |cx| cx.update_main_view(TryWindow::begin).unwrap())
    }

    fn shown(window: &WindowHandle<TryWindow>) -> (String, Vec<String>) {
        lint::settle(window);
        lint::drawn(window, |cx| {
            let nodes = cx.agent_nodes();
            let text = nodes.iter().filter_map(|n| n.name.as_ref().map(|label| label.as_str())).collect::<Vec<_>>().join("\n");
            let enabled = nodes.iter().filter(|n| n.enabled).filter_map(|n| n.name.as_ref().map(ToString::to_string)).collect();
            (text, enabled)
        })
    }

    #[test]
    fn try_it_keeps_the_warning_and_controls_in_small_tiles() {
        use olo_kit::widgets::{button_width, check_box_width};

        crate::test_language::in_language("de", || {
            let _lint = lint::Lint::new();
            let options = || WindowOptions::new("Try Voice Processing", 760.0, 600.0);
            let window = olo_kit::open_window(options(), |cx| TryWindow::for_lint(Example::Silent, cx));
            // The same window goes from a half to a third and back.
            // An agent can read a full label even when its end was cut.
            for (width, height) in [(530., 753.), (1078., 357.), (530., 357.), (349., 753.), (1078., 226.), (760., 600.)] {
                lint::drawn(&window, move |cx| cx.resize_window(olo_kit::size(px(width), px(height))));
                lint::settle(&window);
                lint::drawn(&window, move |cx| {
                    assert_eq!(cx.viewport_size(), olo_kit::size(px(width), px(height)));
                    let nodes = cx.agent_nodes();
                    let cuts = cx.cut_texts();
                    let warning = nodes.iter().find(|n| n.name.as_deref().is_some_and(|text| text.contains("hat keinen Ton aufgenommen"))).expect("the warning was pushed off the screen");
                    assert!(!warning.clickable, "the warning on a silent recording has no action");
                    let visible = warning.bounds.intersect(&warning.clip.unwrap());
                    assert!(visible.size.height >= warning.bounds.size.height - px(0.5), "warning at {width} × {height} was outside the window");
                    assert!(!cuts.iter().any(|(_, text)| Some(text) == warning.name.as_ref()), "only the microphone name showed at {width} × {height}");
                    for key in ["Record", "Play", "Original", "Processed", "Use This Setting"] {
                        let (role, needed) = if matches!(key, "Original" | "Processed") { ("RadioButton", check_box_width(key)) } else { ("Button", button_width(key, false)) };
                        let node = nodes
                            .iter()
                            .find(|n| n.role == role && n.name.as_ref().is_some_and(|name| name.as_str() == words::tr(key)))
                            .unwrap_or_else(|| panic!("missing {key} at {width} × {height}"));
                        if key == "Record" && height < 480.0 {
                            assert!(node.value.as_ref().is_some_and(|text| text.as_str() == words::tr(INTRO)));
                        }
                        let visible = node.bounds.intersect(&node.clip.unwrap());
                        assert!(visible.size.width >= px(needed - 0.5) && visible.size.height >= px(m::CONTROL_HEIGHT - 0.5), "{key} at {width} × {height}: {visible:?}");
                    }
                });
            }
            window.close();
            for lang in ["de", "fr"] {
                words::set(lang);
                let window = olo_kit::open_window(options(), |cx| TryWindow::for_lint(Example::Normal(Phase::Tried), cx));
                for (width, height) in [(760., 600.), (1078., 226.), (349., 753.)] {
                    lint::drawn(&window, move |cx| cx.resize_window(olo_kit::size(px(width), px(height))));
                    lint::settle(&window);
                    lint::drawn(&window, move |cx| {
                        let nodes = cx.agent_nodes();
                        let right = words::tr("Scroll Right");
                        let scrolls = nodes.iter().any(|n| n.role == "Button" && n.enabled && n.name.as_ref().is_some_and(|name| name.as_str() == right));
                        assert_eq!(scrolls, width == 349., "horizontal scroll in {lang} at {width} × {height}");
                        if !scrolls {
                            let cuts = cx.cut_texts();
                            for key in ["Delay", "10 ms frame", "Worst", "Level"] {
                                let title = words::tr(key);
                                assert!(nodes.iter().any(|n| n.role == "ColumnHeader" && n.name.as_ref().is_some_and(|name| name.as_str() == title)), "missing {title}");
                                assert!(!cuts.iter().any(|(_, text)| text.as_str() == title), "shortened {title}");
                            }
                        }
                    });
                }
                window.close();
            }
        });
    }

    #[test]
    fn try_it_distinguishes_silence_from_brief_speech() {
        use olo_system::audio::{Device, Devices, Volume};

        crate::test_language::in_language("en", || {
            let _lint = lint::Lint::new();
            let input = Arc::new(Mutex::new(voice::State { microphone: Some("old".into()), microphone_label: Some("Office".into()), ..Default::default() }));
            let state = input.clone();
            let mut devices = Devices::default();
            devices.inputs.push(Device {
                name: "desk".into(),
                description: "USB Desk Microphone".into(),
                channels: 1,
                is_default: true,
                input_unavailable: false,
                bluetooth: None,
                private: false,
                volume: Volume { level: 0.8, muted: true },
            });
            let window = olo_kit::open_window(WindowOptions::new("Try Voice Processing", 760.0, 600.0), move |cx| {
                TryWindow::new(Settings::default(), move || crate::sound::trial_input(&state.lock().unwrap(), &Default::default(), Some(&devices)), std::sync::mpsc::channel().0, cx)
            });
            follow(window.clone());
            let late = record(&window);
            *input.lock().unwrap() = voice::State { microphone: Some("desk".into()), ..Default::default() };
            let desk = record(&window);
            // A different default does not rename an accepted, fixed take.
            *input.lock().unwrap() = voice::State { microphone: Some("other".into()), ..Default::default() };
            input_changed(None);
            desk.compare(vec![0.0; SAMPLES], |_, _, _| panic!("tried a setting on silence"));
            late.fail("late failure".into());
            let (text, enabled) = shown(&window);
            assert!(text.contains("“USB Desk Microphone” recorded only silence.") && !text.contains("Office") && !text.contains("late failure"), "{text}");
            assert!(enabled.iter().any(|b| b == "Record") && !enabled.iter().any(|b| matches!(b.as_str(), "Play" | "Use This Setting")), "{enabled:?}");

            // A label only belongs to the source it describes. A new
            // input with no label must not borrow the default's name.
            record(&window).compare(vec![-0.0; SAMPLES], |_, _, _| unreachable!());
            let (text, _) = shown(&window);
            assert!(text.contains("The recording is silent.") && !text.contains("USB Desk"), "{text}");

            // The first frame establishes the noise floor. Two seconds
            // above it allow a voice level and a suggested boost.
            for frames in [199, 200] {
                let mut samples = vec![0.02; (1 + frames) * olo_voice::FRAME];
                samples[..olo_voice::FRAME].fill(0.0);
                record(&window).compare(samples, |settings, _, _| Ok(example_trial(settings)));
                let (text, enabled) = shown(&window);
                assert_eq!(text.contains("Olo heard sound but couldn’t measure your voice."), frames < 200, "{text}");
                assert_eq!(text.contains("Your voice came in at -34 dB"), frames == 200, "{text}");
                assert!(enabled.iter().any(|b| b == "Play") && !text.contains("recording is silent"), "{text}");
            }
            window.close();
        });
    }

    fn select(window: &WindowHandle<TryWindow>, name: &'static str) -> (String, Vec<String>) {
        click(window, "Row", name)
    }

    fn click(window: &WindowHandle<TryWindow>, role: &'static str, name: &'static str) -> (String, Vec<String>) {
        let clicks = lint::drawn(window, move |cx| {
            let nodes = cx.agent_nodes();
            let row = nodes.iter().find(|n| n.enabled && n.role == role && n.name.as_deref().is_some_and(|t| t.starts_with(name))).unwrap_or_else(|| panic!("missing {role} {name}"));
            [true, false].map(|down| cx.headless_button(row.bounds.center(), olo_kit::MouseButton::Left, down))
        });
        for reply in clicks {
            reply.recv_timeout(lint::DRAWN_GUARD).unwrap();
        }
        shown(window)
    }

    #[test]
    fn try_it_plays_only_the_tracks_available_at_start() {
        crate::test_language::in_language("en", || {
            let _lint = lint::Lint::new();
            let mic = Arc::new(Mutex::new(Microphone { name: Some("desk".into()), boost_db: 6.0, ..Default::default() }));
            let source = mic.clone();
            let (tx, writes) = std::sync::mpsc::channel();
            let window = olo_kit::open_window(WindowOptions::new("Try Voice Processing", 760.0, 600.0), move |cx| TryWindow::new(Settings::default(), move || source.lock().unwrap().clone(), tx, cx));
            follow(window.clone());
            let take = record(&window);
            let (held, waiting) = std::sync::mpsc::channel();
            let (resume, next) = std::sync::mpsc::channel();
            let trials = std::thread::spawn(move || {
                take.compare(vec![0.001; SAMPLES], |settings, _, _| {
                    if settings.noise == voice::Noise::Moderate {
                        held.send(()).unwrap();
                        next.recv_timeout(lint::DRAWN_GUARD).unwrap();
                    }
                    let mut trial = example_trial(settings);
                    trial.out = vec![0.25; SAMPLES];
                    Ok(trial)
                });
            });
            waiting.recv_timeout(lint::DRAWN_GUARD).unwrap();
            let (text, enabled) = select(&window, "Background noise: Off");
            assert!(text.contains("(in use)") && enabled.iter().any(|b| b == "Use This Setting"), "{text}");
            mic.lock().unwrap().boost_db = 9.0;
            input_changed(None);
            assert!(!shown(&window).0.contains("(in use)"));
            mic.lock().unwrap().boost_db = 6.0;
            input_changed(None);
            assert!(shown(&window).0.contains("(in use)"));
            lint::drawn(&window, |cx| cx.headless_key("down")).recv_timeout(lint::DRAWN_GUARD).unwrap();
            let original_only = || {
                let (_, enabled) = shown(&window);
                assert!(enabled.iter().any(|b| b == "Original") && !enabled.iter().any(|b| b == "Processed"), "{enabled:?}");
                assert!(lint::drawn(&window, |cx| cx
                    .agent_nodes()
                    .iter()
                    .any(|n| n.role == "RadioButton" && n.name.as_ref().is_some_and(|label| label.as_str() == "Original") && n.checked == Some(true))));
            };
            original_only();
            // Hold the exact audio handed to the player while the pending
            // row finishes. Only one track can contain the original.
            let play = || lint::drawn(&window, |cx| cx.update_main_view(TryWindow::begin_playback).unwrap());
            let tracks = play().unwrap();
            assert_eq!(tracks[0][0], 0.001);
            assert!(tracks.len() > 1 && tracks[1..].iter().all(|t| t[0] == 0.25));
            resume.send(()).unwrap();
            trials.join().unwrap();
            original_only();
            assert!(select(&window, "Background noise: Off").1.iter().any(|b| b == "Processed"));
            mic.lock().unwrap().name = Some("other".into());
            // A click on the previously drawn, enabled button may reach
            // the window before the new source notification.
            click(&window, "Button", "Use This Setting");
            assert!(matches!(writes.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)));
            input_changed(None);
            let (text, enabled) = shown(&window);
            assert!(!text.contains("(in use)") && !enabled.iter().any(|b| b == "Use This Setting"), "{text}");
            assert!(enabled.iter().any(|b| b == "Stop") && enabled.iter().any(|b| b == "Processed"));
            mic.lock().unwrap().name = Some("desk".into());
            input_changed(None);
            assert!(shown(&window).1.iter().any(|b| b == "Use This Setting"));
            select(&window, "Background noise: Moderate");
            original_only();
            assert!(play().is_none(), "a second Play should stop the first");
            assert!(shown(&window).1.iter().any(|b| b == "Processed"));
            window.close();
        });
    }

    #[test]
    fn try_it_explains_the_selected_setting_failure() {
        crate::test_language::in_language("en", || {
            let _lint = lint::Lint::new();
            let window =
                olo_kit::open_window(WindowOptions::new("Try Voice Processing", 760.0, 600.0), |cx| TryWindow::new(Settings::default(), Microphone::default, std::sync::mpsc::channel().0, cx));
            record(&window).compare(
                vec![0.001; SAMPLES],
                |settings, _, _| {
                    if settings.noise == voice::Noise::Moderate { Err("Model initialization failed".into()) } else { Ok(example_trial(settings)) }
                },
            );
            let (text, _) = shown(&window);
            assert!(!text.contains("Model initialization failed"), "{text}");
            let (text, enabled) = select(&window, "Background noise: Moderate");
            assert!(text.contains("Olo couldn’t try this setting. Model initialization failed"), "{text}");
            assert!(!enabled.iter().any(|b| matches!(b.as_str(), "Processed" | "Use This Setting")), "{enabled:?}");
            let (text, enabled) = select(&window, "Background noise: Off");
            assert!(text.contains("Olo heard sound") && !text.contains("Model initialization failed"), "{text}");
            assert!(enabled.iter().any(|b| b == "Use This Setting"), "{enabled:?}");
            window.close();
        });
    }

    #[test]
    fn try_it_keeps_the_current_echo_setting_and_reports_save_failures() {
        use std::fs;
        let dir = tempfile::tempdir().unwrap();
        crate::test_language::in_locale("en", "UTC", &[("OLO_VOICE_DIR", dir.path().to_str().unwrap())], || {
            let private = std::path::PathBuf::from(std::env::var_os("OLO_VOICE_DIR").unwrap());
            assert_eq!(Settings::path(), private.join("voice-settings.json"));
            assert_eq!(voice::Boosts::path(), private.join("voice-boost.json"));
            assert!(fs::read_dir(&private).unwrap().next().is_none());
            let _lint = lint::Lint::new();
            let (tx, queue) = std::sync::mpsc::channel();
            let window = olo_kit::open_window(WindowOptions::new("Try Voice Processing", 760.0, 740.0), move |cx| {
                TryWindow::new(Settings::default(), || Microphone { name: Some("desk".into()), label: None, boost_db: 6.0 }, tx, cx)
            });
            record(&window).compare(vec![0.001; SAMPLES], |settings, _, _| Ok(example_trial(settings)));
            shown(&window);
            select(&window, "Not boosted");
            let apply = || {
                click(&window, "Button", "Use This Setting");
                let crate::sound::Change::Trial(save) = queue.recv_timeout(lint::DRAWN_GUARD).unwrap() else { panic!("expected a voice setting") };
                save.apply();
                shown(&window)
            };

            // A change in Sound after this recording, before applying.
            let changed = Settings { enabled: false, echo_cancellation: false, noise: voice::Noise::Off, ..Default::default() };
            changed.save().unwrap();
            let mut boosts = voice::Boosts::default();
            boosts.set("desk", 6.0);
            boosts.set("other", 9.0);
            boosts.save().unwrap();

            let settings_tmp = Settings::path().with_extension("json.new");
            let boost_tmp = voice::Boosts::path().with_extension("json.new");
            fs::create_dir(&settings_tmp).unwrap();
            let (text, _) = apply();
            assert!(text.contains("couldn’t save the setting") && !text.contains("(in use)"), "{text}");
            assert_eq!(Settings::load(), changed);
            assert_eq!(voice::Boosts::load(), boosts);

            fs::remove_dir(settings_tmp).unwrap();
            fs::create_dir(&boost_tmp).unwrap();
            let (text, enabled) = apply();
            assert!(text.contains("couldn’t save the boost") && !text.contains("Not boosted (in use)"), "{text}");
            assert!(enabled.iter().any(|b| b == "Use This Setting"));
            assert_eq!(Settings::load(), Settings { echo_cancellation: false, ..Default::default() });
            assert_eq!(voice::Boosts::load(), boosts);

            fs::remove_dir(boost_tmp).unwrap();
            fs::write(voice::Boosts::path(), b"{").unwrap();
            let (text, _) = apply();
            assert!(text.contains("couldn’t save the boost") && !text.contains("(in use)"), "{text}");
            assert_eq!(fs::read(voice::Boosts::path()).unwrap(), b"{");
            boosts.save().unwrap();
            let (text, enabled) = apply();
            assert!(text.contains("Not boosted (in use)") && !text.contains("couldn’t save"), "{text}");
            assert!(!enabled.iter().any(|b| b == "Use This Setting"));
            boosts.set("desk", 0.0);
            assert_eq!(voice::Boosts::load(), boosts);

            // The new take uses +6. Sound changes it to +9 before the
            // person chooses a noise setting that left the boost alone.
            boosts.set("desk", 6.0);
            boosts.save().unwrap();
            record(&window).compare(vec![0.001; SAMPLES], |settings, _, _| Ok(example_trial(settings)));
            shown(&window);
            select(&window, "Background noise: Moderate");
            boosts.set("desk", 9.0);
            boosts.save().unwrap();
            let (text, enabled) = apply();
            assert_eq!(Settings::load().noise, voice::Noise::Moderate);
            assert_eq!(voice::Boosts::load(), boosts);
            assert!(!text.contains("(in use)") && enabled.iter().any(|b| b == "Use This Setting"), "{text}");
            window.close();
        });
    }

    #[test]
    fn try_it_shows_localized_settings_and_measurements() {
        crate::test_language::in_language("fr", || {
            let _lint = lint::Lint::new();
            for (lang, mode, alternative) in
                [("fr", voice::Mode::Calls, "Réglé pour l’enregistrement"), ("de", voice::Mode::Recording, "Für Anrufe optimiert"), ("en", voice::Mode::Calls, "Tuned for recording")]
            {
                words::set(lang);
                let window = olo_kit::open_window(WindowOptions::new("Try Voice Processing", 1080.0, 740.0), move |cx| {
                    let mic = || Microphone { name: Some("desk".into()), label: None, boost_db: 6.0 };
                    TryWindow::new(Settings { mode, ..Default::default() }, mic, std::sync::mpsc::channel().0, cx)
                });
                let mut samples = vec![0.02; 201 * olo_voice::FRAME];
                samples[..olo_voice::FRAME].fill(0.0);
                record(&window).compare(samples, |settings, _, _| {
                    let mut trial = example_trial(settings);
                    trial.frame_median = std::time::Duration::from_micros(3700);
                    trial.measured.noise.energy_in = 1.0;
                    trial.measured.noise.energy_out = 0.001;
                    Ok(trial)
                });
                let (text, _) = shown(&window);
                assert!(text.contains(alternative), "{text}");
                let values = if lang == "en" { ["3.7 ms", "-30.0 dB", "+6.0 dB"] } else { ["3,7 ms", "-30,0 dB", "+6,0 dB"] };
                assert!(values.iter().all(|v| text.contains(*v)), "{text}");
                if lang == "fr" {
                    for row in [
                        "Bruit de fond : Désactivé",
                        "Bruit de fond : Modéré",
                        "Bruit de fond : Voix seulement",
                        "Modèle de bruit : DeepFilterNet3 faible latence",
                        "Amplifié de +9 dB (suggéré)",
                        "Non amplifié",
                    ] {
                        assert!(text.contains(row), "{row} missing from {text}");
                    }
                }
                window.close();
            }
        });
    }

    #[test]
    fn variants_try_each_choice_once() {
        let now = Settings::default();
        let v = variants(now, 0.0, None);
        assert_eq!(v[0].1, Settings { enabled: true, ..now });
        // Each other noise level, the other noise model, the level the
        // other way, the other mode.
        assert_eq!(v.len(), 1 + 3 + 1 + 1 + 1);
        assert!(v.iter().any(|(name, s, _)| s.model == voice::Model::LowDelay && name.contains(words::tr(voice::Model::LowDelay.label()))), "{v:?}");
        // With noise off, no model to try.
        let off = variants(Settings { noise: voice::Noise::Off, ..now }, 0.0, None);
        assert!(off.iter().all(|(_, s, _)| s.model == now.model), "{off:?}");
        let mut seen = std::collections::HashSet::new();
        assert!(v.iter().all(|(_, s, b)| seen.insert(format!("{s:?} {b}"))), "{v:?}");
        assert!(v.iter().all(|(name, _, _)| !name.is_empty()));
    }

    /// A quiet voice is tried boosted by what it lacks; a boosted one
    /// without its boost; a loud enough one without anything more.
    #[test]
    fn variants_try_the_boost_suggested() {
        let now = Settings::default();
        let boosts = |v: Vec<Variant>| v.iter().map(|(name, _, b)| (name.clone(), *b)).filter(|(name, _)| name.to_lowercase().contains("boost")).collect::<Vec<_>>();
        assert_eq!(boosts(variants(now, 0.0, Some(15.0))), [("Boosted +15 dB (suggested)".to_owned(), 15.0)]);
        assert_eq!(boosts(variants(now, 6.0, Some(15.0))), [("Boosted +15 dB (suggested)".to_owned(), 15.0), ("Not boosted".to_owned(), 0.0)]);
        assert_eq!(boosts(variants(now, 6.0, Some(0.0))), [("Not boosted (suggested)".to_owned(), 0.0)]);
        assert!(boosts(variants(now, 0.0, Some(0.0))).is_empty());
        assert!(boosts(variants(now, 15.0, Some(15.0)))[0].0 == "Not boosted");
        // Every other row as boosted as now.
        let v = variants(now, 6.0, None);
        assert!(v[..v.len() - 1].iter().all(|(_, _, b)| *b == 6.0), "{v:?}");
    }
}

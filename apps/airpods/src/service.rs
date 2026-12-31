//! The service: follows BlueZ for AirPods paired with this computer,
//! talks to each pair connected over Apple's accessory protocol (one
//! thread each, asleep on its channel until they say something), follows
//! the sound server for how their sound is carried, and publishes all of
//! it (`AirPodsState`) for Deskbar, Preferences and agents. Asked things
//! on its socket (`Request`). What it does for the person, by Olo's
//! settings (`AirPodsSettings`): pauses what plays when a bud comes out
//! and plays it again when it's back, turns the sound down while the
//! wearer speaks, and keeps recording from the computer's microphones
//! (so the AirPods stay at music quality) unless told otherwise.

use std::{
    collections::BTreeMap,
    io::{BufRead, BufReader, Write},
    os::unix::net::{UnixListener, UnixStream},
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

use olo_protocol::airpods::{self as ap, AirPods, AirPodsSettings, AirPodsState, BudMicrophone, Change, Charge, ListeningMode, MicrophoneChoice, Reply, Request};
use olo_sync::Mutex;
use olo_system::{
    airpods::{
        self as sys, Model,
        link::Link,
        proto::{self, Message, Part, Placement, Setting},
    },
    audio, bluetooth as bt, media,
};

/// How long after a bud comes out what was paused is still played again
/// when it goes back in.
const RESUME_WITHIN: Duration = Duration::from_secs(10 * 60);
/// The sound while the wearer speaks, at the AirPods' lowest level (of 8).
const SPEAKING_FLOOR: f32 = 0.25;

/// One pair, and what we keep of it besides what's published.
#[derive(Default)]
struct Dev {
    info: AirPods,
    link: Option<Arc<Link>>,
    /// A new microphone source can reuse the same Bluetooth address.
    source: crate::mic::Source,
    /// A thread is opening the channel (or talking over it).
    linking: bool,
    placement: Option<(Placement, Placement)>,
    /// Shared with the current ear-detection worker for this output.
    wear: Arc<Mutex<Wear>>,
    conversation: Conversation,
    /// Their microphone stream is running, and Conversation Awareness's
    /// setting to put back when it stops (it's off while recording, as
    /// in a call on an iPhone: speaking would duck the sound).
    mic_on: bool,
    /// Latest request while this source has a command in flight.
    mic_target: Option<bool>,
    awareness_after: Option<bool>,
    /// Their broadcast: last heard; since when it has said they're
    /// connected to nothing.
    heard_at: Option<Instant>,
    free_since: Option<Instant>,
    /// When they last stopped being connected here (another device took
    /// them, or the person disconnected them): nothing is taken back
    /// automatically until they've been free a minute (`may_take`).
    lost_at: Option<Instant>,
    /// When Olo last asked to connect them by itself.
    tried_at: Option<Instant>,
}

#[derive(Default)]
struct Inner {
    devices: BTreeMap<String, Dev>,
    settings: AirPodsSettings,
    published: Option<AirPodsState>,
    /// The inputs there were last time, and the last one chosen that
    /// wasn't AirPods' (to go back to).
    inputs: Vec<String>,
    computer_input: Option<String>,
    /// The sound server's devices have been seen once: what comes after
    /// is new (an output there at the service's start was already there).
    sound_seen: bool,
    fake: bool,
    /// The broadcasts are heard; if not, why.
    listening: bool,
    not_listening: Option<String>,
    /// Their broadcast keys, by address (keys.rs), and when last read.
    keys: BTreeMap<String, sys::proto::Keys>,
    keys_read: Option<Instant>,
    /// Something is playing on this computer.
    playing: bool,
    /// A thread is waiting to forget pairs not heard from in a while.
    expiring: bool,
}

struct Service {
    inner: Mutex<Inner>,
}

fn service() -> &'static Service {
    static S: OnceLock<Service> = OnceLock::new();
    S.get_or_init(|| Service { inner: Mutex::new(Inner { settings: AirPodsSettings::load(), fake: std::env::var_os("OLO_FAKE_AIRPODS").is_some(), ..Default::default() }) })
}

impl Inner {
    fn state(&self) -> AirPodsState {
        AirPodsState { pid: std::process::id(), devices: self.devices.values().map(|d| d.info.clone()).collect(), listening: self.listening, not_listening: self.not_listening.clone() }
    }
}

/// Publish the state if it changed (the lock held by the caller).
fn publish(inner: &mut Inner) {
    let state = inner.state();
    if inner.published.as_ref() == Some(&state) {
        return;
    }
    if let Err(e) = state.save() {
        tracing::warn!("airpods: couldn't publish: {e}");
    }
    inner.published = Some(state);
}

/// Run the service; never returns.
pub fn run() -> ! {
    let s = service();
    let fake = s.inner.lock().unwrap().fake;
    if fake {
        fake_pair();
    } else {
        refresh();
        if let Err(e) = bt::watch(refresh) {
            tracing::warn!("airpods: can't follow BlueZ: {e}");
        }
        std::thread::Builder::new().name("airpods-sound".into()).spawn(|| audio::watch_devices(sound_changed)).expect("thread");
        listen();
        std::thread::Builder::new().name("airpods-playing".into()).spawn(|| audio::watch_playing(playing_changed)).expect("thread");
    }
    follow_settings();
    serve()
}

// ---- Their broadcast: connecting and switching by themselves -----------------

/// How long they must have been free (connected to nothing, by their
/// broadcast) after another device took them, before Olo takes them by
/// itself again: never a tug of war with a phone.
const FREE_FOR: Duration = Duration::from_secs(60);
/// At most one try to connect by itself this often.
const TRY_EVERY: Duration = Duration::from_secs(15);
/// Not heard for this long: not nearby any more.
const NEARBY_FOR: Duration = Duration::from_secs(60);

/// Whether Olo may take them by itself now (see `lost_at`).
fn may_take(d: &mut Dev) -> bool {
    let free = d.free_since.is_some_and(|t| t.elapsed() >= FREE_FOR);
    if d.lost_at.is_some() && free {
        d.lost_at = None;
    }
    d.lost_at.is_none() && d.tried_at.is_none_or(|t| t.elapsed() >= TRY_EVERY)
}

/// Ask BlueZ to connect them, by itself (on a thread: it can take seconds).
fn take(d: &mut Dev, why: &str) {
    d.tried_at = Some(Instant::now());
    let (path, name) = (d.info.path.clone(), d.info.name.clone());
    tracing::info!("airpods: connecting {name}: {why}");
    std::thread::spawn(move || {
        if let Err(e) = bt::connect(&path) {
            tracing::info!("airpods: couldn't connect {name}: {e}");
        }
    });
}

/// Listen for their broadcasts (BlueZ's advertisement monitor).
fn listen() {
    let listening = |why: Option<String>| {
        if let Some(e) = &why {
            tracing::info!("airpods: not listening for their broadcasts: {e}");
        }
        let mut inner = service().inner.lock().unwrap();
        (inner.listening, inner.not_listening) = (why.is_none(), why);
        publish(&mut inner);
    };
    if let Err(e) = bt::watch_apple(sys::adv::PROXIMITY, heard_broadcast, listening) {
        listening(Some(e.to_string()));
    }
}

/// A proximity broadcast: whose (their private address, resolved with
/// each pair's key), where they are and their levels; then connect or
/// switch by themselves, as the settings say.
fn heard_broadcast(advert: bt::Advert) {
    let Some(p) = sys::adv::parse(&advert.data) else { return };
    let mut inner = service().inner.lock().unwrap();
    let resolve = |keys: &BTreeMap<String, sys::proto::Keys>| keys.iter().find(|(_, k)| k.irk.is_some_and(|irk| sys::adv::resolves(&advert.address, &irk))).map(|(a, k)| (a.clone(), k.clone()));
    let mut found = resolve(&inner.keys);
    if found.is_none() && inner.keys_read.is_none_or(|t| t.elapsed() > Duration::from_secs(10)) {
        // Keys learnt since (they come over the channel once connected).
        inner.keys = crate::keys::all();
        inner.keys_read = Some(Instant::now());
        found = resolve(&inner.keys);
    }
    let Some((addr, keys)) = found else { return };
    let settings = inner.settings.clone();
    let playing = inner.playing;
    let Some(d) = inner.devices.get_mut(&addr) else { return };
    let now = Instant::now();
    d.heard_at = Some(now);
    if p.connected {
        d.free_since = None;
    } else {
        d.free_since.get_or_insert(now);
    }
    let i = &mut d.info;
    i.nearby = true;
    i.elsewhere = p.connected && !i.connected;
    if !i.connected {
        let [left, right, case] = match keys.encryption {
            Some(k) => sys::adv::decrypt(&p, &k),
            None => [p.left, p.right, p.case],
        };
        let level = |c: sys::adv::Charge| c.percent.map(|percent| Charge { percent, charging: c.charging });
        (i.left, i.right, i.case) = (level(left), level(right), level(case));
        i.in_ear = p.left_in_ear as u8 + p.right_in_ear as u8;
    }
    let in_ear = p.left_in_ear || p.right_in_ear;
    if !d.info.connected && in_ear && may_take(d) {
        if settings.connect_automatically && !p.connected {
            take(d, "put in an ear near this computer, connected to nothing");
        } else if settings.switch_automatically && p.connected && playing {
            take(d, "something plays here while they're in an ear");
        }
    }
    publish(&mut inner);
    expire_later(&mut inner);
}

/// Something started or stopped playing on this computer: in ears and on
/// another device, they're taken (switch automatically).
fn playing_changed(playing: Option<bool>) {
    let mut inner = service().inner.lock().unwrap();
    let started = playing == Some(true) && !inner.playing;
    inner.playing = playing == Some(true);
    if !started || !inner.settings.switch_automatically {
        return;
    }
    for d in inner.devices.values_mut() {
        let fresh = d.heard_at.is_some_and(|t| t.elapsed() < Duration::from_secs(10));
        if fresh && !d.info.connected && d.info.elsewhere && d.info.in_ear > 0 && may_take(d) {
            take(d, "something plays here while they're in an ear");
        }
    }
}

/// While any pair is nearby, a thread waits to mark them gone once their
/// broadcast stops (the case closed, carried away): asleep otherwise.
fn expire_later(inner: &mut Inner) {
    if inner.expiring {
        return;
    }
    inner.expiring = true;
    std::thread::spawn(|| {
        loop {
            std::thread::sleep(NEARBY_FOR / 2);
            let mut inner = service().inner.lock().unwrap();
            let mut any = false;
            for d in inner.devices.values_mut() {
                if d.info.nearby && d.heard_at.is_none_or(|t| t.elapsed() >= NEARBY_FOR) {
                    d.info.nearby = false;
                    d.info.elsewhere = false;
                    if !d.info.connected {
                        (d.info.left, d.info.right, d.info.case, d.info.in_ear) = (None, None, None, 0);
                    }
                }
                any |= d.info.nearby;
            }
            publish(&mut inner);
            if !any {
                inner.expiring = false;
                return;
            }
        }
    });
}

// ---- BlueZ --------------------------------------------------------------------

/// Read BlueZ again: AirPods paired, connected or not; open the channel
/// to those newly connected.
fn refresh() {
    let status = match bt::status_if_running() {
        Ok(Some(s)) => s,
        Ok(None) => {
            // (BlueZ has stopped, and every connection with it. The pairs
            // are kept: it has them again when it starts.)
            let mut inner = service().inner.lock().unwrap();
            inner.devices.values_mut().for_each(disconnected);
            publish(&mut inner);
            return;
        }
        Err(e) => {
            tracing::debug!("airpods: BlueZ: {e}");
            return;
        }
    };
    let start = {
        let mut inner = service().inner.lock().unwrap();
        let start = inner.refresh_devices(&status);
        publish(&mut inner);
        start
    };
    for (addr, source) in start {
        std::thread::Builder::new().name("airpods-link".into()).spawn(move || talk(addr, source)).expect("thread");
    }
}

impl Inner {
    /// Update the published devices from one BlueZ snapshot and return
    /// the addresses that need a new accessory channel.
    fn refresh_devices(&mut self, status: &bt::Status) -> Vec<(String, crate::mic::Source)> {
        let mut start = Vec::new();
        let ours: Vec<&bt::Device> = status.devices.iter().filter(|d| d.paired && d.modalias.as_deref().is_some_and(sys::is_airpods)).collect();
        self.devices.retain(|addr, d| {
            let keep = ours.iter().any(|o| &o.address == addr);
            if !keep && let Some(l) = &d.link {
                l.close();
            }
            keep
        });
        for o in ours {
            let product = o.modalias.as_deref().and_then(sys::ids).map_or(0, |(_, p)| p);
            let model = Model::of(product);
            let d = self.devices.entry(o.address.clone()).or_default();
            let i = &mut d.info;
            i.address = o.address.clone();
            i.path = o.path.clone();
            i.name = o.name.clone();
            i.product = product;
            i.model = model.name.to_owned();
            i.abilities = ap::Abilities { noise_control: model.noise_control, adaptive: model.adaptive, buds: model.buds };
            if o.connected {
                // A nearby pair reported these levels in its broadcast.
                // A new connection gets fresh readings on its own channel.
                if !i.connected {
                    (i.left, i.right, i.case, i.whole) = (None, None, None, None);
                }
                i.connected = true;
                i.elsewhere = false;
                if !d.linking {
                    d.linking = true;
                    start.push((o.address.clone(), d.source.clone()));
                }
            } else if i.connected || i.linked || d.link.is_some() {
                disconnected(d);
            }
        }
        start
    }
}

/// They aren't connected here (any more).
fn disconnected(d: &mut Dev) {
    d.linking = false;
    if std::mem::take(&mut d.info.connected) {
        d.lost_at = Some(Instant::now());
    }
    if let Some(l) = d.link.take() {
        l.close();
    }
    forget_live(d);
}

/// What's only true while connected.
fn forget_live(d: &mut Dev) {
    d.source = Default::default();
    d.mic_on = false;
    d.mic_target = None;
    d.awareness_after = None;
    d.wear = Default::default();
    d.conversation = Default::default();
    let i = &mut d.info;
    i.linked = false;
    i.left = None;
    i.right = None;
    i.case = None;
    i.whole = None;
    i.in_ear = 0;
    i.in_case = 0;
    i.speaking = false;
    d.placement = None;
}

fn still_connected(addr: &str, source: &crate::mic::Source) -> bool {
    service().inner.lock().unwrap().devices.get(addr).is_some_and(|d| d.info.connected && Arc::ptr_eq(&d.source, source))
}

/// Talk to one pair for as long as they're connected.
fn talk(addr: String, mut source: crate::mic::Source) {
    // Their channel opens once their profiles are up, a moment after the
    // connection: tried again a few times.
    const WAITS: [u64; 8] = [300, 500, 1000, 1500, 2000, 3000, 5000, 8000];
    let mut failures = 0;
    'again: while still_connected(&addr, &source) {
        let mut link = None;
        for wait in WAITS {
            match Link::connect(&addr, proto::PSM, Duration::from_secs(5)) {
                Ok(l) => {
                    link = Some(Arc::new(l));
                    break;
                }
                Err(e) => {
                    tracing::debug!("airpods {addr}: channel: {e}");
                    std::thread::sleep(Duration::from_millis(wait));
                    if !still_connected(&addr, &source) {
                        break 'again;
                    }
                }
            }
        }
        let Some(link) = link else {
            tracing::warn!("airpods {addr}: they don't answer on their accessory channel");
            break;
        };
        let opened = Instant::now();
        // The hello first, and the rest only once they've answered it:
        // asked for notifications before then, they never send their
        // levels or where the buds are (seen on a reconnection).
        let mut rest = vec![proto::host_features(), proto::ask_notifications(), proto::ask_keys()];
        // What they don't say unasked and forget for other hosts: the
        // modes press and hold goes through, as last chosen here.
        if let Some(modes) = crate::keys::press_and_hold(&addr)
            && let Ok(m) = messages(&Change::PressAndHoldModes(modes))
        {
            rest.extend(m);
        }
        let hello = [proto::hello()];
        if let Err(e) = hello.iter().try_for_each(|m| link.send(m)) {
            tracing::warn!("airpods {addr}: {e}");
        } else {
            {
                let mut inner = service().inner.lock().unwrap();
                let Some(d) = inner.devices.get_mut(&addr).filter(|d| Arc::ptr_eq(&d.source, &source)) else { return };
                d.link = Some(link.clone());
                d.info.linked = true;
                // Apple's own until they say otherwise (or Olo sent its).
                d.info.settings.press_and_hold_modes = crate::keys::press_and_hold(&addr).unwrap_or(vec![ListeningMode::Transparency, ListeningMode::NoiseCancellation]);
                crate::mic::linked(&addr, &d.info.name, &source);
                publish(&mut inner);
            }
            tracing::info!("airpods {addr}: talking");
            loop {
                match link.recv() {
                    Ok(m) if m.is_empty() => break,
                    Ok(m) => {
                        tracing::trace!("airpods {addr}: heard {}", hex(&m));
                        if proto::is_hello_answer(&m) && !rest.is_empty() {
                            if let Err(e) = rest.drain(..).try_for_each(|r| link.send(&r)) {
                                tracing::warn!("airpods {addr}: {e}");
                                break;
                            }
                            continue;
                        }
                        if let Some(msg) = proto::parse(&m) {
                            heard(&addr, &source, msg);
                        } else {
                            tracing::debug!("airpods {addr}: {}", hex(&m));
                        }
                    }
                    Err(e) => {
                        tracing::debug!("airpods {addr}: {e}");
                        break;
                    }
                }
            }
        }
        crate::mic::unlinked(&addr, &source);
        {
            let mut inner = service().inner.lock().unwrap();
            let Some(d) = inner.devices.get_mut(&addr).filter(|d| Arc::ptr_eq(&d.source, &source)) else { return };
            d.link = None;
            forget_live(d);
            source = d.source.clone();
            publish(&mut inner);
        }
        // Closed under us while still connected: open it again, unless it
        // keeps closing at once.
        failures = if opened.elapsed() < Duration::from_secs(5) { failures + 1 } else { 0 };
        if failures >= 3 {
            tracing::warn!("airpods {addr}: their channel keeps closing");
            break;
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    if let Some(d) = service().inner.lock().unwrap().devices.get_mut(&addr).filter(|d| Arc::ptr_eq(&d.source, &source)) {
        d.linking = false;
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(" ")
}

fn charge(l: &proto::Level) -> Option<Charge> {
    Some(Charge { percent: l.percent, charging: l.charging })
}

fn modes_of(mask: u8) -> Vec<ListeningMode> {
    ListeningMode::ALL.into_iter().filter(|m| mask & to_proto(*m).bit() != 0).collect()
}

fn to_proto(m: ListeningMode) -> proto::ListeningMode {
    match m {
        ListeningMode::Off => proto::ListeningMode::Off,
        ListeningMode::Transparency => proto::ListeningMode::Transparency,
        ListeningMode::Adaptive => proto::ListeningMode::Adaptive,
        ListeningMode::NoiseCancellation => proto::ListeningMode::NoiseCancellation,
    }
}

fn from_proto(m: proto::ListeningMode) -> ListeningMode {
    match m {
        proto::ListeningMode::Off => ListeningMode::Off,
        proto::ListeningMode::Transparency => ListeningMode::Transparency,
        proto::ListeningMode::Adaptive => ListeningMode::Adaptive,
        proto::ListeningMode::NoiseCancellation => ListeningMode::NoiseCancellation,
    }
}

/// What a message from the AirPods changes.
fn heard(addr: &str, source: &crate::mic::Source, msg: Message) {
    let mut inner = service().inner.lock().unwrap();
    let settings = inner.settings.clone();
    let Some(d) = inner.devices.get_mut(addr).filter(|d| Arc::ptr_eq(&d.source, source)) else { return };
    let mut act: Option<Box<dyn FnOnce() + Send>> = None;
    match msg {
        Message::Battery(levels) => {
            let find = |p: Part| levels.iter().find(|l| l.part == p).and_then(charge);
            let i = &mut d.info;
            (i.left, i.right, i.case, i.whole) = (find(Part::Left), find(Part::Right), find(Part::Case), find(Part::Whole));
        }
        Message::Ear { primary, secondary } => {
            let before = d.info.in_ear;
            let count = |p: Placement| [primary, secondary].iter().filter(|x| **x == p).count() as u8;
            d.info.in_ear = count(Placement::InEar);
            d.info.in_case = count(Placement::InCase);
            d.placement = Some((primary, secondary));
            if settings.pause_when_removed {
                act = ear_changed(d, before, Players);
            }
        }
        Message::Setting { setting: Some(s), value, .. } => {
            let on = |v: u8| Some(v == 1);
            let st = &mut d.info.settings;
            match s {
                Setting::ListeningMode => st.listening_mode = proto::ListeningMode::from_byte(value[0]).map(from_proto),
                Setting::ListeningModes => st.press_and_hold_modes = modes_of(value[0]),
                Setting::Conversation => {
                    st.conversation_awareness = on(value[0]);
                    if value[0] != 1 && !d.mic_on {
                        stop_lowering(d);
                    }
                }
                Setting::AdaptiveVolume => st.personalized_volume = on(value[0]),
                Setting::AdaptiveStrength => st.adaptive_strength = Some(value[0].min(100)),
                Setting::EarDetection => st.ear_detection = on(value[0]),
                Setting::OneBudAnc => st.one_bud_noise_cancellation = on(value[0]),
                Setting::VolumeSwipe => st.volume_swipe = on(value[0]),
                Setting::CaseSounds => st.case_sounds = Some(value[0] == 0),
                Setting::Microphone => {
                    st.microphone = Some(match value[0] {
                        1 => BudMicrophone::Right,
                        2 => BudMicrophone::Left,
                        _ => BudMicrophone::Automatic,
                    })
                }
                Setting::PressSpeed => st.press_speed = Some(value[0]),
                Setting::HoldDuration => st.hold_duration = Some(value[0]),
                Setting::OwnsConnection | Setting::PressAndHold | Setting::AllowOff => {}
            }
        }
        Message::Setting { id, value, .. } => tracing::debug!("airpods {addr}: setting {id:#04x} = {value:02x?}"),
        Message::Conversation { level } => {
            let speaking = level < 8;
            d.info.speaking = speaking;
            if settings.lower_when_speaking && !d.mic_on && d.info.settings.conversation_awareness != Some(false) {
                act = conversation_level(d, level);
            }
        }
        Message::Info(info) => {
            d.info.model_number = info.model;
            d.info.serial = info.serial;
            d.info.firmware = info.firmware;
            tracing::info!("airpods {addr}: {} {} firmware {}", d.info.model, d.info.model_number, d.info.firmware);
        }
        Message::Keys(keys) => crate::keys::remember(addr, &keys),
        Message::Audio(frames) => crate::mic::frames(addr, frames),
        Message::StemPress { press, left } => tracing::debug!("airpods {addr}: stem press {press:?} (left: {left})"),
        Message::Other { opcode, data } => tracing::debug!("airpods {addr}: opcode {opcode:#06x}: {}", hex(&data)),
    }
    publish(&mut inner);
    drop(inner);
    if let Some(f) = act {
        std::thread::spawn(f);
    }
}

// The players and output can change while a Pause request is in flight.
type Resume = Box<dyn FnOnce() + Send>;

trait Playback: Send {
    type Player;
    fn here(&self, output: &str) -> bool;
    fn playing(&self) -> Vec<Self::Player>;
    fn pause(&self, player: Self::Player) -> Option<Resume>;
}

struct Players;

impl Playback for Players {
    type Player = media::Playing;

    fn here(&self, output: &str) -> bool {
        !output.is_empty() && audio::devices().ok().is_some_and(|ds| ds.default_device(audio::Kind::Output).is_some_and(|o| o.name == output))
    }

    fn playing(&self) -> Vec<Self::Player> {
        media::playing_now().unwrap_or_default()
    }

    fn pause(&self, player: Self::Player) -> Option<Resume> {
        player.pause().inspect_err(|e| tracing::debug!("airpods: pausing a player: {e}")).ok()?;
        Some(Box::new(move || {
            let _ = player.play();
        }))
    }
}

#[derive(Default)]
struct Wear {
    /// The first removal and how many buds were in before it.
    removed: Option<(Instant, u8)>,
    /// Another removal can interrupt Play. Keep each remaining
    /// player's original ten-minute deadline.
    paused: Vec<(Instant, Resume)>,
    needs_pause: bool,
    working: bool,
}

enum Action {
    Pause(Instant),
    Resume(Vec<(Instant, Resume)>),
}

impl Wear {
    fn next(&mut self) -> Option<Action> {
        match self.removed {
            Some((at, _)) if std::mem::take(&mut self.needs_pause) => Some(Action::Pause(at)),
            None if !self.paused.is_empty() => Some(Action::Resume(std::mem::take(&mut self.paused))),
            _ => {
                self.working = false;
                None
            }
        }
    }
}

/// One worker follows both buds. The wearer can put one back while
/// Pause is still waiting for a player. Never hold a lock over that call.
fn ear_changed<'a>(d: &mut Dev, before: u8, players: impl Playback + 'a) -> Option<Box<dyn FnOnce() + Send + 'a>> {
    if !d.info.linked || d.info.sound.output.is_empty() {
        return None;
    }
    let mut wear = d.wear.lock().unwrap();
    let now = d.info.in_ear;
    match wear.removed {
        None if now < before => {
            wear.removed = Some((Instant::now(), before));
            wear.needs_pause = true;
        }
        Some((_, had)) if now >= had => wear.removed = None,
        _ => return None,
    }
    if wear.working {
        return None;
    }
    wear.working = true;
    let output = d.info.sound.output.clone();
    // Disconnecting, switching outputs and disabling ear detection
    // drop this pair's state, including any late replies.
    let active = Arc::downgrade(&d.wear);
    Some(Box::new(move || {
        while let Some(action) = active.upgrade().and_then(|w| w.lock().unwrap().next()) {
            match action {
                Action::Pause(at) => {
                    let mut paused = Vec::new();
                    if players.here(&output) {
                        for player in players.playing() {
                            if !active.upgrade().is_some_and(|w| w.lock().unwrap().removed.is_some()) {
                                break;
                            }
                            if let Some(resume) = players.pause(player) {
                                paused.push((at, resume));
                            }
                        }
                    }
                    if let Some(w) = active.upgrade() {
                        w.lock().unwrap().paused.extend(paused);
                    }
                }
                Action::Resume(paused) => {
                    if paused.iter().all(|(at, _)| at.elapsed() >= RESUME_WITHIN) || !players.here(&output) {
                        continue;
                    }
                    // Both the output lookup and a player's reply can
                    // outlast another removal. Leave the remaining players
                    // paused and pause any that have just started again.
                    let mut sent = false;
                    let mut left = paused.into_iter();
                    while let Some((at, resume)) = left.next() {
                        {
                            let Some(w) = active.upgrade() else { return };
                            let mut wear = w.lock().unwrap();
                            if wear.removed.is_some() {
                                wear.paused.push((at, resume));
                                wear.paused.extend(left);
                                wear.needs_pause = sent;
                                break;
                            }
                        }
                        if at.elapsed() < RESUME_WITHIN {
                            sent = true;
                            resume();
                        }
                    }
                }
            }
        }
    }))
}

/// The audio worker keeps the level it reduced and the last value it
/// set. No sound server request runs under the service lock.
#[derive(Default)]
struct Conversation {
    volume: Arc<Mutex<Option<(f32, f32, usize)>>>,
    request: Arc<()>,
}

fn conversation_level(d: &mut Dev, level: u8) -> Option<Box<dyn FnOnce() + Send>> {
    speaking_changed(d, level, || audio::devices().ok(), |name, volume, channels, current| audio::set_device_volume_if(audio::Kind::Output, name, volume, channels, current).unwrap_or(false))
}

// Recording or disabling Conversation Awareness can cut off the last
// level report. Cancel a pending reduction and undo only our own change.
fn stop_lowering(d: &mut Dev) {
    if let Some(restore) = conversation_level(d, 8) {
        std::thread::spawn(restore);
    }
}

/// Conversation Awareness: 1 is lowest, 8 and above is normal.
fn speaking_changed(
    d: &mut Dev,
    level: u8,
    read: impl FnOnce() -> Option<audio::Devices> + Send + 'static,
    set: impl FnOnce(&str, f32, usize, &dyn Fn(&audio::Devices) -> bool) -> bool + Send + 'static,
) -> Option<Box<dyn FnOnce() + Send>> {
    let name = d.info.sound.output.clone();
    let address = d.info.address.clone();
    if name.is_empty() || address.trim().is_empty() {
        return None;
    }
    let volume = d.conversation.volume.clone();
    d.conversation.request = Arc::new(());
    let current = Arc::downgrade(&d.conversation.request);
    if level >= 8 && volume.try_lock().is_ok_and(|v| v.is_none()) {
        return None;
    }
    Some(Box::new(move || {
        // Serialize this output's writes, including a restore that arrives
        // while the server is still answering the first request.
        let mut saved = volume.lock().unwrap();
        if current.strong_count() == 0 {
            return;
        }
        let ours = |o: &&audio::Device| o.name == name && o.bluetooth.as_ref().is_some_and(|bt| bt.address.eq_ignore_ascii_case(&address));
        let (before, expected, channels) = match *saved {
            Some(prior) => prior,
            None if level >= 8 => return,
            None => {
                let Some(devices) = read() else { return };
                let Some(output) = devices.outputs.iter().find(ours) else { return };
                (output.volume.level, output.volume.level, output.channels)
            }
        };
        let share = SPEAKING_FLOOR + (1.0 - SPEAKING_FLOOR) * (level.saturating_sub(1).min(7) as f32 / 7.0);
        let wanted = before * share;
        let applied = set(&name, wanted, channels, &|devices| {
            // One step of the sound server's volume scale covers rounding.
            current.strong_count() != 0 && devices.outputs.iter().find(ours).is_some_and(|o| o.channels == channels && (o.volume.level - expected).abs() <= 1.0 / 65536.0)
        });
        if applied {
            *saved = (level < 8).then_some((before, wanted, channels));
        } else if current.strong_count() != 0 && level >= 8 {
            *saved = None;
        }
    }))
}

// ---- the sound server -----------------------------------------------------------

/// A new source or sink can appear before the sound server accepts it.
/// Check the destination and the current choice before each attempt.
/// Either can change between the watch notification and the first request.
fn select_default<E>(before: &audio::Devices, kind: audio::Kind, name: &str, mut set: impl FnMut(audio::Kind, &str, &dyn Fn(&audio::Devices) -> bool) -> Result<bool, E>) -> Result<(), E> {
    let devices = match kind {
        audio::Kind::Output if before.no_output => return Ok(()),
        audio::Kind::Output => &before.outputs,
        audio::Kind::Input => &before.inputs,
    };
    let Some(target) = devices.iter().find(|d| d.name == name && !d.is_default) else { return Ok(()) };
    // The sound server can reuse a node name for another pair.
    let same = |old: &audio::Device, new: &audio::Device| {
        old.name == new.name
            && match (&old.bluetooth, &new.bluetooth) {
                (Some(a), Some(b)) => !a.address.trim().is_empty() && a.address.eq_ignore_ascii_case(&b.address),
                (None, None) => true,
                _ => false,
            }
    };
    let current = |now: &audio::Devices| {
        let choices = match kind {
            audio::Kind::Output if now.no_output => return false,
            audio::Kind::Output => &now.outputs,
            audio::Kind::Input => &now.inputs,
        };
        let unchanged = match (before.default_device(kind), now.default_device(kind)) {
            (Some(a), Some(b)) => same(a, b),
            (None, None) => true,
            _ => false,
        };
        unchanged && choices.iter().any(|d| !d.is_default && same(target, d))
    };
    set(kind, name, &current).or_else(|_| set(kind, name, &current))?;
    Ok(())
}

fn use_default(devices: &audio::Devices, kind: audio::Kind, name: &str) {
    if let Err(e) = select_default(devices, kind, name, audio::set_default_automatically_if) {
        tracing::warn!("airpods: {e}");
    }
}

/// The sound server's devices changed: how each pair's sound is carried,
/// and the microphone kept where Olo's settings say.
fn sound_changed(devices: Option<audio::Devices>) {
    let Some(devices) = devices else { return };
    let cards = if devices.outputs.iter().chain(&devices.inputs).any(|d| d.bluetooth.is_some()) { audio::cards().unwrap_or_default() } else { Vec::new() };
    let (mut fix_input, mut make_default, mut use_input) = (None, None, None);
    {
        let mut inner = service().inner.lock().unwrap();
        let seen = std::mem::replace(&mut inner.sound_seen, true);
        let addrs: Vec<String> = inner.devices.keys().cloned().collect();
        for addr in &addrs {
            let ours = |d: &&audio::Device| d.bluetooth.as_ref().is_some_and(|b| b.address.eq_ignore_ascii_case(addr));
            let out = devices.outputs.iter().find(ours);
            // Their headset input (BlueZ's), and their own microphone's
            // source (ours).
            let mic_node = crate::mic::node(addr);
            let input = devices.inputs.iter().filter(ours).find(|d| Some(&d.name) != mic_node.as_ref());
            let microphone = devices.inputs.iter().find(|d| Some(&d.name) == mic_node.as_ref());
            let bt = out.or(input).and_then(|d| d.bluetooth.clone()).unwrap_or_default();
            // Theirs, if the person chose it (their own stream's, or the
            // headset's): made the input as it comes (once; the person
            // may choose otherwise after).
            let (theirs, had) = match inner.settings.microphone {
                MicrophoneChoice::AirPods => (microphone, inner.devices.get(addr).map(|d| d.info.sound.microphone.clone())),
                MicrophoneChoice::AirPodsHeadset => (input, inner.devices.get(addr).map(|d| d.info.sound.input.clone())),
                MicrophoneChoice::Computer => (None, None),
            };
            if let Some(m) = theirs
                && !m.is_default
                && had.is_some_and(|had| had != m.name)
            {
                use_input = Some(m.name.clone());
            }
            let sound = ap::Sound {
                output: out.map(|d| d.name.clone()).unwrap_or_default(),
                input: input.map(|d| d.name.clone()).unwrap_or_default(),
                microphone: microphone.map(|d| d.name.clone()).unwrap_or_default(),
                codec: bt.codec.clone(),
                high_quality: bt.high_quality(),
                card: cards.iter().find(|c| c.address.as_deref().is_some_and(|a| a.eq_ignore_ascii_case(addr))).map(|c| c.name.clone()).unwrap_or_default(),
            };
            if let Some(d) = inner.devices.get_mut(addr) {
                // Their output has just come: sound goes to them, as when
                // headphones are put on (once; the person may choose
                // otherwise after).
                if seen && !sound.output.is_empty() && d.info.sound.output != sound.output && !out.is_some_and(|o| o.is_default) {
                    make_default = Some(sound.output.clone());
                }
                if d.info.sound.output != sound.output {
                    d.wear = Default::default();
                    d.conversation = Default::default();
                }
                d.info.sound = sound;
            }
        }
        // The computer's microphones stay the input while AirPods are
        // connected, unless the person chose theirs: an input of theirs
        // that has just come and been made the default is undone.
        let is_airpods_input = |name: &str| inner.devices.values().any(|d| d.info.sound.input == name || d.info.sound.microphone == name);
        let default_in = devices.default_device(audio::Kind::Input).map(|d| d.name.clone());
        if let Some(name) = &default_in {
            let new = !inner.inputs.contains(name);
            if !is_airpods_input(name) {
                inner.computer_input = Some(name.clone());
            } else if new && inner.settings.microphone == MicrophoneChoice::Computer {
                fix_input = inner
                    .computer_input
                    .clone()
                    .filter(|name| !is_airpods_input(name) && devices.inputs.iter().any(|d| d.name == *name))
                    .or_else(|| devices.inputs.iter().find(|d| d.bluetooth.is_none() && !is_airpods_input(&d.name)).map(|d| d.name.clone()));
            }
        }
        inner.inputs = devices.inputs.iter().map(|d| d.name.clone()).collect();
        publish(&mut inner);
    }
    if let Some(name) = use_input {
        tracing::info!("airpods: recording from their microphone ({name})");
        use_default(&devices, audio::Kind::Input, &name);
    }
    if let Some(name) = make_default {
        tracing::info!("airpods: playing through them ({name})");
        use_default(&devices, audio::Kind::Output, &name);
    }
    if let Some(name) = fix_input {
        tracing::info!("airpods: keeping the computer's microphone ({name}) as the input");
        use_default(&devices, audio::Kind::Input, &name);
    }
}

/// Start or stop a pair's own microphone stream (the microphone's source
/// streaming or not, or asked on the command line). Conversation
/// Awareness is off while it runs. False if they aren't talking to us.
pub fn microphone_wanted(addr: &str, on: bool, event: Option<(&crate::mic::Source, u64)>) -> bool {
    dispatch_microphone(&service().inner, addr, on, event, |d| {
        let link = d.link.clone()?;
        let source = d.source.clone();
        Some(move |on, msgs: &[Vec<u8>]| {
            crate::mic::switched(addr, on, &source);
            if let Err(e) = msgs.iter().try_for_each(|m| link.send(m)) {
                tracing::warn!("airpods {addr}: {e}");
                // A partial command leaves the microphone and Conversation
                // Awareness uncertain. The channel worker will reconnect.
                link.close();
                return false;
            }
            true
        })
    })
}

/// One sender per source. A resume during a slow Stop updates the target
/// immediately, then the sender finishes the Stop before sending Start.
fn dispatch_microphone<F: FnMut(bool, &[Vec<u8>]) -> bool>(inner: &Mutex<Inner>, addr: &str, on: bool, event: Option<(&crate::mic::Source, u64)>, open: impl FnOnce(&Dev) -> Option<F>) -> bool {
    let mut state = inner.lock().unwrap();
    let Some(d) = state.devices.get_mut(addr) else { return false };
    if let Some((source, n)) = event
        && (!Arc::ptr_eq(&d.source, source) || source.load(std::sync::atomic::Ordering::Relaxed) != n)
    {
        return false;
    }
    let Some(mut send) = open(d) else { return false };
    if d.mic_target.replace(on).is_some() {
        return true;
    }
    let source = d.source.clone();
    loop {
        let Some(d) = state.devices.get_mut(addr).filter(|d| Arc::ptr_eq(&d.source, &source)) else { return false };
        let Some(on) = d.mic_target else { return false };
        if d.mic_on == on {
            d.mic_target = None;
            if !on {
                d.awareness_after = None;
            }
            return true;
        }
        let msgs = microphone_messages(d, on);
        drop(state);
        let sent = send(on, &msgs);
        state = inner.lock().unwrap();
        if !sent {
            if let Some(d) = state.devices.get_mut(addr).filter(|d| Arc::ptr_eq(&d.source, &source)) {
                d.mic_target = None;
                d.mic_on = false;
                d.awareness_after = None;
                d.link = None;
                d.info.linked = false;
            }
            return false;
        }
    }
}

fn microphone_messages(d: &mut Dev, on: bool) -> Vec<Vec<u8>> {
    d.mic_on = on;
    let mut msgs = vec![if on { proto::start_microphone() } else { proto::stop_microphone() }];
    if on {
        stop_lowering(d);
        // A queued Start may precede the buds' reply to Stop. Keep the
        // pending restore on the pair until Stop finishes so an explicit
        // choice can still cancel it while the command is in flight.
        if d.awareness_after == Some(true) || d.info.settings.conversation_awareness == Some(true) {
            d.awareness_after = Some(true);
            msgs.push(proto::set_on(Setting::Conversation, false));
        }
    } else if let Some(back) = d.awareness_after {
        msgs.push(proto::set_on(Setting::Conversation, back));
    }
    msgs
}

// ---- settings and requests ------------------------------------------------------

/// The input to make the default so that recording is where `choice`
/// says, with these pairs connected (`pairs`: each one's headset input
/// and its own microphone's source, "" where it has none) and these
/// inputs there (name, whether it's the one in use, whether it's a
/// Bluetooth device's); `computer`: the computer's input last in use.
/// None: it's there already, or there is nothing of the kind to choose.
fn input_for(choice: MicrophoneChoice, pairs: &[(&str, &str)], inputs: &[(&str, bool, bool)], computer: Option<&str>) -> Option<String> {
    let in_use = inputs.iter().find(|i| i.1).map(|i| i.0);
    let there = |name: &str| !name.is_empty() && inputs.iter().any(|i| i.0 == name);
    let theirs = |name: &str| pairs.iter().any(|(headset, own)| *headset == name || *own == name);
    let wanted = match choice {
        MicrophoneChoice::AirPods => pairs.iter().map(|p| p.1).find(|n| there(n)),
        MicrophoneChoice::AirPodsHeadset => pairs.iter().map(|p| p.0).find(|n| there(n)),
        // (Only away from theirs: any of the computer's the person chose stays.)
        MicrophoneChoice::Computer => match in_use {
            Some(now) if theirs(now) => computer.filter(|c| there(c) && !theirs(c)).or_else(|| inputs.iter().find(|i| !i.2 && !theirs(i.0)).map(|i| i.0)),
            _ => None,
        },
    };
    wanted.filter(|w| Some(*w) != in_use).map(str::to_owned)
}

fn follow_settings() {
    let w = olo_kit_base::watch::watch([AirPodsSettings::path()], |_| {
        let new = AirPodsSettings::load();
        let mut inner = service().inner.lock().unwrap();
        if inner.settings != new {
            tracing::info!("airpods: settings changed");
            // Where to record from, changed while a pair is connected:
            // done now, not when a device next comes or goes. (It was
            // only kept: "AirPods (Call Quality)" chosen, the computer's
            // microphones went on being recorded from, and the processed
            // one named for them; Ben, 2026-11-18.)
            let choose = (inner.settings.microphone != new.microphone).then_some(new.microphone);
            let restore = inner.settings.lower_when_speaking && !new.lower_when_speaking;
            for d in inner.devices.values_mut() {
                if !new.pause_when_removed {
                    d.wear = Default::default();
                }
                if restore {
                    stop_lowering(d);
                }
            }
            inner.settings = new;
            if let Some(choice) = choose {
                let pairs: Vec<(String, String)> = inner.devices.values().map(|d| (d.info.sound.input.clone(), d.info.sound.microphone.clone())).collect();
                let computer = inner.computer_input.clone();
                drop(inner);
                // (Off this thread's lock: it asks the sound server.)
                let Ok(devices) = audio::devices() else { return };
                let inputs: Vec<(&str, bool, bool)> = devices.inputs.iter().map(|d| (d.name.as_str(), d.is_default, d.bluetooth.is_some())).collect();
                let pairs: Vec<(&str, &str)> = pairs.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
                if let Some(name) = input_for(choice, &pairs, &inputs, computer.as_deref()) {
                    tracing::info!("airpods: recording from {name} now, as chosen");
                    use_default(&devices, audio::Kind::Input, &name);
                }
            }
        }
    });
    // For as long as the service runs.
    std::mem::forget(w);
}

/// The pair a request is for: the one named, else the one connected.
fn pick(inner: &Inner, address: &Option<String>) -> Result<String, String> {
    match address {
        Some(a) => inner.devices.keys().find(|k| k.eq_ignore_ascii_case(a)).cloned().ok_or_else(|| format!("No AirPods paired at {a}.")),
        None => inner
            .devices
            .values()
            .find(|d| d.info.connected)
            .or_else(|| inner.devices.values().next())
            .map(|d| d.info.address.clone())
            .ok_or_else(|| "No AirPods are paired with this computer.".to_owned()),
    }
}

/// The messages that make a change.
fn messages(change: &Change) -> Result<Vec<Vec<u8>>, String> {
    Ok(vec![match change {
        Change::ListeningMode(m) => proto::set_listening_mode(to_proto(*m)),
        Change::PressAndHoldModes(modes) => {
            if modes.len() < 2 {
                return Err("Press and hold needs at least two modes to switch between.".into());
            }
            let mask = modes.iter().fold(0, |m, x| m | to_proto(*x).bit());
            let mut out = Vec::new();
            if modes.contains(&ListeningMode::Off) {
                out.push(proto::set_on(Setting::AllowOff, true));
            }
            out.push(proto::set(Setting::ListeningModes, &[mask]));
            return Ok(out);
        }
        Change::ConversationAwareness(on) => proto::set_on(Setting::Conversation, *on),
        Change::PersonalizedVolume(on) => proto::set_on(Setting::AdaptiveVolume, *on),
        Change::AdaptiveStrength(v) => proto::set(Setting::AdaptiveStrength, &[(*v).min(100)]),
        Change::EarDetection(on) => proto::set_on(Setting::EarDetection, *on),
        Change::OneBudNoiseCancellation(on) => proto::set_on(Setting::OneBudAnc, *on),
        Change::VolumeSwipe(on) => proto::set_on(Setting::VolumeSwipe, *on),
        Change::CaseSounds(on) => proto::set(Setting::CaseSounds, &[if *on { 0 } else { 1 }]),
        Change::Microphone(m) => proto::set(
            Setting::Microphone,
            &[match m {
                BudMicrophone::Automatic => 0,
                BudMicrophone::Right => 1,
                BudMicrophone::Left => 2,
            }],
        ),
        Change::PressSpeed(v) => proto::set(Setting::PressSpeed, &[(*v).min(2)]),
        Change::HoldDuration(v) => proto::set(Setting::HoldDuration, &[(*v).min(2)]),
        Change::Name(name) => {
            if name.trim().is_empty() {
                return Err("A name can't be empty.".into());
            }
            proto::rename(name.trim())
        }
    }])
}

/// What a change looks like at once (the AirPods confirm it after).
fn apply_locally(d: &mut Dev, change: &Change) {
    let st = &mut d.info.settings;
    match change {
        Change::ListeningMode(m) => st.listening_mode = Some(*m),
        Change::PressAndHoldModes(m) => st.press_and_hold_modes = ListeningMode::ALL.into_iter().filter(|x| m.contains(x)).collect(),
        Change::ConversationAwareness(on) => {
            st.conversation_awareness = Some(*on);
            // A successful explicit choice supersedes the temporary
            // change we made when recording started.
            d.awareness_after = None;
            if !*on {
                stop_lowering(d);
            }
        }
        Change::PersonalizedVolume(on) => st.personalized_volume = Some(*on),
        Change::AdaptiveStrength(v) => st.adaptive_strength = Some(*v),
        Change::EarDetection(on) => st.ear_detection = Some(*on),
        Change::OneBudNoiseCancellation(on) => st.one_bud_noise_cancellation = Some(*on),
        Change::VolumeSwipe(on) => st.volume_swipe = Some(*on),
        Change::CaseSounds(on) => st.case_sounds = Some(*on),
        Change::Microphone(m) => st.microphone = Some(*m),
        Change::PressSpeed(v) => st.press_speed = Some(*v),
        Change::HoldDuration(v) => st.hold_duration = Some(*v),
        Change::Name(n) => d.info.name = n.trim().to_owned(),
    }
}

fn answer(request: Request) -> Reply {
    let ok = |state: Option<AirPodsState>| Reply { ok: true, error: None, state };
    let fail = |e: String| Reply { ok: false, error: Some(e), state: None };
    let mut inner = service().inner.lock().unwrap();
    let fake = inner.fake;
    match request {
        Request::Status => {
            publish(&mut inner);
            ok(inner.published.clone())
        }
        Request::Set { address, change } => {
            let addr = match pick(&inner, &address) {
                Ok(a) => a,
                Err(e) => return fail(e),
            };
            let msgs = match messages(&change) {
                Ok(m) => m,
                Err(e) => return fail(e),
            };
            let d = inner.devices.get_mut(&addr).expect("picked");
            if !fake {
                let Some(link) = d.link.clone() else { return fail(format!("{} aren't connected.", d.info.name)) };
                if let Err(e) = msgs.iter().try_for_each(|m| link.send(m)) {
                    return fail(e.to_string());
                }
            }
            apply_locally(d, &change);
            if let Change::PressAndHoldModes(modes) = &change {
                crate::keys::remember_press_and_hold(&addr, modes);
            }
            let path = d.info.path.clone();
            publish(&mut inner);
            drop(inner);
            // What this computer calls them too.
            if let Change::Name(name) = change
                && !fake
                && let Err(e) = bt::set_alias(&path, name.trim())
            {
                tracing::warn!("airpods: renaming in BlueZ: {e}");
            }
            ok(None)
        }
        Request::Connect { address } | Request::Disconnect { address } if fake => {
            let _ = address;
            ok(None)
        }
        Request::Connect { address } => {
            let path = match pick(&inner, &address) {
                Ok(a) if inner.devices[&a].info.connected => return ok(None),
                Ok(a) => inner.devices[&a].info.path.clone(),
                Err(e) => return fail(e),
            };
            drop(inner);
            bt::connect(&path).map(|_| ok(None)).unwrap_or_else(|e| fail(e.to_string()))
        }
        Request::Disconnect { address } => {
            let path = match pick(&inner, &address) {
                Ok(a) if !inner.devices[&a].info.connected => return ok(None),
                Ok(a) => inner.devices[&a].info.path.clone(),
                Err(e) => return fail(e),
            };
            drop(inner);
            bt::disconnect(&path).map(|_| ok(None)).unwrap_or_else(|e| fail(e.to_string()))
        }
        Request::Microphone { address, on } => {
            let addr = match pick(&inner, &address) {
                Ok(a) => a,
                Err(e) => return fail(e),
            };
            drop(inner);
            if microphone_wanted(&addr, on, None) { ok(None) } else { fail("They aren't connected.".into()) }
        }
        Request::Quality { address, high } => {
            let addr = match pick(&inner, &address) {
                Ok(a) => a,
                Err(e) => return fail(e),
            };
            if fake {
                let d = inner.devices.get_mut(&addr).expect("picked");
                d.info.sound.high_quality = high;
                d.info.sound.codec = if high { "aac" } else { "msbc" }.into();
                publish(&mut inner);
                return ok(None);
            }
            drop(inner);
            audio::set_headset_quality(&addr, high).map(|_| ok(None)).unwrap_or_else(fail)
        }
    }
}

/// Answer requests on the socket, a thread each (connecting and
/// disconnecting wait on BlueZ).
fn serve() -> ! {
    let path = AirPodsState::socket();
    // One service at a time: a socket someone answers on is theirs.
    if UnixStream::connect(&path).is_ok() {
        tracing::warn!("airpods: another service is running");
        std::process::exit(0);
    }
    let _ = std::fs::remove_file(&path);
    let listener = match UnixListener::bind(&path) {
        Ok(l) => l,
        Err(e) => {
            tracing::error!("airpods: can't listen on {}: {e}", path.display());
            std::process::exit(1);
        }
    };
    for stream in listener.incoming().flatten() {
        std::thread::spawn(move || {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
            let mut line = String::new();
            if BufReader::new(&stream).read_line(&mut line).is_err() {
                return;
            }
            let reply = match serde_json::from_str::<Request>(&line) {
                Ok(r) => answer(r),
                Err(e) => Reply { ok: false, error: Some(format!("not understood: {e}")), state: None },
            };
            let mut out = serde_json::to_vec(&reply).unwrap_or_default();
            out.push(b'\n');
            let _ = (&stream).write_all(&out);
        });
    }
    std::process::exit(1)
}

// ---- a pretend pair, for tests ----------------------------------------------------

/// `OLO_FAKE_AIRPODS=1`: a pair of AirPods Pro, connected, that take
/// every change, so Deskbar and Preferences can be driven headless.
fn fake_pair() {
    let model = Model::of(0x2024);
    let mut inner = service().inner.lock().unwrap();
    let d = inner.devices.entry("AA:BB:CC:DD:EE:FF".into()).or_default();
    d.info = AirPods {
        address: "AA:BB:CC:DD:EE:FF".into(),
        path: "/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF".into(),
        name: "AirPods Pro".into(),
        model: model.name.into(),
        product: model.product,
        model_number: "A3048".into(),
        serial: "FAKE000000".into(),
        firmware: "9A348".into(),
        abilities: ap::Abilities { noise_control: true, adaptive: true, buds: true },
        connected: true,
        linked: true,
        left: Some(Charge { percent: 82, charging: false }),
        right: Some(Charge { percent: 79, charging: false }),
        case: Some(Charge { percent: 54, charging: true }),
        whole: None,
        in_ear: 2,
        in_case: 0,
        nearby: true,
        elsewhere: false,
        speaking: false,
        settings: ap::BudSettings {
            listening_mode: Some(ListeningMode::NoiseCancellation),
            press_and_hold_modes: vec![ListeningMode::Transparency, ListeningMode::NoiseCancellation],
            conversation_awareness: Some(true),
            personalized_volume: Some(false),
            adaptive_strength: Some(50),
            ear_detection: Some(true),
            one_bud_noise_cancellation: Some(false),
            volume_swipe: Some(true),
            case_sounds: Some(true),
            microphone: Some(BudMicrophone::Automatic),
            press_speed: Some(0),
            hold_duration: Some(0),
        },
        sound: ap::Sound {
            output: "bluez_output.AA_BB_CC_DD_EE_FF.1".into(),
            input: String::new(),
            microphone: String::new(),
            codec: "aac".into(),
            high_quality: true,
            card: "bluez_card.AA_BB_CC_DD_EE_FF".into(),
        },
    };
    publish(&mut inner);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Desk {
        inner: Mutex<Inner>,
        actions: Arc<Mutex<Vec<String>>>,
        return_during_pause: Mutex<bool>,
        remove_during_output_check: Mutex<bool>,
        both_accept: bool,
        during_first_play: Mutex<Option<Resume>>,
    }

    impl Playback for &Desk {
        type Player = String;

        fn here(&self, output: &str) -> bool {
            if std::mem::take(&mut *self.remove_during_output_check.lock().unwrap()) {
                self.wear(1);
            }
            output == "buds"
        }

        fn playing(&self) -> Vec<String> {
            let actions = self.actions.lock().unwrap();
            ["music", "radio"].into_iter().filter(|&p| actions.iter().rev().find(|a| a.ends_with(p)).is_none_or(|a| a.starts_with("play "))).map(str::to_owned).collect()
        }

        fn pause(&self, player: String) -> Option<Resume> {
            self.actions.lock().unwrap().push(format!("pause {player}"));
            if std::mem::take(&mut *self.return_during_pause.lock().unwrap()) {
                self.wear(2);
            }
            if player != "music" && !self.both_accept {
                return None;
            }
            let actions = self.actions.clone();
            let during = self.during_first_play.lock().unwrap().take();
            Some(Box::new(move || {
                actions.lock().unwrap().push(format!("play {player}"));
                if let Some(during) = during {
                    during();
                }
            }))
        }
    }

    impl Desk {
        fn buds(&self, count: u8) -> Option<Box<dyn FnOnce() + Send + '_>> {
            let mut inner = self.inner.lock().unwrap();
            let d = inner.devices.entry("pair".into()).or_insert_with(|| {
                let mut d = Dev::default();
                d.info.address = "pair".into();
                d.info.connected = true;
                d.info.linked = true;
                d.info.sound.output = "buds".into();
                d.info.in_ear = 2;
                d
            });
            let before = std::mem::replace(&mut d.info.in_ear, count);
            ear_changed(d, before, self)
        }

        fn wear(&self, count: u8) {
            if let Some(work) = self.buds(count) {
                work();
            }
        }
    }

    #[test]
    fn only_players_that_accepted_pause_resume_when_the_bud_returns() {
        let desk = Desk::default();
        desk.wear(1);
        desk.wear(2);
        assert_eq!(*desk.actions.lock().unwrap(), ["pause music", "pause radio", "play music"]);
    }

    #[test]
    fn removing_the_second_bud_keeps_the_first_pause_until_both_return() {
        let desk = Desk::default();
        for count in [1, 0, 1] {
            desk.wear(count);
        }
        assert_eq!(*desk.actions.lock().unwrap(), ["pause music", "pause radio"]);
        desk.wear(2);
        assert_eq!(*desk.actions.lock().unwrap(), ["pause music", "pause radio", "play music"]);
    }

    #[test]
    fn a_delayed_pause_cannot_stop_music_after_the_bud_is_back() {
        let desk = Desk::default();
        let delayed = desk.buds(1).unwrap();
        desk.wear(2);
        delayed();
        assert!(desk.actions.lock().unwrap().is_empty());

        // The same delay before Play must keep the list of paused players.
        desk.wear(1);
        *desk.remove_during_output_check.lock().unwrap() = true;
        desk.wear(2);
        assert_eq!(*desk.actions.lock().unwrap(), ["pause music", "pause radio"]);
        desk.wear(2);
        assert_eq!(*desk.actions.lock().unwrap(), ["pause music", "pause radio", "play music"]);
    }

    #[test]
    fn putting_a_bud_back_while_pause_is_pending_restores_the_player() {
        let desk = Desk::default();
        *desk.return_during_pause.lock().unwrap() = true;
        desk.wear(1);
        assert_eq!(*desk.actions.lock().unwrap(), ["pause music", "play music"]);
    }

    #[test]
    fn conversation_volume_stays_with_the_connection_that_lowered_it() {
        let addr = "02:00:00:00:0A:01";
        let mut pair = Dev::default();
        pair.info.address = addr.into();
        pair.info.sound.output = "headphones".into();
        let mut devices = audio::Devices::default();
        devices.outputs.push(audio::Device {
            name: "headphones".into(),
            description: "Headphones".into(),
            channels: 2,
            is_default: true,
            input_unavailable: false,
            bluetooth: Some(audio::Bluetooth { address: addr.into(), ..Default::default() }),
            private: true,
            volume: audio::Volume { level: 0.8, muted: false },
        });
        let sound = Arc::new(Mutex::new(devices));
        let change = |pair: &mut Dev, level| {
            let (read, write) = (sound.clone(), sound.clone());
            speaking_changed(
                pair,
                level,
                move || Some(read.lock().unwrap().clone()),
                move |_, volume, _, valid| {
                    let mut devices = write.lock().unwrap();
                    if !valid(&devices) {
                        return false;
                    }
                    devices.outputs[0].volume.level = volume;
                    true
                },
            )
        };
        let volume = || sound.lock().unwrap().outputs[0].volume.level;
        let late = change(&mut pair, 1).unwrap();
        let inner = Mutex::new(Inner::default());
        inner.lock().unwrap().devices.insert(addr.into(), pair);
        assert!(dispatch_microphone(&inner, addr, true, None, |_| Some(|_: bool, _: &[Vec<u8>]| true)));
        late();
        assert_eq!(volume(), 0.8, "a delayed report lowered playback after recording started");
        let mut pair = inner.lock().unwrap().devices.remove(addr).unwrap();
        assert_eq!(microphone_messages(&mut pair, false), [proto::stop_microphone()]);
        let late = change(&mut pair, 1).unwrap();
        apply_locally(&mut pair, &Change::ConversationAwareness(false));
        late();
        assert_eq!(volume(), 0.8, "an explicit change canceled the pending reduction");
        apply_locally(&mut pair, &Change::ConversationAwareness(true));
        change(&mut pair, 1).unwrap()();
        assert_eq!(volume(), 0.2);
        change(&mut pair, 8).unwrap()();
        assert_eq!(volume(), 0.8);
        change(&mut pair, 1).unwrap()();
        let late = change(&mut pair, 8).unwrap();
        disconnected(&mut pair);
        sound.lock().unwrap().outputs[0].volume.level = 0.5;
        late();
        assert_eq!(volume(), 0.5);
        if let Some(restore) = change(&mut pair, 8) {
            restore();
        }
        assert_eq!(volume(), 0.5, "the reconnected pair has no old volume to restore");
        change(&mut pair, 1).unwrap()();
        sound.lock().unwrap().outputs[0].volume.level = 0.4;
        change(&mut pair, 8).unwrap()();
        assert_eq!(volume(), 0.4, "keep the person's change");
        change(&mut pair, 1).unwrap()();
        let restore = change(&mut pair, 8).unwrap();
        sound.lock().unwrap().outputs[0].bluetooth.as_mut().unwrap().address = "02:00:00:00:0A:02".into();
        restore();
        assert_eq!(volume(), 0.1, "a different pair reused the output name");
    }

    #[test]
    fn a_bud_removed_during_play_keeps_the_second_player_paused() {
        let desk = Arc::new(Desk { both_accept: true, ..Desk::default() });
        let pair = Arc::downgrade(&desk);
        *desk.during_first_play.lock().unwrap() = Some(Box::new(move || pair.upgrade().unwrap().wear(1)));
        desk.wear(1);
        desk.wear(2);
        assert_eq!(*desk.actions.lock().unwrap(), ["pause music", "pause radio", "play music", "pause music"]);
        desk.wear(2);
        let actions = desk.actions.lock().unwrap();
        let mut resumed: Vec<_> = actions[4..].iter().map(String::as_str).collect();
        resumed.sort_unstable();
        assert_eq!(resumed, ["play music", "play radio"]);
    }

    #[test]
    fn a_delayed_stop_cannot_silence_a_reconnected_microphone() {
        use std::sync::atomic::Ordering::Relaxed;
        let mut pair = Dev::default();
        let old = pair.source.clone();
        old.store(1, Relaxed);
        disconnected(&mut pair);
        let current = pair.source.clone();
        pair.info.settings.conversation_awareness = Some(true);
        current.store(1, Relaxed);
        let inner = Mutex::new(Inner::default());
        let addr = "02:00:00:00:0A:01";
        inner.lock().unwrap().devices.insert(addr.into(), pair);
        let wire = std::cell::RefCell::new(Vec::new());
        let seen = &wire;
        let record = move |_: &Dev| {
            Some(move |_: bool, msgs: &[Vec<u8>]| {
                seen.borrow_mut().extend_from_slice(msgs);
                true
            })
        };
        assert!(dispatch_microphone(&inner, addr, true, Some((&current, 1)), record));
        assert_eq!(wire.take(), [proto::start_microphone(), proto::set_on(Setting::Conversation, false)]);
        // Reusing an address and event number does not revive the old source.
        assert!(!dispatch_microphone(&inner, addr, false, Some((&old, 1)), record));
        current.store(3, Relaxed);
        assert!(!dispatch_microphone(&inner, addr, false, Some((&current, 2)), record));

        // The buds acknowledged the temporary change.
        inner.lock().unwrap().devices.get_mut(addr).unwrap().info.settings.conversation_awareness = Some(false);
        // The listener can resume before the channel accepts the Stop.
        // Nested dispatch is synchronous so the order is deterministic.
        assert!(dispatch_microphone(&inner, addr, false, Some((&current, 3)), |_| Some(|on: bool, msgs: &[Vec<u8>]| {
            assert!(inner.try_lock().is_ok(), "the Bluetooth write blocked the service");
            if !on {
                current.store(4, Relaxed);
                assert!(dispatch_microphone(&inner, addr, true, Some((&current, 4)), record));
            }
            wire.borrow_mut().extend_from_slice(msgs);
            true
        })));
        assert_eq!(wire.take(), [proto::stop_microphone(), proto::set_on(Setting::Conversation, true), proto::start_microphone(), proto::set_on(Setting::Conversation, false)]);

        // A failed send can finish after a new connection is recording.
        assert!(!dispatch_microphone(&inner, addr, false, None, |_| Some(|_: bool, _: &[Vec<u8>]| {
            {
                let mut state = inner.try_lock().unwrap();
                let d = state.devices.get_mut(addr).unwrap();
                disconnected(d);
                d.info.settings.conversation_awareness = Some(true);
            }
            assert!(dispatch_microphone(&inner, addr, true, None, record));
            false
        })));
        assert!(dispatch_microphone(&inner, addr, false, None, record));
        assert_eq!(wire.take(), [proto::start_microphone(), proto::set_on(Setting::Conversation, false), proto::stop_microphone(), proto::set_on(Setting::Conversation, true)]);

        // A failed start must not be mistaken for a running microphone.
        assert!(!dispatch_microphone(&inner, addr, true, None, |_| Some(|_: bool, _: &[Vec<u8>]| false)));
        assert!(dispatch_microphone(&inner, addr, true, None, record));
        assert_eq!(wire.take()[0], proto::start_microphone());
    }

    #[test]
    fn stopping_a_recording_keeps_an_explicit_conversation_choice() {
        let inner = Mutex::new(Inner::default());
        let addr = "02:00:00:00:0A:02";
        let mut pair = Dev::default();
        pair.info.settings.conversation_awareness = Some(true);
        inner.lock().unwrap().devices.insert(addr.into(), pair);
        let record = |on| {
            let wire = std::cell::RefCell::new(Vec::new());
            assert!(dispatch_microphone(&inner, addr, on, None, |_| Some(|_: bool, msgs: &[Vec<u8>]| {
                wire.borrow_mut().extend_from_slice(msgs);
                true
            })));
            wire.into_inner()
        };
        assert_eq!(record(true), [proto::start_microphone(), proto::set_on(Setting::Conversation, false)]);
        apply_locally(inner.lock().unwrap().devices.get_mut(addr).unwrap(), &Change::ConversationAwareness(false));
        assert_eq!(record(false), [proto::stop_microphone()]);

        // Stop has sent its temporary restore. Another recording queues
        // up and the person switches awareness off before Start runs.
        apply_locally(inner.lock().unwrap().devices.get_mut(addr).unwrap(), &Change::ConversationAwareness(true));
        assert_eq!(record(true), [proto::start_microphone(), proto::set_on(Setting::Conversation, false)]);
        let wire = std::cell::RefCell::new(Vec::new());
        assert!(dispatch_microphone(&inner, addr, false, None, |_| Some(|on: bool, msgs: &[Vec<u8>]| {
            wire.borrow_mut().extend_from_slice(msgs);
            if !on {
                assert!(record(true).is_empty());
                apply_locally(inner.try_lock().unwrap().devices.get_mut(addr).unwrap(), &Change::ConversationAwareness(false));
            }
            true
        })));
        assert_eq!(wire.into_inner(), [proto::stop_microphone(), proto::set_on(Setting::Conversation, true), proto::start_microphone()]);
        assert_eq!(record(false), [proto::stop_microphone()]);
    }

    #[test]
    fn a_reconnected_pair_does_not_resume_a_previous_connections_players() {
        let desk = Desk::default();
        desk.wear(1);
        {
            let mut inner = desk.inner.lock().unwrap();
            let d = inner.devices.get_mut("pair").unwrap();
            disconnected(d);
            d.info.connected = true;
            d.info.linked = true;
        }
        desk.wear(2);
        assert_eq!(*desk.actions.lock().unwrap(), ["pause music", "pause radio"]);
    }

    #[test]
    fn a_new_connection_does_not_publish_the_last_broadcast_as_a_live_charge() {
        let address = "02:00:00:00:A1:01";
        let charge = |percent| Some(Charge { percent, charging: false });
        let mut status = bt::Status {
            adapter: None,
            devices: vec![bt::Device {
                path: "/org/bluez/hci0/dev_02_00_00_00_A1_01".into(),
                address: address.into(),
                name: "Studio".into(),
                icon: "audio-headphones".into(),
                named: true,
                paired: true,
                connected: false,
                trusted: true,
                rssi: None,
                battery: None,
                modalias: Some("bluetooth:v004Cp2024d1D0A".into()),
            }],
        };
        let mut inner = Inner::default();
        inner.refresh_devices(&status);
        let d = &mut inner.devices.get_mut(address).unwrap().info;
        d.nearby = true;
        d.left = charge(17);
        d.case = charge(31);
        inner.refresh_devices(&status);
        assert_eq!(inner.state().devices[0].lowest(), Some(17));

        status.devices[0].connected = true;
        inner.refresh_devices(&status);
        assert!(inner.state().connected().unwrap().levels().is_empty());
        let d = &mut inner.devices.get_mut(address).unwrap().info;
        d.linked = true;
        d.right = charge(81);
        inner.refresh_devices(&status);
        assert_eq!(inner.state().connected().unwrap().lowest(), Some(81));

        // BlueZ can reconnect before the old channel's worker exits.
        status.devices[0].connected = false;
        assert!(inner.refresh_devices(&status).is_empty());
        status.devices[0].connected = true;
        assert_eq!(inner.refresh_devices(&status).len(), 1);
        assert!(inner.refresh_devices(&status).is_empty());
    }

    fn ago(s: u64) -> Option<Instant> {
        Instant::now().checked_sub(Duration::from_secs(s))
    }

    #[test]
    fn a_new_sound_device_gets_another_try_unless_the_person_chose_another() {
        use audio::{Device, Devices, Kind, Volume};
        let devices = |now: &str| {
            let rows = || {
                ["built-in", "airpods", "usb"]
                    .into_iter()
                    .map(|name| Device {
                        name: name.into(),
                        description: name.into(),
                        is_default: now == name,
                        input_unavailable: false,
                        volume: Volume { muted: false, level: 1. },
                        channels: 2,
                        bluetooth: None,
                        private: false,
                    })
                    .collect()
            };
            Devices { inputs: rows(), outputs: rows(), ..Default::default() }
        };
        let original = "02:00:00:00:0A:01";
        let pair = |default, address: Option<&str>| {
            let mut d = devices(default);
            for rows in [&mut d.inputs, &mut d.outputs] {
                rows[1].bluetooth = address.map(|a| audio::Bluetooth { address: a.into(), ..Default::default() });
            }
            d
        };
        let before = pair("built-in", Some(original));
        let mut silent = pair("", Some(original));
        silent.no_output = true;
        let check = |kind, before: &Devices, next: &Devices, retry: bool, wanted: &str, expected: Option<&str>| {
            let mut live = if retry { before.clone() } else { next.clone() };
            let mut sent = 0;
            select_default(before, kind, wanted, |requested, name, current| {
                assert_eq!(requested, kind, "an automatic switch changed the wrong direction");
                if !current(&live) {
                    return Ok(false);
                }
                sent += 1;
                if retry && sent == 1 {
                    live = next.clone();
                    return Err("the new device isn't ready");
                }
                live = devices(name);
                Ok(true)
            })
            .unwrap();
            assert_eq!(live.default_device(kind).map(|d| d.name.as_str()), expected);
            assert_eq!(sent, usize::from(retry) + usize::from(expected == Some(wanted)));
        };
        for retry in [false, true] {
            for kind in [Kind::Input, Kind::Output] {
                check(kind, &before, &pair("built-in", Some("02:00:00:00:0a:01")), retry, "airpods", Some("airpods"));
                check(kind, &before, &pair("usb", Some(original)), retry, "airpods", Some("usb"));
                for other in [None, Some(""), Some("02:00:00:00:0A:02")] {
                    check(kind, &before, &pair("built-in", other), retry, "airpods", Some("built-in"));
                    check(kind, &pair("airpods", Some(original)), &pair("airpods", other), retry, "built-in", Some("airpods"));
                }
            }
            check(Kind::Output, &before, &silent, retry, "airpods", None);
            let monitors = pair("airpods", Some(original));
            check(Kind::Input, &monitors, &monitors, retry, "built-in", Some("built-in"));
        }
        check(Kind::Output, &silent, &silent, false, "airpods", None);
        check(Kind::Input, &silent, &silent, false, "airpods", Some("airpods"));
    }

    /// Where to record from, chosen while a pair is connected, is made
    /// so at once: their own microphone's source, their headset's input,
    /// or back to the computer's (the one last in use), and nothing where
    /// it's that already or there is none of the kind.
    #[test]
    fn the_microphone_chosen_is_the_input() {
        use MicrophoneChoice::{AirPods, AirPodsHeadset, Computer};
        let pairs = [("bluez_input.AA", "olo_airpods_mic.AA")];
        let inputs = |in_use: &str| -> Vec<(&'static str, bool, bool)> {
            [("alsa_input.built-in", false), ("alsa_input.usb", false), ("bluez_input.AA", true), ("olo_airpods_mic.AA", false)].into_iter().map(|(n, bt)| (n, n == in_use, bt)).collect()
        };
        let built_in = inputs("alsa_input.built-in");
        assert_eq!(input_for(AirPodsHeadset, &pairs, &built_in, None).as_deref(), Some("bluez_input.AA"));
        assert_eq!(input_for(AirPods, &pairs, &built_in, None).as_deref(), Some("olo_airpods_mic.AA"));
        assert_eq!(input_for(Computer, &pairs, &built_in, None), None, "the computer's already");
        assert_eq!(input_for(Computer, &pairs, &inputs("alsa_input.usb"), Some("alsa_input.built-in")), None, "whichever of the computer's the person chose");
        // From theirs back to the computer's: the one last in use, else any of its own.
        let headset = inputs("bluez_input.AA");
        assert_eq!(input_for(AirPodsHeadset, &pairs, &headset, None), None, "theirs already");
        assert_eq!(input_for(AirPods, &pairs, &headset, None).as_deref(), Some("olo_airpods_mic.AA"));
        assert_eq!(input_for(Computer, &pairs, &headset, Some("alsa_input.usb")).as_deref(), Some("alsa_input.usb"));
        assert_eq!(input_for(Computer, &pairs, &headset, Some("gone")).as_deref(), Some("alsa_input.built-in"));
        // A pair with no microphone of its own streaming yet, or none connected: nothing to choose.
        assert_eq!(input_for(AirPods, &[("bluez_input.AA", "")], &built_in, None), None);
        assert_eq!(input_for(AirPodsHeadset, &[], &built_in, None), None);
        assert_eq!(input_for(AirPodsHeadset, &[("bluez_input.BB", "")], &built_in, None), None, "its input isn't there");
    }

    #[test]
    fn taken_by_another_device_they_are_left_alone_until_free_a_minute() {
        let mut d = Dev::default();
        // Never lost: Olo may.
        assert!(may_take(&mut d));
        // Taken by the phone (lost here), still connected there: not again.
        d.lost_at = ago(5);
        d.free_since = None;
        assert!(!may_take(&mut d));
        // Free (connected to nothing) for 30 s: still not.
        d.free_since = ago(30);
        assert!(!may_take(&mut d));
        // Free for a minute: yes, and the loss is forgotten.
        d.free_since = ago(61);
        assert!(may_take(&mut d));
        assert!(d.lost_at.is_none());
    }

    #[test]
    fn one_try_at_a_time() {
        let mut d = Dev { tried_at: ago(3), ..Dev::default() };
        assert!(!may_take(&mut d));
        d.tried_at = ago(16);
        assert!(may_take(&mut d));
    }
}

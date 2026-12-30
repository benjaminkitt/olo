//! `phone-standin [--address ADDRESS] [--android] [--unpaired]`: a
//! stand-in for BlueZ with one phone paired (`org.bluez` on the bus at
//! ADDRESS; default the session bus), for headless sessions and tests, so
//! nothing touches Bluetooth, a phone or anyone's messages. It answers
//! what Olo's phone link asks of BlueZ (`olo_system::phone::link`: the
//! devices there are, profiles registered, a profile's channel opened)
//! and behind each channel is a stand-in phone
//! (`olo_system::phone::standin`) that speaks the profiles: an iPhone
//! with made-up people in it, or with `--android` a phone with an
//! Android's habits. Point Olo at it with `OLO_PHONE_BLUEZ=ADDRESS`.
//!
//! What a test makes happen, it tells the running stand-in:
//! `phone-standin [--address ADDRESS] --tell receive NAME ADDRESS TEXT…`
//! (a message arrives now, and the phone tells whoever asked to be told),
//! `--tell set messages|contacts|connected|paired yes|no` (the phone's
//! own switches; in reach or not; paired or not; `in-reach`: not
//! connected, but a connecting asked for reaches it; `stuck`: BlueZ busy
//! with it for good, `--tell unstuck` how many times it was let go of),
//! `--tell sent` (prints
//! what was sent through it, a line each).
//! `--tell set hold-page yes` defers the next message connection until
//! `--tell set hold-page no` or a 15-second timeout. While it waits,
//! `--tell set nearby yes` announces another device.

use std::{
    collections::HashMap,
    os::fd::{FromRawFd as _, OwnedFd},
    sync::{Arc, Mutex, mpsc},
};

use olo_system::phone::{
    ancs,
    link::{Closer, Stream},
    map, pbap,
    standin::Phone,
};
use zvariant::{OwnedObjectPath, OwnedValue, Value};

const NAME: &str = "org.bluez";
const ADAPTER: &str = "/org/bluez/hci0";
const DEVICE: &str = "/org/bluez/hci0/dev_02_00_00_00_F0_01";
const STANDIN: &str = "org.olo.PhoneStandin";
/// Its services over low energy, as BlueZ numbers a device's: Device
/// Information with its model number, and Apple's notification service
/// with its three characteristics.
const INFORMATION: &str = "/org/bluez/hci0/dev_02_00_00_00_F0_01/service0010";
const MODEL: &str = "/org/bluez/hci0/dev_02_00_00_00_F0_01/service0010/char0011";
const NOTIFICATIONS: &str = "/org/bluez/hci0/dev_02_00_00_00_F0_01/service0040";
const SOURCE: &str = "/org/bluez/hci0/dev_02_00_00_00_F0_01/service0040/char0041";
const CONTROL_POINT: &str = "/org/bluez/hci0/dev_02_00_00_00_F0_01/service0040/char0044";
const DATA: &str = "/org/bluez/hci0/dev_02_00_00_00_F0_01/service0040/char0047";
/// The sound server's telephony service, which the stand-in is too: a
/// gateway for the phone while its hands-free side is connected, its
/// calls under it.
const TELEPHONY: &str = "org.pipewire.Telephony";
const TELEPHONY_ROOT: &str = "/org/pipewire/Telephony";
const GATEWAY: &str = "/org/pipewire/Telephony/ag0";
/// How much of an answer goes in a packet (the least a link carries: an
/// answer of any length comes in pieces).
const PACKET: usize = 20;
/// The phone's music player, where BlueZ puts a connected phone's.
const PLAYER: &str = "/org/bluez/hci0/dev_02_00_00_00_F0_01/avrcp/player0";

#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.bluez.Error")]
enum Error {
    #[zbus(error)]
    ZBus(zbus::Error),
    NotAvailable(String),
    AlreadyExists(String),
    InvalidArguments(String),
    AuthenticationRejected(String),
    InProgress(String),
    Failed(String),
}

enum Job {
    /// Which of its services show changed (the low-energy link, or
    /// `classic-gatt`).
    Shown,
    /// Open a channel of `uuid` to whoever registered that profile.
    Open(String),
    /// Tell whoever asked that message `handle` came in `folder`.
    Tell(String, String),
    /// Say that the device's properties changed.
    Changed,
    /// Announce an unrelated device during discovery.
    Nearby,
    /// Pair: the agent is asked whether the code matches; yes pairs.
    /// Told how it went, when someone waits (a `Connect` to the phone
    /// unpaired, which it pairs from its side).
    Pair(Option<async_channel::Sender<bool>>),
    /// An advertisement was registered (who, their object): read what
    /// it solicits.
    Advert(String, String),
    /// The phone closes every channel it has open, and stays connected
    /// (its owner turned a switch off; it had enough).
    HangUp,
    /// What the phone plays changed: said, as BlueZ says it.
    Music,
    /// The low-energy link comes (its services appear) or goes.
    LowEnergy(bool),
    /// A packet for the Notification Source, or the Data Source (an
    /// answer, cut into packets).
    Source(Vec<u8>),
    Answer(Vec<u8>),
    /// The Notification Source was subscribed to: what's on the phone
    /// already is told of, as there before.
    Subscribed,
    /// The phone's hands-free side connects (its gateway appears in the
    /// telephony service, with a call ringing if one is) or lets go.
    HandsFree(bool),
    /// A call's object comes, changes state, or goes.
    CallCame(u32),
    CallChanged(u32),
    CallWent(u32),
}

/// A call on the stand-in phone.
#[derive(Clone)]
struct OnCall {
    n: u32,
    number: String,
    name: String,
    /// As the telephony service says it: incoming, dialing, active.
    state: &'static str,
    /// Its notification on the phone while it rings.
    uid: Option<u32>,
}

/// A notification on the stand-in phone.
#[derive(Clone)]
struct OnPhone {
    told: ancs::Told,
    says: ancs::Notification,
}

/// What the stand-in phone plays.
#[derive(Clone, Default)]
struct Playing {
    playing: bool,
    title: String,
    artist: String,
}

struct World {
    phone: Phone,
    /// Profiles registered: uuid → (who, their object).
    profiles: HashMap<String, (String, String)>,
    paired: bool,
    connected: bool,
    android: bool,
    discovering: bool,
    /// The pairing agent registered: (who, their object).
    agent: Option<(String, String)>,
    /// How many times it has paired (one pairing, one entry on the
    /// phone: `--tell pairings`).
    pairings: u32,
    /// The profile whose phone-book client record is published (an
    /// iPhone offers Sync Contacts only to a computer that has one).
    pce_record: Option<String>,
    /// BlueZ takes the phone's messages for connected already (`--tell
    /// set stale yes`): asked to connect them, it says yes and opens
    /// nothing, until it's told to let go (`DisconnectProfile`).
    stale: bool,
    /// The phone is asleep (`--tell set asleep yes`): it takes a channel
    /// to its messages and answers nothing on it until it wakes (Ben's
    /// iPhone at night: nothing for 30 s and more, 71 times of 78).
    asleep: bool,
    /// Its characteristics show over the classic link, its low-energy
    /// one down (`--tell set classic-gatt yes`), as BlueZ shows an
    /// iPhone's: subscribed to there, the socket is closed at once.
    classic_gatt: bool,
    /// It doesn't tell of the messages that come (`--tell set quiet
    /// yes`): they're in its inbox, for whoever looks.
    quiet: bool,
    /// Subscribed to over low energy too, its characteristics close at
    /// once (`--tell set deaf yes`: a phone that won't tell this
    /// computer, a BlueZ that doesn't say which link is up).
    deaf: bool,
    /// How many times its messages were asked for (`ConnectProfile`),
    /// and its characteristics subscribed to (`--tell asked`,
    /// `acquired`).
    asked: u32,
    acquired: u32,
    /// An unanswered ConnectProfile call. The control bus releases it
    /// with `--tell set hold-page no`.
    hold_page: bool,
    page: Option<async_channel::Sender<()>>,
    /// An advertisement soliciting Apple's notification service is
    /// broadcast: an iPhone shows its switches for the computer only
    /// while one is.
    soliciting: bool,
    /// Who registered the advertisement.
    advertiser: Option<String>,
    /// Its owner allowed its notifications to this computer (`--tell set
    /// notifications`), the low-energy link is up, the phone's ends of
    /// the two notified characteristics once subscribed to, the
    /// notifications on it, the apps' names, and the actions done.
    notifications_allowed: bool,
    low_energy: bool,
    source: Option<std::fs::File>,
    data: Option<std::fs::File>,
    on_phone: Vec<OnPhone>,
    next_uid: u32,
    apps: HashMap<String, String>,
    acted: Vec<String>,
    /// Not connected, but in reach (`--tell set in-reach yes`): asked
    /// to connect one of its profiles, BlueZ pages it and it connects, as
    /// a real phone back in the room that doesn't connect by itself.
    in_reach: bool,
    /// BlueZ stuck connecting it (`--tell set stuck yes`,
    /// `--tell set stuck-failed yes`, `--tell set stuck-cycles N`): every
    /// connecting asked for is refused `"br-connection-busy"` until
    /// `Disconnect` clears each cycle, which `unstuck` counts.
    stuck_left: u32,
    stuck_failed: bool,
    unstuck: u32,
    /// Its hands-free side is connected (or won't be), and its calls.
    hands_free: bool,
    refuses_hands_free: bool,
    calls: Vec<OnCall>,
    next_call: u32,
    /// What it's playing (`--tell music`; none: it has no player), and
    /// what its remote control was pressed (`--tell pressed`).
    music: Option<Playing>,
    pressed: Vec<String>,
    jobs: mpsc::Sender<Job>,
}

type Shared = Arc<Mutex<World>>;

struct Manager(Shared);

#[zbus::interface(name = "org.bluez.ProfileManager1")]
impl Manager {
    /// As BlueZ: kept by the phone's service it connects to (the phone
    /// book's client connects to its server); the client's service record
    /// published unless it's registered as a client only.
    fn register_profile(&self, profile: OwnedObjectPath, uuid: String, options: HashMap<String, OwnedValue>, #[zbus(header)] header: zbus::message::Header<'_>) -> Result<(), Error> {
        let who = header.sender().map(|s| s.to_string()).unwrap_or_default();
        let mut w = self.0.lock().expect("world");
        let uuid = uuid.to_ascii_lowercase();
        let remote = if uuid == pbap::PCE_UUID { pbap::PSE_UUID.to_owned() } else { uuid.clone() };
        if w.profiles.contains_key(&remote) {
            return Err(Error::AlreadyExists("UUID already registered".into()));
        }
        let role = options.get("Role").and_then(|v| <&str>::try_from(v).ok().map(str::to_owned));
        if uuid == pbap::PCE_UUID && role.as_deref() != Some("client") {
            w.pce_record = Some(profile.as_str().to_owned());
        }
        w.profiles.insert(remote, (who, profile.as_str().to_owned()));
        Ok(())
    }

    fn unregister_profile(&self, profile: OwnedObjectPath) {
        let mut w = self.0.lock().expect("world");
        w.profiles.retain(|_, (_, path)| path != profile.as_str());
        if w.pce_record.as_deref() == Some(profile.as_str()) {
            w.pce_record = None;
        }
    }
}

struct Adverts(Shared);

#[zbus::interface(name = "org.bluez.LEAdvertisingManager1")]
impl Adverts {
    fn register_advertisement(&self, advert: OwnedObjectPath, _options: HashMap<String, OwnedValue>, #[zbus(header)] header: zbus::message::Header<'_>) {
        let who = header.sender().map(|s| s.to_string()).unwrap_or_default();
        // (Read once this has answered: asking from in here would wait
        // on the thread that hears the answer.)
        let mut w = self.0.lock().expect("world");
        w.advertiser = Some(who.clone());
        let _ = w.jobs.send(Job::Advert(who, advert.as_str().to_owned()));
    }

    fn unregister_advertisement(&self, _advert: OwnedObjectPath) {
        self.0.lock().expect("world").soliciting = false;
    }
}

struct Agents(Shared);

#[zbus::interface(name = "org.bluez.AgentManager1")]
impl Agents {
    fn register_agent(&self, agent: OwnedObjectPath, _capability: String, #[zbus(header)] header: zbus::message::Header<'_>) {
        let who = header.sender().map(|s| s.to_string()).unwrap_or_default();
        self.0.lock().expect("world").agent = Some((who, agent.as_str().to_owned()));
    }

    fn unregister_agent(&self, _agent: OwnedObjectPath) {
        self.0.lock().expect("world").agent = None;
    }

    fn request_default_agent(&self, _agent: OwnedObjectPath) {}
}

struct Adapter(Shared);

#[zbus::interface(name = "org.bluez.Adapter1")]
impl Adapter {
    #[zbus(property)]
    fn address(&self) -> String {
        "02:00:00:00:00:01".into()
    }
    #[zbus(property)]
    fn powered(&self) -> bool {
        true
    }
    #[zbus(property)]
    fn power_state(&self) -> String {
        "on".into()
    }
    #[zbus(property)]
    fn discoverable(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn discovering(&self) -> bool {
        self.0.lock().expect("world").discovering
    }
    #[zbus(property)]
    fn alias(&self) -> String {
        "studio-laptop".into()
    }
    /// A laptop's (Computer, Laptop), as BlueZ's default is.
    #[zbus(property)]
    fn class(&self) -> u32 {
        0x6c010c
    }

    fn start_discovery(&self) {
        self.0.lock().expect("world").discovering = true;
    }

    fn stop_discovery(&self) {
        self.0.lock().expect("world").discovering = false;
    }
}

struct Device(Shared);

#[zbus::interface(name = "org.bluez.Device1")]
impl Device {
    #[zbus(property)]
    fn address(&self) -> String {
        "02:00:00:00:F0:01".into()
    }
    #[zbus(property)]
    fn name(&self) -> String {
        if self.0.lock().expect("world").android { "Pixel 11".into() } else { "Mira’s iPhone".into() }
    }
    #[zbus(property)]
    fn alias(&self) -> String {
        self.name()
    }
    #[zbus(property)]
    fn icon(&self) -> String {
        "phone".into()
    }
    #[zbus(property)]
    fn modalias(&self) -> String {
        if self.0.lock().expect("world").android { "bluetooth:v00E0p1200d1436".into() } else { "bluetooth:v004Cp7A1Ad1A40".into() }
    }
    #[zbus(property)]
    fn paired(&self) -> bool {
        self.0.lock().expect("world").paired
    }
    #[zbus(property)]
    fn trusted(&self) -> bool {
        self.0.lock().expect("world").paired
    }
    #[zbus(property)]
    fn set_trusted(&self, _trusted: bool) {}
    #[zbus(property)]
    fn connected(&self) -> bool {
        self.0.lock().expect("world").connected
    }
    #[zbus(property, name = "UUIDs")]
    fn uuids(&self) -> Vec<String> {
        vec![map::MAS_UUID.into(), pbap::PSE_UUID.into(), "0000110a-0000-1000-8000-00805f9b34fb".into()]
    }

    async fn connect_profile(&self, uuid: String) -> Result<(), Error> {
        let uuid = uuid.to_ascii_lowercase();
        if uuid == map::MAS_UUID {
            let page = {
                let mut w = self.0.lock().expect("world");
                w.asked += 1;
                std::mem::take(&mut w.hold_page).then(|| {
                    let (tx, rx) = async_channel::bounded(1);
                    w.page = Some(tx);
                    rx
                })
            };
            if let Some(page) = page {
                let timeout = async {
                    async_io::Timer::after(std::time::Duration::from_secs(15)).await;
                    false
                };
                if !futures_lite::future::or(async { page.recv().await.is_ok() }, timeout).await {
                    return Err(Error::NotAvailable("br-connection-page-timeout".into()));
                }
            }
        }
        let mut w = self.0.lock().expect("world");
        // (BlueZ's first look: anything pending with the device, and it's
        // busy.)
        if w.stuck_left > 0 {
            return Err(if w.stuck_failed { Error::Failed("br-connection-busy".into()) } else { Error::InProgress("br-connection-busy".into()) });
        }
        // Paged, in reach: connected.
        if w.paired && !w.connected && w.in_reach {
            w.connected = true;
            let _ = w.jobs.send(Job::Changed);
        }
        if !w.paired || !w.connected {
            return Err(Error::NotAvailable("br-connection-page-timeout".into()));
        }
        // (Its hands-free side: the sound server's to speak, there in
        // its telephony service once connected. `--tell set refuses
        // hands-free`: a phone that won't.)
        if uuid == "0000111f-0000-1000-8000-00805f9b34fb" {
            if w.refuses_hands_free {
                return Err(Error::NotAvailable("br-connection-refused".into()));
            }
            let _ = w.jobs.send(Job::HandsFree(true));
            return Ok(());
        }
        if !w.profiles.contains_key(&uuid) {
            return Err(Error::InvalidArguments("no such profile registered".into()));
        }
        // (As BlueZ with a profile it takes for connected: yes, and
        // nothing opened.)
        if w.stale && uuid == map::MAS_UUID {
            return Ok(());
        }
        let _ = w.jobs.send(Job::Open(uuid));
        Ok(())
    }

    fn disconnect_profile(&self, uuid: String) -> Result<(), Error> {
        let mut w = self.0.lock().expect("world");
        if uuid.eq_ignore_ascii_case(map::MAS_UUID) && w.stale {
            w.stale = false;
            return Ok(());
        }
        if uuid.eq_ignore_ascii_case("0000111f-0000-1000-8000-00805f9b34fb") && w.hands_free {
            let _ = w.jobs.send(Job::HandsFree(false));
            return Ok(());
        }
        Err(Error::NotAvailable("not connected".into()))
    }

    /// Pairing: answered once the agent has (the code confirmed).
    fn pair(&self) -> Result<(), Error> {
        let w = self.0.lock().expect("world");
        if w.agent.is_none() {
            return Err(Error::NotAvailable("no agent".into()));
        }
        let _ = w.jobs.send(Job::Pair(None));
        Ok(())
    }

    fn cancel_pairing(&self) {}

    /// Connected to unpaired, a phone refuses without security and
    /// starts pairing itself (the agent asked to confirm the code): the
    /// connection is answered once that's done, as BlueZ's is.
    async fn connect(&self) -> Result<(), Error> {
        let waited = {
            let mut w = self.0.lock().expect("world");
            if w.stuck_left > 0 {
                return Err(if w.stuck_failed { Error::Failed("br-connection-busy".into()) } else { Error::InProgress("br-connection-busy".into()) });
            }
            if w.paired {
                w.connected = true;
                let _ = w.jobs.send(Job::Changed);
                return Ok(());
            }
            if w.agent.is_none() {
                return Err(Error::NotAvailable("no agent".into()));
            }
            let (tx, rx) = async_channel::bounded(1);
            let _ = w.jobs.send(Job::Pair(Some(tx)));
            rx
        };
        match waited.recv().await {
            Ok(true) => Ok(()),
            _ => Err(Error::AuthenticationRejected("the code was said not to match".into())),
        }
    }

    fn disconnect(&self) {
        let mut w = self.0.lock().expect("world");
        // Device1.Disconnect drops a wedged ACL or stranded pending request
        // whether BlueZ reported Connected=true or Connected=false.
        if w.stuck_left > 0 {
            w.stuck_left -= 1;
            w.unstuck += 1;
        }
        w.connected = false;
        let _ = w.jobs.send(Job::Changed);
    }
}

/// What a test tells the stand-in to play.
/// The phone as a player this computer is the remote control of, as
/// BlueZ shows a connected phone's (AVRCP).
struct Control(Shared);

#[zbus::interface(name = "org.bluez.MediaControl1")]
impl Control {
    #[zbus(property)]
    fn connected(&self) -> bool {
        let w = self.0.lock().expect("world");
        w.connected && w.music.is_some()
    }

    #[zbus(property)]
    fn player(&self) -> zbus::fdo::Result<OwnedObjectPath> {
        let w = self.0.lock().expect("world");
        if !w.connected || w.music.is_none() {
            return Err(zbus::fdo::Error::UnknownProperty("no player".into()));
        }
        Ok(zvariant::ObjectPath::try_from(PLAYER).expect("a path").into())
    }
}

struct Player(Shared);

impl Player {
    /// A press of the remote control: kept, and done as a phone does it.
    fn press(&self, what: &str) {
        let mut w = self.0.lock().expect("world");
        w.pressed.push(what.to_owned());
        if let Some(m) = &mut w.music {
            match what {
                "play" => m.playing = true,
                "pause" => m.playing = false,
                "next" => m.title = format!("After {}", m.title),
                _ => m.title = format!("Before {}", m.title),
            }
        }
        let _ = w.jobs.send(Job::Music);
    }
}

#[zbus::interface(name = "org.bluez.MediaPlayer1")]
impl Player {
    #[zbus(property)]
    fn status(&self) -> String {
        match &self.0.lock().expect("world").music {
            Some(m) if m.playing => "playing".into(),
            Some(_) => "paused".into(),
            None => "stopped".into(),
        }
    }

    #[zbus(property)]
    fn track(&self) -> HashMap<String, OwnedValue> {
        track(self.0.lock().expect("world").music.as_ref())
    }

    /// (Moves all the while on a real phone: never what's followed.)
    #[zbus(property)]
    fn position(&self) -> u32 {
        41_000
    }

    fn play(&self) {
        self.press("play");
    }

    fn pause(&self) {
        self.press("pause");
    }

    fn next(&self) {
        self.press("next");
    }

    fn previous(&self) {
        self.press("previous");
    }
}

/// A track as BlueZ gives it.
fn track(music: Option<&Playing>) -> HashMap<String, OwnedValue> {
    let mut t = HashMap::new();
    if let Some(m) = music {
        let text = |s: &str| OwnedValue::try_from(Value::from(s)).expect("a string");
        t.insert("Title".to_owned(), text(&m.title));
        if !m.artist.is_empty() {
            t.insert("Artist".to_owned(), text(&m.artist));
        }
        t.insert("Duration".to_owned(), OwnedValue::from(545_000u32));
    }
    t
}

/// The phone in the telephony service while its hands-free side is
/// connected.
struct Gateway(Shared);

#[zbus::interface(name = "org.pipewire.Telephony.AudioGateway1")]
impl Gateway {
    #[zbus(property)]
    fn address(&self) -> String {
        "02:00:00:00:F0:01".into()
    }

    fn dial(&self, number: &str) -> Result<(), Error> {
        let mut w = self.0.lock().expect("world");
        if !w.calls.is_empty() {
            return Err(Error::NotAvailable("a call is on".into()));
        }
        w.next_call += 1;
        let n = w.next_call;
        w.calls.push(OnCall { n, number: number.to_owned(), name: String::new(), state: "dialing", uid: None });
        w.acted.push(format!("dialed {number}"));
        let _ = w.jobs.send(Job::CallCame(n));
        Ok(())
    }

    fn hangup_all(&self) {
        let mut w = self.0.lock().expect("world");
        for call in std::mem::take(&mut w.calls) {
            let _ = w.jobs.send(Job::CallWent(call.n));
        }
    }
}

/// One of its calls there.
struct CallObject {
    world: Shared,
    n: u32,
}

impl CallObject {
    fn with<T>(&self, read: impl FnOnce(&OnCall) -> T) -> Option<T> {
        self.world.lock().expect("world").calls.iter().find(|c| c.n == self.n).map(read)
    }
}

/// The notification of a call that rings no more goes from the phone.
fn rung(w: &mut World, uid: Option<u32>) {
    if let Some(at) = uid.and_then(|uid| w.on_phone.iter().position(|n| n.told.uid == uid)) {
        let n = w.on_phone.remove(at);
        let _ = w.jobs.send(Job::Source(ancs::told_bytes(&ancs::Told { event: ancs::Event::Removed, ..n.told }, 0)));
    }
}

#[zbus::interface(name = "org.pipewire.Telephony.Call1")]
impl CallObject {
    #[zbus(property)]
    fn state(&self) -> String {
        self.with(|c| c.state.to_owned()).unwrap_or_else(|| "disconnected".into())
    }

    #[zbus(property)]
    fn line_identification(&self) -> String {
        self.with(|c| c.number.clone()).unwrap_or_default()
    }

    #[zbus(property)]
    fn name(&self) -> String {
        self.with(|c| c.name.clone()).unwrap_or_default()
    }

    /// Answered from the computer: the call is on, its sound there.
    fn answer(&self) -> Result<(), Error> {
        let mut w = self.world.lock().expect("world");
        let Some(call) = w.calls.iter_mut().find(|c| c.n == self.n && c.state == "incoming") else { return Err(Error::NotAvailable("not ringing".into())) };
        call.state = "active";
        let (uid, who) = (call.uid.take(), if call.name.is_empty() { call.number.clone() } else { call.name.clone() });
        w.acted.push(format!("answered here {who}"));
        rung(&mut w, uid);
        let _ = w.jobs.send(Job::CallChanged(self.n));
        Ok(())
    }

    fn hangup(&self) -> Result<(), Error> {
        let mut w = self.world.lock().expect("world");
        let Some(at) = w.calls.iter().position(|c| c.n == self.n) else { return Err(Error::NotAvailable("no such call".into())) };
        let call = w.calls.remove(at);
        w.acted.push(format!("hung up {}", if call.name.is_empty() { call.number.clone() } else { call.name.clone() }));
        rung(&mut w, call.uid);
        let _ = w.jobs.send(Job::CallWent(self.n));
        Ok(())
    }
}

/// The phone over low energy, as BlueZ shows the link (asked to connect
/// it: it comes if the phone's owner allowed its notifications here).
struct LowEnergy(Shared);

#[zbus::interface(name = "org.bluez.Bearer.LE1")]
impl LowEnergy {
    fn connect(&self) -> Result<(), Error> {
        let w = self.0.lock().expect("world");
        if !w.paired || !w.connected || w.android || !w.notifications_allowed {
            return Err(Error::NotAvailable("le-connection-abort-by-local".into()));
        }
        let _ = w.jobs.send(Job::LowEnergy(true));
        Ok(())
    }

    #[zbus(property)]
    fn connected(&self) -> bool {
        self.0.lock().expect("world").low_energy
    }
}

/// A service of the phone's, as BlueZ shows one.
struct Service(&'static str);

#[zbus::interface(name = "org.bluez.GattService1")]
impl Service {
    #[zbus(property, name = "UUID")]
    fn uuid(&self) -> String {
        self.0.to_owned()
    }

    #[zbus(property)]
    fn primary(&self) -> bool {
        true
    }
}

/// One of its characteristics.
struct Characteristic {
    world: Shared,
    uuid: &'static str,
}

#[zbus::interface(name = "org.bluez.GattCharacteristic1")]
impl Characteristic {
    #[zbus(property, name = "UUID")]
    fn uuid(&self) -> String {
        self.uuid.to_owned()
    }

    fn read_value(&self, _options: HashMap<String, OwnedValue>) -> Result<Vec<u8>, Error> {
        match self.uuid {
            "00002a24-0000-1000-8000-00805f9b34fb" => Ok(b"iPhone17,3".to_vec()),
            _ => Err(Error::NotAvailable("not to be read".into())),
        }
    }

    /// Subscribed to, as a socket: a packet each notification.
    fn acquire_notify(&self, _options: HashMap<String, OwnedValue>) -> Result<(zvariant::OwnedFd, u16), Error> {
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: two descriptors of ours, owned from here on.
        let (ours, theirs) = unsafe {
            if libc::socketpair(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0, fds.as_mut_ptr()) != 0 {
                return Err(Error::NotAvailable("no socket".into()));
            }
            (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1]))
        };
        let mut w = self.world.lock().expect("world");
        w.acquired += 1;
        // (Over the classic link: taken, and closed at once.)
        if !w.low_energy || w.deaf {
            drop(ours);
            return Ok((theirs.into(), (PACKET + 3) as u16));
        }
        match self.uuid {
            ancs::NOTIFICATION_SOURCE => {
                w.source = Some(ours.into());
                let _ = w.jobs.send(Job::Subscribed);
            }
            ancs::DATA_SOURCE => w.data = Some(ours.into()),
            _ => return Err(Error::NotAvailable("not notified".into())),
        }
        Ok((theirs.into(), (PACKET + 3) as u16))
    }

    /// The Control Point: a question answered on the Data Source, an
    /// action done; anything else refused, as a phone refuses it.
    fn write_value(&self, value: Vec<u8>, _options: HashMap<String, OwnedValue>) -> Result<(), Error> {
        if self.uuid != ancs::CONTROL_POINT {
            return Err(Error::NotAvailable("not to be written".into()));
        }
        let mut w = self.world.lock().expect("world");
        match ancs::command(&value) {
            Some(ancs::Command::GetNotification(uid)) => {
                let Some(n) = w.on_phone.iter().find(|n| n.told.uid == uid) else { return Err(Error::InvalidArguments("0xa2: no such notification".into())) };
                let _ = w.jobs.send(Job::Answer(ancs::answer_bytes(&ancs::Answer::Notification(n.says.clone()))));
            }
            Some(ancs::Command::GetApp(id)) => {
                let name = w.apps.get(&id).cloned().unwrap_or_default();
                let _ = w.jobs.send(Job::Answer(ancs::answer_bytes(&ancs::Answer::App(id, name))));
            }
            Some(ancs::Command::Act { uid, positive }) => {
                let Some(at) = w.on_phone.iter().position(|n| n.told.uid == uid) else { return Err(Error::InvalidArguments("0xa2: no such notification".into())) };
                let n = w.on_phone.remove(at);
                w.acted.push(format!("{} {}", if positive { "positive" } else { "negative" }, n.says.title));
                // (A call's: answered on the phone itself, or declined.)
                if let Some(at) = w.calls.iter().position(|c| c.uid == Some(uid)) {
                    if positive {
                        w.calls[at].state = "active";
                        w.calls[at].uid = None;
                        let _ = w.jobs.send(Job::CallChanged(w.calls[at].n));
                    } else {
                        let call = w.calls.remove(at);
                        let _ = w.jobs.send(Job::CallWent(call.n));
                    }
                }
                // (Answered, declined or cleared: it goes from the phone.)
                let _ = w.jobs.send(Job::Source(ancs::told_bytes(&ancs::Told { event: ancs::Event::Removed, ..n.told }, 0)));
            }
            None => return Err(Error::InvalidArguments("0xa1: not a command".into())),
        }
        Ok(())
    }
}

struct Told(Shared);

#[zbus::interface(name = "org.olo.PhoneStandin")]
impl Told {
    /// A notification comes on the phone (from app `app`, named `name`
    /// there): its number. `kind` "call" is an incoming call, with
    /// Answer and Decline; "silent" one delivered quietly; anything else
    /// an ordinary one, with Clear.
    fn notify(&self, app: &str, name: &str, title: &str, message: &str, kind: &str) -> u32 {
        let mut w = self.0.lock().expect("world");
        w.next_uid += 1;
        let uid = w.next_uid;
        w.apps.insert(app.to_owned(), name.to_owned());
        let call = kind == "call";
        let told = ancs::Told {
            event: ancs::Event::Added,
            silent: kind == "silent",
            important: call,
            pre_existing: false,
            positive: call,
            negative: true,
            category: if call { ancs::Category::IncomingCall } else { ancs::Category::Other },
            uid,
        };
        let says = ancs::Notification {
            uid,
            app: app.to_owned(),
            title: title.to_owned(),
            subtitle: String::new(),
            message: message.to_owned(),
            positive: if call { "Answer".into() } else { String::new() },
            negative: if call { "Decline".into() } else { "Clear".into() },
        };
        w.on_phone.push(OnPhone { told, says });
        let _ = w.jobs.send(Job::Source(ancs::told_bytes(&told, 1)));
        uid
    }

    /// The phone rings: a call from `number` (`name` in its contacts).
    /// Its notification comes (an iPhone's, with Answer and Decline),
    /// and, with its hands-free side connected, the call in the
    /// telephony service. The notification's number.
    fn call(&self, number: &str, name: &str) -> u32 {
        let uid = self.notify("com.apple.mobilephone", "Phone", if name.is_empty() { number } else { name }, "Incoming Call", "call");
        let mut w = self.0.lock().expect("world");
        w.next_call += 1;
        let n = w.next_call;
        w.calls.push(OnCall { n, number: number.to_owned(), name: name.to_owned(), state: "incoming", uid: Some(uid) });
        if w.hands_free {
            let _ = w.jobs.send(Job::CallCame(n));
        }
        uid
    }

    /// The other end picks up a call made from here.
    fn picked_up(&self) {
        let mut w = self.0.lock().expect("world");
        let changed: Vec<u32> = w
            .calls
            .iter_mut()
            .filter(|c| c.state == "dialing")
            .map(|c| {
                c.state = "active";
                c.n
            })
            .collect();
        for n in changed {
            let _ = w.jobs.send(Job::CallChanged(n));
        }
    }

    /// The other end hangs up (or gives up ringing): the calls are over.
    fn hung_up(&self) {
        let mut w = self.0.lock().expect("world");
        for call in std::mem::take(&mut w.calls) {
            rung(&mut w, call.uid);
            let _ = w.jobs.send(Job::CallWent(call.n));
        }
    }

    /// The phone's owner dealt with notification `uid` there (read it,
    /// the caller gave up): it goes.
    fn unnotify(&self, uid: u32) {
        let mut w = self.0.lock().expect("world");
        if let Some(at) = w.on_phone.iter().position(|n| n.told.uid == uid) {
            let n = w.on_phone.remove(at);
            let _ = w.jobs.send(Job::Source(ancs::told_bytes(&ancs::Told { event: ancs::Event::Removed, ..n.told }, 0)));
        }
    }

    /// The actions done on its notifications from the computer, in
    /// order ("positive Mira Kovač").
    fn acted(&self) -> Vec<String> {
        self.0.lock().expect("world").acted.clone()
    }

    /// What the phone plays: `status` playing or paused, or none (it has
    /// no player).
    fn music(&self, status: &str, title: &str, artist: &str) -> Result<(), Error> {
        let mut w = self.0.lock().expect("world");
        w.music = match status {
            "playing" | "paused" => Some(Playing { playing: status == "playing", title: title.to_owned(), artist: artist.to_owned() }),
            "none" => None,
            _ => return Err(Error::InvalidArguments(format!("music is playing, paused or none, not {status}"))),
        };
        let _ = w.jobs.send(Job::Music);
        Ok(())
    }

    /// What its remote control was pressed, in order.
    fn pressed(&self) -> Vec<String> {
        self.0.lock().expect("world").pressed.clone()
    }

    fn receive(&self, name: &str, from: &str, text: &str) -> String {
        let w = self.0.lock().expect("world");
        let handle = w.phone.receive(name, from, text, &now());
        let _ = w.jobs.send(Job::Tell(handle.clone(), "TELECOM/MSG/INBOX".into()));
        handle
    }

    /// A reply sent directly on the phone (lands in `sent` and notifies MNS
    /// unless `quiet` is on).
    fn reply(&self, name: &str, to: &str, text: &str) -> String {
        let w = self.0.lock().expect("world");
        let handle = w.phone.send_on_phone(name, to, text, &now());
        let _ = w.jobs.send(Job::Tell(handle.clone(), "TELECOM/MSG/SENT".into()));
        handle
    }

    fn set(&self, key: &str, value: &str) -> Result<(), Error> {
        let on = value == "yes";
        let mut w = self.0.lock().expect("world");
        // An iPhone's switches for a computer are there to turn on only
        // while the computer advertises for them (BlueFerry's notes, iOS
        // 26); an Android phone asks as it pairs.
        if on && !w.android && !w.soliciting && matches!(key, "messages" | "contacts") {
            return Err(Error::NotAvailable("an iPhone shows this switch only while the computer advertises for it, and it isn't".into()));
        }
        if on && !w.android && key == "contacts" && w.pce_record.is_none() {
            return Err(Error::NotAvailable("an iPhone shows Sync Contacts only to a computer with a phone book client's service record, and this one has none".into()));
        }
        match key {
            "messages" => w.phone.0.lock().expect("phone").messages_allowed = on,
            "contacts" => w.phone.0.lock().expect("phone").contacts_allowed = on,
            "stale" => w.stale = on,
            "asleep" => w.asleep = on,
            "quiet" => w.quiet = on,
            "hold-page" => {
                w.hold_page = on;
                if !on && let Some(answer) = w.page.take() {
                    let _ = answer.try_send(());
                }
                return Ok(());
            }
            "nearby" => {
                if on {
                    let _ = w.jobs.send(Job::Nearby);
                }
                return Ok(());
            }
            "deaf" => w.deaf = on,
            "classic-gatt" => {
                w.classic_gatt = on;
                let _ = w.jobs.send(Job::Shown);
            }
            // Its owner allows its notifications to this computer (or no
            // longer): the phone connects over low energy to a computer
            // advertising for them, and lets go when they're taken back.
            "notifications" => {
                w.notifications_allowed = on;
                let come = on && w.soliciting && w.connected && !w.android;
                if come || !on {
                    let _ = w.jobs.send(Job::LowEnergy(come));
                }
            }
            // The low-energy link alone goes (out of its reach, the
            // phone asleep), or is asked back.
            // The phone connects its hands-free side by itself (as to a
            // car), or lets go.
            "hands-free" => {
                let _ = w.jobs.send(Job::HandsFree(on && w.connected));
            }
            "refuses-hands-free" => w.refuses_hands_free = on,
            "low-energy" => {
                let _ = w.jobs.send(Job::LowEnergy(on && w.notifications_allowed && w.connected && !w.android));
            }
            "connected" => w.connected = on,
            "paired" => w.paired = on,
            "in-reach" => w.in_reach = on,
            "stuck" => {
                w.stuck_left = u32::from(on);
                w.stuck_failed = false;
            }
            "stuck-failed" => {
                w.stuck_left = u32::from(on);
                w.stuck_failed = on;
            }
            "stuck-cycles" => {
                let n = value.parse::<u32>().map_err(|_| Error::InvalidArguments(format!("not a count: {value}")))?;
                w.stuck_left = n;
                w.stuck_failed = n > 0;
            }
            _ => return Err(Error::InvalidArguments(format!("nothing called {key}"))),
        }
        let _ = w.jobs.send(Job::Changed);
        Ok(())
    }

    /// Whether an advertisement soliciting Apple's notification service
    /// is registered.
    fn soliciting(&self) -> bool {
        self.0.lock().expect("world").soliciting
    }

    fn hang_up(&self) {
        let _ = self.0.lock().expect("world").jobs.send(Job::HangUp);
    }

    fn pairings(&self) -> u32 {
        self.0.lock().expect("world").pairings
    }

    /// How many times its messages were asked for, and how many times
    /// its characteristics were subscribed to.
    fn counts(&self) -> (u32, u32, u32) {
        let w = self.0.lock().expect("world");
        (w.asked, w.acquired, w.unstuck)
    }

    fn sent(&self) -> Vec<String> {
        let w = self.0.lock().expect("world");
        w.phone.0.lock().expect("phone").sent.iter().map(|(to, text)| format!("{}: {}", to.join(", "), text.replace('\n', " / "))).collect()
    }
}

/// Now, as a listing says it (UTC, with its Z).
fn now() -> String {
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    let (days, secs) = (t.div_euclid(86_400), t.rem_euclid(86_400));
    let z = days + 719_468;
    let (era, doe) = (z.div_euclid(146_097), z.rem_euclid(146_097));
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (d, m) = (doy - (153 * mp + 2) / 5 + 1, if mp < 10 { mp + 3 } else { mp - 9 });
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}{m:02}{d:02}T{:02}{:02}{:02}Z", secs / 3600, secs % 3600 / 60, secs % 60)
}

const USAGE: &str = "usage: phone-standin [--address ADDRESS] [--android] [--unpaired]
       phone-standin [--address ADDRESS] --tell receive NAME ADDRESS TEXT…
       phone-standin [--address ADDRESS] --tell set messages|contacts|connected|paired|stale yes|no
       phone-standin [--address ADDRESS] --tell hang-up | soliciting | pairings | sent
       phone-standin [--address ADDRESS] --tell music playing|paused|none [TITLE [ARTIST]]
       phone-standin [--address ADDRESS] --tell pressed
       phone-standin [--address ADDRESS] --tell set notifications|low-energy yes|no
       phone-standin [--address ADDRESS] --tell notify APP NAME TITLE MESSAGE [call|silent]
       phone-standin [--address ADDRESS] --tell unnotify NUMBER | acted
       phone-standin [--address ADDRESS] --tell set hands-free yes|no
       phone-standin [--address ADDRESS] --tell call NUMBER [NAME…] | picked-up | hung-up";

fn main() {
    olo_crash::install();
    let mut address = std::env::var("OLO_PHONE_BLUEZ").or_else(|_| std::env::var("DBUS_SESSION_BUS_ADDRESS")).unwrap_or_default();
    let (mut android, mut unpaired) = (false, false);
    let mut tell: Option<Vec<String>> = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--address" => address = args.next().expect("--address ADDRESS"),
            "--android" => android = true,
            "--unpaired" => unpaired = true,
            "--tell" => tell = Some(args.by_ref().collect()),
            _ => {
                eprintln!("{USAGE}");
                std::process::exit(2);
            }
        }
    }
    if let Some(words) = tell {
        std::process::exit(told(&address, &words));
    }
    let (tx, jobs) = mpsc::channel::<Job>();
    let phone = Phone::sample();
    phone.0.lock().expect("phone").android = android;
    let world: Shared = Arc::new(Mutex::new(World {
        phone: phone.clone(),
        profiles: HashMap::new(),
        paired: !unpaired,
        connected: !unpaired,
        android,
        discovering: false,
        agent: None,
        soliciting: false,
        advertiser: None,
        notifications_allowed: false,
        low_energy: false,
        source: None,
        data: None,
        on_phone: Vec::new(),
        next_uid: 100,
        apps: HashMap::new(),
        acted: Vec::new(),
        hands_free: false,
        refuses_hands_free: false,
        calls: Vec::new(),
        next_call: 0,
        music: None,
        pressed: Vec::new(),
        pairings: 0,
        pce_record: None,
        stale: false,
        asleep: false,
        classic_gatt: false,
        quiet: false,
        deaf: false,
        asked: 0,
        acquired: 0,
        hold_page: false,
        page: None,
        in_reach: false,
        stuck_left: 0,
        stuck_failed: false,
        unstuck: 0,
        jobs: tx,
    }));
    let built = zbus::blocking::connection::Builder::address(address.as_str())
        .and_then(|b| b.serve_at("/", zbus::fdo::ObjectManager))
        .and_then(|b| b.serve_at("/org/bluez", Manager(world.clone())))
        .and_then(|b| b.serve_at("/org/bluez", Told(world.clone())))
        .and_then(|b| b.serve_at("/org/bluez", Agents(world.clone())))
        .and_then(|b| b.serve_at(ADAPTER, Adapter(world.clone())))
        .and_then(|b| b.serve_at(ADAPTER, Adverts(world.clone())))
        .and_then(|b| b.serve_at(DEVICE, Device(world.clone())))
        .and_then(|b| b.serve_at(DEVICE, Control(world.clone())))
        .and_then(|b| b.serve_at(DEVICE, LowEnergy(world.clone())))
        .and_then(|b| b.serve_at(TELEPHONY_ROOT, zbus::fdo::ObjectManager))
        .and_then(|b| b.name(TELEPHONY))
        .and_then(|b| b.serve_at(PLAYER, Player(world.clone())))
        .and_then(|b| b.name(NAME))
        .and_then(|b| b.build());
    let conn = match built {
        Ok(c) => c,
        Err(e) => {
            eprintln!("phone-standin: can't take {NAME} on {address}: {e}");
            std::process::exit(1);
        }
    };
    // Who registered a profile, the agent or an advertisement and has
    // left the bus: BlueZ forgets what was theirs (a service killed
    // leaves nothing registered for the next one to trip over).
    {
        let world = world.clone();
        let conn = conn.clone();
        std::thread::spawn(move || {
            let Ok(dbus) = zbus::blocking::fdo::DBusProxy::new(&conn) else { return };
            let Ok(changes) = dbus.receive_name_owner_changed() else { return };
            for change in changes {
                let Ok(args) = change.args() else { continue };
                if args.new_owner().is_some() {
                    continue;
                }
                let gone = args.name().to_string();
                let mut w = world.lock().expect("world");
                w.profiles.retain(|_, (who, _)| *who != gone);
                if w.agent.as_ref().is_some_and(|(who, _)| *who == gone) {
                    w.agent = None;
                }
                if w.advertiser.as_deref() == Some(gone.as_str()) {
                    (w.advertiser, w.soliciting) = (None, false);
                }
            }
        });
    }
    // What the methods ask for, done once they've answered: a channel
    // opened is a socket pair, one end the stand-in phone's, the other
    // handed to whoever registered the profile.
    // (The channels open, to end them when the phone goes out of reach.)
    let open: Mutex<Vec<Closer>> = Mutex::new(Vec::new());
    // A channel's two ends, as BlueZ's are: the one handed over
    // non-blocking (BlueZ reads its sockets from its own loop), and of
    // packets where the phone offers OBEX over L2CAP, which BlueZ then
    // connects by (an Android's messages and contacts; never the
    // Notification Server's, whose record offers RFCOMM alone).
    let pair = |packets: bool| -> Option<(OwnedFd, OwnedFd)> {
        let mut fds = [0 as libc::c_int; 2];
        let kind = if packets { libc::SOCK_SEQPACKET } else { libc::SOCK_STREAM };
        // SAFETY: two descriptors of ours, owned from here on.
        unsafe {
            if libc::socketpair(libc::AF_UNIX, kind | libc::SOCK_CLOEXEC, 0, fds.as_mut_ptr()) != 0 {
                return None;
            }
            let flags = libc::fcntl(fds[1], libc::F_GETFL);
            libc::fcntl(fds[1], libc::F_SETFL, flags | libc::O_NONBLOCK);
            Some((OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])))
        }
    };
    for job in jobs {
        let hand_over = |uuid: &str, serve: Box<dyn FnOnce(Stream) + Send>| {
            let (found, android) = {
                let w = world.lock().expect("world");
                (w.profiles.get(uuid).cloned(), w.android)
            };
            let Some((who, path)) = found else { return };
            let Some((ours, theirs)) = pair(android && uuid != map::MNS_UUID) else { return };
            // (The phone's end: it waits for what's asked of it as long
            // as it takes.)
            let ours = Stream::adopt(ours);
            ours.patience(std::time::Duration::ZERO);
            open.lock().expect("open").push(ours.closer());
            // (Served to its end, then closed, as a phone closes a
            // channel it's done with.)
            let done = ours.closer();
            std::thread::spawn(move || {
                serve(ours);
                done.close();
            });
            let device = zvariant::ObjectPath::try_from(DEVICE).expect("a path");
            let fd = zvariant::OwnedFd::from(theirs);
            let none: HashMap<&str, Value> = HashMap::new();
            if let Err(e) = conn.call_method(Some(who.as_str()), path.as_str(), Some("org.bluez.Profile1"), "NewConnection", &(device, fd, none)) {
                eprintln!("phone-standin: handing over a channel: {e}");
            }
        };
        match job {
            Job::Open(uuid) => {
                let p = phone.clone();
                if uuid == map::MAS_UUID {
                    // (Asleep: the channel is taken and nothing said on
                    // it until the phone wakes.)
                    let world = world.clone();
                    hand_over(
                        &uuid,
                        Box::new(move |link| {
                            while world.lock().expect("world").asleep {
                                std::thread::sleep(std::time::Duration::from_millis(30));
                            }
                            drop(p.serve_messages(link))
                        }),
                    );
                } else if uuid == pbap::PSE_UUID {
                    hand_over(&uuid, Box::new(move |link| drop(p.serve_contacts(link))));
                }
            }
            Job::Tell(handle, folder) => {
                let w = world.lock().expect("world");
                let (connected, quiet) = (w.connected, w.quiet);
                drop(w);
                if phone.notifying() && connected && !quiet {
                    let p = phone.clone();
                    hand_over(map::MNS_UUID, Box::new(move |link| drop(p.tell_folder(link, &handle, &folder))));
                }
            }
            // The code on both: the agent is asked; its yes pairs the
            // phone and brings it in reach.
            Job::Pair(told) => {
                let Some((who, path)) = world.lock().expect("world").agent.clone() else { continue };
                let device = zvariant::ObjectPath::try_from(DEVICE).expect("a path");
                let asked = conn.call_method(Some(who.as_str()), path.as_str(), Some("org.bluez.Agent1"), "RequestConfirmation", &(device, 482_913u32));
                if asked.is_ok() {
                    let mut w = world.lock().expect("world");
                    (w.paired, w.connected) = (true, true);
                    w.pairings += 1;
                    let _ = w.jobs.send(Job::Changed);
                }
                if let Some(told) = told {
                    let _ = told.send_blocking(asked.is_ok());
                }
            }
            Job::Advert(who, path) => {
                let solicits = conn
                    .call_method(Some(who.as_str()), path.as_str(), Some("org.freedesktop.DBus.Properties"), "GetAll", &("org.bluez.LEAdvertisement1",))
                    .ok()
                    .and_then(|m| m.body().deserialize::<HashMap<String, OwnedValue>>().ok())
                    .and_then(|all| all.get("SolicitUUIDs").and_then(|v| <Vec<String>>::try_from(v.try_clone().ok()?).ok()))
                    .unwrap_or_default();
                let mut w = world.lock().expect("world");
                w.soliciting = solicits.iter().any(|u| u.eq_ignore_ascii_case("7905f431-b5ce-4e99-a40f-4b1e122d00d0"));
                // An iPhone whose owner allowed its notifications here
                // connects over low energy to the computer advertising
                // for them.
                if w.soliciting && w.notifications_allowed && w.connected && !w.android && !w.low_energy {
                    let _ = w.jobs.send(Job::LowEnergy(true));
                }
            }
            Job::LowEnergy(on) => {
                let mut w = world.lock().expect("world");
                if w.low_energy == on {
                    continue;
                }
                w.low_energy = on;
                // (Gone: the subscriptions end with it.)
                (w.source, w.data) = (None, None);
                let _ = w.jobs.send(Job::Shown);
                drop(w);
                let mut changed: HashMap<&str, Value> = HashMap::new();
                changed.insert("Connected", on.into());
                let none: Vec<&str> = Vec::new();
                let _ = conn.emit_signal(None::<&str>, DEVICE, "org.freedesktop.DBus.Properties", "PropertiesChanged", &("org.bluez.Bearer.LE1", changed, none));
            }
            // Its services show while the low-energy link is up, or over
            // the classic one (`classic-gatt`).
            Job::Shown => {
                let on = {
                    let w = world.lock().expect("world");
                    w.low_energy || (w.classic_gatt && w.connected)
                };
                let server = conn.object_server();
                let characteristic = |uuid: &'static str| Characteristic { world: world.clone(), uuid };
                if on {
                    let _ = server.at(INFORMATION, Service("0000180a-0000-1000-8000-00805f9b34fb"));
                    let _ = server.at(MODEL, characteristic("00002a24-0000-1000-8000-00805f9b34fb"));
                    let _ = server.at(NOTIFICATIONS, Service(ancs::SERVICE));
                    let _ = server.at(SOURCE, characteristic(ancs::NOTIFICATION_SOURCE));
                    let _ = server.at(CONTROL_POINT, characteristic(ancs::CONTROL_POINT));
                    let _ = server.at(DATA, characteristic(ancs::DATA_SOURCE));
                } else {
                    for path in [MODEL, SOURCE, CONTROL_POINT, DATA] {
                        let _ = server.remove::<Characteristic, _>(path);
                    }
                    for path in [INFORMATION, NOTIFICATIONS] {
                        let _ = server.remove::<Service, _>(path);
                    }
                }
                let mut changed: HashMap<&str, Value> = HashMap::new();
                changed.insert("ServicesResolved", on.into());
                let none: Vec<&str> = Vec::new();
                let _ = conn.emit_signal(None::<&str>, DEVICE, "org.freedesktop.DBus.Properties", "PropertiesChanged", &("org.bluez.Device1", changed, none));
            }
            Job::HandsFree(on) => {
                let mut w = world.lock().expect("world");
                if w.hands_free == on {
                    continue;
                }
                w.hands_free = on;
                let calls: Vec<u32> = w.calls.iter().map(|c| c.n).collect();
                drop(w);
                let server = conn.object_server();
                if on {
                    let _ = server.at(GATEWAY, Gateway(world.clone()));
                    // (A call ringing or on: the service learns of it as
                    // the phone connects.)
                    for n in calls {
                        let _ = server.at(format!("{GATEWAY}/call{n}"), CallObject { world: world.clone(), n });
                    }
                } else {
                    for n in calls {
                        let _ = server.remove::<CallObject, _>(format!("{GATEWAY}/call{n}"));
                    }
                    let _ = server.remove::<Gateway, _>(GATEWAY);
                }
            }
            Job::CallCame(n) => {
                if world.lock().expect("world").hands_free {
                    let _ = conn.object_server().at(format!("{GATEWAY}/call{n}"), CallObject { world: world.clone(), n });
                }
            }
            Job::CallChanged(n) => {
                let state = world.lock().expect("world").calls.iter().find(|c| c.n == n).map(|c| c.state);
                if let Some(state) = state {
                    let mut changed: HashMap<&str, Value> = HashMap::new();
                    changed.insert("State", state.into());
                    let none: Vec<&str> = Vec::new();
                    let _ = conn.emit_signal(None::<&str>, format!("{GATEWAY}/call{n}"), "org.freedesktop.DBus.Properties", "PropertiesChanged", &("org.pipewire.Telephony.Call1", changed, none));
                }
            }
            Job::CallWent(n) => {
                let _ = conn.object_server().remove::<CallObject, _>(format!("{GATEWAY}/call{n}"));
            }
            Job::Source(packet) => {
                use std::io::Write as _;
                if let Some(source) = &mut world.lock().expect("world").source {
                    let _ = source.write_all(&packet);
                }
            }
            Job::Answer(answer) => {
                use std::io::Write as _;
                if let Some(data) = &mut world.lock().expect("world").data {
                    for packet in answer.chunks(PACKET) {
                        let _ = data.write_all(packet);
                    }
                }
            }
            Job::Subscribed => {
                use std::io::Write as _;
                let mut w = world.lock().expect("world");
                let there: Vec<Vec<u8>> = w.on_phone.iter().map(|n| ancs::told_bytes(&ancs::Told { pre_existing: true, ..n.told }, 1)).collect();
                if let Some(source) = &mut w.source {
                    for packet in there {
                        let _ = source.write_all(&packet);
                    }
                }
            }
            Job::HangUp => {
                for channel in open.lock().expect("open").drain(..) {
                    channel.close();
                }
            }
            Job::Music => {
                let music = world.lock().expect("world").music.clone();
                let none: Vec<&str> = Vec::new();
                let mut control: HashMap<&str, Value> = HashMap::new();
                control.insert("Connected", music.is_some().into());
                let _ = conn.emit_signal(None::<&str>, DEVICE, "org.freedesktop.DBus.Properties", "PropertiesChanged", &("org.bluez.MediaControl1", control, &none));
                let mut player: HashMap<&str, Value> = HashMap::new();
                let status = match &music {
                    Some(m) if m.playing => "playing",
                    Some(_) => "paused",
                    None => "stopped",
                };
                player.insert("Status", status.into());
                player.insert("Track", Value::from(track(music.as_ref())));
                let _ = conn.emit_signal(None::<&str>, PLAYER, "org.freedesktop.DBus.Properties", "PropertiesChanged", &("org.bluez.MediaPlayer1", player, &none));
            }
            Job::Nearby => {
                let path = zvariant::ObjectPath::try_from("/org/bluez/hci0/dev_02_00_00_00_F0_02").expect("a path");
                let properties: HashMap<&str, Value> = HashMap::from([("Paired", false.into()), ("Address", "02:00:00:00:F0:02".into())]);
                let added = HashMap::from([("org.bluez.Device1", properties)]);
                let _ = conn.emit_signal(None::<&str>, "/", "org.freedesktop.DBus.ObjectManager", "InterfacesAdded", &(path, added));
            }
            Job::Changed => {
                let w = world.lock().expect("world");
                let mut changed: HashMap<&str, Value> = HashMap::new();
                changed.insert("Connected", w.connected.into());
                changed.insert("Paired", w.paired.into());
                if !w.connected || !w.paired {
                    for channel in open.lock().expect("open").drain(..) {
                        channel.close();
                    }
                }
                drop(w);
                let none: Vec<&str> = Vec::new();
                let _ = conn.emit_signal(None::<&str>, DEVICE, "org.freedesktop.DBus.Properties", "PropertiesChanged", &("org.bluez.Device1", changed, none));
            }
        }
    }
}

/// Tell the stand-in running on `address` what to play.
fn told(address: &str, words: &[String]) -> i32 {
    let conn = match zbus::blocking::connection::Builder::address(address).and_then(|b| b.build()) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("phone-standin: {address}: {e}");
            return 1;
        }
    };
    let call = |done: zbus::Result<zbus::Message>| match done {
        Ok(m) => {
            if let Ok(lines) = m.body().deserialize::<Vec<String>>() {
                for l in lines {
                    println!("{l}");
                }
            }
            0
        }
        Err(e) => {
            eprintln!("phone-standin: {e}");
            1
        }
    };
    match words.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["receive", name, from, text @ ..] if !text.is_empty() => call(conn.call_method(Some(NAME), "/org/bluez", Some(STANDIN), "Receive", &(*name, *from, text.join(" ").as_str()))),
        ["reply", name, to, text @ ..] if !text.is_empty() => call(conn.call_method(Some(NAME), "/org/bluez", Some(STANDIN), "Reply", &(*name, *to, text.join(" ").as_str()))),
        ["set", key, value] => call(conn.call_method(Some(NAME), "/org/bluez", Some(STANDIN), "Set", &(*key, *value))),
        ["soliciting"] => match conn.call_method(Some(NAME), "/org/bluez", Some(STANDIN), "Soliciting", &()).and_then(|m| m.body().deserialize::<bool>()) {
            Ok(on) => {
                println!("{}", if on { "yes" } else { "no" });
                0
            }
            Err(e) => {
                eprintln!("phone-standin: {e}");
                1
            }
        },
        ["pairings"] => match conn.call_method(Some(NAME), "/org/bluez", Some(STANDIN), "Pairings", &()).and_then(|m| m.body().deserialize::<u32>()) {
            Ok(n) => {
                println!("{n}");
                0
            }
            Err(e) => {
                eprintln!("phone-standin: {e}");
                1
            }
        },
        ["hang-up"] => call(conn.call_method(Some(NAME), "/org/bluez", Some(STANDIN), "HangUp", &())),
        [what @ ("asked" | "acquired" | "unstuck")] => match conn.call_method(Some(NAME), "/org/bluez", Some(STANDIN), "Counts", &()).and_then(|m| m.body().deserialize::<(u32, u32, u32)>()) {
            Ok((asked, acquired, unstuck)) => {
                println!(
                    "{}",
                    match *what {
                        "asked" => asked,
                        "acquired" => acquired,
                        _ => unstuck,
                    }
                );
                0
            }
            Err(e) => {
                eprintln!("phone-standin: {e}");
                1
            }
        },
        ["music", status, words @ ..] => {
            let (title, artist) = (words.first().copied().unwrap_or_default(), words.get(1).copied().unwrap_or_default());
            call(conn.call_method(Some(NAME), "/org/bluez", Some(STANDIN), "Music", &(*status, title, artist)))
        }
        ["pressed"] => call(conn.call_method(Some(NAME), "/org/bluez", Some(STANDIN), "Pressed", &())),
        ["notify", app, name, title, message, kind @ ..] => match conn
            .call_method(Some(NAME), "/org/bluez", Some(STANDIN), "Notify", &(*app, *name, *title, *message, kind.first().copied().unwrap_or_default()))
            .and_then(|m| m.body().deserialize::<u32>())
        {
            Ok(uid) => {
                println!("{uid}");
                0
            }
            Err(e) => {
                eprintln!("phone-standin: {e}");
                1
            }
        },
        ["unnotify", uid] => call(conn.call_method(Some(NAME), "/org/bluez", Some(STANDIN), "Unnotify", &(uid.parse::<u32>().unwrap_or(0),))),
        ["acted"] => call(conn.call_method(Some(NAME), "/org/bluez", Some(STANDIN), "Acted", &())),
        ["call", number, name @ ..] => match conn.call_method(Some(NAME), "/org/bluez", Some(STANDIN), "Call", &(*number, name.join(" ").as_str())).and_then(|m| m.body().deserialize::<u32>()) {
            Ok(uid) => {
                println!("{uid}");
                0
            }
            Err(e) => {
                eprintln!("phone-standin: {e}");
                1
            }
        },
        ["picked-up"] => call(conn.call_method(Some(NAME), "/org/bluez", Some(STANDIN), "PickedUp", &())),
        ["hung-up"] => call(conn.call_method(Some(NAME), "/org/bluez", Some(STANDIN), "HungUp", &())),
        ["sent"] => call(conn.call_method(Some(NAME), "/org/bluez", Some(STANDIN), "Sent", &())),
        _ => {
            eprintln!("{USAGE}");
            2
        }
    }
}

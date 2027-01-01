//! Sound devices and their volumes, over the PulseAudio native protocol (which
//! PipeWire serves too), with a change feed instead of polling.

use std::{
    ffi::CString,
    io::BufReader,
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    time::Duration,
};

use pulseaudio::protocol::{self, ChannelVolume, Command, CommandReply, ProtocolError, SetDeviceMuteParams, SetDeviceVolumeParams, SubscriptionMask, Volume as PaVolume};

pub type Result<T> = std::result::Result<T, ProtocolError>;

const DEFAULT_SINK: &str = "@DEFAULT_SINK@";

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Volume {
    /// 0.0–1.0 (and above when amplified), on the server's cubic scale, so
    /// it matches what other mixers show.
    pub level: f32,
    pub muted: bool,
}

/// The sound server's socket, as libpulse finds it (`PULSE_SERVER`,
/// `PULSE_RUNTIME_PATH`, `XDG_RUNTIME_DIR`).
pub(crate) fn socket_path() -> Option<PathBuf> {
    if let Ok(s) = std::env::var("PULSE_SERVER")
        && let Some(p) = s.strip_prefix("unix:")
    {
        return Some(p.into());
    }
    let runtime = std::env::var_os("PULSE_RUNTIME_PATH").map(PathBuf::from).or_else(|| std::env::var_os("XDG_RUNTIME_DIR").map(|d| PathBuf::from(d).join("pulse")))?;
    let p = runtime.join("native");
    p.exists().then_some(p)
}

/// The folder of the private sound server `tools/dev/pw-sandbox` runs,
/// when this process reaches that server and keeps its own state in that
/// folder too: what a test that plays, moves or records sound makes sure
/// of first, so it never reaches the person's sound or files. The error
/// names what isn't the sandbox's.
#[doc(hidden)]
pub fn sandbox() -> std::result::Result<PathBuf, String> {
    let dir = std::env::var("PULSE_RUNTIME_PATH").ok().and_then(|p| p.strip_suffix("/run/pulse").map(PathBuf::from));
    let in_sandbox_root = |d: &PathBuf| {
        (d.starts_with("/var/tmp") && d.components().count() > 3)
            || std::env::var_os("TMPDIR").map(PathBuf::from).filter(|t| t.is_absolute() && !t.starts_with("/tmp")).is_some_and(|t| d.starts_with(&t) && d != &t)
    };
    let dir = dir.filter(in_sandbox_root).ok_or("only in a pw-sandbox (PULSE_RUNTIME_PATH)")?;
    if std::env::var_os("PULSE_SERVER").is_some() || std::env::var_os("PIPEWIRE_REMOTE").is_some() {
        return Err("a sound server named outside the sandbox".into());
    }
    for var in ["XDG_RUNTIME_DIR", "PIPEWIRE_RUNTIME_DIR", "XDG_STATE_HOME", "XDG_CONFIG_HOME", "HOME"] {
        if !std::env::var(var).is_ok_and(|v| Path::new(&v).starts_with(&dir)) {
            return Err(format!("{var} isn't the sandbox's"));
        }
    }
    Ok(dir)
}

/// The cookie to show the sound server. No cookie file (a new account, a
/// sandbox): one of zeros, the length the protocol wants. PipeWire doesn't
/// check what's in it, but turns away an empty one, and with it every
/// sound control.
pub(crate) fn cookie() -> Vec<u8> {
    pulseaudio::cookie_path_from_env().and_then(|p| std::fs::read(p).ok()).filter(|c| c.len() == 256).unwrap_or_else(|| vec![0; 256])
}

struct Conn {
    sock: BufReader<UnixStream>,
    version: u16,
    seq: u32,
}

impl Conn {
    fn connect() -> Result<Conn> {
        let path = socket_path().ok_or_else(|| ProtocolError::Invalid("no sound server".into()))?;
        Self::at(&path)
    }

    fn at(path: &Path) -> Result<Conn> {
        let stream = UnixStream::connect(path)?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        let mut c = Conn { sock: BufReader::new(stream), version: protocol::MAX_VERSION, seq: 0 };
        let cookie = cookie();
        let auth = protocol::AuthParams { version: protocol::MAX_VERSION, supports_shm: false, supports_memfd: false, cookie };
        let reply: protocol::AuthReply = c.request(&Command::Auth(auth))?;
        c.version = protocol::MAX_VERSION.min(reply.version);
        let mut props = protocol::Props::new();
        props.set(protocol::Prop::ApplicationName, CString::new("Olo").unwrap());
        let _: protocol::SetClientNameReply = c.request(&Command::SetClientName(props))?;
        Ok(c)
    }

    fn send(&mut self, cmd: &Command) -> Result<()> {
        self.seq += 1;
        protocol::write_command_message(self.sock.get_mut(), self.seq, cmd, self.version)
    }

    fn request<T: CommandReply>(&mut self, cmd: &Command) -> Result<T> {
        self.send(cmd)?;
        Ok(protocol::read_reply_message::<T>(&mut self.sock, self.version)?.1)
    }

    fn ack(&mut self, cmd: &Command) -> Result<()> {
        self.send(cmd)?;
        protocol::read_ack_message(&mut self.sock).map(|_| ())
    }

    /// Subscribe needs an answer within the usual timeout. Once the
    /// server has accepted it, a quiet device can wait indefinitely.
    fn subscribe(&mut self, events: SubscriptionMask) -> Result<()> {
        self.ack(&Command::Subscribe(events))?;
        self.sock.get_ref().set_read_timeout(None)?;
        Ok(())
    }

    fn sink(&mut self) -> Result<protocol::SinkInfo> {
        let q = protocol::GetSinkInfo { index: None, name: Some(CString::new(DEFAULT_SINK).unwrap()) };
        self.request(&Command::GetSinkInfo(q))
    }

    fn volume(&mut self) -> Result<Volume> {
        let s = self.sink()?;
        Ok(Volume { level: level(&s.cvolume), muted: s.muted })
    }

    fn devices(&mut self) -> Result<Devices> {
        let server: protocol::ServerInfo = self.request(&Command::GetServerInfo)?;
        let default_out = server.default_sink_name.map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        let default_in = server.default_source_name.map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        let sinks: protocol::SinkInfoList = self.request(&Command::GetSinkInfoList)?;
        let sources: protocol::SourceInfoList = self.request(&Command::GetSourceInfoList)?;
        // Some servers list outputs and inputs without supporting the
        // card query. Keep the devices and their own Bluetooth metadata.
        let cards = match self.request::<protocol::CardInfoList>(&Command::GetCardInfoList) {
            Ok(cards) => cards,
            Err(ProtocolError::ServerError(protocol::PulseError::NotSupported)) => Vec::new(),
            Err(error) => return Err(error),
        };
        let device = |name: &CString, description: &Option<CString>, cvolume: &ChannelVolume, muted: bool, default: &str, props: &protocol::Props, card: Option<&protocol::CardInfo>| {
            let bluetooth = bluetooth(props, card);
            let name = name.to_string_lossy().into_owned();
            Device {
                private: bluetooth.is_some() || prop(props, "device.form_factor").is_some_and(|f| matches!(f.as_str(), "headphone" | "headset" | "handset" | "hands-free" | "earpiece")),
                bluetooth,
                description: description.as_ref().map(|d| tidy_description(&d.to_string_lossy())).filter(|d| !d.is_empty()).unwrap_or_else(|| name.clone()),
                is_default: name == default,
                input_unavailable: false,
                volume: Volume { level: level(cvolume), muted },
                channels: cvolume.channels().len().max(1),
                name,
            }
        };
        let outputs: Vec<Device> = sinks
            .iter()
            .map(|s| {
                let card = s.card_index.and_then(|index| cards.iter().find(|c| c.index == index));
                let mut d = device(&s.name, &s.description, &s.cvolume, s.muted, &default_out, &s.props, card);
                // What the active port is: headphones in the jack are
                // private however the card is described.
                use protocol::port_info::PortType;
                if let Some(port) = s.ports.get(s.active_port) {
                    d.private |= matches!(port.port_type, PortType::Headphones | PortType::Headset | PortType::Handset | PortType::Earpiece | PortType::Handsfree);
                }
                d
            })
            .collect();
        // A sink's monitor isn't a microphone.
        let inputs: Vec<Device> = sources
            .iter()
            .filter(|s| s.monitor_of_sink_index.is_none())
            .map(|s| {
                let mut d = device(&s.name, &s.description, &s.cvolume, s.muted, &default_in, &s.props, None);
                d.input_unavailable = s.ports.get(s.active_port).is_some_and(|p| p.available == protocol::port_info::PortAvailable::No);
                d
            })
            .collect();
        // Bluetooth devices connected with nothing playing through them.
        let mut silent = unplayable(&outputs, &cards);
        // Olo creates the AirPods microphone over a separate link. It can
        // arrive without a Bluetooth audio card or before the card lists a
        // playback profile. A phone sending audio here needs no output.
        for input in &inputs {
            let Some(node) = input.name.strip_prefix("airpods_mic.") else { continue };
            let Some(bt) = &input.bluetooth else { continue };
            let address = &bt.address;
            if address.len() != 17
                || !address.split(':').all(|part| part.len() == 2 && part.as_bytes().iter().all(u8::is_ascii_hexdigit))
                || !node.eq_ignore_ascii_case(&address.replace(':', "_"))
                || outputs.iter().any(|o| o.bluetooth.as_ref().is_some_and(|b| b.address.eq_ignore_ascii_case(address)))
                || silent.iter().any(|u| u.address.eq_ignore_ascii_case(address))
            {
                continue;
            }
            let card = cards.iter().find(|k| prop(&k.props, "api.bluez5.address").is_some_and(|a| a.eq_ignore_ascii_case(address)));
            let description = card
                .and_then(|k| prop(&k.props, "device.description"))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| input.description.strip_suffix(" Microphone").unwrap_or(&input.description).to_owned());
            silent.push(Unplayable { card: card.map(|k| k.name.to_string_lossy().into_owned()).unwrap_or_default(), description, address: address.clone(), why: Silence::NoWay, profile: None });
        }
        Ok(Devices { outputs, inputs, no_output: false, unplayable: silent })
    }
}

/// Sound goes nowhere: Olo's silent output ([`NO_OUTPUT`]) made (once a
/// login: the sound server forgets it) and made the default. The sound
/// server's own default (WirePlumber keeps it) comes back to it whenever
/// it is made again.
pub fn set_no_output() -> Result<()> {
    ensure_no_output()?;
    set_default(Kind::Output, NO_OUTPUT)
}

/// Remember whether None is the output, for the next login.
fn remember_no_output(on: bool) {
    let choice = olo_protocol::sound::SoundChoice { no_output: on };
    if olo_protocol::sound::SoundChoice::load() != choice {
        let _ = choice.save();
    }
}

/// Olo's silent output, made if it isn't there (at login, when None was
/// the choice: `olo_protocol::SoundChoice`).
pub fn ensure_no_output() -> Result<()> {
    if Conn::connect()?.devices()?.outputs.iter().any(|d| d.name == NO_OUTPUT) {
        return Ok(());
    }
    let mut c = Conn::connect()?;
    let args = format!("sink_name={NO_OUTPUT} sink_properties=device.description=None");
    c.ack(&Command::LoadModule(protocol::LoadModuleParams {
        name: CString::new("module-null-sink").expect("no NUL"),
        arguments: Some(CString::new(args).map_err(|e| ProtocolError::Invalid(e.to_string()))?),
    }))
}

/// An output of a program's own that plays nowhere (a null sink named
/// `name`, described as `description`), as Olo's silent output is made,
/// whose monitor the program records. Returns the module that holds it,
/// which [`remove_output`] takes away again, once the output is there:
/// PipeWire makes it a moment after the module is loaded, and making it
/// the default before then fails.
pub fn add_output(name: &str, description: &str) -> Result<u32> {
    let invalid = |e: std::ffi::NulError| ProtocolError::Invalid(e.to_string());
    // (Quoted twice: the module's arguments, then the properties in one
    // of them, so a description may hold spaces.)
    let args = format!("sink_name={name} sink_properties=\"device.description='{}'\"", description.replace(['"', '\'', '\\'], ""));
    // (Listening from before it's asked for.)
    let mut streams = Streams::open()?;
    let mut c = Conn::connect()?;
    let module: protocol::LookupReply =
        c.request(&Command::LoadModule(protocol::LoadModuleParams { name: CString::new("module-null-sink").map_err(invalid)?, arguments: Some(CString::new(args).map_err(invalid)?) }))?;
    streams.until(MADE_WITHIN, |s| Ok(s.output(name)?.is_some()))?;
    Ok(module.0)
}

/// How long the sound server has to make or remove an output.
const MADE_WITHIN: Duration = Duration::from_secs(5);

/// Take away every output [`add_output`] made named `name`, whichever
/// run of the program made it (the module's number doesn't outlive the
/// sound server, and a program that crashed never said it). Streams on
/// it go to the default output. Ok when there is none, and once it's
/// gone (an output made next by the same name is never this one).
pub fn remove_output(name: &str) -> Result<()> {
    let mut streams = Streams::open()?;
    let mut c = Conn::connect()?;
    let modules: protocol::ModuleInfoList = c.request(&Command::GetModuleInfoList)?;
    let ours = format!("sink_name={name} ");
    for m in modules.iter().filter(|m| m.name.as_bytes() == b"module-null-sink") {
        if m.argument.as_ref().is_some_and(|a| a.to_string_lossy().starts_with(&ours)) {
            c.ack(&Command::UnloadModule(m.index))?;
        }
    }
    streams.until(MADE_WITHIN, |s| Ok(s.output(name)?.is_none()))
}

/// Make output `name` where new sound goes for now, without taking it
/// for the person's choice ([`set_default`] remembers whether None is
/// chosen; a program's own output is never that choice).
pub fn set_default_output_for_now(name: &str) -> Result<()> {
    let command = default_command(Kind::Output, name)?;
    Conn::connect()?.ack(&command)
}

/// [`set_default_output_for_now`], once the sound server says `name` is
/// the default ([`MADE_WITHIN`] at most). WirePlumber chooses the default
/// among the outputs it has taken in, which a new output joins a moment
/// after it's listed, and a choice made before then is lost: it's made
/// again as the server changes, until it holds.
pub fn make_default_output_for_now(name: &str) -> Result<()> {
    let mut streams = Streams::open()?;
    set_default_output_for_now(name)?;
    let mut asked = 1;
    streams.until_with_retry(
        MADE_WITHIN,
        |s| Ok(s.default_output()? == name),
        || {
            // Retry only after a server notification. Reading the result
            // of a pending switch must not issue another routing command.
            if asked < 8 {
                asked += 1;
                set_default_output_for_now(name)?;
            }
            Ok(())
        },
    )
}

/// A property's text.
fn prop(props: &protocol::Props, key: &str) -> Option<String> {
    let key = CString::new(key).ok()?;
    let v = props.get_bytes(&key)?;
    Some(String::from_utf8_lossy(v.strip_suffix(&[0]).unwrap_or(v)).into_owned())
}

/// How a Bluetooth device's sound is carried (PipeWire's properties).
fn bluetooth(props: &protocol::Props, card: Option<&protocol::CardInfo>) -> Option<Bluetooth> {
    // A sink can leave its address on the card. Its own address takes
    // precedence if the card changed between the two server replies.
    let card_address = card.and_then(|card| prop(&card.props, "api.bluez5.address"));
    // A blank address still identifies a private Bluetooth output.
    // Use the linked card's address when it has one.
    let address = prop(props, "api.bluez5.address").filter(|a| card_address.is_none() || !a.trim().is_empty()).or_else(|| card_address.clone())?;
    // A sink may carry its own address but leave the profile on
    // the card. Ignore a card whose address no longer matches.
    let matched = card.filter(|_| card_address.is_some_and(|a| a.eq_ignore_ascii_case(&address)));
    let profile = prop(props, "api.bluez5.profile").filter(|p| !p.is_empty()).or_else(|| Some(matched?.active_profile.as_ref()?.to_string_lossy().into_owned())).unwrap_or_default();
    Some(Bluetooth { address, codec: prop(props, "api.bluez5.codec").unwrap_or_default(), profile })
}

/// The name one of Olo's own sources is listed by in other programs (the
/// voice service's processed one, the AirPods' wideband microphone).
/// Chrome lists any device whose name has "AirPods" in it as just
/// "AirPods" (a privacy measure: AirPods are named after their owner,
/// "Ben's AirPods Pro"), so in Google Meet a pair's call microphone,
/// Olo's wideband one and the processed one were three "AirPods" (Ben,
/// 2026-11-16). Such a name keeps the model alone, from "AirPods" on (no
/// one's name), with an invisible word joiner (U+2060) between "Air" and
/// "Pods", which Chrome lets through and text shapers hide (Olo's too:
/// `a_word_joiner_is_nothing_to_see`): "AirPods Pro Microphone (Voice
/// Processing)" as it's written. Others are as they are.
pub fn listed_name(name: &str) -> String {
    match name.find("AirPods") {
        Some(at) => name[at..].replace("AirPods", "Air\u{2060}Pods"),
        None => name.to_owned(),
    }
}

/// Drop Apple board codes ("MacBook Pro J416 Speakers" → "MacBook Pro
/// Speakers"), which mean nothing to people.
fn tidy_description(s: &str) -> String {
    let board = |w: &str| {
        let mut c = w.chars();
        c.next() == Some('J') && {
            let rest: String = c.collect();
            let digits = rest.trim_end_matches(|ch: char| ch.is_ascii_lowercase());
            (3..=4).contains(&digits.len()) && digits.chars().all(|ch| ch.is_ascii_digit())
        }
    };
    s.split_whitespace().filter(|w| !board(w)).collect::<Vec<_>>().join(" ")
}

fn level(cvolume: &ChannelVolume) -> f32 {
    let ch = cvolume.channels();
    if ch.is_empty() { 0.0 } else { ch.iter().map(|v| v.as_u32() as f32).sum::<f32>() / ch.len() as f32 / PaVolume::NORM.as_u32() as f32 }
}

fn channel_volume(level: f32, channels: usize) -> ChannelVolume {
    let raw = (level.clamp(0.0, 1.5) * PaVolume::NORM.as_u32() as f32).round() as u32;
    let mut volume = ChannelVolume::empty();
    for _ in 0..channels.max(1) {
        volume.push(PaVolume::from_u32_clamped(raw));
    }
    volume
}

/// Speakers and headphones, or microphones.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Output,
    Input,
}

/// A sound device as the server knows it.
#[derive(Debug, Clone, PartialEq)]
pub struct Device {
    /// The server's name for it (what the setters take).
    pub name: String,
    /// What to show ("MacBook Pro Speakers").
    pub description: String,
    pub volume: Volume,
    pub channels: usize,
    pub is_default: bool,
    /// Only true when the sound server says the active input port is
    /// unavailable. Some microphones have no ports or no jack detection.
    pub input_unavailable: bool,
    /// A Bluetooth device's address and how its sound is carried.
    pub bluetooth: Option<Bluetooth>,
    /// Heard (or hearing) only by the person: headphones, a headset, an
    /// earpiece, anything Bluetooth. An output that isn't is heard by the
    /// microphone too (echo cancellation's business).
    pub private: bool,
}

/// How a Bluetooth device's sound is carried.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Bluetooth {
    /// "AA:BB:CC:DD:EE:FF".
    pub address: String,
    /// "aac", "sbc", "msbc", "cvsd", "lc3" …
    pub codec: String,
    /// "a2dp-sink" (music), "headset-head-unit" (calls) …
    pub profile: String,
}

impl Bluetooth {
    /// Music quality (A2DP), not a headset's call quality.
    pub fn high_quality(&self) -> bool {
        self.profile.starts_with("a2dp")
    }

    /// The codec as people know it ("AAC").
    pub fn codec_name(&self) -> String {
        match self.codec.as_str() {
            "sbc_xq" => "SBC XQ".to_owned(),
            "msbc" => "mSBC".to_owned(),
            "aptx_hd" => "aptX HD".to_owned(),
            "aptx" => "aptX".to_owned(),
            "lc3_swb" => "LC3-SWB".to_owned(),
            c => c.to_uppercase(),
        }
    }
}

/// A sound card (a Bluetooth device's, here) and the ways it can work.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Card {
    pub name: String,
    /// The Bluetooth address, for a Bluetooth device's.
    pub address: Option<String>,
    pub profile: String,
    /// Name, description, available.
    pub profiles: Vec<(String, String, bool)>,
}

/// The sound server's cards.
pub fn cards() -> Result<Vec<Card>> {
    let mut c = Conn::connect()?;
    let list: protocol::CardInfoList = c.request(&Command::GetCardInfoList)?;
    Ok(list
        .iter()
        .map(|k| Card {
            name: k.name.to_string_lossy().into_owned(),
            address: prop(&k.props, "api.bluez5.address"),
            profile: k.active_profile.as_ref().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
            profiles: k
                .profiles
                .iter()
                .map(|p| (p.name.to_string_lossy().into_owned(), p.description.as_ref().map(|d| d.to_string_lossy().into_owned()).unwrap_or_default(), p.available != 0))
                .collect(),
        })
        .collect())
}

/// Switch card `card` to `profile` ("a2dp-sink", "headset-head-unit").
pub fn set_card_profile(card: &str, profile: &str) -> Result<()> {
    let bad = |e: std::ffi::NulError| ProtocolError::Invalid(e.to_string());
    Conn::connect()?.set_profile(CString::new(card).map_err(bad)?, CString::new(profile).map_err(bad)?)
}

/// Switch a Bluetooth headset to music quality or calls.
pub fn set_headset_quality(address: &str, high: bool) -> std::result::Result<(), String> {
    Conn::connect().map_err(|e| e.to_string())?.set_headset_quality(address, high)
}

impl Conn {
    fn set_profile(&mut self, card: CString, profile: CString) -> Result<()> {
        self.ack(&Command::SetCardProfile(protocol::SetCardProfileParams { card_index: None, card_name: Some(card), profile_name: profile }))
    }

    fn set_headset_quality(&mut self, address: &str, high: bool) -> std::result::Result<(), String> {
        let cards: protocol::CardInfoList = self.request(&Command::GetCardInfoList).map_err(|e| e.to_string())?;
        let card = cards.into_iter().find(|c| prop(&c.props, "api.bluez5.address").is_some_and(|a| a.eq_ignore_ascii_case(address))).ok_or("Their sound isn't connected.")?;
        let requested = if high { Playback::Music } else { Playback::Calls };
        let profile = card.profiles.into_iter().find(|p| p.available != 0 && playback_kind(p) == Some(requested) && (high || p.num_sources > 0)).ok_or(if high {
            "They can't play at music quality now."
        } else {
            "Their microphone isn't available."
        })?;
        self.set_profile(card.name, profile.name).map_err(|e| e.to_string())
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Devices {
    pub outputs: Vec<Device>,
    pub inputs: Vec<Device>,
    /// Sound goes nowhere: "None" chosen as the output ([`set_no_output`]).
    pub no_output: bool,
    /// Bluetooth devices connected with no output: nothing plays through
    /// them (Ben's AirPods, 2026-11-04: an input, but no output).
    pub unplayable: Vec<Unplayable>,
}

/// A Bluetooth playback device with no output and the reason it is missing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Unplayable {
    /// The card name for [`set_card_profile`], empty if there is no card.
    pub card: String,
    /// "AirPods Pro".
    pub description: String,
    pub address: String,
    pub why: Silence,
    /// The profile that plays through it (music's, A2DP, else a call's),
    /// if it offers one now.
    pub profile: Option<String>,
}

/// Why a connected Bluetooth device plays nothing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Silence {
    /// Its sound is turned off (its card's profile is "off").
    #[default]
    Off,
    /// It offers no way to play sound now (no music or call profile
    /// available: BlueZ's audio connection didn't come up).
    NoWay,
    /// A way is chosen, yet no output came of it.
    NotStarted,
}

impl Silence {
    /// Said after "… is connected but plays no sound:".
    pub fn said(self) -> &'static str {
        match self {
            Silence::Off => "its sound is turned off",
            Silence::NoWay => "it offers no way to play sound (its Bluetooth audio didn't connect)",
            Silence::NotStarted => "its sound didn't start",
        }
    }
}

/// Prefer music when either profile can restart playback.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Playback {
    Music,
    Calls,
}

fn playback_kind(profile: &protocol::CardProfileInfo) -> Option<Playback> {
    if profile.num_sinks == 0 {
        return None;
    }
    let name = profile.name.as_bytes();
    if name.starts_with(b"a2dp-sink") || name.starts_with(b"a2dp_sink") {
        Some(Playback::Music)
    } else if name.starts_with(b"headset-head-unit") || name.starts_with(b"headset_head_unit") {
        Some(Playback::Calls)
    } else {
        None
    }
}

/// Explain Bluetooth playback cards that have no output. A phone
/// sending audio to this computer needs no output of its own.
fn unplayable(outputs: &[Device], cards: &[protocol::CardInfo]) -> Vec<Unplayable> {
    cards
        .iter()
        .filter_map(|card| {
            let address = prop(&card.props, "api.bluez5.address")?;
            if outputs.iter().any(|o| o.bluetooth.as_ref().is_some_and(|b| b.address.eq_ignore_ascii_case(&address))) {
                return None;
            }
            // Prefer music over calls. Keep the server's spelling for
            // SetCardProfile, including any codec suffix.
            let mut playback = card.profiles.iter().filter_map(|p| Some((playback_kind(p)?, p))).peekable();
            playback.peek()?;
            let profile = playback.filter(|(_, p)| p.available != 0).min_by_key(|(rank, _)| *rank).map(|(_, p)| p.name.to_string_lossy().into_owned());
            let active = card.active_profile.as_ref().map(|p| p.to_string_lossy()).unwrap_or_default();
            let why = match (&profile, active.as_ref()) {
                (None, _) => Silence::NoWay,
                (Some(_), "off" | "") => Silence::Off,
                (Some(_), _) => Silence::NotStarted,
            };
            let description = prop(&card.props, "device.description").filter(|d| !d.is_empty()).unwrap_or_else(|| address.clone());
            Some(Unplayable { card: card.name.to_string_lossy().into_owned(), description, address, why, profile })
        })
        .collect()
}

/// The output that is none: a silent sink of Olo's (PipeWire's null sink),
/// made the default when the person chooses None, so sound goes nowhere
/// rather than to the only device there is (a speaker in another room).
/// Never listed as a device ([`Devices::presented`]).
pub const NO_OUTPUT: &str = "olo.no-output";

impl Devices {
    /// See [`devices`].
    pub fn presented(mut self) -> Devices {
        use olo_protocol::voice;
        // None, chosen: not a device, but the choice.
        if let Some(i) = self.outputs.iter().position(|d| d.name == NO_OUTPUT) {
            self.no_output = self.outputs.remove(i).is_default;
        }
        if let Some(i) = self.inputs.iter().position(|d| d.name == voice::NODE) {
            let processed = self.inputs.remove(i);
            if processed.is_default {
                let listening = voice::State::load().microphone;
                for d in &mut self.inputs {
                    d.is_default = listening.as_deref() == Some(d.name.as_str());
                }
            }
        }
        self
    }

    pub fn default_device(&self, kind: Kind) -> Option<&Device> {
        match kind {
            Kind::Output => &self.outputs,
            Kind::Input => &self.inputs,
        }
        .iter()
        .find(|d| d.is_default)
    }
}

/// The device lists as people see them: the voice service's processed
/// source ([`olo_protocol::voice::NODE`]) isn't one of them; the microphone
/// it listens to stands in its place (and is the default when it is).
pub fn devices() -> Result<Devices> {
    Conn::connect()?.devices().map(Devices::presented)
}

/// The device lists as the sound server has them (the voice service's own
/// source included).
pub fn devices_raw() -> Result<Devices> {
    Conn::connect()?.devices()
}

/// Whether the sound server is the stand-in that tests run
/// (`olo-fakesound`, by the name it gives), not the computer's own.
pub fn stand_in() -> bool {
    Conn::connect().and_then(|mut c| c.request::<protocol::ServerInfo>(&Command::GetServerInfo)).is_ok_and(|s| s.server_name.as_deref() == Some(c"fakesound"))
}

fn default_command(kind: Kind, name: &str) -> Result<Command> {
    let name = CString::new(name).map_err(|e| ProtocolError::Invalid(e.to_string()))?;
    Ok(match kind {
        Kind::Output => Command::SetDefaultSink(name),
        Kind::Input => Command::SetDefaultSource(name),
    })
}

/// Make `name` where new sound goes (or comes from).
pub fn set_default(kind: Kind, name: &str) -> Result<()> {
    let command = default_command(kind, name)?;
    Conn::connect()?.ack(&command)?;
    if kind == Kind::Output {
        remember_no_output(name == NO_OUTPUT);
    }
    Ok(())
}

/// Switch automatically only while the devices still match. Leave the
/// person's saved choice alone, including None before Deskbar restores
/// the silent output. Return whether the server accepted a change.
pub fn set_default_automatically_if(kind: Kind, name: &str, current: &dyn Fn(&Devices) -> bool) -> Result<bool> {
    let command = default_command(kind, name)?;
    let mut c = Conn::connect()?;
    let devices = c.devices()?;
    let initial = devices.default_device(kind).map(|d| d.name.clone());
    let now = devices.presented();
    if !current(&now) || kind == Kind::Output && (now.no_output || olo_protocol::sound::SoundChoice::load().no_output) {
        return Ok(false);
    }
    // The server named the default before listing sinks, sources and
    // cards. Check again on that connection after the last reply. Use
    // the server's name even when the voice service hides its source.
    let server: protocol::ServerInfo = c.request(&Command::GetServerInfo)?;
    let latest = match kind {
        Kind::Output => server.default_sink_name,
        Kind::Input => server.default_source_name,
    };
    if latest.as_ref().map_or(&[][..], |s| s.as_bytes()) != initial.as_deref().unwrap_or_default().as_bytes() {
        return Ok(false);
    }
    c.ack(&command)?;
    Ok(true)
}

/// Set every channel of device `name` to `level` (0.0–1.0).
pub fn set_device_volume(kind: Kind, name: &str, level: f32, channels: usize) -> Result<()> {
    set_device_volume_unless(kind, name, level, channels, || false).map(|_| ())
}

fn volume_command(kind: Kind, name: &str, level: f32, channels: usize) -> Result<Command> {
    let params = SetDeviceVolumeParams { device_index: None, device_name: Some(CString::new(name).map_err(|e| ProtocolError::Invalid(e.to_string()))?), volume: channel_volume(level, channels) };
    Ok(match kind {
        Kind::Output => Command::SetSinkVolume(params),
        Kind::Input => Command::SetSourceVolume(params),
    })
}

/// Set a volume only if the devices still match. Check and write on
/// one connection. Return false when the change no longer applies.
pub fn set_device_volume_if(kind: Kind, name: &str, level: f32, channels: usize, current: impl FnOnce(&Devices) -> bool) -> Result<bool> {
    let command = volume_command(kind, name, level, channels)?;
    let mut c = Conn::connect()?;
    if !current(&c.devices()?.presented()) {
        return Ok(false);
    }
    c.ack(&command)?;
    Ok(true)
}

/// [`set_device_volume`], unless `cancelled` says so once the sound server
/// is reached and before it is asked. Reaching it takes a moment (two
/// requests and their answers), in which what the volume was for can have
/// changed: the voice service's reset of its source, and an app that began
/// to record from it. Whether it was set.
pub fn set_device_volume_unless(kind: Kind, name: &str, level: f32, channels: usize, cancelled: impl FnOnce() -> bool) -> Result<bool> {
    let command = volume_command(kind, name, level, channels)?;
    let mut c = Conn::connect()?;
    if cancelled() {
        return Ok(false);
    }
    c.ack(&command)?;
    Ok(true)
}

pub fn set_device_muted(kind: Kind, name: &str, mute: bool) -> Result<()> {
    let params = SetDeviceMuteParams { device_index: None, device_name: Some(CString::new(name).map_err(|e| ProtocolError::Invalid(e.to_string()))?), mute };
    Conn::connect()?.ack(&match kind {
        Kind::Output => Command::SetSinkMute(params),
        Kind::Input => Command::SetSourceMute(params),
    })
}

/// Like [`watch`], for the whole device list as people see it
/// ([`devices`]; Preferences ▸ Sound, the Deskbar).
pub fn watch_devices(mut changed: impl FnMut(Option<Devices>)) -> ! {
    watch_devices_raw(move |d| changed(d.map(Devices::presented)))
}

/// [`watch_devices`], as the sound server has them ([`devices_raw`]).
pub fn watch_devices_raw(changed: impl FnMut(Option<Devices>)) -> ! {
    watch_inventory(|list| list.ok(), changed)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceListError {
    NoServer,
    AccessDenied,
    Unavailable,
}

pub type DeviceList = std::result::Result<Devices, DeviceListError>;

/// Like [`watch_devices`], with the reason a list is unavailable.
pub fn watch_device_list(mut changed: impl FnMut(DeviceList)) -> ! {
    watch_inventory(|list| list, move |list| changed(list.map(Devices::presented)))
}

// Compare what each observer sees. For observers that only know None,
// changing from one error to another is still the same missing list.
fn watch_inventory<T: Clone + PartialEq>(project: impl Fn(DeviceList) -> T, mut changed: impl FnMut(T)) -> ! {
    use std::io::ErrorKind;
    let mut last = None;
    let mut report = |list| {
        let d = project(list);
        if last.as_ref() != Some(&d) {
            last = Some(d.clone());
            changed(d);
        }
    };
    loop {
        let r: Result<()> = (|| {
            let path = socket_path().ok_or_else(|| std::io::Error::from(ErrorKind::NotFound))?;
            let mut query = Conn::at(&path)?;
            let mut events = Conn::at(&path)?;
            // (Cards too: a Bluetooth device's profile turned on or off.)
            events.subscribe(SubscriptionMask::SINK | SubscriptionMask::SOURCE | SubscriptionMask::SERVER | SubscriptionMask::CARD)?;
            report(Ok(query.devices()?));
            loop {
                let (_, cmd) = protocol::read_command_message(&mut events.sock, events.version)?;
                if let Command::SubscribeEvent(_) = cmd {
                    std::thread::sleep(Duration::from_millis(30));
                    report(Ok(query.devices()?));
                }
            }
        })();
        if let Err(e) = r {
            tracing::debug!("sound server: {e}");
            report(Err(match e {
                ProtocolError::ServerError(protocol::PulseError::AccessDenied) => DeviceListError::AccessDenied,
                ProtocolError::Io(e) if e.kind() == ErrorKind::PermissionDenied => DeviceListError::AccessDenied,
                ProtocolError::Io(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::ConnectionRefused) => DeviceListError::NoServer,
                _ => DeviceListError::Unavailable,
            }));
        }
        std::thread::sleep(Duration::from_secs(3));
    }
}

pub fn volume() -> Result<Volume> {
    Conn::connect()?.volume()
}

/// Set every channel of the default output to `level` (0.0–1.0).
pub fn set_volume(level: f32) -> Result<()> {
    let mut c = Conn::connect()?;
    let volume = channel_volume(level, c.sink()?.cvolume.channels().len());
    c.ack(&Command::SetSinkVolume(SetDeviceVolumeParams { device_index: None, device_name: Some(CString::new(DEFAULT_SINK).unwrap()), volume }))
}

pub fn set_muted(mute: bool) -> Result<()> {
    Conn::connect()?.ack(&Command::SetSinkMute(SetDeviceMuteParams { device_index: None, device_name: Some(CString::new(DEFAULT_SINK).unwrap()), mute }))
}

pub fn toggle_mute() -> Result<()> {
    let muted = volume()?.muted;
    set_muted(!muted)
}

/// Mute the microphone in use, or unmute it (a laptop's microphone key):
/// whether it is muted now. When that is Olo's voice processing
/// (`olo_voice`), the microphone it records from is muted with it: the
/// sound stops at the hardware, and a laptop's microphone light (the
/// kernel's `audio-micmute` trigger, following the card's capture
/// switch) says so.
pub fn toggle_input_mute() -> Result<bool> {
    let mut c = Conn::connect()?;
    let q = protocol::GetSourceInfo { index: None, name: Some(CString::new("@DEFAULT_SOURCE@").unwrap()) };
    let source: protocol::SourceInfo = c.request(&Command::GetSourceInfo(q))?;
    let mute = !source.muted;
    let mut sources = vec![source.index];
    if source.name.to_bytes().starts_with(b"olo_voice") {
        let outputs: protocol::SourceOutputInfoList = c.request(&Command::GetSourceOutputInfoList)?;
        sources.extend(outputs.iter().filter(|o| prop(&o.props, "node.name").as_deref() == Some(VOICE_MICROPHONE)).map(|o| o.source_index));
    }
    sources.dedup();
    for index in sources {
        let params = SetDeviceMuteParams { device_index: Some(index), device_name: None, mute };
        Conn::connect()?.ack(&Command::SetSourceMute(params))?;
    }
    Ok(mute)
}

/// The stream Olo's voice processing records the microphone with.
const VOICE_MICROPHONE: &str = "olo_voice.microphone";

/// Call `changed` with the volume now and whenever it (or the default
/// output) changes; None while there is no sound server. Never returns:
/// run it on its own thread.
pub fn watch(mut changed: impl FnMut(Option<Volume>)) -> ! {
    let mut last: Option<Option<Volume>> = None;
    let mut report = |v: Option<Volume>| {
        if last != Some(v) {
            changed(v);
            last = Some(v);
        }
    };
    loop {
        if let Err(e) = watch_once(&mut report) {
            tracing::debug!("sound server: {e}");
        }
        report(None);
        std::thread::sleep(Duration::from_secs(3));
    }
}

fn watch_once(report: &mut impl FnMut(Option<Volume>)) -> Result<()> {
    let mut query = Conn::connect()?;
    let mut events = Conn::connect()?;
    events.subscribe(SubscriptionMask::SINK | SubscriptionMask::SERVER)?;
    report(Some(query.volume()?));
    loop {
        let (_, cmd) = protocol::read_command_message(&mut events.sock, events.version)?;
        if let Command::SubscribeEvent(_) = cmd {
            // Events come in bursts (one per channel change); let them settle.
            std::thread::sleep(Duration::from_millis(30));
            report(Some(query.volume()?));
        }
    }
}

#[cfg(test)]
#[path = "../../../tools/dev/test_child.rs"]
mod test_child;
#[cfg(test)]
#[path = "../../../tools/dev/test_invocation.rs"]
mod test_invocation;

#[cfg(test)]
mod tests {
    /// A refused switch must leave None selected at the next login.
    /// Run the client with private settings and a private sound server.
    #[test]
    fn a_failed_output_change_keeps_none_for_next_login() {
        use olo_protocol::sound::SoundChoice;
        use std::{env, os::unix::net::UnixListener, time::Instant};

        let test = "audio::tests::a_failed_output_change_keeps_none_for_next_login";
        let invocation = test_invocation::Invocation { marker: "OLO_TEST_SOUND_CHOICE", test, args: &["--exact", test, "--nocapture"] };
        if !invocation.is_child() {
            let dir = crate::test_dir::with_limit("sound-choice-", 96);
            let root = dir.path();
            let mut cmd = std::process::Command::new(env::current_exe().unwrap());
            cmd.env_clear().current_dir(root).env("HOME", root).env("XDG_CONFIG_HOME", root).env("PULSE_RUNTIME_PATH", root).env("XDG_RUNTIME_DIR", root).env("TMPDIR", root);
            let mut child = invocation.prepare(&mut cmd).stdout(std::process::Stdio::null()).spawn().unwrap();
            assert!(test_child::wait(&mut child, Instant::now() + Duration::from_secs(20)).success());
            assert!(root.join("olo/sound.json").is_file());
            return;
        }

        let root = env::current_dir().unwrap();
        assert_eq!(SoundChoice::path(), root.join("olo/sound.json"));
        let server = UnixListener::bind(root.join("native")).unwrap();
        assert_eq!(socket_path(), Some(root.join("native")));
        let peer = std::thread::spawn(move || {
            let version = protocol::MAX_VERSION;
            let outputs = ["speakers", "usb", "airpods"]
                .into_iter()
                .map(|name| protocol::SinkInfo { name: CString::new(name).unwrap(), cvolume: ChannelVolume::norm(2), ..Default::default() })
                .collect::<Vec<_>>();
            for (latest, expected) in [("speakers", Some(NO_OUTPUT)), ("speakers", Some("removed")), ("speakers", None), ("speakers", Some("speakers")), ("usb", None), ("speakers", Some("airpods"))] {
                let mut client = BufReader::new(server.accept().unwrap().0);
                let mut selected = None;
                let mut default = "speakers";
                while let Ok((seq, command)) = protocol::read_command_message(&mut client, version) {
                    let out = client.get_mut();
                    match command {
                        Command::Auth(_) => protocol::write_reply_message(out, seq, &protocol::AuthReply { version, ..Default::default() }, version),
                        Command::SetClientName(_) => protocol::write_reply_message(out, seq, &protocol::SetClientNameReply { client_id: 1 }, version),
                        Command::GetServerInfo => {
                            let info = protocol::ServerInfo { default_sink_name: Some(CString::new(default).unwrap()), ..Default::default() };
                            default = latest;
                            protocol::write_reply_message(out, seq, &info, version)
                        }
                        Command::GetSinkInfoList => protocol::write_reply_message(out, seq, &outputs, version),
                        Command::GetSourceInfoList => protocol::write_reply_message(out, seq, &protocol::SourceInfoList::new(), version),
                        Command::GetCardInfoList => protocol::write_reply_message(out, seq, &protocol::CardInfoList::new(), version),
                        Command::SetDefaultSink(name) => {
                            assert!(selected.replace(name.into_string().unwrap()).is_none());
                            if selected.as_deref() == Some("removed") { protocol::write_error(out, seq, &protocol::PulseError::AccessDenied) } else { protocol::write_ack_message(out, seq) }
                        }
                        _ => panic!("unexpected sound request"),
                    }
                    .unwrap();
                }
                assert_eq!(selected.as_deref(), expected);
            }
        });
        let automatic = || set_default_automatically_if(Kind::Output, "airpods", &|d| d.default_device(Kind::Output).is_some_and(|o| o.name == "speakers")).unwrap();
        set_default(Kind::Output, NO_OUTPUT).unwrap();
        assert!(SoundChoice::load().no_output);
        assert!(set_default(Kind::Output, "removed").is_err());
        assert!(SoundChoice::load().no_output);
        assert!(!automatic(), "Deskbar has yet to restore None");
        set_default(Kind::Output, "speakers").unwrap();
        assert!(!SoundChoice::load().no_output);
        assert!(!automatic(), "the person switched to USB while the server listed cards");
        assert!(automatic());
        peer.join().unwrap();
    }

    // Feed a private connection a complete device listing. Version 33
    // carries the availability of a port without the newer grouping data.
    fn microphone_list(version: u16, sources: protocol::SourceInfoList, stale_port: bool) -> Devices {
        device_list(version, vec![], sources, vec![], stale_port)
    }

    fn device_list(version: u16, sinks: protocol::SinkInfoList, sources: protocol::SourceInfoList, cards: protocol::CardInfoList, stale_port: bool) -> Devices {
        let server = protocol::ServerInfo { default_source_name: Some(c"jack".to_owned()), ..Default::default() };
        let mut bytes = Vec::new();
        protocol::write_reply_message(&mut bytes, 1, &server, version).unwrap();
        protocol::write_reply_message(&mut bytes, 2, &sinks, version).unwrap();
        protocol::write_reply_message(&mut bytes, 3, &sources, version).unwrap();
        if stale_port {
            // Only the active name, after the list of port names.
            let pos = bytes.windows(6).rposition(|s| s == b"plug-0").unwrap();
            bytes[pos..pos + 6].copy_from_slice(b"absent");
        }
        protocol::write_reply_message(&mut bytes, 4, &cards, version).unwrap();
        read_devices(version, &bytes).unwrap()
    }

    fn read_devices(version: u16, bytes: &[u8]) -> Result<Devices> {
        use std::io::Write as _;
        let (query, mut peer) = UnixStream::pair().unwrap();
        for socket in [&query, &peer] {
            socket.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            socket.set_write_timeout(Some(Duration::from_secs(2))).unwrap();
        }
        peer.write_all(bytes).unwrap();
        peer.shutdown(std::net::Shutdown::Write).unwrap();
        Conn { sock: BufReader::new(query), version, seq: 0 }.devices()
    }

    fn microphone(name: &str, active_port: usize, ports: &[protocol::port_info::PortAvailable]) -> protocol::SourceInfo {
        use protocol::port_info::{PortDirection, PortInfo, PortType};
        let ports = ports
            .iter()
            .enumerate()
            .map(|(i, &available)| PortInfo {
                name: CString::new(format!("plug-{i}")).unwrap(),
                description: None,
                port_type: PortType::Mic,
                dir: PortDirection::Output,
                priority: 1,
                available,
                availability_group: None,
            })
            .collect();
        protocol::SourceInfo { name: CString::new(name).unwrap(), cvolume: ChannelVolume::norm(1), active_port, ports, ..Default::default() }
    }

    #[test]
    fn a_server_without_card_listing_keeps_its_default_output_and_microphone() {
        use protocol::PulseError::{AccessDenied, NotSupported};

        let version = protocol::MAX_VERSION;
        let server = protocol::ServerInfo { default_sink_name: Some(c"speaker".to_owned()), default_source_name: Some(c"mic".to_owned()), ..Default::default() };
        let mut speaker = protocol::SinkInfo { name: c"speaker".to_owned(), card_index: Some(7), cvolume: ChannelVolume::norm(2), ..Default::default() };
        speaker.props.set_bytes(c"api.bluez5.address", "02:00:00:00:A1:07\0");
        let mut replies = Vec::new();
        protocol::write_reply_message(&mut replies, 1, &server, version).unwrap();
        protocol::write_reply_message(&mut replies, 2, &vec![speaker], version).unwrap();
        let rejected = |bytes: &[u8], seq, reason| {
            let mut bytes = bytes.to_vec();
            protocol::write_error(&mut bytes, seq, &reason).unwrap();
            read_devices(version, &bytes)
        };
        assert!(matches!(rejected(&replies, 3, NotSupported), Err(ProtocolError::ServerError(NotSupported))));
        protocol::write_reply_message(&mut replies, 3, &vec![microphone("mic", 0, &[])], version).unwrap();
        assert!(matches!(read_devices(version, &replies), Err(ProtocolError::Io(_))));
        assert!(matches!(rejected(&replies, 4, AccessDenied), Err(ProtocolError::ServerError(AccessDenied))));

        let devices = rejected(&replies, 4, NotSupported).unwrap();
        let output = devices.default_device(Kind::Output).unwrap();
        assert_eq!(output.name, "speaker");
        assert_eq!(output.bluetooth.as_ref().unwrap().address, "02:00:00:00:A1:07");
        assert_eq!(devices.default_device(Kind::Input).unwrap().name, "mic");
        assert!(devices.unplayable.is_empty());
    }

    #[test]
    fn airpods_without_a_playback_card_still_explain_the_missing_output() {
        let source = |name: &str| {
            let mut mic = microphone(name, 0, &[]);
            mic.props.set_bytes(c"api.bluez5.address", "02:00:00:00:a1:01\0");
            mic.description = Some(c"AirPods Pro Microphone".into());
            mic
        };
        let unrelated = vec![source("phone"), source("airpods_mic.02_00_00_00_A2_02")];
        assert!(microphone_list(33, unrelated, false).unplayable.is_empty());

        let devices = microphone_list(33, vec![source("airpods_mic.02_00_00_00_A1_01")], false);
        assert!(devices.outputs.is_empty());
        assert_eq!(devices.inputs.len(), 1);
        let [row] = devices.unplayable.as_slice() else { panic!("expected one AirPods explanation, got {:?}", devices.unplayable) };
        assert_eq!(row.description, "AirPods Pro");
        assert_eq!(row.why, Silence::NoWay);
        assert!(row.profile.is_none());
    }

    #[test]
    fn microphone_ports_report_an_unplugged_jack_and_notice_it_returning() {
        use protocol::port_info::PortAvailable::{No, Unknown, Yes};
        let list = |port| {
            microphone_list(
                33,
                vec![
                    microphone("jack", 0, &[port, Yes]),
                    microphone("unknown", 0, &[Unknown]),
                    microphone("built-in", 0, &[]),
                    microphone("other", 1, &[No, Yes]),
                    protocol::SourceInfo { monitor_of_sink_index: Some(1), ..microphone("monitor", 0, &[]) },
                ],
                false,
            )
        };
        let out = list(No);
        assert_eq!(out.inputs.iter().map(|i| (i.name.as_str(), i.input_unavailable)).collect::<Vec<_>>(), [("jack", true), ("unknown", false), ("built-in", false), ("other", false)]);
        assert_eq!(out.default_device(Kind::Input).unwrap().name, "jack");
        let plugged = list(Yes);
        assert!(!plugged.inputs[0].input_unavailable);
        assert_ne!(out, plugged, "the watcher would miss a port change");
        assert!(!microphone_list(23, vec![microphone("jack", 0, &[No])], false).inputs[0].input_unavailable);
    }

    #[test]
    fn microphone_ports_do_not_guess_the_first_port_when_none_is_active() {
        use protocol::port_info::PortAvailable::No;
        let listing = microphone_list(33, vec![microphone("jack", 1, &[No])], false);
        assert!(!listing.inputs[0].input_unavailable);
    }

    #[test]
    fn microphone_ports_do_not_guess_the_first_port_when_the_active_name_is_unknown() {
        use protocol::port_info::PortAvailable::No;
        let listing = microphone_list(33, vec![microphone("jack", 0, &[No])], true);
        assert!(!listing.inputs[0].input_unavailable);
    }

    // Private socket pairs start at the end of authentication. The event
    // peer accepts Subscribe or stays silent until the client gives up.
    fn subscription(answer: bool) -> (Result<Streams>, std::thread::JoinHandle<()>, UnixStream) {
        use std::io::Read as _;
        let (query, answers) = UnixStream::pair().unwrap();
        let (events, peer) = UnixStream::pair().unwrap();
        let guard = Duration::from_secs(2);
        query.set_read_timeout(Some(guard)).unwrap();
        answers.set_read_timeout(Some(guard)).unwrap();
        peer.set_read_timeout(Some(guard)).unwrap();
        events.set_read_timeout(Some(if answer { guard } else { Duration::from_millis(100) })).unwrap();
        let server = std::thread::spawn(move || {
            let mut peer = BufReader::new(peer);
            let (seq, cmd) = protocol::read_command_message(&mut peer, protocol::MAX_VERSION).unwrap();
            assert!(matches!(cmd, Command::Subscribe(_)));
            if answer {
                protocol::write_ack_message(peer.get_mut(), seq).unwrap();
            }
            let _ = peer.read(&mut [0u8]);
        });
        let connected = |socket| Conn { sock: BufReader::new(socket), version: protocol::MAX_VERSION, seq: 0 };
        (Streams::open_on(connected(query), connected(events)), server, answers)
    }

    #[test]
    fn a_silent_sound_server_cannot_hold_stream_setup() {
        use std::io::ErrorKind;
        let (opened, server, _) = subscription(false);
        let result = opened.map(drop);
        server.join().unwrap();
        assert!(matches!(&result, Err(ProtocolError::Io(e)) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut)), "{result:?}");
    }

    #[test]
    fn a_zero_stream_wait_checks_once_and_expires() {
        let (streams, server, _) = subscription(true);
        let mut streams = streams.unwrap();
        streams.until(Duration::ZERO, |_| Ok(true)).unwrap();
        let result = streams.until(Duration::ZERO, |_| Ok(false));
        drop(streams);
        server.join().unwrap();
        assert!(matches!(result, Err(ProtocolError::Invalid(_))), "{result:?}");
    }

    #[test]
    fn the_default_output_can_change_after_the_last_notification() {
        let (streams, events, query) = subscription(true);
        let mut streams = streams.unwrap();
        let answers = std::thread::spawn(move || {
            let mut peer = BufReader::new(query);
            // The first read still sees the speakers. WirePlumber then
            // finishes the switch without another PulseAudio notification.
            for output in ["speakers", "temporary"] {
                let Ok((seq, Command::GetServerInfo)) = protocol::read_command_message(&mut peer, protocol::MAX_VERSION) else { return };
                let info = protocol::ServerInfo { default_sink_name: Some(CString::new(output).unwrap()), ..Default::default() };
                protocol::write_reply_message(peer.get_mut(), seq, &info, protocol::MAX_VERSION).unwrap();
            }
        });
        let result = streams.until(Duration::from_millis(250), |s| Ok(s.default_output()? == "temporary"));
        drop(streams);
        answers.join().unwrap();
        events.join().unwrap();
        result.unwrap();
    }

    fn card(index: u32, active: &str, profiles: &[(&str, u32, u32)]) -> protocol::CardInfo {
        let mut props = protocol::Props::new();
        props.set_bytes(c"api.bluez5.address", format!("02:00:00:00:A1:{index:02}\0"));
        protocol::CardInfo {
            index,
            name: CString::new(format!("bluez_card.{index}")).unwrap(),
            props,
            active_profile: Some(CString::new(active).unwrap()),
            profiles: profiles
                .iter()
                .map(|&(name, num_sinks, available)| protocol::CardProfileInfo { name: CString::new(name).unwrap(), num_sinks, available, description: None, priority: 0, num_sources: 0 })
                .collect(),
            owner_module_index: None,
            driver: None,
            ports: Vec::new(),
        }
    }

    #[test]
    fn changing_headset_quality_keeps_playback_and_requires_a_microphone_for_calls() {
        use std::io::BufRead as _;

        for (high, available, expected) in [(true, 1, Some("a2dp-sink-aac")), (false, 1, Some("headset-head-unit-msbc")), (true, 0, None), (false, 0, None)] {
            let mut pair = card(
                2,
                if high { "headset-head-unit-msbc" } else { "a2dp-sink-aac" },
                &[
                    ("a2dp-source", 0, 1),
                    ("a2dp_sink", 0, 1),
                    ("headset-audio-gateway", 1, 1),
                    ("headset_head_unit", 1, 1),
                    ("a2dp-sink-aac", 1, if high { available } else { 1 }),
                    ("headset-head-unit-msbc", 1, if high { 1 } else { available }),
                ],
            );
            for p in &mut pair.profiles {
                p.num_sources = u32::from(matches!(p.name.as_bytes(), b"a2dp-source" | b"headset-audio-gateway" | b"headset-head-unit-msbc"));
            }
            let cards = vec![card(1, "off", &[("a2dp-sink", 1, 1)]), pair];
            let (query, mut peer) = UnixStream::pair().unwrap();
            for socket in [&query, &peer] {
                socket.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                socket.set_write_timeout(Some(Duration::from_secs(2))).unwrap();
            }
            let version = protocol::MAX_VERSION;
            protocol::write_reply_message(&mut peer, 1, &cards, version).unwrap();
            if expected.is_some() {
                protocol::write_ack_message(&mut peer, 2).unwrap();
            }
            peer.shutdown(std::net::Shutdown::Write).unwrap();
            let result = Conn { sock: BufReader::new(query), version, seq: 0 }.set_headset_quality("02:00:00:00:a1:02", high);
            let mut peer = BufReader::new(peer);
            assert!(matches!(protocol::read_command_message(&mut peer, version).unwrap().1, Command::GetCardInfoList));
            if let Some(expected) = expected {
                result.unwrap();
                let Command::SetCardProfile(change) = protocol::read_command_message(&mut peer, version).unwrap().1 else { panic!("expected a profile switch") };
                assert_eq!(change.card_name.as_deref(), Some(c"bluez_card.2"));
                assert_eq!(change.profile_name.as_bytes(), expected.as_bytes());
            } else {
                assert!(result.is_err());
                assert!(peer.fill_buf().unwrap().is_empty(), "no usable profile, so the working one must stay selected");
            }
        }
    }

    #[test]
    fn bluetooth_cards_with_no_output() {
        let music = [("a2dp-sink", 1, 1)];
        let cards = vec![
            card(1, "a2dp-sink", &music),
            card(2, "off", &[("headset-head-unit", 1, 1), ("a2dp-sink-aac", 1, 1)]),
            card(3, "off", &[("a2dp-sink", 1, 0)]),
            card(4, "headset-head-unit", &[("headset-head-unit", 1, 1)]),
            card(5, "a2dp-source", &[("a2dp-source", 0, 1), ("audio-gateway", 0, 1)]),
            card(6, "off", &[("a2dp-sink", 0, 1), ("headset_head_unit", 1, 1)]),
            card(7, "off", &[("headset_head_unit", 1, 1), ("a2dp_sink", 1, 1)]),
            card(8, "a2dp-sink", &music),
            card(9, "a2dp-sink", &music),
            card(10, "a2dp-sink", &music),
        ];
        // The first sink has only a card index. The second has an
        // explicit address that disagrees with its card index.
        let output = |index, card_index| protocol::SinkInfo {
            index,
            card_index: Some(card_index),
            name: CString::new(format!("output{index}")).unwrap(),
            cvolume: ChannelVolume::norm(2),
            ..Default::default()
        };
        let mut explicit = output(4, 2);
        explicit.props.set_bytes(c"api.bluez5.address", "02:00:00:00:a1:08\0");
        let mut mic = microphone("airpods_mic.02_00_00_00_A1_01", 0, &[]);
        mic.props.set_bytes(c"api.bluez5.address", "02:00:00:00:a1:01\0");
        let mut matching = output(5, 9);
        matching.props.set_bytes(c"api.bluez5.address", "02:00:00:00:a1:09\0");
        let mut blank = output(6, 10);
        blank.props.set_bytes(c"api.bluez5.address", "   \0");
        let mut unlinked = output(7, 99);
        unlinked.props.set_bytes(c"api.bluez5.address", "\0");
        let devices = device_list(33, vec![output(2, 1), explicit, matching, blank, unlinked], vec![mic], cards, false);
        let said: Vec<_> = devices.unplayable.iter().map(|u| (u.card.as_str(), u.why, u.profile.as_deref())).collect();
        assert_eq!(
            said,
            [
                ("bluez_card.2", Silence::Off, Some("a2dp-sink-aac")),
                ("bluez_card.3", Silence::NoWay, None),
                ("bluez_card.4", Silence::NotStarted, Some("headset-head-unit")),
                ("bluez_card.6", Silence::Off, Some("headset_head_unit")),
                ("bluez_card.7", Silence::Off, Some("a2dp_sink")),
            ]
        );
        let first = &devices.outputs[0];
        assert!(first.private);
        let bt = first.bluetooth.as_ref().unwrap();
        assert_eq!(bt.address, "02:00:00:00:A1:01");
        assert!(bt.high_quality());
        assert!(devices.outputs[1].bluetooth.as_ref().unwrap().profile.is_empty(), "a different card uses this index");
        assert!(devices.outputs[2].bluetooth.as_ref().unwrap().high_quality(), "the matching card supplies the music profile");
        assert_eq!(devices.outputs[3].bluetooth.as_ref().unwrap().address, "02:00:00:00:A1:10");
        assert!(devices.outputs[4].private, "a missing card does not make the Bluetooth output public");
    }

    use super::*;

    #[test]
    fn channel_volumes() {
        let v = channel_volume(0.5, 2);
        assert_eq!(v.channels().len(), 2);
        assert!((level(&v) - 0.5).abs() < 0.001);
        assert_eq!(channel_volume(9.0, 0).channels().len(), 1);
        assert_eq!(tidy_description("MacBook Pro J416 Speakers"), "MacBook Pro Speakers");
        assert_eq!(tidy_description("MacBook Air J413s Microphone"), "MacBook Air Microphone");
        assert_eq!(tidy_description("JBL Flip 5"), "JBL Flip 5");
    }

    /// Olo's AirPods sources listed by their model, joined so Chrome
    /// shows them as they're called; others as they are.
    #[test]
    fn airpods_listed_by_their_model() {
        assert_eq!(listed_name("AirPods Pro Microphone (Voice Processing)"), "Air\u{2060}Pods Pro Microphone (Voice Processing)");
        assert_eq!(listed_name("Ben’s AirPods Pro Microphone"), "Air\u{2060}Pods Pro Microphone");
        assert_eq!(listed_name("MacBook Pro Microphone (Voice Processing)"), "MacBook Pro Microphone (Voice Processing)");
        // (Joined already: as it is.)
        let once = listed_name("AirPods Max");
        assert_eq!(listed_name(&once), once);
    }

    /// Reads (never changes) the real server: `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn live_devices() {
        let d = devices().expect("sound server");
        for dev in d.outputs.iter().chain(&d.inputs) {
            eprintln!("{} {:?} {:?}", if dev.is_default { "*" } else { " " }, dev.description, dev.volume);
        }
        assert!(d.default_device(Kind::Output).is_some());
    }
}

#[cfg(test)]
mod live_write {
    use super::*;

    /// Write the private sound server's default input settings back.
    #[test]
    #[ignore]
    fn rewrite_input_unchanged() {
        sandbox().unwrap();
        let before = devices().unwrap();
        let mic = before.default_device(Kind::Input).expect("an input").clone();
        set_device_volume(Kind::Input, &mic.name, mic.volume.level, mic.channels).unwrap();
        set_device_muted(Kind::Input, &mic.name, mic.volume.muted).unwrap();
        set_default(Kind::Input, &mic.name).unwrap();
        let after = devices().unwrap();
        let again = after.default_device(Kind::Input).unwrap();
        assert_eq!(again.name, mic.name);
        assert_eq!(again.volume.muted, mic.volume.muted);
        assert!((again.volume.level - mic.volume.level).abs() < 0.001);
    }
}

/// Whether anything is playing (a playback stream that isn't paused),
/// told `changed` when that changes; None while there is no sound server.
/// For "switch automatically": the moment something starts to play.
pub fn watch_playing(mut changed: impl FnMut(Option<bool>)) -> ! {
    let mut last: Option<Option<bool>> = None;
    let mut report = |p: Option<bool>| {
        if last != Some(p) {
            last = Some(p);
            changed(p);
        }
    };
    loop {
        let r: Result<()> = (|| {
            let mut query = Conn::connect()?;
            let mut events = Conn::connect()?;
            events.subscribe(SubscriptionMask::SINK_INPUT)?;
            let playing = |q: &mut Conn| -> Result<bool> {
                let list: protocol::SinkInputInfoList = q.request(&Command::GetSinkInputInfoList)?;
                Ok(list.iter().any(|s| !s.corked))
            };
            report(Some(playing(&mut query)?));
            loop {
                let (_, cmd) = protocol::read_command_message(&mut events.sock, events.version)?;
                if let Command::SubscribeEvent(_) = cmd {
                    report(Some(playing(&mut query)?));
                }
            }
        })();
        if let Err(e) = r {
            tracing::debug!("sound server: {e}");
        }
        report(None);
        std::thread::sleep(Duration::from_secs(3));
    }
}

/// The apps recording from a microphone now (a call, a meeting): each
/// recording stream that isn't paused, on a source that isn't another's
/// monitor, and not Olo's own (its voice processing's stream, Olo's
/// programs: dictation, a screen recording), by its application's
/// name, told `changed` when that changes; None while there is no sound
/// server. Never returns: run it on its own thread.
pub fn watch_listening(mut changed: impl FnMut(Option<Vec<String>>)) -> ! {
    let mut last: Option<Option<Vec<String>>> = None;
    let mut report = |p: Option<Vec<String>>| {
        if last.as_ref() != Some(&p) {
            last = Some(p.clone());
            changed(p);
        }
    };
    loop {
        let r: Result<()> = (|| {
            let mut query = Conn::connect()?;
            let mut events = Conn::connect()?;
            events.subscribe(SubscriptionMask::SOURCE_OUTPUT)?;
            report(Some(listening(&mut query)?));
            loop {
                let (_, cmd) = protocol::read_command_message(&mut events.sock, events.version)?;
                if let Command::SubscribeEvent(_) = cmd {
                    // (Streams come and go in bursts as a call starts.)
                    std::thread::sleep(Duration::from_millis(30));
                    report(Some(listening(&mut query)?));
                }
            }
        })();
        if let Err(e) = r {
            tracing::debug!("sound server: {e}");
        }
        report(None);
        std::thread::sleep(Duration::from_secs(3));
    }
}

/// An app's sound on its way to an output (a sink input), as the sound
/// server has it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stream {
    /// The server's number for it (what [`Streams::move_to`] takes).
    pub index: u32,
    /// The output it plays to, by its number ([`Streams::output`]).
    pub output: u32,
    /// The process playing it, as it says.
    pub pid: Option<u32>,
    /// What it says it is ("Firefox", "Music").
    pub app: String,
    /// Whether it is playing (not paused: corked).
    pub playing: bool,
}

/// The streams playing, followed as they come and go, and moved from one
/// output to another (a window shown on AirPlay: its sound only on the
/// TV). Two connections: one waits for changes, one asks and moves.
pub struct Streams {
    query: Conn,
    events: Conn,
}

impl Streams {
    pub fn open() -> Result<Streams> {
        Self::open_on(Conn::connect()?, Conn::connect()?)
    }

    fn open_on(query: Conn, mut events: Conn) -> Result<Streams> {
        // (Outputs and the default too: the one moved to may come later,
        // the default change.)
        events.subscribe(SubscriptionMask::SINK_INPUT | SubscriptionMask::SINK | SubscriptionMask::SERVER)?;
        Ok(Streams { query, events })
    }

    /// The streams now.
    pub fn list(&mut self) -> Result<Vec<Stream>> {
        let list: protocol::SinkInputInfoList = self.query.request(&Command::GetSinkInputInfoList)?;
        Ok(list
            .iter()
            .map(|s| Stream {
                index: s.index,
                output: s.sink_index,
                pid: prop(&s.props, "application.process.id").and_then(|p| p.parse().ok()),
                app: prop(&s.props, "application.name").or_else(|| prop(&s.props, "application.process.binary")).unwrap_or_default(),
                playing: !s.corked,
            })
            .collect())
    }

    /// Wait until a stream, an output or the default changes. An error:
    /// the server went, or [`Streams::closer`]'s was called.
    pub fn wait(&mut self) -> Result<()> {
        loop {
            let (_, cmd) = protocol::read_command_message(&mut self.events.sock, self.events.version)?;
            if let Command::SubscribeEvent(_) = cmd {
                return Ok(());
            }
        }
    }

    /// [`Streams::wait`], or until `wake` (a descriptor another thread
    /// makes readable, and the caller empties) is readable: true for a
    /// change, false for `wake`. A thread that owns the streams waits
    /// here for the sound server and for what it is told, both at once.
    pub fn wait_or(&mut self, wake: std::os::fd::BorrowedFd<'_>) -> Result<bool> {
        use std::os::fd::AsRawFd as _;
        loop {
            // (A change already read in needs no wait.)
            if self.events.sock.buffer().is_empty() {
                let mut fds = [libc::pollfd { fd: self.events.sock.get_ref().as_raw_fd(), events: libc::POLLIN, revents: 0 }, libc::pollfd { fd: wake.as_raw_fd(), events: libc::POLLIN, revents: 0 }];
                // SAFETY: `fds` is two valid pollfds.
                if unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) } < 0 {
                    let e = std::io::Error::last_os_error();
                    if e.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(e.into());
                }
                if fds[1].revents != 0 {
                    return Ok(false);
                }
            }
            let (_, cmd) = protocol::read_command_message(&mut self.events.sock, self.events.version)?;
            if let Command::SubscribeEvent(_) = cmd {
                return Ok(true);
            }
        }
    }

    /// What ends a [`Streams::wait`] on another thread, now and for good.
    pub fn closer(&self) -> Result<impl Fn() + Send + Sync + 'static> {
        let sock = self.events.sock.get_ref().try_clone()?;
        Ok(move || {
            let _ = sock.shutdown(std::net::Shutdown::Both);
        })
    }

    /// Output `name`'s number, while there is one.
    pub fn output(&mut self, name: &str) -> Result<Option<u32>> {
        let sinks: protocol::SinkInfoList = self.query.request(&Command::GetSinkInfoList)?;
        Ok(sinks.iter().find(|s| s.name.as_bytes() == name.as_bytes()).map(|s| s.index))
    }

    /// The outputs, each its number and name.
    pub fn outputs(&mut self) -> Result<Vec<(u32, String)>> {
        let sinks: protocol::SinkInfoList = self.query.request(&Command::GetSinkInfoList)?;
        Ok(sinks.iter().map(|s| (s.index, s.name.to_string_lossy().into_owned())).collect())
    }

    /// The default output's volume.
    pub fn default_volume(&mut self) -> Result<Volume> {
        self.query.volume()
    }

    /// Where new sound goes: the default output's name.
    pub fn default_output(&mut self) -> Result<String> {
        let server: protocol::ServerInfo = self.query.request(&Command::GetServerInfo)?;
        Ok(server.default_sink_name.map(|s| s.to_string_lossy().into_owned()).unwrap_or_default())
    }

    /// Play stream `index` on output `output` (by name). Moved to the
    /// default output, it follows the default again (PipeWire forgets
    /// where it was sent).
    pub fn move_to(&mut self, index: u32, output: &str) -> Result<()> {
        let name = CString::new(output).map_err(|e| ProtocolError::Invalid(e.to_string()))?;
        self.query.ack(&Command::MoveSinkInput(protocol::MoveStreamParams { index: Some(index), device_index: None, device_name: Some(name) }))
    }

    /// Wait until `done` says so, looking again at each change, for
    /// `within` at most: an error after that.
    pub fn until(&mut self, within: Duration, done: impl FnMut(&mut Streams) -> Result<bool>) -> Result<()> {
        self.until_with_retry(within, done, || Ok(()))
    }

    fn until_with_retry(&mut self, within: Duration, mut done: impl FnMut(&mut Streams) -> Result<bool>, mut retry: impl FnMut() -> Result<()>) -> Result<()> {
        use std::os::fd::{AsFd as _, FromRawFd as _, OwnedFd};
        let start = std::time::Instant::now();
        // SAFETY: timerfd_create makes a descriptor, owned from here on.
        let fd = unsafe { libc::timerfd_create(libc::CLOCK_MONOTONIC, libc::TFD_CLOEXEC) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        // SAFETY: the descriptor timerfd_create made.
        let timer = unsafe { OwnedFd::from_raw_fd(fd) };
        // Pulse can signal a change before WirePlumber's choice is visible
        // to the query connection, then stay quiet. Check again while this
        // operation is pending. Notifications never reset the deadline.
        let mut checks = [25, 100, 400, 1600].map(Duration::from_millis).into_iter();
        let mut armed = Duration::ZERO;
        let mut changed = false;
        while !done(self)? {
            let elapsed = start.elapsed();
            if elapsed >= within {
                return Err(ProtocolError::Invalid(format!("the sound server didn't answer within {} s", within.as_secs())));
            }
            if elapsed >= armed {
                armed = checks.find(|&at| at > elapsed).unwrap_or(within).min(within);
                let left = armed - elapsed;
                let at = libc::itimerspec {
                    it_interval: libc::timespec { tv_sec: 0, tv_nsec: 0 },
                    it_value: libc::timespec { tv_sec: left.as_secs() as libc::time_t, tv_nsec: left.subsec_nanos() as libc::c_long },
                };
                // SAFETY: our timer and a positive one-shot interval.
                if unsafe { libc::timerfd_settime(std::os::fd::AsRawFd::as_raw_fd(&timer), 0, &at, std::ptr::null_mut()) } < 0 {
                    return Err(std::io::Error::last_os_error().into());
                }
            }
            if changed {
                retry()?;
            }
            changed = self.wait_or(timer.as_fd())?;
        }
        Ok(())
    }

    /// [`Streams::move_to`] for a stream that may have ended since it was
    /// listed: false when the server says it can't move it (gone, or one
    /// that mustn't move), which leaves the connection as it was.
    pub fn move_if_there(&mut self, index: u32, output: &str) -> Result<bool> {
        match self.move_to(index, output) {
            Ok(()) => Ok(true),
            Err(ProtocolError::ServerError(_)) => Ok(false),
            Err(e) => Err(e),
        }
    }
}

/// [`watch_listening`]'s apps, now.
fn listening(q: &mut Conn) -> Result<Vec<String>> {
    let sources: protocol::SourceInfoList = q.request(&Command::GetSourceInfoList)?;
    let monitors: std::collections::HashSet<u32> = sources.iter().filter(|s| s.monitor_of_sink_index.is_some()).map(|s| s.index).collect();
    let outputs: protocol::SourceOutputInfoList = q.request(&Command::GetSourceOutputInfoList)?;
    let mut apps: Vec<String> = outputs
        .iter()
        // (A monitor's, by its source, or as PipeWire marks one not yet
        // linked to it.)
        .filter(|o| !o.corked && !monitors.contains(&o.source_index) && prop(&o.props, "stream.capture.sink").as_deref() != Some("true"))
        .filter(|o| prop(&o.props, "node.name").as_deref() != Some(VOICE_MICROPHONE))
        .filter(|o| !prop(&o.props, "application.process.binary").is_some_and(|b| b.starts_with("olo-") || b.starts_with("olo_")))
        .map(|o| prop(&o.props, "application.name").or_else(|| prop(&o.props, "application.process.binary")).unwrap_or_else(|| "An app".to_owned()))
        .collect();
    apps.sort();
    apps.dedup();
    Ok(apps)
}

#[cfg(test)]
mod mic_mute_tests {
    /// The microphone key on this machine (`cargo test -p olo-system
    /// mic_key -- --ignored --nocapture`): muted, its light, unmuted.
    #[test]
    #[ignore]
    fn mic_key() {
        super::sandbox().unwrap();
        let led = || std::fs::read_to_string("/sys/class/leds/platform::micmute/brightness").unwrap_or_default().trim().to_owned();
        eprintln!("before: light {}", led());
        let muted = super::toggle_input_mute().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));
        eprintln!("muted {muted}: light {}", led());
        let muted = super::toggle_input_mute().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));
        eprintln!("muted {muted}: light {}", led());
    }
}

#[cfg(test)]
mod no_output_tests {
    /// Choose None on a private sound server. Sound goes nowhere and
    /// None isn't listed as a device.
    #[test]
    #[ignore]
    fn live_no_output() {
        use super::{Command, Conn, Duration, SubscriptionMask, protocol};

        super::sandbox().unwrap();
        const HANG_GUARD: Duration = Duration::from_secs(75);
        // Subscribe first so a change during the query stays queued.
        let mut events = Conn::connect().unwrap();
        events.ack(&Command::Subscribe(SubscriptionMask::SERVER | SubscriptionMask::SINK)).unwrap();
        super::set_no_output().unwrap();
        let start = std::time::Instant::now();
        while !super::devices_raw().unwrap().outputs.iter().any(|o| o.is_default && o.name == super::NO_OUTPUT) {
            let left = HANG_GUARD.checked_sub(start.elapsed()).expect("WirePlumber never made None the default");
            events.sock.get_ref().set_read_timeout(Some(left)).unwrap();
            protocol::read_command_message(&mut events.sock, events.version).expect("waiting for WirePlumber to change the output");
        }
        let d = super::devices().unwrap();
        eprintln!("no_output={} outputs={:?}", d.no_output, d.outputs.iter().map(|o| (&o.description, o.is_default)).collect::<Vec<_>>());
        assert!(d.no_output && !d.outputs.iter().any(|o| o.name == super::NO_OUTPUT));
    }
}

#[cfg(test)]
mod listening_tests {
    /// The apps recording, as a sound server says them
    /// (`OLO_LISTEN_SECONDS=N cargo test -p olo-system listening_live --
    /// --ignored --nocapture`, with `PULSE_SERVER` a private server's).
    #[test]
    #[ignore]
    fn listening_live() {
        let seconds: u64 = std::env::var("OLO_LISTEN_SECONDS").ok().and_then(|s| s.parse().ok()).unwrap_or(5);
        let start = std::time::Instant::now();
        std::thread::spawn(move || {
            super::watch_listening(move |apps| eprintln!("{:.1}: {apps:?}", start.elapsed().as_secs_f32()));
        });
        std::thread::sleep(std::time::Duration::from_secs(seconds));
    }
}

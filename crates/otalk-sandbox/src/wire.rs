//! Bounded request, broker call and response messages over one private socket.

use std::{
    collections::BTreeMap,
    io::{self, Read, Write},
    ops::Range,
    sync::Arc,
};

use anyhow::{Result, ensure};
use otalk_lang::{Interface, Span};
use otalk_runtime::{Cause, DesktopRequest, Edit, Effect, Limits, MAX_TONES, Query, Stop, TaskTimings, Thing, Tone, View};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value as J;

pub const VERSION: u32 = 2;
const HEADER: usize = 8;
const MAX: usize = 16 << 20;

// Both endpoints announce a version range and the capabilities they can
// provide. No source, state or host request precedes agreement.
const MAGIC: [u8; 4] = *b"OTWK";
const SCOPED_CALLS: u32 = 1;
const WINDOW_STATE: u32 = 2;
const ISOLATED_CHECKS: u32 = 4;
const CHECK_RESET: u32 = 8;
const WINDOW_IMPORT: u32 = 16;
const TASK_TIMINGS: u32 = 32;
const PREPARE_WINDOW: u32 = 64;
const DEFER_EMPTY_CHECKS: u32 = 128;
const DESKTOP_TASKS: u32 = 256;
const DESKTOP_CLOCK: u32 = 512;
const TONES: u32 = 1024;
const INITIAL_SETTINGS: u32 = 2048;
const WINDOW_CONTEXT: u32 = 4096;
const INITIAL_DISPLAY: u32 = 8192;
const WAKE_TIME: u32 = 1 << 14;
const KEY_RELEASE: u32 = 1 << 15;
const RENDER_WINDOW: u32 = 1 << 16;
const ADVANCE_CLOCK: u32 = 1 << 17;
const REQUIRED: u32 = SCOPED_CALLS | WINDOW_STATE | ISOLATED_CHECKS;

pub fn announce(w: &mut impl Write, prepare_window: bool, defer_empty_checks: bool) -> Result<()> {
    let mut flags = REQUIRED
        | CHECK_RESET
        | WINDOW_IMPORT
        | TASK_TIMINGS
        | DESKTOP_TASKS
        | DESKTOP_CLOCK
        | TONES
        | INITIAL_SETTINGS
        | WINDOW_CONTEXT
        | INITIAL_DISPLAY
        | WAKE_TIME
        | KEY_RELEASE
        | RENDER_WINDOW
        | ADVANCE_CLOCK;
    if prepare_window {
        flags |= PREPARE_WINDOW;
    }
    if defer_empty_checks {
        flags |= DEFER_EMPTY_CHECKS;
    }
    w.write_all(&[MAGIC, VERSION.to_be_bytes(), VERSION.to_be_bytes(), flags.to_be_bytes()].concat())?;
    Ok(())
}

pub struct Capabilities {
    pub check_reset: bool,
    pub window_import: bool,
    pub task_timings: bool,
    pub prepare_window: bool,
    pub defer_empty_checks: bool,
    pub desktop_tasks: bool,
    pub desktop_clock: bool,
    pub tones: bool,
    pub initial_settings: bool,
    pub window_context: bool,
    pub initial_display: bool,
    pub wake_time: bool,
    pub key_release: bool,
    pub render_window: bool,
    pub advance_clock: bool,
}

pub fn agree(r: &mut impl Read) -> Result<Capabilities> {
    let mut bytes = [0; 16];
    r.read_exact(&mut bytes)?;
    let word = |n| u32::from_be_bytes(bytes[n..n + 4].try_into().unwrap());
    ensure!(bytes[..4] == MAGIC && (word(4)..=word(8)).contains(&VERSION), "Incompatible worker protocol.");
    ensure!(word(12) & REQUIRED == REQUIRED, "The worker lacks required capabilities.");
    Ok(Capabilities {
        check_reset: word(12) & CHECK_RESET != 0,
        window_import: word(12) & WINDOW_IMPORT != 0,
        task_timings: word(12) & TASK_TIMINGS != 0,
        prepare_window: word(12) & PREPARE_WINDOW != 0,
        defer_empty_checks: word(12) & DEFER_EMPTY_CHECKS != 0,
        desktop_tasks: word(12) & DESKTOP_TASKS != 0,
        desktop_clock: word(12) & DESKTOP_CLOCK != 0,
        tones: word(12) & TONES != 0,
        initial_settings: word(12) & INITIAL_SETTINGS != 0,
        window_context: word(12) & WINDOW_CONTEXT != 0,
        initial_display: word(12) & INITIAL_DISPLAY != 0,
        wake_time: word(12) & WAKE_TIME != 0,
        key_release: word(12) & KEY_RELEASE != 0,
        render_window: word(12) & RENDER_WINDOW != 0,
        advance_clock: word(12) & ADVANCE_CLOCK != 0,
    })
}

#[derive(Debug)]
pub struct TooLarge;

impl std::fmt::Display for TooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("The worker message exceeds 16 MiB.")
    }
}
impl std::error::Error for TooLarge {}

pub struct Packet(Vec<u8>);
impl Write for Packet {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > HEADER + MAX - self.0.len() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, TooLarge));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub fn encode<T: Serialize>(message: &T) -> Result<Packet> {
    // Keep the header and JSON together. The first allocation has room
    // for a short reply as well as the two header words.
    let mut packet = Packet(Vec::with_capacity(128));
    packet.0.resize(HEADER, 0);
    if let Err(e) = serde_json::to_writer(&mut packet, message) {
        if e.io_error_kind() == Some(io::ErrorKind::InvalidData) {
            return Err(TooLarge.into());
        }
        return Err(e.into());
    }
    Ok(packet)
}

impl Packet {
    pub fn send(mut self, w: &mut impl Write) -> Result<()> {
        let size = (self.0.len() - HEADER) as u32;
        self.0[..4].copy_from_slice(&VERSION.to_be_bytes());
        self.0[4..HEADER].copy_from_slice(&size.to_be_bytes());
        w.write_all(&self.0)?;
        Ok(())
    }
}

pub fn send<T: Serialize>(w: &mut impl Write, message: &T) -> Result<()> {
    encode(message)?.send(w)
}

pub fn receive<T: DeserializeOwned>(r: &mut impl Read) -> Result<T> {
    Ok(serde_json::from_slice(&payload(r)?)?)
}

fn payload(r: &mut impl Read) -> Result<Vec<u8>> {
    // Reject an incompatible peer before waiting for its length word.
    let mut u = [0u8; 4];
    r.read_exact(&mut u)?;
    ensure!(u32::from_be_bytes(u) == VERSION, "The worker protocol changed.");
    r.read_exact(&mut u)?;
    let n = u32::from_be_bytes(u) as usize;
    ensure!((1..=MAX).contains(&n), "The worker message has an invalid size.");
    let mut data = vec![0u8; n];
    r.read_exact(&mut data)?;
    Ok(data)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Start {
    pub source: String,
    pub ends: usize,
    pub imports: Vec<Interface>,
    pub clock: i64,
    pub seed: u64,
    pub zone: String,
    pub isolated: bool,
    pub origins: Vec<(Span, String)>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub settings: BTreeMap<String, J>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display: Option<otalk_runtime::WindowDisplay>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowSource {
    pub source: String,
    pub ends: usize,
    pub imports: Vec<Interface>,
}

#[derive(Serialize, Deserialize)]
pub enum Preparation {
    Compiled,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Initialize {
    pub clock: i64,
    pub seed: u64,
    pub zone: String,
    pub origins: Vec<(Span, String)>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub settings: BTreeMap<String, J>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display: Option<otalk_runtime::WindowDisplay>,
}

#[derive(Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Options {
    pub clock: Option<i64>,
    pub theme: Option<(bool, BTreeMap<String, u32>)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub viewport: Option<(f64, f64)>,
    pub visible: Vec<(String, Range<usize>, Range<usize>)>,
    pub limits: Option<Limits>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Command {
    pub op: Operation,
    pub options: Options,
    pub budget_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wake_time: Option<i64>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Operation {
    Open,
    Invoke(u64, Vec<J>),
    Event(String, Vec<J>),
    Advance(i64),
    AdvanceTimed(i64),
    Key(String, bool),
    ReleaseKeys(Option<String>),
    Setting(String, J),
    Settings,
    Offer(String, Vec<J>),
    Render(f64, f64),
    RenderWindow(f64, f64),
    Restore(J, bool),
    Transfer(J, otalk_runtime::WindowContext),
    ImportWindow(J),
    Check(usize),
    ResetCheck {
        clock: i64,
        seed: u64,
        zone: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        settings: BTreeMap<String, J>,
    },
}

impl Operation {
    pub fn may_sound(&self) -> bool {
        matches!(self, Self::Invoke(..) | Self::Event(..) | Self::Key(..) | Self::Advance(_) | Self::AdvanceTimed(_))
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Answer<T = Output> {
    pub result: Result<T, Stop>,
    pub wake: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped_at: Option<i64>,
    pub trace: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty", deserialize_with = "read_tones")]
    pub tones: Vec<Tone>,
}

// Stop at the first excess cue. A worker packet can hold many more
// entries than we want to allocate in the parent.
fn read_tones<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Vec<Tone>, D::Error> {
    use serde::de::{Error as _, SeqAccess, Visitor};
    struct Tones;
    impl<'de> Visitor<'de> for Tones {
        type Value = Vec<Tone>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "up to {MAX_TONES} sound cues")
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut tones = Vec::new();
            while let Some(tone) = seq.next_element::<Tone>()? {
                if tone.wave == "quiet" && !tones.is_empty() {
                    return Err(A::Error::custom("Only the first entry can stop earlier sounds."));
                }
                if Tone::voices(&tones) >= MAX_TONES {
                    return Err(A::Error::custom("The worker returned too many sound cues."));
                }
                tone.validate().map_err(A::Error::custom)?;
                tones.push(tone);
            }
            Ok(tones)
        }
    }
    deserializer.deserialize_seq(Tones)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Output {
    Done,
    Timings(TaskTimings),
    Json(J),
    Rendered { view: Arc<View>, state: J },
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Request {
    Clock(i64),
    Begin(u64),
    Source(Vec<Span>),
    Query(Query),
    Edit(Edit, Cause),
    Effect(Effect, Cause),
    Ask(String, String, Vec<J>),
    Offer(String, String, Vec<J>, Cause),
    Kept(String, String),
    Keep(String, String, J),
    Give(String, J),
    Commit,
    Rollback,
    Select,
    Choose(String),
    Read(String),
    Save(String, String),
    Desktop(DesktopRequest),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Response {
    Ok,
    Text(String),
    Desktop(String, i64),
    Optional(Option<String>),
    Selection(Vec<String>),
    Records(Vec<Thing>),
    Json(J),
    Saved(Option<J>),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Message {
    Call(Request),
    Answer(Answer),
}

// A control occupies two JSON levels. Near the VM's depth limit the
// control tree no longer fits in the decoder's ordinary 128 levels.
// Decode the envelope, including window state, with the usual limits.
// Only the view gets the separate budget below.
pub fn worker_message(r: &mut impl Read) -> Result<Message> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    enum Frame<'a> {
        Answer(#[serde(borrow)] Answer<Render<'a>>),
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    enum Render<'a> {
        Rendered {
            #[serde(borrow)]
            view: &'a serde_json::value::RawValue,
            state: J,
        },
    }

    let data = payload(r)?;
    let original = match serde_json::from_slice(&data) {
        Ok(message) => return Ok(message),
        Err(e) if e.is_syntax() => e,
        Err(e) => return Err(e.into()),
    };
    let Ok(Frame::Answer(Answer { result: Ok(Render::Rendered { view, state }), wake, stopped_at, trace, tones })) = serde_json::from_slice(&data) else {
        return Err(original.into());
    };
    let data = view.get().as_bytes();
    if !view_fits(data) {
        return Err(original.into());
    }
    // Bound recursion before decoding this exact slice. Process::publish
    // also checks the depth and identity of every control in the result.
    let mut decoder = serde_json::Deserializer::from_slice(data);
    decoder.disable_recursion_limit();
    let view = Arc::new(View::deserialize(&mut decoder)?);
    decoder.end()?;
    let result = Ok(Output::Rendered { view, state });
    Ok(Message::Answer(Answer { result, wake, stopped_at, trace, tones }))
}

// Count only structural delimiters. Quoted text can include braces,
// escaped quotes and escaped backslashes. Serde checks the JSON grammar.
// Allow a wrapper, two levels per control and space for nested properties.
fn view_fits(data: &[u8]) -> bool {
    const MAX_NESTING: usize = 2 * View::MAX_DEPTH + 10;
    let mut depth = 0usize;
    let mut quoted = false;
    let mut bytes = data.iter().copied();
    while let Some(b) = bytes.next() {
        match b {
            b'"' => quoted = !quoted,
            b'\\' if quoted => {
                bytes.next();
            }
            b'[' | b'{' if !quoted => {
                depth += 1;
                if depth > MAX_NESTING {
                    return false;
                }
            }
            b']' | b'}' if !quoted => {
                let Some(previous) = depth.checked_sub(1) else { return false };
                depth = previous;
            }
            _ => {}
        }
    }
    !quoted && depth == 0
}

pub type Reply = std::result::Result<Response, String>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_endpoints_require_a_common_version_and_the_full_capability_set() {
        let mut greeting = Vec::new();
        announce(&mut greeting, true, true).unwrap();
        let current = agree(&mut greeting.as_slice()).unwrap();
        assert!(
            current.check_reset
                && current.window_import
                && current.task_timings
                && current.prepare_window
                && current.defer_empty_checks
                && current.desktop_tasks
                && current.desktop_clock
                && current.tones
                && current.initial_settings
                && current.window_context
                && current.initial_display
                && current.wake_time
                && current.key_release
                && current.render_window
                && current.advance_clock
        );
        let mut ordinary = Vec::new();
        announce(&mut ordinary, false, false).unwrap();
        let ordinary = agree(&mut ordinary.as_slice()).unwrap();
        assert!(!ordinary.prepare_window && !ordinary.defer_empty_checks);
        let original = [MAGIC, VERSION.to_be_bytes(), VERSION.to_be_bytes(), REQUIRED.to_be_bytes()].concat();
        let prior = agree(&mut original.as_slice()).unwrap();
        assert!(
            !prior.check_reset
                && !prior.window_import
                && !prior.task_timings
                && !prior.prepare_window
                && !prior.defer_empty_checks
                && !prior.desktop_tasks
                && !prior.desktop_clock
                && !prior.tones
                && !prior.initial_settings
                && !prior.window_context
                && !prior.initial_display
                && !prior.wake_time
                && !prior.key_release
                && !prior.render_window
                && !prior.advance_clock
        );
        let files = [MAGIC, VERSION.to_be_bytes(), VERSION.to_be_bytes(), (REQUIRED | DESKTOP_TASKS).to_be_bytes()].concat();
        let files = agree(&mut files.as_slice()).unwrap();
        assert!(files.desktop_tasks && !files.desktop_clock);
        let peer = |lo: u32, hi: u32, mask: u32| {
            let bytes = [MAGIC, lo.to_be_bytes(), hi.to_be_bytes(), mask.to_be_bytes()].concat();
            agree(&mut bytes.as_slice()).is_ok()
        };
        assert!(!peer(1, VERSION - 1, REQUIRED));
        assert!(!peer(VERSION + 1, VERSION + 2, REQUIRED));
        assert!(!peer(VERSION, VERSION, REQUIRED & !SCOPED_CALLS));
        assert!(!peer(VERSION, VERSION, REQUIRED & !WINDOW_STATE));
        assert!(!peer(VERSION, VERSION, REQUIRED & !ISOLATED_CHECKS));
        assert!(peer(VERSION - 1, VERSION + 1, REQUIRED | (1 << 31)));
        assert!(agree(&mut &greeting[..15]).is_err());
    }

    #[test]
    fn startup_packets_without_settings_match_earlier_workers() {
        let start = br#"{"source":"app A {}","ends":8,"imports":[],"clock":1,"seed":2,"zone":"UTC","isolated":true,"origins":[]}"#;
        let window = br#"{"clock":1,"seed":2,"zone":"UTC","origins":[]}"#;
        let reset = br#"{"ResetCheck":{"clock":1,"seed":2,"zone":"UTC"}}"#;
        let app: Start = serde_json::from_slice(start).unwrap();
        let init: Initialize = serde_json::from_slice(window).unwrap();
        let next: Operation = serde_json::from_slice(reset).unwrap();
        assert!(app.settings.is_empty() && init.settings.is_empty());
        assert!(app.display.is_none() && init.display.is_none());
        assert!(matches!(&next, Operation::ResetCheck { settings, .. } if settings.is_empty()));
        assert_eq!(serde_json::to_vec(&app).unwrap(), start);
        assert_eq!(serde_json::to_vec(&init).unwrap(), window);
        assert_eq!(serde_json::to_vec(&next).unwrap(), reset);
    }

    #[test]
    fn an_earlier_worker_can_report_failed_clocks_without_observing_wakes() {
        let flags = REQUIRED | TASK_TIMINGS | KEY_RELEASE | RENDER_WINDOW | ADVANCE_CLOCK;
        let peer = [MAGIC, VERSION.to_be_bytes(), VERSION.to_be_bytes(), flags.to_be_bytes()].concat();
        let features = agree(&mut peer.as_slice()).unwrap();
        assert!(features.task_timings && features.key_release && features.render_window && features.advance_clock);
        assert!(!features.wake_time);
    }

    #[test]
    fn earlier_advances_round_trip_without_the_observed_time() {
        let prior = br#"{"op":{"Advance":240},"options":{"clock":null,"theme":null,"visible":[],"limits":null},"budget_ms":1000}"#;
        let mut command: Command = serde_json::from_slice(prior).unwrap();
        assert_eq!(command.wake_time, None);
        assert_eq!(serde_json::to_vec(&command).unwrap(), prior);
        command.wake_time = Some(1000);
        let mut packet = Vec::new();
        send(&mut packet, &command).unwrap();
        let received: Command = receive(&mut packet.as_slice()).unwrap();
        assert_eq!(received.wake_time, Some(1000));
        assert!(matches!(received.op, Operation::Advance(240)));
        assert_eq!(received.budget_ms, 1000);
    }

    #[test]
    fn silent_answers_are_byte_compatible_and_sound_cues_are_bounded() {
        use serde_json::json;

        let prior = br#"{"Answer":{"result":{"Ok":"Done"},"wake":null,"trace":[]}}"#;
        let answer: Message = serde_json::from_slice(prior).unwrap();
        assert_eq!(serde_json::to_vec(&answer).unwrap(), prior);
        let Message::Answer(answer) = answer else { panic!("Expected an answer") };
        assert!(answer.tones.is_empty());
        let cue = json!({"wave":"sine", "from":440.0, "to":660.0, "length_ms":100, "volume":0.25, "delay_ms":5});
        let mut packet: J = serde_json::from_slice(prior).unwrap();
        packet["Answer"]["tones"] = json!(vec![cue.clone(); MAX_TONES]);
        let Message::Answer(accepted) = serde_json::from_value(packet.clone()).unwrap() else { panic!("Expected an answer") };
        assert_eq!(accepted.tones.len(), MAX_TONES);
        let quiet = json!({"wave":"quiet", "from":0, "to":0, "length_ms":0, "volume":0, "delay_ms":0});
        packet["Answer"]["tones"].as_array_mut().unwrap().insert(0, quiet.clone());
        assert!(serde_json::from_value::<Message>(packet.clone()).is_ok());
        packet["Answer"]["tones"] = json!([cue, quiet]);
        assert!(serde_json::from_value::<Message>(packet.clone()).is_err());
        packet["Answer"]["tones"] = json!(vec![cue.clone(); MAX_TONES + 1]);
        assert!(serde_json::from_value::<Message>(packet.clone()).is_err());
        for (field, value) in [("wave", json!("other")), ("from", json!(0)), ("volume", json!(2)), ("delay_ms", json!(-1)), ("length_ms", json!(0)), ("path", json!("file"))] {
            packet["Answer"]["tones"] = json!([cue]);
            packet["Answer"]["tones"][0][field] = value;
            assert!(serde_json::from_value::<Message>(packet.clone()).is_err(), "{field}");
        }
    }

    #[test]
    fn desktop_calls_accept_only_the_declared_arguments() {
        let capture = DesktopRequest::Capture { window: true, border: false, pointer: true, delay: 5 };
        let mut bytes = Vec::new();
        send(&mut bytes, &Request::Desktop(capture.clone())).unwrap();
        let Request::Desktop(replayed) = receive(&mut bytes.as_slice()).unwrap() else { panic!("Expected a desktop request") };
        assert_eq!(replayed, capture);
        let mut extra = serde_json::to_value(Request::Desktop(capture)).unwrap();
        extra["Desktop"]["Capture"]["path"] = "untrusted".into();
        assert!(serde_json::from_value::<Request>(extra).is_err());
    }

    #[test]
    fn shared_view_packets_match_the_owned_view_format() {
        let prior = br#"{"Rendered":{"view":{"nodes":[],"revision":27},"state":{"count":1}}}"#;
        let packet: Output = serde_json::from_slice(prior).unwrap();
        assert_eq!(serde_json::to_vec(&packet).unwrap(), prior);
        let Output::Rendered { view, .. } = packet else { panic!("Expected a window") };
        assert_eq!(Arc::try_unwrap(view).unwrap().revision, 27);
    }

    #[test]
    fn deep_replies_keep_limits_on_control_depth_and_ordinary_json() {
        fn nest(levels: usize) -> Vec<u8> {
            let text = serde_json::to_string(&r#"\"]]]}"\\[[[[{"#.repeat(80)).unwrap();
            format!("{}{text}{}", "[".repeat(levels), "]".repeat(levels)).into_bytes()
        }
        assert!(view_fits(&nest(7)));
        assert!(view_fits(&nest(128)));
        assert!(view_fits(&nest(2 * View::MAX_DEPTH + 10)));
        assert!(!view_fits(&nest(2 * View::MAX_DEPTH + 11)));
        for (start, end) in [(r#"{"Json":"#, "}"), (r#"{"Rendered":{"view":{"nodes":[],"revision":2},"state":{"$otalk":{},"extra":"#, "}}}")] {
            let mut packet = Packet(vec![0; HEADER]);
            packet.write_all(br#"{"Answer":{"result":{"Ok":"#).unwrap();
            packet.write_all(start.as_bytes()).unwrap();
            packet.write_all(&nest(130)).unwrap();
            packet.write_all(end.as_bytes()).unwrap();
            packet.write_all(br#"},"wake":null,"trace":[]}}"#).unwrap();
            let mut data = vec![];
            packet.send(&mut data).unwrap();
            assert!(worker_message(&mut data.as_slice()).is_err());
        }
    }

    #[test]
    fn check_version_and_length_before_reading_body() {
        let wrong = (VERSION + 1).to_be_bytes();
        assert!(receive::<J>(&mut wrong.as_slice()).unwrap_err().to_string().contains("protocol"));
        for (v, n) in [(VERSION + 1, 1u32), (VERSION, MAX as u32 + 1), (VERSION, u32::MAX), (VERSION, 0)] {
            let data = [v.to_be_bytes(), n.to_be_bytes()].concat();
            let e = receive::<J>(&mut data.as_slice()).unwrap_err();
            assert!(e.to_string().contains(if n == 1 { "protocol" } else { "size" }));
        }
        let mut data = Vec::new();
        send(&mut data, &J::from("Hello")).unwrap();
        assert_eq!(receive::<J>(&mut data.as_slice()).unwrap(), "Hello");
    }

    #[test]
    fn the_limit_counts_only_encoded_payload_bytes() {
        let mut text = "x".repeat(MAX - 2); // The JSON quotes take two bytes.
        let mut frame = Vec::new();
        send(&mut frame, &text).unwrap();
        assert_eq!(frame.len(), HEADER + MAX);
        assert_eq!(frame[4..HEADER], (MAX as u32).to_be_bytes());
        assert_eq!(receive::<String>(&mut frame.as_slice()).unwrap(), text);
        text.push('x');
        frame.clear();
        assert!(send(&mut frame, &text).unwrap_err().is::<TooLarge>());
        assert!(frame.is_empty());
    }

    #[test]
    fn one_write_when_possible_and_exact_framing_on_short_io() {
        struct Writer {
            bytes: Vec<u8>,
            calls: usize,
            chunk: usize,
            cancel: bool,
        }
        impl Write for Writer {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                if self.cancel && self.calls > 0 {
                    return Err(io::ErrorKind::ConnectionAborted.into());
                }
                self.calls += 1;
                let n = self.chunk.min(bytes.len());
                self.bytes.extend_from_slice(&bytes[..n]);
                Ok(n)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let expected = b"\0\0\0\x02\0\0\0\x05\"\xe6\x9c\xa8\"";
        for chunk in [expected.len(), 3, 1] {
            let mut writer = Writer { bytes: vec![], calls: 0, chunk, cancel: false };
            send(&mut writer, &"木").unwrap();
            assert_eq!(writer.calls, expected.len().div_ceil(chunk));
            assert_eq!(writer.bytes, expected);
        }
        let first = &expected[..2];
        let mut short = first.chain(&expected[2..6]).chain(&expected[6..10]).chain(&expected[10..]);
        assert_eq!(receive::<String>(&mut short).unwrap(), "木");
        for n in 0..expected.len() {
            let err = receive::<String>(&mut &expected[..n]).unwrap_err();
            assert_eq!(err.downcast_ref::<io::Error>().unwrap().kind(), io::ErrorKind::UnexpectedEof);
        }
        let mut writer = Writer { bytes: vec![], calls: 0, chunk: 6, cancel: true };
        let err = send(&mut writer, &"木").unwrap_err();
        assert_eq!(err.downcast_ref::<io::Error>().unwrap().kind(), io::ErrorKind::ConnectionAborted);
        assert_eq!(writer.bytes, expected[..6]);
    }
}

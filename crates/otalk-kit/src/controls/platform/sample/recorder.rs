use super::*;

// One stereo take at 48 kHz. The cursor is on a marker five seconds
// into the recording. The idle transport hides live recording controls.
pub(super) fn mark(n: &Node, _mode: &str) -> Option<Mark> {
    Some(match n.kind.as_str() {
        "RecordingStatus" => Mark::Text(format!("{}    {} · 48000 Hz    00:05.000 / 00:12.000", tr("Recording.wav"), tr("Stereo"))),
        "AudioZoom" => Mark::Field(tr("Fit Project").into()),
        "PlaybackButton" => Mark::Action(tr("Play")),
        "RecordButton" => Mark::Action(tr("Record")),
        "RepeatPlayback" => Mark::Toggle(tr("Loop"), false),
        "PlaybackSpeed" => Mark::Text(format!("{} 1.00×", tr("Speed"))),
        "AudioButton" => {
            let command = n.string("command");
            if matches!(command, "show-input" | "open" | "clear-clipping") {
                return None;
            }
            Mark::Action(tr(olo_sound_recorder::audio_button_label(command, true)?))
        }
        _ => return None,
    })
}

pub(super) fn detail(n: &Node, _mode: &str) -> Option<Detail> {
    use Detail::{Action, Label, Toggle, Value};
    // Node::number is for dimensions. Audio settings include negative dB.
    let amount = |key: &str, fallback: i32, min: i32, max: i32| {
        let Some(prop) = n.props.get(key) else { return Some(fallback) };
        let value = prop.as_f64()?;
        (value.fract() == 0. && (f64::from(min)..=f64::from(max)).contains(&value)).then_some(value as i32)
    };
    let db = |fallback, min, max| amount("db", fallback, min, max).map(|v| format!("{v} dB"));
    Some(match n.kind.as_str() {
        "AudioButton" if n.string("command") != "clear-clipping" => Action(tr(olo_sound_recorder::audio_button_label(n.string("command"), true)?)),
        "RecordingSource" => Value(tr("Recording source"), tr("Default microphone").into()),
        "StereoInput" => Toggle(tr("Stereo"), false),
        "InputGain" => Value(tr("Input gain"), "0 dB".into()),
        "HeadphoneMonitor" => Value(tr("Headphone monitoring"), tr("Off").into()),
        "TrackSelector" => Value(tr("Track"), format!("1 · {}", tr("Voice"))),
        "TrackName" => Value(tr("Track name"), tr("Voice").into()),
        "TrackMute" => Toggle(tr("Mute"), false),
        "TrackSolo" => Toggle(tr("Solo"), false),
        "TrackVolume" => Value(tr("Track volume"), "0 dB".into()),
        "StereoPan" => Value(tr("Pan"), "0%".into()),
        "MasterVolume" => Value(tr("Master volume"), "0 dB".into()),
        "ChannelRouting" => Value(if n.flag("selection") { tr("Selection") } else { tr("Channel routing") }, tr("Stereo").into()),
        "SelectionGain" => Value(tr("Gain"), db(3, -36, 24)?),
        "EqualizerBand" => {
            let band = match n.string("band") {
                "low" => tr("Bass"),
                "middle" => tr("Midrange"),
                "high" => tr("Treble"),
                _ => return None,
            };
            Value(band, db(0, -24, 24)?)
        }
        "CompressorThreshold" => Value(tr("Threshold"), db(-18, -60, 0)?),
        "CompressorRatio" => Value(tr("Ratio"), format!("{}:1", amount("ratio", 4, 1, 20)?)),
        "NoiseFloor" => Value(tr("Noise floor"), db(-48, -90, -12)?),
        "SilenceDuration" => {
            let ms = amount("ms", 500, 100, 3000).filter(|ms| ms % 50 == 0)?;
            Value(tr("Minimum gap"), format!("{ms} ms"))
        }
        "FramePosition" => Value(tr("Go to frame"), "240000".into()),
        "MarkerName" => Value(tr("Marker name"), tr("Welcome").into()),
        "MarkerList" => Value(tr("Markers"), format!("00:05.000   {}", tr("Welcome"))),
        "TranscriptList" => Value(tr("Transcript"), "00:05.000".into()),
        "TranscriptDetail" => Label(tr("Welcome")),
        "RecordingMetadata" => Value(tr("Title"), tr("Recording").into()),
        "RecordingFolder" => Action(tr("Choose Folder…")),
        "RecordingSearch" => Label(tr("Find recordings")),
        "RecordingList" => Value(tr("Recordings"), tr("Recording.wav").into()),
        "AudioHistory" => Value(tr("History"), tr("Start").into()),
        _ => return None,
    })
}

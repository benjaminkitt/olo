//! What the command line says: the options on it, each with what it is
//! given. It is read once from the left, so that what one option is given is
//! never taken for another: `--caption --discard` is a caption that reads
//! "--discard". A line that can't be meant is refused before any of it is
//! done, since some commands end a recording.

use std::str::FromStr;

/// What an option is given: the word after it.
#[derive(Clone, Copy)]
enum Takes {
    Nothing,
    /// This, always. (A word that begins with `--` is another option, its
    /// own forgotten: `./--name` is a file of that name.)
    Needs(&'static str),
    /// A whole number, always.
    Number,
    /// Something, or nothing where another option follows.
    Maybe,
    /// Text, whatever it says.
    Text,
}

/// The options that are given something. Every other is given nothing.
const TAKES: [(&str, Takes); 28] = [
    ("--after", Takes::Needs("the recording's or the picture's path")),
    ("--camera", Takes::Maybe),
    ("--caption", Takes::Text),
    ("--codec", Takes::Needs("h264, hevc or av1")),
    ("--controls", Takes::Maybe),
    ("--countdown", Takes::Number),
    ("--crop", Takes::Needs("X,Y,W,H (the video's pixels)")),
    ("--cut", Takes::Needs("A-B stretches in seconds")),
    ("--display", Takes::Needs("a display's name")),
    ("--encoder", Takes::Needs("auto, cpu, nvidia or vaapi")),
    ("--end", Takes::Needs("where it ends (seconds)")),
    ("--export", Takes::Needs("the video to export")),
    ("--format", Takes::Needs("mp4 or gif")),
    ("--fps", Takes::Number),
    ("--gif", Takes::Needs("the video to make a GIF of")),
    ("--keep", Takes::Needs("A-B stretches in seconds")),
    ("--mark", Takes::Text),
    ("--pointer-size", Takes::Needs("1 to 4 (times the pointer's size)")),
    ("--quality", Takes::Needs("high, medium or low")),
    ("--region", Takes::Maybe),
    ("--seconds", Takes::Needs("a number of seconds")),
    ("--sound", Takes::Needs("computer, microphone, both or none")),
    ("--start", Takes::Needs("where it starts (seconds)")),
    ("--to", Takes::Needs("the file to write")),
    ("--trim", Takes::Needs("the video to trim")),
    ("--width", Takes::Number),
    ("--window", Takes::Maybe),
    ("--zoom-to", Takes::Needs("X,Y,W,H (points from the display's top left) or out")),
];

/// What can be asked for, one to a line. (`--region` is also what a
/// recording is of, and `--silent` says of it only what it does anyway.)
const COMMANDS: [&str; 24] = [
    "--record",
    "--stop",
    "--gif",
    "--export",
    "--trim",
    "--toggle-record",
    "--start-record",
    "--pause",
    "--discard",
    "--restart",
    "--controls",
    "--saved",
    "--after",
    "--library",
    "--recordings",
    "--resume",
    "--recording",
    "--zoom-to",
    "--mark",
    "--caption",
    "--camera-bubble",
    "--pick-color",
    "--region",
    "--silent",
];

/// An option on the line.
pub struct Given<'a> {
    /// Which word of the line it is.
    pub at: usize,
    pub name: &'a str,
    /// What it is given: the next word.
    pub value: Option<&'a str>,
}

fn takes(name: &str) -> Takes {
    TAKES.iter().find(|(n, _)| *n == name).map_or(Takes::Nothing, |(_, takes)| *takes)
}

/// The options on the line, in order. (Any other word is passed over.)
fn given(args: &[String]) -> impl Iterator<Item = Given<'_>> {
    let mut next = 0;
    std::iter::from_fn(move || {
        while !args.get(next)?.starts_with("--") {
            next += 1;
        }
        let (at, name) = (next, args[next].as_str());
        let word = args.get(at + 1).map(String::as_str);
        let value = match takes(name) {
            Takes::Nothing => None,
            Takes::Text => word,
            Takes::Needs(_) | Takes::Number | Takes::Maybe => word.filter(|w| !w.starts_with("--")),
        };
        next += 1 + usize::from(value.is_some());
        Some(Given { at, name, value })
    })
}

/// The option `name`, if it is on the line.
pub fn find<'a>(args: &'a [String], name: &str) -> Option<Given<'a>> {
    given(args).find(|g| g.name == name)
}

pub fn has(args: &[String], name: &str) -> bool {
    find(args, name).is_some()
}

/// What the option `name` is given.
pub fn value<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    find(args, name)?.value
}

/// The number the option `name` is given.
pub fn number<T: FromStr>(args: &[String], name: &str) -> Result<Option<T>, String> {
    value(args, name).map(str::parse).transpose().map_err(|_| format!("{name} takes a number"))
}

/// What the line asks for (None: Screenshot's window), or why it can't be
/// meant.
pub fn command(args: &[String]) -> Result<Option<&'static str>, String> {
    for g in given(args) {
        match (takes(g.name), g.value) {
            (Takes::Needs(what), None | Some("")) => return Err(format!("{} needs {what}", g.name)),
            (Takes::Number, None) => return Err(format!("{} takes a number", g.name)),
            (Takes::Number, Some(n)) if n.parse::<u32>().is_err() => return Err(format!("{} takes a number", g.name)),
            (Takes::Nothing, _) => {}
            // (Only the first would be read, and nothing said of the other.)
            _ if find(args, g.name).is_some_and(|first| first.at != g.at) => return Err(format!("{} can be given only once", g.name)),
            _ => {}
        }
    }
    // (Taken for no window at all, it would be of the active one, or of the
    // whole screen.)
    if value(args, "--window").is_some_and(|id| id.parse::<olo_protocol::WindowId>().is_err()) {
        return Err("--window takes a window's id".into());
    }
    if number::<f64>(args, "--seconds")?.is_some_and(|seconds| !seconds.is_finite()) {
        return Err("--seconds takes a number of seconds".into());
    }
    let asked: Vec<&'static str> = COMMANDS.into_iter().filter(|c| has(args, c)).collect();
    let command = match asked[..] {
        [] => None,
        [command] | [command @ ("--record" | "--toggle-record" | "--start-record"), "--region"] | [command @ "--region", "--silent"] => Some(command),
        [one, other, ..] => return Err(format!("{one} and {other} are two commands, and a line takes one: nothing was done")),
    };
    // A picture is of the display that the pointer is on, or of what is
    // dragged out. (No command: Screenshot's window, which takes one.)
    if matches!(command, None | Some("--silent" | "--region")) {
        if value(args, "--region").is_some() {
            return Err("--region takes X,Y,W,H only for a recording: for a picture, it is dragged out".into());
        }
        if has(args, "--display") {
            return Err("--display is for a recording: a picture is of the display that the pointer is on".into());
        }
    }
    Ok(command)
}

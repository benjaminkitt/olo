//! What a group of shortcuts can be finished with, shown while it waits
//! for its second chord (app_server's `chord`: ⌃⌥⌘Z begins Zoom's, and
//! Z, V, H or B picks from it). app_server starts `olo-palette --chord
//! FIRST [OUTPUT]` once a group has waited a moment (keys typed straight
//! through show nothing), which hands it to the running copy: a small
//! panel at the foot of the display, the group's name, each second key
//! on a cap and what it does, as the shortcuts sheet names them.
//!
//! It takes no keys and no pointer: app_server has the keyboard's next
//! key (it picks, or lets go), and the panel goes when app_server says
//! the group waits no more (`Event::Chord`), or it has waited as long
//! as a group can. Agents read it as any window: a heading and a label
//! a key ("V: Zoom vertically").

use std::time::Duration;

use olo_kit::{Proxy, WindowHandle};
pub use olo_kit::chord_panel::Panel;
use olo_protocol::{ChordInfo, Client, Event, EventKind, Reply, Request};

/// What `--chord` asked for: the first chord, as profiles write it, and
/// the display to show on.
#[derive(Debug, Clone, PartialEq)]
pub struct Ask {
    pub first: String,
    pub output: Option<String>,
}

impl Ask {
    pub fn parse(args: &[String]) -> Option<Ask> {
        let i = args.iter().position(|a| a == "--chord")?;
        Some(Ask { first: args.get(i + 1)?.clone(), output: args.get(i + 2).filter(|o| !o.starts_with("--")).cloned() })
    }
}

/// A group that's waiting, to show; and which asking it was.
pub struct Learned {
    pub info: ChordInfo,
    pub output: Option<String>,
    pub turn: u64,
}

/// The group asked about at `turn` waits no more.
pub struct Ended(pub u64);

/// How long a panel stays at the most: as long as a group waits
/// (app_server's `keymap::CHORD_WAIT`) and a little, in case its word
/// that it ended never came.
const STAYS: Duration = olo_protocol::shortcuts::CHORD_WAIT.saturating_add(Duration::from_millis(500));

/// Learn what `ask`'s chord begins and send [`Learned`] if it's still
/// waiting, then [`Ended`] when app_server says it is no longer.
pub fn learn(ask: Ask, turn: u64, proxy: Proxy) {
    let _ = std::thread::Builder::new().name("palette-chord".into()).spawn(move || {
        // Listening before asking: an end that came between the two is
        // heard.
        let Some(events) = Client::connect().ok().and_then(|c| c.into_events_of(&[EventKind::Chord]).ok()) else { return };
        let info = match Client::connect().ok().and_then(|mut c| c.request(&Request::Chord { first: Some(ask.first.clone()) }).ok()) {
            Some(Reply::Chord { chord }) if chord.waiting && !chord.options.is_empty() => chord,
            _ => return,
        };
        proxy.send(Learned { info, output: ask.output, turn });
        let late = proxy.clone();
        let _ = std::thread::Builder::new().name("palette-chord-late".into()).spawn(move || {
            std::thread::sleep(STAYS);
            late.send(Ended(turn));
        });
        for e in events.flatten() {
            if matches!(e, Event::Chord { .. }) {
                proxy.send(Ended(turn));
                break;
            }
        }
    });
}

pub fn open(learned: Learned) -> WindowHandle<Panel> {
    Panel::new(learned.info).open(learned.output)
}

#[cfg(test)]
#[path = "../../../tools/dev/test_child.rs"]
mod test_child;
#[cfg(test)]
#[path = "../../../tools/dev/test_live.rs"]
mod test_live;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "live: two-part shortcuts on a private desktop with Kache and Weather"]
    fn the_palette_follows_the_waiting_chord() {
        use std::{
            process::Command,
            time::{Duration, Instant},
        };
        let target = test_live::desktop_target();
        for app in ["olo-app-server", "olo-bus", "olo-kache", "olo-palette", "olo-weather"] {
            if !target.join("debug").join(app).is_file() {
                eprintln!("not tried: {app} is missing. Run tools/dev/test-changed for the palette.");
                return;
            }
        }
        let mut child = Command::new("/usr/bin/python3")
            .args(["-I", "../../tools/dev/chord-check"])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("TMPDIR", std::env::var_os("TMPDIR").unwrap_or_else(|| "/var/tmp".into()))
            .env("CARGO_TARGET_DIR", target)
            .env("TSESSION_PROFILE", "debug")
            .env("OLO_DATA", concat!(env!("CARGO_MANIFEST_DIR"), "/../../data"))
            .env("OLO_LANGUAGE", "en")
            .env("OLO_REALTIME", "0")
            .spawn()
            .unwrap();
        assert!(test_child::wait(&mut child, Instant::now() + Duration::from_secs(240)).success());
    }

    #[test]
    fn asks() {
        let args = |s: &str| s.split(' ').map(str::to_owned).collect::<Vec<_>>();
        assert_eq!(Ask::parse(&args("--chord Ctrl+Alt+Cmd+Z DP-2")), Some(Ask { first: "Ctrl+Alt+Cmd+Z".into(), output: Some("DP-2".into()) }));
        assert_eq!(Ask::parse(&args("--chord Ctrl+Alt+Cmd+Z")), Some(Ask { first: "Ctrl+Alt+Cmd+Z".into(), output: None }));
        assert_eq!(Ask::parse(&args("--toggle")), None);
    }
}

//! A receiver, as it announces itself: what it is and what it takes,
//! from its service's TXT record. An AirPlay one's names and bits are
//! Apple's, as others have written them down
//! (openairplay.github.io/airplay-spec); a Chromecast's are Google
//! Cast's, whose own sender reads the same ones (Open Screen's
//! `cast/common/public/receiver_info`).

use std::net::IpAddr;

use olo_protocol::airplay::Speaks;
use serde::Serialize;

use crate::{browse::Service, legible};

/// What kind of thing a receiver is, by the model it says.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    AppleTv,
    Mac,
    /// A HomePod or another speaker: sound alone.
    Speaker,
    /// A television or a box with AirPlay built in, not Apple's.
    Television,
    /// Anything with a screen that speaks Google Cast: a Chromecast, a
    /// television or a smart display with it built in. (A speaker that
    /// speaks it is a [`Kind::Speaker`].)
    Chromecast,
}

/// What a Cast receiver says it can do (`ca`), as far as it matters here.
const CAST_SHOWS: u64 = 1;
const CAST_SOUNDS: u64 = 1 << 2;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Receiver {
    /// The name people gave it ("Living Room").
    pub name: String,
    /// AirPlay, or Google Cast.
    pub speaks: Speaks,
    pub kind: Kind,
    /// Its model as it says it ("AppleTV14,1", "Mac16,8").
    pub model: String,
    pub host: String,
    pub port: u16,
    pub addrs: Vec<IpAddr>,
    /// Its id (a MAC address's form; a Chromecast's, 32 hexadecimal
    /// digits), the same whatever it's named.
    pub device_id: String,
    /// What it can do: AirPlay's 64 bits of it, or Cast's.
    pub features: u64,
    /// How it is now (AirPlay's status flags).
    pub flags: u32,
    /// The version of AirPlay it runs (`srcvers`); of Cast (`ve`).
    pub version: String,
    /// Plays a video it's given the address of (its picture and sound
    /// as they are: the receiver fetches and decodes it itself).
    pub plays_video: bool,
    /// Can show Olo’s screen stream, by mirroring or HTTP Live Streaming.
    pub shows_screens: bool,
    /// Plays sound.
    pub plays_sound: bool,
    /// Wants to be paired with before it takes anything (a code it
    /// shows, typed here once), or a password.
    pub asks_to_pair: bool,
    /// Has only the AirPlay from before AirPlay 2, which pairs another
    /// way (an Apple TV of the third generation, an app that says it is
    /// one), and is played on another way too ([`crate::older`]).
    pub older: bool,
}

/// The features that come with AirPlay 2, any of which says its pairing
/// is there: its media control (38), pairing as part of the system (43),
/// HomeKit's (46), the same without a code (48), and the one way to set
/// up them all (51). pyatv goes by 38 and 48.
const AIRPLAY_2: [u32; 5] = [38, 43, 46, 48, 51];

impl Receiver {
    /// Where it's reached: its IPv4 address where it has one (a film's
    /// address is given to it with ours in it, and a link-local IPv6 one
    /// means nothing over there).
    pub fn at(&self) -> Option<std::net::SocketAddr> {
        let addr = self.addrs.iter().find(|a| a.is_ipv4()).or(self.addrs.first())?;
        Some(std::net::SocketAddr::new(*addr, self.port))
    }

    /// A receiver of a test's own, at an address: an Apple TV by what it
    /// says, taking a film and wanting to be paired with first.
    pub fn of_a_test(name: &str, at: std::net::SocketAddr) -> Receiver {
        // (An id from its name, so two of them are two.)
        let n = name.bytes().fold(0u32, |n, b| n.wrapping_mul(31).wrapping_add(u32::from(b)));
        Receiver {
            name: name.to_owned(),
            speaks: Speaks::AirPlay,
            kind: Kind::AppleTv,
            model: "AppleTV14,1".into(),
            host: "localhost".into(),
            port: at.port(),
            addrs: vec![at.ip()],
            device_id: format!("02:00:{:02X}:{:02X}:{:02X}:{:02X}", n >> 24, n >> 16 & 0xff, n >> 8 & 0xff, n & 0xff),
            features: 1 | 1 << 7 | 1 << 9,
            flags: 1 << 9,
            version: "870.14.1".into(),
            plays_video: true,
            shows_screens: true,
            plays_sound: true,
            asks_to_pair: true,
            older: false,
        }
    }

    /// A Chromecast of a test's own, at an address (its id ends in the
    /// port: two may have one name).
    pub fn of_a_test_cast(name: &str, at: std::net::SocketAddr) -> Receiver {
        let n = name.bytes().fold(0u128, |n, b| n.wrapping_mul(31).wrapping_add(u128::from(b))) << 16 | u128::from(at.port());
        Receiver {
            speaks: Speaks::Cast,
            kind: Kind::Chromecast,
            model: "Chromecast".into(),
            device_id: format!("{n:032x}"),
            features: CAST_SHOWS | CAST_SOUNDS,
            flags: 0,
            version: "05".into(),
            asks_to_pair: false,
            ..Receiver::of_a_test(name, at)
        }
    }

    /// A Cast receiver, from what it says of itself (`_googlecast._tcp`):
    /// `fn` its name (its service's own is its model and id), `md` its
    /// model, `id`, and `ca`, what it can do. Any sender on its network
    /// may use one: it asks for no pairing.
    pub fn of_cast(s: &Service) -> Receiver {
        let get = |k: &str| s.txt.get(k).map(|v| legible(v)).unwrap_or_default();
        let can = get("ca").parse::<u64>().ok();
        // (One that doesn't say has a screen: the first ones didn't.)
        let shows = can.is_none_or(|c| c & CAST_SHOWS != 0);
        Receiver {
            name: Some(get("fn")).filter(|n| !n.is_empty()).unwrap_or_else(|| legible(&s.name)),
            speaks: Speaks::Cast,
            kind: if shows { Kind::Chromecast } else { Kind::Speaker },
            model: get("md"),
            host: legible(&s.host),
            port: s.port,
            addrs: s.addrs.clone(),
            device_id: get("id"),
            features: can.unwrap_or(CAST_SHOWS | CAST_SOUNDS),
            flags: 0,
            version: get("ve"),
            plays_video: shows,
            shows_screens: shows,
            plays_sound: can.is_none_or(|c| c & CAST_SOUNDS != 0),
            asks_to_pair: false,
            older: false,
        }
    }

    pub fn of(s: &Service) -> Receiver {
        let get = |k: &str| s.txt.get(k).map(|v| legible(v)).unwrap_or_default();
        // Removing control characters can turn malformed digits into a
        // different, valid feature word. Read the original values.
        let (features, whole) = features(s.txt.get("features").map_or("", String::as_str));
        let flags = s.txt.get("flags").and_then(|flags| hex(flags)).unwrap_or(0);
        let model = get("model");
        let bit = |n: u32| features >> n & 1 == 1;
        // Incomplete feature words cannot rule out AirPlay 2.
        let older = whole && features != 0 && !AIRPLAY_2.into_iter().any(bit);
        Receiver {
            name: legible(&s.name),
            speaks: Speaks::AirPlay,
            kind: kind(&model, features),
            host: legible(&s.host),
            port: s.port,
            addrs: s.addrs.clone(),
            device_id: get("deviceid"),
            version: get("srcvers"),
            // Video (0), by HTTP Live Streaming (4), or the newer way (49).
            plays_video: bit(0) || bit(4) || bit(49),
            // Olo sends a live playlist to older receivers. Their
            // mirroring feature alone cannot display that stream.
            shows_screens: if older { bit(4) } else { bit(7) },
            plays_sound: bit(9),
            // A PIN (3), a password (7), pairing once (9), or HomeKit's
            // say on who may (10).
            asks_to_pair: flags & (1 << 3 | 1 << 7 | 1 << 9 | 1 << 10) != 0,
            older,
            features,
            flags,
            model,
        }
    }
}

fn kind(model: &str, features: u64) -> Kind {
    if model.starts_with("AppleTV") {
        Kind::AppleTv
    } else if model.starts_with("Mac") || model.starts_with("iMac") {
        Kind::Mac
    } else if model.starts_with("AudioAccessory") || features >> 7 & 1 == 0 && features & 0b1_0001 == 0 {
        // (A HomePod, or anything that shows nothing.)
        Kind::Speaker
    } else {
        Kind::Television
    }
}

/// "0x4A7FDFD5,0x3C177FDE": the low half, then the high, which an older
/// receiver may leave out. A half that can't be read is 0. Whether every
/// part of it was read, too.
fn features(said: &str) -> (u64, bool) {
    let mut halves = said.split(',').map(hex);
    let low = halves.next().flatten();
    let high = halves.next().unwrap_or(Some(0));
    let whole = low.is_some() && high.is_some() && halves.next().is_none();
    (u64::from(high.unwrap_or(0)) << 32 | u64::from(low.unwrap_or(0)), whole)
}

fn hex(s: &str) -> Option<u32> {
    // Receivers can leave space around the comma between feature words.
    let s = s.trim();
    let digits = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")).unwrap_or(s);
    if !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u32::from_str_radix(digits, 16).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn said(name: &str, txt: &[(&str, &str)]) -> Receiver {
        Receiver::of(&Service {
            name: name.into(),
            host: "h.local".into(),
            port: 7000,
            addrs: vec!["10.0.0.7".parse().unwrap()],
            txt: txt.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect(),
        })
    }

    /// What three kinds of receiver say of themselves (their TXT records
    /// as such devices send them), read.
    #[test]
    fn what_a_receiver_says_of_itself() {
        let tv = said("Front Room", &[("model", "AppleTV14,1"), ("features", "0x4A7FDFD5,0x3C177FDE"), ("flags", "0x244"), ("srcvers", "1005.13.2"), ("deviceid", "AA:BB:CC:DD:EE:FF")]);
        assert_eq!((tv.kind, tv.plays_video, tv.shows_screens, tv.plays_sound, tv.asks_to_pair), (Kind::AppleTv, true, true, true, true));
        assert_eq!((tv.features, tv.flags, tv.version.as_str(), tv.device_id.as_str()), (0x3C177FDE_4A7FDFD5, 0x244, "1005.13.2", "AA:BB:CC:DD:EE:FF"));
        let mac = said("Studio", &[("model", "Mac16,8"), ("features", "0x4A7FCFD5,0x38174FCE"), ("flags", "0x204")]);
        assert_eq!((mac.kind, mac.plays_video, mac.shows_screens, mac.asks_to_pair), (Kind::Mac, true, true, true));
        // A television with AirPlay built in: no first-version video, but
        // HLS and the newer way.
        let set = said("Den", &[("model", "DU80MD_PML"), ("features", "0x7F8AD0,0x38BCF46"), ("flags", "0x244")]);
        assert_eq!((set.kind, set.plays_video, set.shows_screens), (Kind::Television, true, true));
        // A speaker: sound alone, and nothing asked.
        let speaker = said("Kitchen", &[("model", "AudioAccessory5,1"), ("features", "0x4A7FCA00,0x3C356BD0"), ("flags", "0x4")]);
        assert_eq!((speaker.kind, speaker.shows_screens, speaker.plays_sound, speaker.asks_to_pair), (Kind::Speaker, false, true, false));
        assert!([&tv, &mac, &set, &speaker].iter().all(|r| !r.older));
        // An Apple TV of the third generation, as an app says it is one.
        let old = said("Phone", &[("model", "AppleTV3,1"), ("features", "0x5A7FFFF7,0xE"), ("flags", "0x24c"), ("srcvers", "220.68")]);
        assert_eq!((old.kind, old.plays_video, old.shows_screens, old.asks_to_pair, old.older), (Kind::AppleTv, true, true, true, true));
        // Olo sends a playlist to an older receiver and a mirror stream to a newer one.
        for (features, older, offered) in [("0x10", true, true), ("0x80", true, false), ("0x10,0x40", false, false), ("0x80,0x40", false, true)] {
            let r = said("Hall", &[("features", features)]);
            assert_eq!((r.older, r.shows_screens), (older, offered), "{features}");
        }
        // What a Chromecast, a speaker with Cast in it and one that says
        // little say.
        let cast = |name: &str, txt: &[(&str, &str)]| {
            Receiver::of_cast(&Service {
                name: name.into(),
                host: "h.local".into(),
                port: 8009,
                addrs: vec!["10.0.0.8".parse().unwrap()],
                txt: txt.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect(),
            })
        };
        let id = "0123456789abcdef0123456789abcdef";
        let tv = cast("Chromecast-0123456789abcdef0123456789abcdef", &[("id", id), ("ve", "05"), ("md", "Chromecast"), ("fn", "Living Room"), ("ca", "201221"), ("st", "0"), ("rs", "")]);
        assert_eq!((tv.name.as_str(), tv.kind, tv.speaks, tv.device_id.as_str()), ("Living Room", Kind::Chromecast, Speaks::Cast, id));
        assert_eq!((tv.plays_video, tv.shows_screens, tv.plays_sound, tv.asks_to_pair), (true, true, true, false));
        let speaker = cast("Google-Home-Mini-1", &[("md", "Google Home Mini"), ("fn", "Kitchen"), ("ca", "199172")]);
        assert_eq!((speaker.kind, speaker.shows_screens, speaker.plays_sound), (Kind::Speaker, false, true));
        // A name that would clear a terminal and colour what follows.
        let loud = cast("Chromecast-2", &[("fn", "Den\u{1b}[2J\u{9b}31m"), ("md", "TV\u{7}")]);
        assert_eq!((loud.name.as_str(), loud.model.as_str()), ("Den[2J31m", "TV"));
        let bare = cast("Chromecast-1", &[]);
        assert_eq!((bare.name.as_str(), bare.kind, bare.shows_screens), ("Chromecast-1", Kind::Chromecast, true));
        // One that says nothing of itself is still one to list.
        let bare = said("Bare", &[]);
        assert_eq!((bare.features, bare.flags, bare.plays_video, bare.asks_to_pair, bare.older), (0, 0, false, false, false));
        // Older only by features that can all be read: any other receiver
        // may have AirPlay 2.
        let older = |features| said("Hall", &[("features", features)]).older;
        for features in ["0x5A7FFFF7", "0x5A7FFFF7,0xE", " 0X5A7FFFF7 , 0xe "] {
            assert!(older(features), "{features}");
        }
        for features in ["", "0x0", "+1", "0x+1", "0x1,+E", "0x1\n2", "0x4A7FDFD5,0x3C177FDE", "0x4A7FDFD5,0xZZ", "0x4A7FDFD5,", "0x3C177FDE4A7FDFD5", "0x5A7FFFF7,0x10000000E", "0x5A7FFFF7,0xE,0x40"]
        {
            assert!(!older(features), "{features}");
        }
        assert!(said("Hall", &[("flags", " 0X200 ")]).asks_to_pair);
        assert!(!said("Hall", &[("flags", "0x+200")]).asks_to_pair);
    }
}

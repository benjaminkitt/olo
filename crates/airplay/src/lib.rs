//! Sending to receivers in the room: AirPlay's (an Apple TV, a Mac, a
//! television with AirPlay built in) and Google Cast's (a Chromecast, a
//! television with it built in: [`cast`]). (AirPlay's: Ben, 2026-11-12,
//! "add airplay support to olo so that i can broadcast/stream either a
//! specific window, a specific workspace, an agent screen or a video
//! file to an airplay compatible display/receiver". docs/TODO.md has the
//! plan and what is and isn't open to a sender that isn't Apple's.)
//!
//! AirPlay's so far: finding the receivers, pairing with one, and
//! playing a film on one. They announce themselves by mDNS (`_airplay._tcp`), which
//! this asks itself ([`dns`], [`browse`]: no Avahi, no tool), and each
//! says in its announcement what it is and what it takes ([`Receiver`]).
//! Every one of today's wants to be paired with before it takes anything
//! ([`pairing`]: HomeKit's, with the code it shows). A film is played by
//! its address ([`play`]): the receiver fetches it, from this computer
//! or from the web, and plays the file's own picture and sound. One from
//! before AirPlay 2 pairs and plays the way it had then ([`older`]).
//!
//! Nothing here is ever tried against a real receiver by a test, nor
//! against the network a test happens to be on: a test answers its own
//! questions (a responder of its own on the loopback, `Via`).

pub mod browse;
pub mod cast;
pub mod dns;
pub mod kept;
pub mod mirror;
pub mod older;
pub mod pairing;
pub mod play;
mod receiver;
#[cfg(test)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

pub use browse::{Service, Via, browse};
pub use olo_protocol::airplay::{Speaks, legible};
pub use receiver::{Kind, Receiver};

/// AirPlay's service, as receivers announce it.
pub const SERVICE: &str = "_airplay._tcp";

/// A test's own receivers, in place of the network's:
/// "Front Room=127.0.0.1:7000;Den=cast:127.0.0.1:8009" (`cast:`, a
/// Chromecast). The features an AirPlay one announces can follow its
/// address, after a space ("Den=127.0.0.1:7001 0x5A7FFFF7,0xE"), and a
/// Chromecast's id ("Den=cast:127.0.0.1:8009 id=", one with none). With it
/// set the network is never asked (a window looked at headless finds a
/// receiver of the test's own, and nobody else's).
pub const RECEIVERS_ENV: &str = "OLO_AIRPLAY_RECEIVERS";

/// The receivers that answer within `wait` on the networks this
/// computer is on, by name (those of one name by what they speak, then
/// by id): AirPlay's and Chromecasts, both asked for at once. Blocks for
/// `wait`: off a looper.
pub fn receivers(wait: std::time::Duration) -> std::io::Result<Vec<Receiver>> {
    let mut found: Vec<Receiver> = match std::env::var(RECEIVERS_ENV) {
        Ok(given) => of_a_test(&given),
        Err(_) => {
            let via = Via::lan();
            let casts = {
                let via = via.clone();
                std::thread::Builder::new().name("cast-browse".into()).spawn(move || browse(cast::SERVICE, wait, &via))?
            };
            let mut found: Vec<Receiver> = browse(SERVICE, wait, &via)?.iter().map(Receiver::of).collect();
            match casts.join() {
                Ok(casts) => found.extend(casts?.iter().map(Receiver::of_cast)),
                Err(_) => return Err(std::io::Error::other("asking for Chromecasts failed")),
            }
            found
        }
    };
    // (In the menus' order: `olo_protocol::airplay::paired`'s.)
    found.sort_by_cached_key(|r| (r.name.to_lowercase(), !r.speaks.is_airplay(), r.device_id.clone()));
    Ok(found)
}

fn of_a_test(given: &str) -> Vec<Receiver> {
    use std::net::ToSocketAddrs as _;
    let one = |(name, said): (&str, &str)| {
        let said = said.trim();
        let (at, features) = said.split_once(char::is_whitespace).map_or((said, None), |(at, features)| (at, Some(features)));
        if let Some(at) = at.strip_prefix("cast:") {
            let r = Receiver::of_a_test_cast(name.trim(), at.to_socket_addrs().ok()?.next()?);
            let Some(id) = features.and_then(|f| f.strip_prefix("id=")) else { return Some(r) };
            return Some(Receiver { device_id: id.to_owned(), ..r });
        }
        let r = Receiver::of_a_test(name.trim(), at.to_socket_addrs().ok()?.next()?);
        let Some(features) = features else { return Some(r) };
        // (Read as a real one's announcement is.)
        let txt = [("model", r.model), ("deviceid", r.device_id), ("srcvers", r.version), ("features", features.into()), ("flags", format!("{:#x}", r.flags))];
        Some(Receiver::of(&Service { name: r.name, host: r.host, port: r.port, addrs: r.addrs, txt: txt.map(|(k, v)| (k.to_owned(), v)).into() }))
    };
    given.split(';').filter_map(|r| r.split_once('=')).filter_map(one).collect()
}

/// What a receiver lists this computer as.
pub fn our_name() -> String {
    let host = std::fs::read_to_string("/proc/sys/kernel/hostname").map(|h| h.trim().to_owned()).unwrap_or_default();
    if host.is_empty() { "Olo".into() } else { format!("Olo on {host}") }
}

/// A pairing begun: the receiver is showing its code, and waits for it
/// to be typed here ([`Pairing::finish`]). Dropped, the receiver takes
/// its code down.
pub struct Pairing {
    way: Way,
    device_id: String,
    name: String,
}

/// HomeKit's pairing, or the one before it.
enum Way {
    HomeKit(pairing::Http, pairing::Setup),
    Older(older::Setup),
}

impl Pairing {
    /// Ask the receiver at `at` to show its code; `older`: it's one from
    /// before AirPlay 2 ([`Receiver::older`]). Blocks while it answers
    /// (`wait` at most for each step): off a looper.
    pub fn begin(at: std::net::SocketAddr, older: bool, device_id: &str, name: &str, wait: std::time::Duration) -> Result<Pairing, pairing::Error> {
        let way = if older {
            Way::Older(older::Setup::begin(older::Link::connect(at, wait)?)?)
        } else {
            let mut http = pairing::Http::connect(at, wait)?;
            let setup = pairing::Setup::begin(&mut http)?;
            Way::HomeKit(http, setup)
        };
        Ok(Pairing { way, device_id: device_id.to_owned(), name: name.to_owned() })
    }

    /// The code it shows, typed: paired, and the pairing kept. Whether
    /// the receiver signed for its key as HomeKit says (one that didn't
    /// is paired with all the same). Blocks: off a looper.
    pub fn finish(self, code: &str) -> Result<bool, String> {
        self.finish_with(code, true)
    }

    /// Preferences and discovery must be able to identify the receiver
    /// again. Only the command with an explicit address can skip that.
    pub fn finish_for_menu(self, code: &str) -> Result<bool, String> {
        self.finish_with(code, false)
    }

    fn finish_with(self, code: &str, allow_address_only: bool) -> Result<bool, String> {
        let (proof, line, theirs, signed) = match self.way {
            Way::HomeKit(mut http, setup) => {
                let paired = setup.finish(&mut http, code, &our_name()).map_err(|e| e.to_string())?;
                let c = paired.credentials;
                let (line, theirs) = (c.to_line(), String::from_utf8_lossy(&c.receiver_id).into_owned());
                (kept::Proof::HomeKit(c), line, theirs, paired.signed)
            }
            // (It gives itself no id.)
            Way::Older(setup) => {
                let paired = setup.finish(code).map_err(|e| e.to_string())?;
                let line = paired.credentials.to_line();
                (kept::Proof::Older(paired.credentials), line, String::new(), paired.signed)
            }
        };
        // (One that announced no id, or was found by its address: the one
        // it gave in pairing, and what it's kept as by that.)
        let device_id = if self.device_id.is_empty() { kept::id_of(&proof).unwrap_or(theirs) } else { self.device_id };
        let pairing = kept::Kept { device_id, name: self.name, credentials: line, speaks: Speaks::AirPlay };
        if !allow_address_only && pairing.address_only() {
            return Err("the receiver gave no ID or key. Pair by address with olo-airplay pair NAME --at older:HOST:PORT".into());
        }
        kept::keep(pairing).map_err(|e| format!("paired, but the pairing couldn't be kept: {e}"))?;
        Ok(signed)
    }
}

/// Ask the receiver whether it still knows this computer. Verify its
/// identity if it gave a key at pairing. Call this off the looper.
pub fn check(at: std::net::SocketAddr, kept: &kept::Kept, wait: std::time::Duration) -> Result<(), String> {
    match kept.proof().ok_or("its pairing here can't be read: pair with it again")? {
        kept::Proof::HomeKit(credentials) => {
            let mut http = pairing::Http::connect(at, wait).map_err(|e| e.to_string())?;
            pairing::verify(&mut http, &credentials).map(drop)
        }
        kept::Proof::Older(credentials) => older::check(at, &credentials, wait),
    }
    .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tests_own_receivers() {
        let found = of_a_test("Front Room=127.0.0.1:7000; Den = 127.0.0.1:7001;nothing;Gone=nowhere");
        assert_eq!(found.iter().map(|r| (r.name.as_str(), r.port)).collect::<Vec<_>>(), [("Front Room", 7000), ("Den", 7001)]);
        assert!(found[0].device_id != found[1].device_id && found[0].device_id.len() == 17);
        assert!(found[0].plays_video && found[0].asks_to_pair);
        assert_eq!(found[0].at(), Some("127.0.0.1:7000".parse().unwrap()));
        let cast = &of_a_test("Kitchen=cast:127.0.0.1:8009")[0];
        assert_eq!((cast.speaks, cast.at(), cast.asks_to_pair, cast.device_id.len()), (Speaks::Cast, Some("127.0.0.1:8009".parse().unwrap()), false, 32));
        // Its IPv4 address is where it's reached, when it has both.
        let mut both = found[0].clone();
        both.addrs = vec!["fe80::1".parse().unwrap(), "10.0.0.7".parse().unwrap()];
        assert_eq!(both.at(), Some("10.0.0.7:7000".parse().unwrap()));
    }
}

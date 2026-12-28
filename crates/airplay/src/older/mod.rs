//! Receivers from before AirPlay 2 ([`crate::Receiver::older`]): an
//! Apple TV of the third generation, or an app that says it is one
//! (AirScreen on a phone). They pair another way ([`Setup`]), and what
//! they're asked afterwards goes in the clear, on a connection where each
//! side has proved its key ([`Link`]).
//!
//! A film is played by its address, as on any other ([`play`]). A screen
//! shown live the way Apple's senders do it needs FairPlay, which is
//! Apple's, so here a screen is a film too: one that's still being made,
//! which the receiver fetches in pieces of a second as they come
//! ([`live`]). It's a few seconds behind for that.
//!
//! How the pairing goes is as pyatv has found it (its "legacy" one).
//! AirScreen, which this was tried with, answers only what comes with a
//! session's id, and beside the pairing it asks for the code it shows as
//! a password (HTTP's Digest, as AirPlay's passwords are) before it says
//! how a film goes or stops one. So the code is kept with the keys.
//!
//! **Nothing here is enciphered on the network**, the film and the screen
//! included, whatever the receiver: the older AirPlay has no way to. The
//! code itself is never sent.

#[doc(hidden)]
pub mod fake;
#[cfg(feature = "show")]
pub mod live;
mod pairing;
mod play;
#[cfg(feature = "show")]
mod ts;

use std::{
    net::SocketAddr,
    time::{Duration, Instant},
};

use md5::{Digest as _, Md5};
use zeroize::Zeroize as _;

pub use self::{
    pairing::{Paired, Setup},
    play::play,
};
use crate::pairing::{Answer, Closer, Error, Http, hap};

const AGENT: &str = "MediaControl/1.0";
pub(crate) const BPLIST: &str = "application/x-apple-binary-plist";

/// What a pairing leaves this side with.
#[derive(Clone, PartialEq)]
pub struct Credentials {
    /// The receiver's long-term key, if it gave one that could be read.
    pub receiver_key: Option<[u8; 32]>,
    /// Ed25519's seed: who holds it is us, to that receiver.
    pub our_secret: [u8; 32],
    /// The code it showed, which is its password too.
    pub code: String,
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Credentials for an older receiver")
    }
}

impl Drop for Credentials {
    fn drop(&mut self) {
        self.our_secret.zeroize();
        self.code.zeroize();
    }
}

/// How a line of these begins, where a pairing's are kept: what AirPlay
/// 2's never does, so neither is taken for the other.
const LINE: &str = "older:";

impl Credentials {
    fn connected(&self) -> String {
        if self.receiver_key.is_some() { "connected, both keys verified" } else { "connected, the receiver supplied no key at pairing" }.to_owned()
    }

    /// In a line, to keep: the receiver's key (nothing for none), ours,
    /// and the code, in hexadecimal with colons between.
    pub fn to_line(&self) -> String {
        format!("{LINE}{}:{}:{}", self.receiver_key.map(|k| hap::hex(&k)).unwrap_or_default(), hap::hex(&self.our_secret), hap::hex(self.code.as_bytes()))
    }

    pub fn from_line(line: &str) -> Option<Credentials> {
        let mut parts = line.trim().strip_prefix(LINE)?.split(':').map(hap::unhex);
        let (receiver_key, our_secret, code) = (parts.next()??, parts.next()??, parts.next()??);
        let receiver_key = if receiver_key.is_empty() { None } else { Some(receiver_key.try_into().ok()?) };
        Some(Credentials { receiver_key, our_secret: our_secret.try_into().ok()?, code: String::from_utf8(code).ok()? })
    }
}

/// A connection to such a receiver. Every request names the session it
/// belongs to, and answers for the password where the receiver asks.
pub struct Link {
    http: Http,
    host: String,
    pub(crate) session: String,
    code: String,
    /// What it asks the password with (its realm and nonce), once it has.
    asks: Option<(String, String)>,
}

impl Link {
    /// Connected, waiting `wait` at most for that and for each answer.
    pub fn connect(at: SocketAddr, wait: Duration) -> Result<Link, Error> {
        let session = String::from_utf8(hap::new_id()).expect("a UUID");
        Ok(Link { http: Http::connect(at, wait)?, host: at.to_string(), session, code: String::new(), asks: None })
    }

    /// Prove our key and verify the receiver's key if it gave us one.
    pub fn proved(at: SocketAddr, credentials: &Credentials, wait: Duration) -> Result<Link, Error> {
        let mut link = Link::connect(at, wait)?;
        pairing::verify(&mut link, credentials)?;
        link.code = credentials.code.clone();
        Ok(link)
    }

    /// Some receivers accept /play before checking whether this code
    /// can seek or stop it. Check on the same connection first.
    fn controlled(at: SocketAddr, credentials: &Credentials, wait: Duration) -> Result<Link, Error> {
        let mut link = Self::proved(at, credentials, wait)?;
        let status = link.ask("GET", "/playback-info", "", &[])?.status;
        if (200..300).contains(&status) { Ok(link) } else { Err(Error::Status(status)) }
    }

    /// A request ("GET", "/playback-info") and its answer, whatever its
    /// status. A receiver that asks for its password is asked again with
    /// it; one that doesn't take it shows another code by now.
    pub fn ask(&mut self, method: &str, path: &str, kind: &str, body: &[u8]) -> Result<Answer, Error> {
        let since = Instant::now();
        let answer = self.exchange(since, method, path, kind, body)?;
        if answer.status != 401 || self.code.is_empty() {
            return Ok(answer);
        }
        self.asks = answer.header("www-authenticate").and_then(asked);
        if self.asks.is_none() {
            return Ok(answer);
        }
        match self.exchange(since, method, path, kind, body)? {
            answer if answer.status == 401 => Err(Error::AnotherCode),
            answer => Ok(answer),
        }
    }

    fn exchange(&mut self, since: Instant, method: &str, path: &str, kind: &str, body: &[u8]) -> Result<Answer, Error> {
        let length = body.len().to_string();
        let mut head = vec![("Host", self.host.as_str()), ("User-Agent", AGENT), ("X-Apple-Session-ID", self.session.as_str()), ("Content-Length", length.as_str())];
        if !body.is_empty() {
            head.push(("Content-Type", kind));
        }
        let signed = self.asks.as_ref().map(|asks| authorization(asks, &self.code, method, path));
        head.extend(signed.as_deref().map(|signed| ("Authorization", signed)));
        self.http.exchange_since(since, &format!("{method} {path} HTTP/1.1"), &head, body)
    }

    /// This end's address, which the receiver reaches this computer by.
    pub(crate) fn local(&self) -> Option<SocketAddr> {
        self.http.local()
    }

    pub(crate) fn closer(&self) -> Option<Closer> {
        self.http.closer()
    }

    pub(crate) fn wait(&mut self, wait: Duration) {
        self.http.wait(wait);
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        self.code.zeroize();
    }
}

/// Check the pairing and ask for playback status. Only a receiver
/// that gave its key at pairing can prove its identity.
pub fn check(at: SocketAddr, credentials: &Credentials, wait: Duration) -> Result<(), Error> {
    Link::controlled(at, credentials, wait).map(drop)
}

/// The realm and the nonce of a "Digest" asked for; None: it asks for
/// something else.
fn asked(header: &str) -> Option<(String, String)> {
    let rest = header.trim().strip_prefix("Digest ")?;
    let of = |name: &str| rest.split(',').filter_map(|p| p.trim().split_once('=')).find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.trim().trim_matches('"').to_owned());
    Some((of("realm")?, of("nonce")?))
}

/// The answer to it, without the code itself: HTTP's Digest in the form
/// the older AirPlay has it (RFC 2069's), by the name its senders use.
pub(crate) fn authorization((realm, nonce): &(String, String), code: &str, method: &str, path: &str) -> String {
    const WHO: &str = "AirPlay";
    let md5 = |text: String| hap::hex(&Md5::digest(text.as_bytes()));
    let proof = md5(format!("{}:{nonce}:{}", md5(format!("{WHO}:{realm}:{code}")), md5(format!("{method}:{path}"))));
    format!("Digest username=\"{WHO}\", realm=\"{realm}\", nonce=\"{nonce}\", uri=\"{path}\", response=\"{proof}\"")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kept_in_a_line() {
        let mut c = Credentials { receiver_key: Some([7; 32]), our_secret: [9; 32], code: "0042".into() };
        assert_eq!(Credentials::from_line(&c.to_line()).as_ref(), Some(&c));
        c.receiver_key = None;
        assert_eq!(Credentials::from_line(&c.to_line()).as_ref(), Some(&c));
        // Neither kind is read as the other.
        assert_eq!(crate::pairing::Credentials::from_line(&c.to_line()), None);
        let newer = crate::pairing::Credentials { receiver_id: b"AA:BB".to_vec(), receiver_key: [1; 32], our_id: b"us".to_vec(), our_secret: [2; 32] };
        assert_eq!(Credentials::from_line(&newer.to_line()), None);
        assert_eq!(Credentials::from_line("older:zz:00:00"), None);
        let said = format!("{c:?}");
        assert!(!said.contains("0042") && !said.contains("0909"), "{said}");
    }

    /// As another implementation (Python's hashlib) comes to it.
    #[test]
    fn the_password_answered_for() {
        let asks = asked("Digest realm=\"airplay\", nonce=\"abc123\"").unwrap();
        assert_eq!(asks, ("airplay".into(), "abc123".into()));
        assert_eq!(
            authorization(&asks, "3939", "POST", "/rate?value=0.000000"),
            "Digest username=\"AirPlay\", realm=\"airplay\", nonce=\"abc123\", uri=\"/rate?value=0.000000\", response=\"8efc1fdbc7b74b3ca6c3887e12899b7f\""
        );
        assert_eq!(asked("Basic realm=\"airplay\""), None);
    }
}

//! The pairing AirPlay had before HomeKit's: SRP with the code the
//! receiver shows ([`srp::OLDER`]), then each side's long-term key under
//! AES-GCM; and at each connection after, a key exchange each side signs
//! ([`verify`]).

use aes::{
    Aes128,
    cipher::{KeyIvInit as _, StreamCipher as _},
};
use aes_gcm::{
    AesGcm, KeyInit as _,
    aead::{Aead as _, consts::U16},
};
use curve25519_dalek::montgomery::MontgomeryPoint;
use ed25519_dalek::{Signer as _, SigningKey};
use plist::Value;
use sha2::{Digest as _, Sha512};
use zeroize::Zeroize as _;

use super::{BPLIST, Credentials, Link};
use crate::{
    pairing::{
        Error,
        hap::{random, signed_by},
        srp,
    },
    play::lists as pl,
};

pub(super) type Gcm = AesGcm<Aes128, U16>;
pub(super) type Ctr = ctr::Ctr128BE<Aes128>;

/// The first 16 bytes of what a secret comes to for a purpose.
pub(super) fn made(purpose: &str, secret: &[u8]) -> [u8; 16] {
    let hash = Sha512::new().chain_update(purpose).chain_update(secret).finalize();
    hash[..16].try_into().expect("16 of 64 bytes")
}

/// What the keys cross under, one way (`turn` 1: ours; 2: theirs).
pub(super) fn sealing(session: &[u8], turn: u8) -> (Gcm, [u8; 16]) {
    let mut iv = made("Pair-Setup-AES-IV", session);
    iv[15] = iv[15].wrapping_add(turn);
    (Gcm::new(&made("Pair-Setup-AES-Key", session).into()), iv)
}

/// A pairing begun: the receiver is showing its code.
pub struct Setup {
    link: Link,
    /// Who we are to it, in this pairing.
    name: String,
    salt: Vec<u8>,
    their_public: Vec<u8>,
}

/// A pairing made.
#[derive(Debug, Clone, PartialEq)]
pub struct Paired {
    pub credentials: Credentials,
    /// The receiver gave its long-term key, so it can be told from
    /// another at each connection. (If not, the pairing still stands on
    /// the code: both sides proved they knew it.)
    pub signed: bool,
}

fn bytes(v: &Value, name: &str) -> Option<Vec<u8>> {
    v.as_dictionary()?.get(name)?.as_data().map(<[u8]>::to_vec)
}

/// A step of the pairing: its answer's list, if it has one.
fn step(link: &mut Link, said: &Value) -> Result<Option<Value>, Error> {
    let answer = link.ask("POST", "/pair-setup-pin", BPLIST, &pl::write(said))?;
    match answer.status {
        // (What it says to a proof that isn't of its code.)
        401 | 470 => Err(Error::WrongCode),
        status if !(200..300).contains(&status) => Err(Error::Status(status)),
        _ if answer.body.is_empty() => Ok(None),
        _ => pl::read(&answer.body).map(Some).ok_or(Error::Unexpected("not a property list")),
    }
}

impl Setup {
    /// Ask the receiver to show its code, and begin.
    pub fn begin(mut link: Link) -> Result<Setup, Error> {
        let shown = link.ask("POST", "/pair-pin-start", BPLIST, &[])?;
        if shown.status >= 300 {
            return Err(Error::Status(shown.status));
        }
        let name = random::<8>().iter().map(|b| format!("{b:02X}")).collect::<String>();
        let began = step(&mut link, &pl::dict([("method", Value::from("pin")), ("user", Value::from(name.as_str()))]))?.ok_or(Error::Unexpected("not a property list"))?;
        let salt = bytes(&began, "salt").ok_or(Error::Unexpected("no salt"))?;
        let their_public = bytes(&began, "pk").ok_or(Error::Unexpected("no key"))?;
        Ok(Setup { link, name, salt, their_public })
    }

    /// With the code the receiver shows: the pairing.
    pub fn finish(mut self, code: &str) -> Result<Paired, Error> {
        let code = code.trim();
        let mut secret = random::<32>();
        let client = srp::Client::new(&srp::OLDER, &self.name, &secret, &self.salt, &self.their_public, code);
        secret.zeroize();
        let client = client.ok_or(Error::Unexpected("a key no receiver sends"))?;
        let proved = step(&mut self.link, &pl::dict([("pk", Value::Data(client.public.clone())), ("proof", Value::Data(client.proof.clone()))]))?;
        if !proved.and_then(|p| bytes(&p, "proof")).is_some_and(|p| client.answered(&p)) {
            // (It took our proof and can't prove it knew the code itself.)
            return Err(Error::Imposter);
        }
        // Our long-term key, under the session's; then its own the same
        // way.
        let our_secret = zeroize::Zeroizing::new(random::<32>());
        let ours = SigningKey::from_bytes(&our_secret).verifying_key().to_bytes();
        let (seal, iv) = sealing(&client.key, 1);
        let mut sealed = seal.encrypt(&iv.into(), &ours[..]).expect("sealing a key");
        let tag = sealed.split_off(ours.len());
        let theirs = step(&mut self.link, &pl::dict([("epk", Value::Data(sealed)), ("authTag", Value::Data(tag))]))?;
        // Only an empty reply means the receiver offers no key. A
        // nonempty reply must contain a complete, authenticated key.
        let receiver_key = if let Some(t) = theirs {
            let key = bytes(&t, "epk").filter(|k| k.len() == 32).ok_or(Error::Unexpected("missing or incomplete receiver key"))?;
            let tag = bytes(&t, "authTag").filter(|t| t.len() == 16).ok_or(Error::Unexpected("missing or incomplete key tag"))?;
            let (open, iv) = sealing(&client.key, 2);
            let key = open.decrypt(&iv.into(), &[key, tag].concat()[..]).map_err(|_| Error::Imposter)?;
            Some(key.try_into().map_err(|_| Error::Unexpected("wrong receiver key length"))?)
        } else {
            None
        };
        Ok(Paired { signed: receiver_key.is_some(), credentials: Credentials { receiver_key, our_secret: *our_secret, code: code.to_owned() } })
    }
}

/// Prove to the receiver that we are who it paired with, and have it
/// prove it is the one we paired with, where it gave its key.
pub(super) fn verify(link: &mut Link, c: &Credentials) -> Result<(), Error> {
    const PLAIN: &str = "application/octet-stream";
    let mut said = |body: &[u8]| match link.ask("POST", "/pair-verify", PLAIN, body)? {
        answer if answer.status < 300 => Ok(answer.body),
        // (It has forgotten us, or was reset.)
        answer if matches!(answer.status, 401 | 403 | 470) => Err(Error::Forgotten),
        answer => Err(Error::Status(answer.status)),
    };
    let signing = SigningKey::from_bytes(&c.our_secret);
    let mut secret = zeroize::Zeroizing::new(random::<32>());
    let our_public = MontgomeryPoint::mul_base_clamped(*secret).to_bytes();
    let theirs = said(&[&[1, 0, 0, 0][..], &our_public, &signing.verifying_key().to_bytes()].concat())?;
    let (their_public, signature) = theirs.split_first_chunk::<32>().ok_or(Error::Unexpected("no key for the connection"))?;
    let mut signature: [u8; 64] = signature.try_into().map_err(|_| Error::Unexpected("no signature"))?;
    let mut shared = MontgomeryPoint(*their_public).mul_clamped(*secret).to_bytes();
    secret.zeroize();
    // One stream of AES for both signatures, theirs first.
    let mut stream = Ctr::new(&made("Pair-Verify-AES-Key", &shared).into(), &made("Pair-Verify-AES-IV", &shared).into());
    shared.zeroize();
    stream.apply_keystream(&mut signature);
    if let Some(key) = &c.receiver_key
        && !signed_by(key, &[&their_public[..], &our_public].concat(), Some(&signature))
    {
        return Err(Error::Imposter);
    }
    let mut ours = signing.sign(&[&our_public[..], their_public].concat()).to_bytes();
    stream.apply_keystream(&mut ours);
    said(&[&[0; 4][..], &ours].concat()).map(drop)
}

#[cfg(test)]
mod tests {
    use std::{
        net::SocketAddr,
        sync::{Arc, Mutex},
        time::Duration,
    };

    use super::{super::fake, *};

    const WAIT: Duration = crate::cast::fake::HANG;

    fn pair(at: SocketAddr, code: &str) -> Result<Paired, Error> {
        Setup::begin(Link::connect(at, WAIT)?)?.finish(code)
    }

    #[test]
    fn paired_with_the_code_it_shows() {
        let tv = Arc::new(Mutex::new(fake::Tv::new("0420")));
        let at = fake::serve(tv.clone());
        assert_eq!(pair(at, "0421"), Err(Error::WrongCode));
        assert!(tv.lock().unwrap().paired.is_empty());

        // (Typed with a space after it, as a phone's keyboard leaves one.)
        let paired = pair(at, "0420 ").unwrap();
        assert!(paired.signed && paired.credentials.receiver_key.is_some());
        assert_eq!(paired.credentials.code, "0420");
        assert_eq!(super::super::check(at, &paired.credentials, WAIT), Ok(()));
        // It was asked nothing without the session's id, which AirScreen
        // never answers.
        assert!(!tv.lock().unwrap().asked.iter().any(|a| a.contains("no session")));
    }

    /// One that takes any code and can't prove it knew it: nothing is
    /// paired, and it's never told this computer's key.
    #[test]
    fn one_that_only_says_yes() {
        let tv = Arc::new(Mutex::new(fake::Tv::new("4444")));
        tv.lock().unwrap().proves = false;
        let at = fake::serve(tv.clone());
        assert_eq!(pair(at, "4444"), Err(Error::Imposter));
        let tv = tv.lock().unwrap();
        assert!(tv.paired.is_empty());
        assert_eq!(tv.asked, ["POST /pair-pin-start", "POST /pair-setup-pin", "POST /pair-setup-pin"]);
    }

    /// One that keeps its own key to itself: paired all the same, and
    /// that said.
    #[test]
    fn one_that_gives_no_key() {
        let tv = Arc::new(Mutex::new(fake::Tv::new("1111")));
        tv.lock().unwrap().gives_its_key = false;
        let at = fake::serve(tv);
        let paired = pair(at, "1111").unwrap();
        assert!(!paired.signed && paired.credentials.receiver_key.is_none());
        assert_eq!(super::super::check(at, &paired.credentials, WAIT), Ok(()));
    }

    #[test]
    fn closing_the_connection_delimits_the_final_key_reply() {
        let tv = Arc::new(Mutex::new(fake::Tv::new("1111")));
        tv.lock().unwrap().close_key_reply = true;
        let at = fake::serve(tv.clone());
        let paired = pair(at, "1111").unwrap();
        assert!(paired.signed && paired.credentials.receiver_key.is_some());
        tv.lock().unwrap().key_reply = Some(b"incomplete".to_vec());
        assert!(pair(at, "1111").is_err());
    }

    #[test]
    fn a_broken_key_reply_is_not_an_offer_to_pair_without_a_key() {
        let tv = Arc::new(Mutex::new(fake::Tv::new("1111")));
        let at = fake::serve(tv.clone());
        let missing = pl::dict([("epk", Value::Data(vec![0; 32]))]);
        let invalid = pl::dict([("epk", Value::Data(vec![0; 32])), ("authTag", Value::Data(vec![0; 16]))]);
        for reply in [b"incomplete".to_vec(), pl::write(&missing), pl::write(&invalid)] {
            tv.lock().unwrap().key_reply = Some(reply);
            assert!(pair(at, "1111").is_err());
        }
    }

    /// What can have changed since: it has forgotten this computer, it's
    /// another receiver by now, or it shows another code.
    #[test]
    fn no_longer_the_one_paired_with() {
        let (tv, at, credentials) = fake::paired("2222");
        tv.lock().unwrap().code = "3333".into();
        assert_eq!(super::super::check(at, &credentials, WAIT), Err(Error::AnotherCode));
        tv.lock().unwrap().paired.clear();
        assert_eq!(super::super::check(at, &credentials, WAIT), Err(Error::Forgotten));
        tv.lock().unwrap().reset();
        assert_eq!(super::super::check(at, &credentials, WAIT), Err(Error::Imposter));
    }
}

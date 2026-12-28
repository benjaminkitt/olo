//! SRP-6a, as a receiver proves the code it shows. HomeKit's pair-setup
//! ([`HOMEKIT`]): the 3072-bit group of RFC 5054, SHA-512, the name
//! "Pair-Setup". The one AirPlay had before it ([`OLDER`]): the 2048-bit
//! group, SHA-1, a session key of two hashes, and the name the sender
//! goes by. The code is the password in both. The sender's side; the
//! receiver's is here too, for the tests' own receiver.
//!
//! The details that differ between implementations are as Apple's
//! receivers take them (as srptools has them, which pyatv pairs with
//! Apple TVs by, and as Apple's open HomeKit ADK has them): k = H(N |
//! PAD(g)); u = H(PAD(A) | PAD(B)); x = H(s | H(I ":" P)); the session
//! key K = H(S), S without its leading zeros (the older's: H(S | 0) |
//! H(S | 1), the numbers four bytes each); the proofs M1 = H(H(N) xor
//! H(g) | H(I) | s | A | B | K) and M2 = H(A | M1 | K), A and B without
//! their leading zeros.

use num_bigint::BigUint;
use sha1::Sha1;
use sha2::{Digest as _, Sha512};

/// The name in HomeKit's.
pub const NAME: &str = "Pair-Setup";

/// Which SRP: its group (RFC 5054's), its hash, and how the session key
/// is made of the secret both sides come to.
pub struct Flavour {
    prime: &'static str,
    generator: u8,
    hash: fn(&[&[u8]]) -> Vec<u8>,
    key: fn(&[u8]) -> Vec<u8>,
}

pub static HOMEKIT: Flavour = Flavour {
    prime: "FFFFFFFFFFFFFFFFC90FDAA22168C234C4C6628B80DC1CD129024E088A67CC74020BBEA63B139B22514A08798E3404DDEF9519B3CD3A431B302B0A6DF25F14374FE1356D6D51C245E485B576625E7EC6F44C42E9A637ED6B0BFF5CB6F406B7EDEE386BFB5A899FA5AE9F24117C4B1FE649286651ECE45B3DC2007CB8A163BF0598DA48361C55D39A69163FA8FD24CF5F83655D23DCA3AD961C62F356208552BB9ED529077096966D670C354E4ABC9804F1746C08CA18217C32905E462E36CE3BE39E772C180E86039B2783A2EC07A28FB5C55DF06F4C52C9DE2BCBF6955817183995497CEA956AE515D2261898FA051015728E5A8AAAC42DAD33170D04507A33A85521ABDF1CBA64ECFB850458DBEF0A8AEA71575D060C7DB3970F85A6E1E4C7ABF5AE8CDB0933D71E8C94E04A25619DCEE3D2261AD2EE6BF12FFA06D98A0864D87602733EC86A64521F2B18177B200CBBE117577A615D6C770988C0BAD946E208E24FA074E5AB3143DB5BFCE0FD108E4B82D120A93AD2CAFFFFFFFFFFFFFFFF",
    generator: 5,
    hash: sha512,
    key: |secret| sha512(&[secret]),
};

pub static OLDER: Flavour = Flavour {
    prime: "AC6BDB41324A9A9BF166DE5E1389582FAF72B6651987EE07FC3192943DB56050A37329CBB4A099ED8193E0757767A13DD52312AB4B03310DCD7F48A9DA04FD50E8083969EDB767B0CF6095179A163AB3661A05FBD5FAAAE82918A9962F0B93B855F97993EC975EEAA80D740ADBF4FF747359D041D5C33EA71D281E446B14773BCA97B43A23FB801676BD207A436C6481F1D2B9078717461A5B9D32E688F87748544523B524B0D57D5EA77A2775D2ECFA032CFBDBF52FB3786160279004E57AE6AF874E7303CE53299CCC041C7BC308D82A5698F3A8D0C38271AE35F8E9DBFBB694B5C803D89F7AE435DE236D525F54759B65E372FCD68EF20FA7111F9E4AFF73",
    generator: 2,
    hash: sha1,
    key: |secret| [sha1(&[secret, &[0, 0, 0, 0]]), sha1(&[secret, &[0, 0, 0, 1]])].concat(),
};

fn sha512(parts: &[&[u8]]) -> Vec<u8> {
    parts.iter().fold(Sha512::new(), |hash, part| hash.chain_update(part)).finalize().to_vec()
}

fn sha1(parts: &[&[u8]]) -> Vec<u8> {
    parts.iter().fold(Sha1::new(), |hash, part| hash.chain_update(part)).finalize().to_vec()
}

impl Flavour {
    fn n(&self) -> BigUint {
        BigUint::parse_bytes(self.prime.as_bytes(), 16).expect("the group")
    }

    fn g(&self) -> BigUint {
        BigUint::from(self.generator)
    }

    /// A public value's length: the group's.
    pub fn key_bytes(&self) -> usize {
        self.prime.len() / 2
    }

    /// A number as its bytes, the group's length (zeros before it).
    fn pad(&self, v: &BigUint) -> Vec<u8> {
        let bytes = v.to_bytes_be();
        let mut out = vec![0; self.key_bytes().saturating_sub(bytes.len())];
        out.extend(bytes);
        out
    }

    fn number(&self, parts: &[&[u8]]) -> BigUint {
        BigUint::from_bytes_be(&(self.hash)(parts))
    }

    fn k(&self) -> BigUint {
        self.number(&[&self.n().to_bytes_be(), &self.pad(&self.g())])
    }

    fn x(&self, salt: &[u8], name: &str, code: &str) -> BigUint {
        self.number(&[salt, &(self.hash)(&[name.as_bytes(), b":", code.as_bytes()])])
    }

    fn u(&self, a_pub: &BigUint, b_pub: &BigUint) -> BigUint {
        self.number(&[&self.pad(a_pub), &self.pad(b_pub)])
    }

    fn m1(&self, name: &str, salt: &[u8], a_pub: &[u8], b_pub: &[u8], key: &[u8]) -> Vec<u8> {
        let (hn, hg) = ((self.hash)(&[&self.n().to_bytes_be()]), (self.hash)(&[&[self.generator]]));
        let both: Vec<u8> = hn.iter().zip(hg).map(|(a, b)| a ^ b).collect();
        (self.hash)(&[strip(&both), strip(&(self.hash)(&[name.as_bytes()])), salt, strip(a_pub), strip(b_pub), key])
    }

    fn m2(&self, a_pub: &[u8], m1: &[u8], key: &[u8]) -> Vec<u8> {
        (self.hash)(&[strip(a_pub), m1, key])
    }
}

fn strip(bytes: &[u8]) -> &[u8] {
    &bytes[bytes.iter().position(|b| *b != 0).unwrap_or(bytes.len())..]
}

/// What the sender works out from the receiver's salt and public value
/// and the code: its own public value, its proof, the session key, and
/// the proof the receiver must answer with.
pub struct Client {
    pub public: Vec<u8>,
    pub proof: Vec<u8>,
    pub key: Vec<u8>,
    answer: Vec<u8>,
}

impl Client {
    /// `name`: who the sender says it is; `secret`: random, kept by
    /// nobody after. None if the receiver's public value is one no honest
    /// receiver sends (a multiple of the group's prime: the key would be
    /// the same whatever the code).
    pub fn new(of: &Flavour, name: &str, secret: &[u8], salt: &[u8], their_public: &[u8], code: &str) -> Option<Client> {
        let (n, g, a) = (of.n(), of.g(), BigUint::from_bytes_be(secret));
        let b_pub = BigUint::from_bytes_be(their_public);
        if (&b_pub % &n) == BigUint::ZERO {
            return None;
        }
        let a_pub = g.modpow(&a, &n);
        let (u, x) = (of.u(&a_pub, &b_pub), of.x(salt, name, code));
        if u == BigUint::ZERO {
            return None;
        }
        // S = (B - k g^x) ^ (a + u x)
        let base = (&b_pub + &n * of.k() - (of.k() * g.modpow(&x, &n)) % &n) % &n;
        let s = base.modpow(&(a + u * x), &n);
        let key = (of.key)(&s.to_bytes_be());
        let public = of.pad(&a_pub);
        let proof = of.m1(name, salt, &public, their_public, &key);
        Some(Client { answer: of.m2(&public, &proof, &key), public, proof, key })
    }

    /// Whether the receiver's proof is right: it knew the code too.
    pub fn answered(&self, their_proof: &[u8]) -> bool {
        their_proof == self.answer
    }
}

/// The receiver's side, for a receiver of a test's own.
#[doc(hidden)]
pub struct Server {
    of: &'static Flavour,
    name: String,
    pub salt: Vec<u8>,
    pub public: Vec<u8>,
    secret: BigUint,
    verifier: BigUint,
}

#[doc(hidden)]
impl Server {
    pub fn new(of: &'static Flavour, name: &str, secret: &[u8], salt: &[u8], code: &str) -> Server {
        let (n, g, b) = (of.n(), of.g(), BigUint::from_bytes_be(secret));
        let verifier = g.modpow(&of.x(salt, name, code), &n);
        let public = of.pad(&((of.k() * &verifier + g.modpow(&b, &n)) % &n));
        Server { of, name: name.to_owned(), salt: salt.to_vec(), public, secret: b, verifier }
    }

    /// The session key and the proof to answer with, if the sender's
    /// proof is right.
    pub fn check(&self, their_public: &[u8], their_proof: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
        let (of, n) = (self.of, self.of.n());
        let a_pub = BigUint::from_bytes_be(their_public);
        if (&a_pub % &n) == BigUint::ZERO {
            return None;
        }
        let u = of.u(&a_pub, &BigUint::from_bytes_be(&self.public));
        let s = (a_pub * self.verifier.modpow(&u, &n)).modpow(&self.secret, &n);
        let key = (of.key)(&s.to_bytes_be());
        let expected = of.m1(&self.name, &self.salt, their_public, &self.public, &key);
        (their_proof == expected).then(|| (key.clone(), of.m2(their_public, &expected, &key)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BOTH: [&Flavour; 2] = [&HOMEKIT, &OLDER];

    #[test]
    fn both_sides_come_to_the_same_key_with_the_same_code() {
        for of in BOTH {
            let (salt, long) = ([0x5a; 16], of.key_bytes());
            let server = Server::new(of, NAME, &[0x21; 32], &salt, "3939");
            assert_eq!(server.public.len(), long);
            let client = Client::new(of, NAME, &[0x42; 32], &salt, &server.public, "3939").unwrap();
            assert_eq!(client.public.len(), long);
            let (key, answer) = server.check(&client.public, &client.proof).expect("the right code");
            assert_eq!(key, client.key);
            assert!(client.answered(&answer));
            assert!(!client.answered(&vec![0; answer.len()]));
            // Another code, or another name: the receiver refuses the proof.
            let wrong = Client::new(of, NAME, &[0x42; 32], &salt, &server.public, "3940").unwrap();
            assert_ne!(wrong.key, client.key);
            assert!(server.check(&wrong.public, &wrong.proof).is_none());
            let other = Client::new(of, "Other", &[0x42; 32], &salt, &server.public, "3939").unwrap();
            assert!(server.check(&other.public, &other.proof).is_none());
        }
    }

    /// The older one's numbers, as srptools (with pyatv's session key)
    /// comes to them.
    #[test]
    fn the_older_ones_as_pyatv_has_them() {
        let hex = |b: &[u8]| b.iter().map(|b| format!("{b:02x}")).collect::<String>();
        let server = Server::new(&OLDER, "0102030405060708", &[0x21; 32], &[0x5a; 16], "3939");
        let client = Client::new(&OLDER, "0102030405060708", &[0x42; 32], &[0x5a; 16], &server.public, "3939").unwrap();
        assert_eq!((hex(&server.public[..16]), hex(&client.public[..16])), ("43e1c2aed600d171a6fd38c72f53e5ec".into(), "8701fe90082cfd99b2141d58958ab737".into()));
        assert_eq!(
            (hex(&client.proof), hex(&client.key)),
            ("02a58dff6821c54ae31026da57e2a97577cb31ba".into(), "883c65293986c68651ecc0a657d91f725c06f40a799d4a281ee96135dfe9942b75529da8dc927a5f".into())
        );
    }

    /// A salt that begins with a zero is hashed whole (srptools drops the
    /// zero; a receiver doesn't), and public values that begin with zeros
    /// agree between the two sides.
    #[test]
    fn leading_zeros() {
        let salt = [0, 0, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7];
        for of in BOTH {
            let server = Server::new(of, NAME, &[9; 32], &salt, "0000");
            let client = Client::new(of, NAME, &[3; 32], &salt, &server.public, "0000").unwrap();
            assert!(server.check(&client.public, &client.proof).is_some());
        }
        assert_eq!(strip(&[0, 0, 5, 0]), &[5, 0]);
        assert_eq!(strip(&[0, 0]), &[] as &[u8]);
    }

    /// Compare both public values, both proofs and the session key with
    /// the HomeKit implementation from before Olo added older receivers.
    /// A round trip alone would miss a change shared by both sides.
    #[test]
    fn homekit_keeps_the_same_exchange_with_leading_zeros() {
        let salt = [0, 0, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7];
        let server = Server::new(&HOMEKIT, NAME, &[9; 32], &salt, "0000");
        let client = Client::new(&HOMEKIT, NAME, &[3; 32], &salt, &server.public, "0000").unwrap();
        let (key, answer) = server.check(&client.public, &client.proof).unwrap();
        let bytes = sha512(&[&server.public, &client.public, &client.proof, &key, &answer]);
        let digest = bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
        assert_eq!(digest, "805e91a84825a5258110b5c82977b2b41625973e39cfc2b218a4c48278bd19c920858c47b9efaa8e1f62198866a2218dfd640c9df4f00e0286e68aec6a93b7dd");
    }

    /// The two hashes that are the same for every pairing begin with no
    /// zero byte: whether an implementation drops leading zeros of them
    /// or not (they differ in that), the proof is the same.
    #[test]
    fn the_constants_need_no_stripping() {
        for of in BOTH {
            let (hn, hg) = ((of.hash)(&[&of.n().to_bytes_be()]), (of.hash)(&[&[of.generator]]));
            assert_ne!(hn[0] ^ hg[0], 0);
            assert_eq!(of.n().to_bytes_be().len(), of.key_bytes());
        }
        assert_ne!(sha512(&[NAME.as_bytes()])[0], 0);
    }

    #[test]
    fn a_public_value_no_honest_side_sends_is_refused() {
        for of in BOTH {
            assert!(Client::new(of, NAME, &[1; 32], &[1; 16], &vec![0; of.key_bytes()], "1111").is_none());
            assert!(Client::new(of, NAME, &[1; 32], &[1; 16], &of.n().to_bytes_be(), "1111").is_none());
            let server = Server::new(of, NAME, &[9; 32], &[1; 16], "1111");
            assert!(server.check(&vec![0; of.key_bytes()], &[0; 64]).is_none());
        }
    }
}

//! quinn configs for Olo-to-Olo QUIC links (Rex, Armada) that keep their
//! traffic on a 256-bit cipher suite.
//!
//! QUIC protects its Initial packets with `TLS13_AES_128_GCM_SHA256`
//! (RFC 9001 §5.2), and rustls 0.23.48 and later refuse a QUIC connection
//! whose provider lacks that suite. [`strict_quic_provider`] lists it
//! last. A link built with [`server`] and [`client`] that connects uses it
//! for its Initial packets alone. A handshake that would go on with it
//! ends before it completes, with no stream read or written, though the
//! server's own handshake messages may be protected with it by then:
//!
//! - The server takes the first suite in its own list that the client
//!   offers, so a client that offers a 256-bit suite gets one.
//! - Each end reads the cipher suite its ServerHello names: the client as
//!   the ServerHello arrives, the server as it sends one. If the suite
//!   isn't one of [`PQ_STRICT_CIPHER_SUITES`], the client ends the
//!   handshake at once, and the server ends it when the client's Finished
//!   comes, before the handshake completes. The link gets no connection,
//!   so no stream is read or written.
//! - A HelloRetryRequest names a suite too, and each end checks it the
//!   same way, then reads on to the ServerHello after it. The ServerHello
//!   may come split over any number of CRYPTO frames: the check waits for
//!   the bytes that hold its suite.
//!
//! quinn doesn't say which suite a connection negotiated, so the check is
//! made in its crypto session.
//!
//! [`strict_quic_provider`]: crate::tls::strict_quic_provider
//! [`PQ_STRICT_CIPHER_SUITES`]: crate::tls::PQ_STRICT_CIPHER_SUITES

use std::{any::Any, sync::Arc};

use quinn_proto::{
    ConnectError, ConnectionId, Side, TransportError, TransportErrorCode,
    crypto::{
        self, ExportKeyingMaterialError, HeaderKey, KeyPair, Keys, PacketKey, UnsupportedVersion,
        rustls::{NoInitialCipherSuite, QuicClientConfig, QuicServerConfig},
    },
    transport_parameters::TransportParameters,
};
use rustls::{AlertDescription, CipherSuite};

use crate::tls::{is_strict_cipher_suite, quic_initial_suite};

/// The quinn crypto config for a strict link's server, from `tls` built
/// with [`strict_quic_provider`](crate::tls::strict_quic_provider).
pub fn server(mut tls: rustls::ServerConfig) -> Result<StrictServer, NoInitialCipherSuite> {
    tls.ignore_client_order = true;
    Ok(StrictServer(Arc::new(QuicServerConfig::with_initial(Arc::new(tls), quic_initial_suite())?)))
}

/// The quinn crypto config for a strict link's client, from `tls` built
/// with [`strict_quic_provider`](crate::tls::strict_quic_provider).
pub fn client(tls: rustls::ClientConfig) -> Result<StrictClient, NoInitialCipherSuite> {
    Ok(StrictClient(Arc::new(QuicClientConfig::with_initial(Arc::new(tls), quic_initial_suite())?)))
}

/// quinn's server config, whose handshakes end on a suite that isn't strict.
pub struct StrictServer(Arc<QuicServerConfig>);

impl crypto::ServerConfig for StrictServer {
    fn initial_keys(&self, version: u32, dst_cid: &ConnectionId) -> Result<Keys, UnsupportedVersion> {
        crypto::ServerConfig::initial_keys(&*self.0, version, dst_cid)
    }

    fn retry_tag(&self, version: u32, orig_dst_cid: &ConnectionId, packet: &[u8]) -> [u8; 16] {
        crypto::ServerConfig::retry_tag(&*self.0, version, orig_dst_cid, packet)
    }

    fn start_session(self: Arc<Self>, version: u32, params: &TransportParameters) -> Box<dyn crypto::Session> {
        Box::new(Strict::new(Side::Server, crypto::ServerConfig::start_session(Arc::clone(&self.0), version, params)))
    }
}

/// quinn's client config, whose handshakes end on a suite that isn't strict.
pub struct StrictClient(Arc<QuicClientConfig>);

impl crypto::ClientConfig for StrictClient {
    fn start_session(self: Arc<Self>, version: u32, server_name: &str, params: &TransportParameters) -> Result<Box<dyn crypto::Session>, ConnectError> {
        let inner = crypto::ClientConfig::start_session(Arc::clone(&self.0), version, server_name, params)?;
        Ok(Box::new(Strict::new(Side::Client, inner)))
    }
}

/// One handshake's quinn session, which reads the suite the ServerHello
/// names and refuses one that isn't strict.
struct Strict {
    inner: Box<dyn crypto::Session>,
    side: Side,
    /// The server's handshake messages from the start of the next
    /// ServerHello or HelloRetryRequest, until the ServerHello's suite is
    /// read.
    hello: Option<Vec<u8>>,
    /// How many bytes of a HelloRetryRequest whose suite was read are
    /// still to come.
    skip: usize,
    /// The suite a server sent and refuses: its handshake ends at the
    /// client's next message.
    refused: Option<CipherSuite>,
}

impl Strict {
    fn new(side: Side, inner: Box<dyn crypto::Session>) -> Self {
        Self { inner, side, hello: Some(Vec::new()), skip: 0, refused: None }
    }

    /// Takes in more of the server's handshake messages, and gives the
    /// suite a HelloRetryRequest or the ServerHello names once it is read,
    /// if it isn't strict.
    fn heard(&mut self, bytes: &[u8]) -> Option<CipherSuite> {
        let hello = self.hello.as_mut()?;
        let skipped = self.skip.min(bytes.len());
        self.skip -= skipped;
        hello.extend_from_slice(&bytes[skipped..]);
        loop {
            match server_hello(hello)? {
                Hello::Retry { suite, len } if is_strict_cipher_suite(suite) => {
                    self.skip = len.saturating_sub(hello.len());
                    hello.drain(..len.min(hello.len()));
                }
                Hello::Retry { suite, .. } | Hello::Final(suite) => {
                    self.hello = None;
                    return (!is_strict_cipher_suite(suite)).then_some(suite);
                }
            }
        }
    }
}

/// RFC 8446 §4.1.3: the random a HelloRetryRequest has where a ServerHello
/// has its own, SHA-256 of "HelloRetryRequest".
const RETRY_RANDOM: [u8; 32] =
    [0xcf, 0x21, 0xad, 0x74, 0xe5, 0x9a, 0x61, 0x11, 0xbe, 0x1d, 0x8c, 0x02, 0x1e, 0x65, 0xb8, 0x91, 0xc2, 0xa2, 0x11, 0x16, 0x7a, 0xbb, 0x8c, 0x5e, 0x07, 0x9e, 0x09, 0xe2, 0xc8, 0xa8, 0x33, 0x9c];

/// The message that begins the server's handshake messages.
enum Hello {
    /// A HelloRetryRequest of `len` bytes that names `suite`. The
    /// ServerHello comes after it.
    Retry { suite: CipherSuite, len: usize },
    /// The ServerHello's suite, or `TLS_NULL_WITH_NULL_NULL` when another
    /// message comes where the ServerHello should.
    Final(CipherSuite),
}

/// The ServerHello or HelloRetryRequest that begins `stream`, the server's
/// handshake messages: `None` while too few bytes have come to say.
fn server_hello(stream: &[u8]) -> Option<Hello> {
    // RFC 8446 §4 and §4.1.3: the message type (2 for both), a 3-byte
    // length, legacy_version (2 bytes), random (32 bytes),
    // legacy_session_id_echo (a length byte and that many bytes), then
    // cipher_suite (2 bytes).
    const RANDOM: usize = 1 + 3 + 2;
    const SESSION_ID: usize = RANDOM + 32;
    if *stream.first()? != 2 {
        return Some(Hello::Final(CipherSuite::TLS_NULL_WITH_NULL_NULL));
    }
    let at = SESSION_ID + 1 + usize::from(*stream.get(SESSION_ID)?);
    let suite = stream.get(at..at + 2)?;
    let suite = CipherSuite::from(u16::from_be_bytes([suite[0], suite[1]]));
    if stream[RANDOM..SESSION_ID] != RETRY_RANDOM {
        return Some(Hello::Final(suite));
    }
    let len = 4 + (usize::from(stream[1]) << 16 | usize::from(stream[2]) << 8 | usize::from(stream[3]));
    Some(Hello::Retry { suite, len })
}

fn refusal(suite: CipherSuite) -> TransportError {
    TransportError { code: TransportErrorCode::crypto(AlertDescription::HandshakeFailure.into()), frame: None, reason: format!("{suite:?} is not a 256-bit suite") }
}

impl crypto::Session for Strict {
    fn initial_keys(&self, dst_cid: &ConnectionId, side: Side) -> Keys {
        self.inner.initial_keys(dst_cid, side)
    }

    fn handshake_data(&self) -> Option<Box<dyn Any>> {
        self.inner.handshake_data()
    }

    fn peer_identity(&self) -> Option<Box<dyn Any>> {
        self.inner.peer_identity()
    }

    fn early_crypto(&self) -> Option<(Box<dyn HeaderKey>, Box<dyn PacketKey>)> {
        self.inner.early_crypto()
    }

    fn early_data_accepted(&self) -> Option<bool> {
        self.inner.early_data_accepted()
    }

    fn is_handshaking(&self) -> bool {
        self.inner.is_handshaking()
    }

    fn read_handshake(&mut self, buf: &[u8]) -> Result<bool, TransportError> {
        if let Some(suite) = self.refused {
            return Err(refusal(suite));
        }
        // The client reads the suite before rustls takes the ServerHello:
        // the suite comes before the message's end, so rustls can't act
        // on a ServerHello whose suite hasn't been read yet.
        if self.side == Side::Client
            && let Some(suite) = self.heard(buf)
        {
            return Err(refusal(suite));
        }
        self.inner.read_handshake(buf)
    }

    fn transport_parameters(&self) -> Result<Option<TransportParameters>, TransportError> {
        self.inner.transport_parameters()
    }

    fn write_handshake(&mut self, buf: &mut Vec<u8>) -> Option<Keys> {
        let start = buf.len();
        let keys = self.inner.write_handshake(buf);
        if self.side == Side::Server
            && let Some(suite) = self.heard(&buf[start..])
        {
            self.refused = Some(suite);
        }
        keys
    }

    fn next_1rtt_keys(&mut self) -> Option<KeyPair<Box<dyn PacketKey>>> {
        self.inner.next_1rtt_keys()
    }

    fn is_valid_retry(&self, orig_dst_cid: &ConnectionId, header: &[u8], payload: &[u8]) -> bool {
        self.inner.is_valid_retry(orig_dst_cid, header, payload)
    }

    fn export_keying_material(&self, output: &mut [u8], label: &[u8], context: &[u8]) -> Result<(), ExportKeyingMaterialError> {
        self.inner.export_keying_material(output, label, context)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        net::Ipv4Addr,
        sync::{Arc, Mutex},
        time::Duration,
    };

    use rustls::{
        DigitallySignedStruct, KeyLog, SignatureScheme, SupportedCipherSuite,
        client::{
            KeyShareSelection, KeyShareSelector,
            danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
        },
        crypto::{CryptoProvider, SupportedKxGroup, aws_lc_rs::cipher_suite::*},
        pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime},
    };

    use super::*;
    use crate::tls::{MlDsa87Cert, generate_mldsa87_self_signed, strict_quic_provider};

    /// Ends a test whose connection neither works nor fails.
    const HANG_GUARD: Duration = Duration::from_secs(75);

    /// Trusts the test server's one certificate.
    #[derive(Debug)]
    struct Pinned(CertificateDer<'static>, Arc<CryptoProvider>);

    impl ServerCertVerifier for Pinned {
        fn verify_server_cert(&self, end: &CertificateDer<'_>, _: &[CertificateDer<'_>], _: &ServerName<'_>, _: &[u8], _: UnixTime) -> Result<ServerCertVerified, rustls::Error> {
            if end.as_ref() == self.0.as_ref() { Ok(ServerCertVerified::assertion()) } else { Err(rustls::Error::General("not the test server's certificate".into())) }
        }

        fn verify_tls12_signature(&self, m: &[u8], c: &CertificateDer<'_>, d: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
            rustls::crypto::verify_tls12_signature(m, c, d, &self.1.signature_verification_algorithms)
        }

        fn verify_tls13_signature(&self, m: &[u8], c: &CertificateDer<'_>, d: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
            rustls::crypto::verify_tls13_signature(m, c, d, &self.1.signature_verification_algorithms)
        }

        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            self.1.signature_verification_algorithms.supported_schemes()
        }
    }

    /// The length of each traffic secret the client derived: 48 bytes is
    /// SHA-384, which only `TLS13_AES_256_GCM_SHA384` uses of these suites.
    #[derive(Debug, Default)]
    struct SecretLengths(Mutex<Vec<usize>>);

    impl KeyLog for SecretLengths {
        fn log(&self, label: &str, _: &[u8], secret: &[u8]) {
            if label == "SERVER_TRAFFIC_SECRET_0" {
                self.0.lock().unwrap().push(secret.len());
            }
        }
    }

    /// Sends no key share, so the server asks the client to retry with
    /// the group it picks.
    #[derive(Debug)]
    struct NoKeyShares;

    impl KeyShareSelector for NoKeyShares {
        fn select_key_shares(&self, _: Option<usize>, _: &[&'static dyn SupportedKxGroup]) -> KeyShareSelection {
            KeyShareSelection::new()
        }
    }

    /// [`strict_quic_provider`] with only `suites`, in that order.
    fn offering(suites: &[SupportedCipherSuite]) -> CryptoProvider {
        CryptoProvider { cipher_suites: suites.to_vec(), ..strict_quic_provider() }
    }

    fn server_tls(cert: &MlDsa87Cert, provider: CryptoProvider) -> rustls::ServerConfig {
        rustls::ServerConfig::builder_with_provider(Arc::new(provider))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert.cert.clone()], PrivateKeyDer::Pkcs8(cert.key.clone_key()))
            .unwrap()
    }

    fn client_tls(cert: &MlDsa87Cert, provider: CryptoProvider) -> rustls::ClientConfig {
        let provider = Arc::new(provider);
        rustls::ClientConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(Pinned(cert.cert.clone(), provider)))
            .with_no_client_auth()
    }

    /// Connects `client` to `server` over loopback and sends a byte each
    /// way on a stream. Each end's result is Ok once it has the other's
    /// byte, and otherwise what ended its connection.
    async fn exchange(server: Arc<dyn crypto::ServerConfig>, client: Arc<dyn crypto::ClientConfig>) -> (Result<(), String>, Result<(), String>) {
        let listening = quinn::Endpoint::server(quinn::ServerConfig::with_crypto(server), (Ipv4Addr::LOCALHOST, 0).into()).unwrap();
        let to = listening.local_addr().unwrap();
        let serving = async {
            let connection = listening.accept().await.ok_or("no connection came")?.await.map_err(|e| e.to_string())?;
            let (mut send, mut recv) = connection.accept_bi().await.map_err(|e| e.to_string())?;
            let mut byte = [0];
            recv.read_exact(&mut byte).await.map_err(|e| e.to_string())?;
            send.write_all(&byte).await.map_err(|e| e.to_string())?;
            send.finish().map_err(|e| e.to_string())?;
            connection.closed().await;
            Ok(())
        };
        let calling = async {
            let endpoint = quinn::Endpoint::client((Ipv4Addr::LOCALHOST, 0).into()).unwrap();
            let connection = endpoint.connect_with(quinn::ClientConfig::new(client), to, "olo-test").unwrap().await.map_err(|e| e.to_string())?;
            let (mut send, mut recv) = connection.open_bi().await.map_err(|e| e.to_string())?;
            send.write_all(&[7]).await.map_err(|e| e.to_string())?;
            send.finish().map_err(|e| e.to_string())?;
            let mut byte = [0];
            recv.read_exact(&mut byte).await.map_err(|e| e.to_string())?;
            connection.close(0u32.into(), b"done");
            Ok(())
        };
        tokio::time::timeout(HANG_GUARD, async { tokio::join!(serving, calling) }).await.expect("the connection neither worked nor ended")
    }

    /// Olo's two ends agree on AES-256, also when the client lists AES-128
    /// first: the server picks from its own list.
    #[tokio::test]
    async fn olo_quic_links_agree_on_a_256_bit_suite() {
        let cert = generate_mldsa87_self_signed("olo-test").unwrap();
        for suites in
            [vec![TLS13_AES_256_GCM_SHA384, TLS13_CHACHA20_POLY1305_SHA256, TLS13_AES_128_GCM_SHA256], vec![TLS13_AES_128_GCM_SHA256, TLS13_AES_256_GCM_SHA384, TLS13_CHACHA20_POLY1305_SHA256]]
        {
            let lengths = Arc::new(SecretLengths::default());
            let mut tls = client_tls(&cert, offering(&suites));
            tls.key_log = lengths.clone();
            let ends = exchange(Arc::new(server(server_tls(&cert, strict_quic_provider())).unwrap()), Arc::new(client(tls).unwrap())).await;
            assert_eq!(ends, (Ok(()), Ok(())), "with a client offering {suites:?}");
            assert_eq!(*lengths.0.lock().unwrap(), [48], "with a client offering {suites:?}, the suite wasn't AES-256-GCM-SHA384");
        }
    }

    /// A peer that offers only AES-128 is refused, by an Olo server and by
    /// an Olo client.
    #[tokio::test]
    async fn a_peer_offering_only_aes_128_is_refused() {
        let cert = generate_mldsa87_self_signed("olo-test").unwrap();
        let refused = "TLS13_AES_128_GCM_SHA256 is not a 256-bit suite";

        let only_128 = QuicClientConfig::with_initial(Arc::new(client_tls(&cert, offering(&[TLS13_AES_128_GCM_SHA256]))), quic_initial_suite()).unwrap();
        let (served, called) = exchange(Arc::new(server(server_tls(&cert, strict_quic_provider())).unwrap()), Arc::new(only_128)).await;
        assert!(served.as_ref().is_err_and(|e| e.contains(refused)), "the Olo server: {served:?}");
        assert!(called.is_err(), "the client offering only AES-128: {called:?}");

        let only_128 = QuicServerConfig::with_initial(Arc::new(server_tls(&cert, offering(&[TLS13_AES_128_GCM_SHA256]))), quic_initial_suite()).unwrap();
        let (served, called) = exchange(Arc::new(only_128), Arc::new(client(client_tls(&cert, strict_quic_provider())).unwrap())).await;
        assert!(called.as_ref().is_err_and(|e| e.contains(refused)), "the Olo client: {called:?}");
        assert!(served.is_err(), "the server offering only AES-128: {served:?}");
    }

    /// quinn's transport parameters, all at their defaults.
    fn defaults() -> TransportParameters {
        let mut none: &[u8] = &[];
        TransportParameters::read(Side::Server, &mut none).unwrap()
    }

    /// Hands `from`'s handshake messages to `to` a byte at a time, as CRYPTO
    /// frames may split them, until `from` has no more to send. Gives what
    /// `from` sent, a buffer for each encryption level in turn.
    fn pass(from: &mut dyn crypto::Session, to: &mut dyn crypto::Session) -> Result<Vec<Vec<u8>>, TransportError> {
        let mut sent = Vec::new();
        loop {
            let mut level = Vec::new();
            let keys = from.write_handshake(&mut level);
            for byte in level.chunks(1) {
                to.read_handshake(byte)?;
            }
            match (level.is_empty(), keys) {
                (true, None) => return Ok(sent),
                (true, Some(_)) => {}
                (false, _) => sent.push(level),
            }
        }
    }

    /// Runs a handshake between a client's and a server's quinn crypto
    /// sessions, a byte at a time. Gives the server's messages, or what
    /// ended the handshake.
    fn handshake(client: &mut dyn crypto::Session, server: &mut dyn crypto::Session) -> Result<Vec<Vec<u8>>, TransportError> {
        let mut served = Vec::new();
        // (A retried handshake takes three flights each way, and a ticket.)
        for _ in 0..8 {
            let called = pass(client, server)?;
            let answered = pass(server, client)?;
            if called.is_empty() && answered.is_empty() {
                return Ok(served);
            }
            served.extend(answered);
        }
        panic!("the handshake didn't end");
    }

    /// The crypto session quinn starts for a connection with `config`.
    fn client_session(config: Arc<dyn crypto::ClientConfig>) -> Box<dyn crypto::Session> {
        config.start_session(1, "olo-test", &defaults()).unwrap()
    }

    /// The crypto session quinn starts for a connection with `config`.
    fn server_session(config: Arc<dyn crypto::ServerConfig>) -> Box<dyn crypto::Session> {
        config.start_session(1, &defaults())
    }

    /// A client that sends no key share is asked to retry, and ends on
    /// AES-256 with every message split into single bytes: each end's
    /// check reads past the HelloRetryRequest to the ServerHello.
    #[test]
    fn a_retried_handshake_split_into_bytes_ends_on_aes_256() {
        let cert = generate_mldsa87_self_signed("olo-test").unwrap();
        let lengths = Arc::new(SecretLengths::default());
        let mut tls = client_tls(&cert, offering(&[TLS13_AES_128_GCM_SHA256, TLS13_AES_256_GCM_SHA384]));
        tls.key_log = lengths.clone();
        tls.kx_selector = &NoKeyShares;
        let mut called = client_session(Arc::new(client(tls).unwrap()));
        let mut served = server_session(Arc::new(server(server_tls(&cert, strict_quic_provider())).unwrap()));
        let messages = handshake(&mut *called, &mut *served).unwrap();
        assert_eq!(messages[0][6..38], RETRY_RANDOM, "the server didn't ask the client to retry");
        assert!(!called.is_handshaking() && !served.is_handshaking(), "the handshake didn't end");
        assert_eq!(*lengths.0.lock().unwrap(), [48], "the suite wasn't AES-256-GCM-SHA384");
    }

    /// An Olo client refuses AES-128 in a ServerHello split into single
    /// bytes, in a HelloRetryRequest, and in the ServerHello after a
    /// HelloRetryRequest that named AES-256.
    #[test]
    fn an_olo_client_refuses_aes_128_in_split_and_retried_hellos() {
        let cert = generate_mldsa87_self_signed("olo-test").unwrap();
        let refused = "TLS13_AES_128_GCM_SHA256 is not a 256-bit suite";
        let olo_client = |retried: bool| {
            let mut tls = client_tls(&cert, strict_quic_provider());
            if retried {
                tls.kx_selector = &NoKeyShares;
            }
            client_session(Arc::new(client(tls).unwrap()))
        };
        let only_128 = || server_session(Arc::new(QuicServerConfig::with_initial(Arc::new(server_tls(&cert, offering(&[TLS13_AES_128_GCM_SHA256]))), quic_initial_suite()).unwrap()));

        for retried in [false, true] {
            let ended = handshake(&mut *olo_client(retried), &mut *only_128());
            assert!(ended.as_ref().is_err_and(|e| e.reason.contains(refused)), "retried {retried}, against a server offering only AES-128: {ended:?}");
        }

        let mut called = olo_client(true);
        let mut retrying = server_session(Arc::new(server(server_tls(&cert, strict_quic_provider())).unwrap()));
        pass(&mut *called, &mut *retrying).unwrap();
        let retry = pass(&mut *retrying, &mut *called).unwrap();
        assert_eq!(retry[0][6..38], RETRY_RANDOM, "the Olo server didn't ask the client to retry");
        let mut switching = only_128();
        pass(&mut *called, &mut *switching).unwrap();
        let ended = pass(&mut *switching, &mut *called);
        assert!(ended.as_ref().is_err_and(|e| e.reason.contains(refused)), "a ServerHello naming AES-128 after the retry: {ended:?}");
    }
}

//! Post-quantum TLS 1.3 / QUIC `CryptoProvider`s and FIPS 204 ML-DSA-87
//! self-signed X.509 v3 certificates (CNSA 2.0).

#[cfg(feature = "webpki-roots")]
use std::sync::Arc;

use aws_lc_rs::{
    encoding::AsDer as _,
    signature::{KeyPair as _, ML_DSA_87_SIGNING, PqdsaKeyPair},
};
use rustls::{
    SignatureScheme, SupportedCipherSuite,
    crypto::{CryptoProvider, SupportedKxGroup, aws_lc_rs as r_aws},
    pki_types::{CertificateDer, PrivatePkcs8KeyDer},
};
use sha2::Digest as _;

/// Key exchange groups for general internet TLS: standard IANA-deployed
/// post-quantum hybrid groups first (sending `X25519MLKEM768` as the initial
/// TLS 1.3 KeyShare), with classical ECDHE retained as fallback for unupgraded
/// third-party servers. Avoids experimental standalone ML-KEM groups on the
/// public internet so middleboxes and WAFs never reject the ClientHello.
pub static PQ_PREFERRED_KX_GROUPS: &[&dyn SupportedKxGroup] =
    &[r_aws::kx_group::X25519MLKEM768, r_aws::kx_group::SECP256R1MLKEM768, r_aws::kx_group::X25519, r_aws::kx_group::SECP256R1, r_aws::kx_group::SECP384R1];

/// Standard browser/Codex-like key exchange groups (`X25519MLKEM768` first,
/// classical ECDHE fallbacks) for Token Manager's exact ClientHello likeness.
pub static PQ_STANDARD_KX_GROUPS: &[&dyn SupportedKxGroup] = &[r_aws::kx_group::X25519MLKEM768, r_aws::kx_group::X25519, r_aws::kx_group::SECP256R1, r_aws::kx_group::SECP384R1];

/// Post-quantum-only key exchange groups for Olo-to-Olo links (Rex QUIC):
/// NIST Level 5 `MLKEM1024` first, hybrid `X25519MLKEM768` second (which also
/// interoperates seamlessly with pre-upgrade Olo clients via TLS 1.3 HRR),
/// and zero classical-only fallback.
pub static PQ_STRICT_KX_GROUPS: &[&dyn SupportedKxGroup] = &[r_aws::kx_group::MLKEM1024, r_aws::kx_group::X25519MLKEM768, r_aws::kx_group::SECP256R1MLKEM768, r_aws::kx_group::MLKEM768];

/// Cipher suites for general internet TLS: CNSA 2.0 256-bit TLS 1.3 AEAD
/// suites (`AES-256-GCM-SHA384`, `ChaCha20-Poly1305`) strictly ahead of
/// 128-bit and TLS 1.2 fallbacks (so 256-bit is always chosen whenever the
/// remote server supports it, preserving 128-bit Grover security).
pub static PQ_PREFERRED_CIPHER_SUITES: &[SupportedCipherSuite] = &[
    r_aws::cipher_suite::TLS13_AES_256_GCM_SHA384,
    r_aws::cipher_suite::TLS13_CHACHA20_POLY1305_SHA256,
    r_aws::cipher_suite::TLS13_AES_128_GCM_SHA256,
    r_aws::cipher_suite::TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384,
    r_aws::cipher_suite::TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256,
    r_aws::cipher_suite::TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384,
    r_aws::cipher_suite::TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256,
    r_aws::cipher_suite::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256,
    r_aws::cipher_suite::TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256,
];

/// CNSA 2.0 256-bit TLS 1.3 cipher suites only (zero 128-bit suites, zero TLS 1.2).
pub static PQ_STRICT_CIPHER_SUITES: &[SupportedCipherSuite] = &[r_aws::cipher_suite::TLS13_AES_256_GCM_SHA384, r_aws::cipher_suite::TLS13_CHACHA20_POLY1305_SHA256];

/// [`PQ_STRICT_CIPHER_SUITES`] and then `TLS13_AES_128_GCM_SHA256`, last,
/// for Olo-to-Olo QUIC. QUIC protects its Initial packets with that suite
/// (RFC 9001 §5.2), and rustls 0.23.48 and later refuse a QUIC connection
/// whose provider lacks it. It never protects a link's traffic: the
/// [`crate::quic`] configs end a handshake whose ServerHello names it.
pub static PQ_STRICT_QUIC_CIPHER_SUITES: &[SupportedCipherSuite] =
    &[r_aws::cipher_suite::TLS13_AES_256_GCM_SHA384, r_aws::cipher_suite::TLS13_CHACHA20_POLY1305_SHA256, r_aws::cipher_suite::TLS13_AES_128_GCM_SHA256];

/// Post-quantum-preferred `rustls` `CryptoProvider` for general internet TLS
/// (HTTPS, IMAP, CalDAV, Google APIs, GitHub, AI endpoints, Token Manager).
pub fn provider() -> CryptoProvider {
    let mut p = r_aws::default_provider();
    p.kx_groups = PQ_PREFERRED_KX_GROUPS.to_vec();
    p.cipher_suites = PQ_PREFERRED_CIPHER_SUITES.to_vec();
    p
}

/// Post-quantum-preferred `rustls` `CryptoProvider` that keeps `aws-lc-rs`'s
/// default cipher-suite ordering (`TLS13_AES_256_GCM_SHA384` is still first),
/// for Token Manager's exact Codex-under-authority ClientHello likeness while
/// sending `X25519MLKEM768` first.
pub fn provider_with_default_suite_order() -> CryptoProvider {
    let mut p = r_aws::default_provider();
    p.kx_groups = PQ_STANDARD_KX_GROUPS.to_vec();
    p
}

/// Strict post-quantum `rustls` `CryptoProvider` for Olo-to-Olo TLS 1.3
/// links: ML-KEM key exchange only (`MLKEM1024` preferred) and 256-bit AEAD
/// cipher suites only (`AES-256-GCM-SHA384`, `ChaCha20-Poly1305`). QUIC
/// links use [`strict_quic_provider`].
pub fn strict_provider() -> CryptoProvider {
    let mut p = r_aws::default_provider();
    p.kx_groups = PQ_STRICT_KX_GROUPS.to_vec();
    p.cipher_suites = PQ_STRICT_CIPHER_SUITES.to_vec();
    p
}

/// [`strict_provider`] for Olo-to-Olo QUIC links, with
/// `TLS13_AES_128_GCM_SHA256` last for the Initial packets alone
/// ([`PQ_STRICT_QUIC_CIPHER_SUITES`]). Build the link's quinn config with
/// [`crate::quic::server`] or [`crate::quic::client`], which keep that suite
/// from protecting traffic.
pub fn strict_quic_provider() -> CryptoProvider {
    let mut p = strict_provider();
    p.cipher_suites = PQ_STRICT_QUIC_CIPHER_SUITES.to_vec();
    p
}

/// Whether `suite` is one of [`PQ_STRICT_CIPHER_SUITES`], the 256-bit TLS 1.3
/// suites a strict link may use for its traffic.
pub fn is_strict_cipher_suite(suite: rustls::CipherSuite) -> bool {
    PQ_STRICT_CIPHER_SUITES.iter().any(|s| s.suite() == suite)
}

/// The RFC 9001 §5.2 Initial packet suite (`TLS13_AES_128_GCM_SHA256`) that
/// quinn's `with_initial` takes. [`crate::quic`] passes it.
pub fn quic_initial_suite() -> rustls::quic::Suite {
    r_aws::cipher_suite::TLS13_AES_128_GCM_SHA256.tls13().and_then(|s| s.quic_suite()).expect("aws-lc-rs TLS13_AES_128_GCM_SHA256 QUIC initial suite")
}

/// Install [`provider`] as the process-wide default `rustls` `CryptoProvider`.
/// Safe to call multiple times (only the first installation takes effect).
pub fn install_default() {
    let _ = provider().install_default();
}

/// Whether `scheme` is a NIST FIPS 204 ML-DSA post-quantum signature scheme.
pub fn is_pq_signature_scheme(scheme: SignatureScheme) -> bool {
    matches!(scheme, SignatureScheme::ML_DSA_44 | SignatureScheme::ML_DSA_65 | SignatureScheme::ML_DSA_87)
}

/// Whether `group` is a post-quantum (ML-KEM or hybrid ECDHE+ML-KEM) TLS group.
pub fn is_pq_kx_group(group: rustls::NamedGroup) -> bool {
    matches!(group, rustls::NamedGroup::X25519MLKEM768 | rustls::NamedGroup::secp256r1MLKEM768 | rustls::NamedGroup::MLKEM768 | rustls::NamedGroup::MLKEM1024)
}

/// A `rustls::ClientConfig` using [`provider`] and Mozilla WebPKI roots,
/// ready for `reqwest::ClientBuilder::use_preconfigured_tls` or direct
/// `tokio_rustls` connections.
#[cfg(feature = "webpki-roots")]
pub fn webpki_client_config(alpn: &[&[u8]]) -> Result<rustls::ClientConfig, rustls::Error> {
    let roots = rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
    let mut cfg = rustls::ClientConfig::builder_with_provider(Arc::new(provider())).with_safe_default_protocol_versions()?.with_root_certificates(roots).with_no_client_auth();
    if !alpn.is_empty() {
        cfg.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
    }
    Ok(cfg)
}

/// Ephemeral self-signed FIPS 204 **ML-DSA-87** X.509 v3 certificate and its
/// PKCS#8 v1 private key, with both SHA-256 (backward-compatible pin) and
/// SHA-384 (CNSA 2.0 pin) hex digests.
pub struct MlDsa87Cert {
    pub cert: CertificateDer<'static>,
    pub key: PrivatePkcs8KeyDer<'static>,
    pub sha256_hex: String,
    pub sha384_hex: String,
}

/// Lowercase hex digest of `bytes` using SHA-256.
pub fn sha256_hex(bytes: &[u8]) -> String {
    sha2::Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// Lowercase hex digest of `bytes` using SHA-384 (CNSA 2.0).
pub fn sha384_hex(bytes: &[u8]) -> String {
    sha2::Sha384::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// Generate a fresh self-signed X.509 v3 certificate using NIST FIPS 204
/// **ML-DSA-87** (CNSA 2.0 Category 5, OID `2.16.840.1.101.3.4.3.19`), valid
/// for DNS name `dns_name`.
pub fn generate_mldsa87_self_signed(dns_name: &str) -> Result<MlDsa87Cert, String> {
    if dns_name.is_empty() || !dns_name.is_ascii() {
        return Err("certificate DNS name must be non-empty ASCII".into());
    }
    let keypair = PqdsaKeyPair::generate(&ML_DSA_87_SIGNING).map_err(|_| "ML-DSA-87 key generation failed".to_owned())?;
    let pkcs8 = keypair.to_pkcs8v1().map_err(|_| "ML-DSA-87 PKCS#8 encoding failed".to_owned())?;
    let spki = keypair.public_key().as_der().map_err(|_| "ML-DSA-87 SPKI encoding failed".to_owned())?;

    // AlgorithmIdentifier for id-ml-dsa-87 (OID 2.16.840.1.101.3.4.3.19, absent params per RFC 9881).
    const ML_DSA_87_OID: &[u8] = &[0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x03, 0x13];
    let alg_id = der_seq(ML_DSA_87_OID);

    // Random positive 16-byte serial number (high bit cleared, leading 0x01 if zero).
    let mut serial = [0u8; 16];
    getrandom::fill(&mut serial).map_err(|e| format!("random serial failed: {e}"))?;
    serial[0] = (serial[0] & 0x7f) | 0x01;

    // Subject / Issuer: CN=<dns_name>
    let cn_oid = [0x06, 0x03, 0x55, 0x04, 0x03]; // 2.5.4.3 (commonName)
    let mut atv = Vec::with_capacity(cn_oid.len() + 2 + dns_name.len());
    atv.extend_from_slice(&cn_oid);
    atv.extend_from_slice(&der_tlv(0x0c, dns_name.as_bytes())); // UTF8String
    let rdn = der_tlv(0x31, &der_seq(&atv)); // SET { SEQUENCE { OID, UTF8String } }
    let name = der_seq(&rdn);

    // Validity: 2020-01-01T00:00:00Z .. 2099-12-31T23:59:59Z (GeneralizedTime).
    let mut validity_inner = Vec::new();
    validity_inner.extend_from_slice(&der_tlv(0x18, b"20200101000000Z"));
    validity_inner.extend_from_slice(&der_tlv(0x18, b"20991231235959Z"));
    let validity = der_seq(&validity_inner);

    // X.509 v3 Extensions:
    //  - basicConstraints (2.5.29.19): CA=FALSE
    //  - keyUsage (2.5.29.15): critical, digitalSignature
    //  - subjectAltName (2.5.29.17): dNSName = dns_name
    let bc_ext = der_seq(&[&[0x06, 0x03, 0x55, 0x1d, 0x13][..], &der_tlv(0x04, &der_seq(&[]))].concat());
    let ku_ext = der_seq(&[&[0x06, 0x03, 0x55, 0x1d, 0x0f][..], &[0x01, 0x01, 0xff][..], &der_tlv(0x04, &der_tlv(0x03, &[0x07, 0x80]))].concat());
    let san_val = der_seq(&der_tlv(0x82, dns_name.as_bytes()));
    let san_ext = der_seq(&[&[0x06, 0x03, 0x55, 0x1d, 0x11][..], &der_tlv(0x04, &san_val)].concat());
    let exts = der_tlv(0xa3, &der_seq(&[bc_ext, ku_ext, san_ext].concat()));

    // TBSCertificate
    let mut tbs_body = Vec::with_capacity(spki.as_ref().len() + 256);
    tbs_body.extend_from_slice(&[0xa0, 0x03, 0x02, 0x01, 0x02]); // [0] EXPLICIT INTEGER 2 (v3)
    tbs_body.extend_from_slice(&der_tlv(0x02, &serial)); // serialNumber
    tbs_body.extend_from_slice(&alg_id); // signature
    tbs_body.extend_from_slice(&name); // issuer
    tbs_body.extend_from_slice(&validity); // validity
    tbs_body.extend_from_slice(&name); // subject
    tbs_body.extend_from_slice(spki.as_ref()); // subjectPublicKeyInfo
    tbs_body.extend_from_slice(&exts); // [3] EXPLICIT extensions
    let tbs = der_seq(&tbs_body);

    // Sign TBSCertificate directly with pure ML-DSA-87 (empty context per FIPS 204 / RFC 9881).
    let mut sig = vec![0u8; ML_DSA_87_SIGNING.signature_len()];
    let sig_len = keypair.sign(&tbs, &mut sig).map_err(|_| "ML-DSA-87 certificate signing failed".to_owned())?;
    sig.truncate(sig_len);

    // Certificate ::= SEQUENCE { tbsCertificate, signatureAlgorithm, signatureValue BIT STRING }
    let mut sig_bits = Vec::with_capacity(1 + sig.len());
    sig_bits.push(0x00); // 0 unused bits
    sig_bits.extend_from_slice(&sig);
    let cert_der = der_seq(&[tbs, alg_id, der_tlv(0x03, &sig_bits)].concat());

    let sha256_hex = sha256_hex(&cert_der);
    let sha384_hex = sha384_hex(&cert_der);
    Ok(MlDsa87Cert { cert: CertificateDer::from(cert_der), key: PrivatePkcs8KeyDer::from(pkcs8.as_ref().to_vec()), sha256_hex, sha384_hex })
}

fn der_seq(content: &[u8]) -> Vec<u8> {
    der_tlv(0x30, content)
}

fn der_tlv(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + 5 + content.len());
    out.push(tag);
    let len = content.len();
    if len < 0x80 {
        out.push(len as u8);
    } else if len <= 0xff {
        out.push(0x81);
        out.push(len as u8);
    } else if len <= 0xffff {
        out.push(0x82);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        out.push(0x83);
        out.push(((len >> 16) & 0xff) as u8);
        out.push(((len >> 8) & 0xff) as u8);
        out.push((len & 0xff) as u8);
    }
    out.extend_from_slice(content);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::{
        ClientConfig, ClientConnection, ServerConfig, ServerConnection,
        client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
        pki_types::{ServerName, UnixTime},
    };
    use std::{io, sync::Arc};

    #[derive(Debug)]
    struct PinVerifier {
        sha384: String,
        require_pq_sig: bool,
        provider: Arc<CryptoProvider>,
    }

    impl ServerCertVerifier for PinVerifier {
        fn verify_server_cert(&self, end: &CertificateDer<'_>, _: &[CertificateDer<'_>], _: &ServerName<'_>, _: &[u8], _: UnixTime) -> Result<ServerCertVerified, rustls::Error> {
            if sha384_hex(end.as_ref()) == self.sha384 { Ok(ServerCertVerified::assertion()) } else { Err(rustls::Error::General("cert pin mismatch".into())) }
        }

        fn verify_tls12_signature(&self, m: &[u8], c: &CertificateDer<'_>, d: &rustls::DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
            rustls::crypto::verify_tls12_signature(m, c, d, &self.provider.signature_verification_algorithms)
        }

        fn verify_tls13_signature(&self, m: &[u8], c: &CertificateDer<'_>, d: &rustls::DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
            if self.require_pq_sig && !is_pq_signature_scheme(d.scheme) {
                return Err(rustls::Error::General(format!("non-PQ signature scheme {:?}", d.scheme)));
            }
            rustls::crypto::verify_tls13_signature(m, c, d, &self.provider.signature_verification_algorithms)
        }

        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            self.provider.signature_verification_algorithms.supported_schemes()
        }
    }

    fn handshake(client: &mut ClientConnection, server: &mut ServerConnection) -> Result<(), rustls::Error> {
        let mut c2s = Vec::new();
        let mut s2c = Vec::new();
        for _ in 0..32 {
            while client.wants_write() {
                client.write_tls(&mut c2s).map_err(|e| rustls::Error::General(e.to_string()))?;
            }
            if !c2s.is_empty() {
                let mut slice = &c2s[..];
                while !slice.is_empty() {
                    server.read_tls(&mut slice).map_err(|e| rustls::Error::General(e.to_string()))?;
                    server.process_new_packets()?;
                }
                c2s.clear();
            }
            while server.wants_write() {
                server.write_tls(&mut s2c).map_err(|e| rustls::Error::General(e.to_string()))?;
            }
            if !s2c.is_empty() {
                let mut slice = &s2c[..];
                while !slice.is_empty() {
                    client.read_tls(&mut slice).map_err(|e| rustls::Error::General(e.to_string()))?;
                    client.process_new_packets()?;
                }
                s2c.clear();
            }
            if !client.is_handshaking() && !server.is_handshaking() {
                return Ok(());
            }
        }
        Err(rustls::Error::General(io::Error::new(io::ErrorKind::TimedOut, "handshake did not finish").to_string()))
    }

    /// Strict Olo-to-Olo TLS 1.3 handshake negotiates CNSA 2.0 end-to-end:
    /// ML-KEM-1024 key exchange, AES-256-GCM-SHA384, and ML-DSA-87 signature.
    #[test]
    fn strict_cnsa2_handshake_uses_mlkem1024_aes256_and_mldsa87() {
        let cert = generate_mldsa87_self_signed("olo-rex").expect("ML-DSA-87 cert");
        let server_provider = Arc::new(strict_provider());
        let server_cfg = ServerConfig::builder_with_provider(server_provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert.cert], cert.key.into())
            .unwrap();

        let client_provider = Arc::new(strict_provider());
        let client_cfg = ClientConfig::builder_with_provider(client_provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(PinVerifier { sha384: cert.sha384_hex, require_pq_sig: true, provider: client_provider }))
            .with_no_client_auth();

        let mut server = ServerConnection::new(Arc::new(server_cfg)).unwrap();
        let mut client = ClientConnection::new(Arc::new(client_cfg), ServerName::try_from("olo-rex").unwrap()).unwrap();
        handshake(&mut client, &mut server).expect("CNSA 2.0 handshake");

        assert_eq!(client.negotiated_key_exchange_group().unwrap().name(), rustls::NamedGroup::MLKEM1024);
        assert_eq!(client.negotiated_cipher_suite().unwrap().suite(), rustls::CipherSuite::TLS13_AES_256_GCM_SHA384);
    }

    /// Strict provider refuses classical-only peers (X25519-only or AES-128-only),
    /// while seamlessly accepting pre-upgrade Olo clients that still advertise
    /// `X25519MLKEM768` alongside `X25519`.
    #[test]
    fn strict_provider_rejects_classical_only_and_accepts_pre_upgrade_client() {
        let cert = generate_mldsa87_self_signed("olo-rex").expect("ML-DSA-87 cert");
        let server_cfg = Arc::new(
            ServerConfig::builder_with_provider(Arc::new(strict_provider()))
                .with_protocol_versions(&[&rustls::version::TLS13])
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(vec![cert.cert], cert.key.into())
                .unwrap(),
        );

        // 1. Classical-only client (X25519 only) MUST be rejected.
        let mut classical = r_aws::default_provider();
        classical.kx_groups = vec![r_aws::kx_group::X25519];
        let classical = Arc::new(classical);
        let classical_cfg = ClientConfig::builder_with_provider(classical.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(PinVerifier { sha384: cert.sha384_hex.clone(), require_pq_sig: false, provider: classical }))
            .with_no_client_auth();
        let mut server = ServerConnection::new(server_cfg.clone()).unwrap();
        let mut client = ClientConnection::new(Arc::new(classical_cfg), ServerName::try_from("olo-rex").unwrap()).unwrap();
        assert!(handshake(&mut client, &mut server).is_err(), "classical-only X25519 client must be rejected");

        // 2. AES-128-only client MUST be rejected.
        let mut aes128 = strict_provider();
        aes128.cipher_suites = vec![r_aws::cipher_suite::TLS13_AES_128_GCM_SHA256];
        let aes128 = Arc::new(aes128);
        let aes128_cfg = ClientConfig::builder_with_provider(aes128.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(PinVerifier { sha384: cert.sha384_hex.clone(), require_pq_sig: false, provider: aes128 }))
            .with_no_client_auth();
        let mut server = ServerConnection::new(server_cfg.clone()).unwrap();
        let mut client = ClientConnection::new(Arc::new(aes128_cfg), ServerName::try_from("olo-rex").unwrap()).unwrap();
        assert!(handshake(&mut client, &mut server).is_err(), "128-bit-only client must be rejected");

        // 3. Pre-upgrade client (X25519 first, X25519MLKEM768 later in list)
        // seamlessly upgrades to X25519MLKEM768 + AES-256-GCM + ML-DSA-87 via HRR.
        let mut legacy = r_aws::default_provider();
        legacy.kx_groups = vec![r_aws::kx_group::X25519, r_aws::kx_group::X25519MLKEM768];
        let legacy = Arc::new(legacy);
        let legacy_cfg = ClientConfig::builder_with_provider(legacy.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(PinVerifier { sha384: cert.sha384_hex, require_pq_sig: true, provider: legacy }))
            .with_no_client_auth();
        let mut server = ServerConnection::new(server_cfg).unwrap();
        let mut client = ClientConnection::new(Arc::new(legacy_cfg), ServerName::try_from("olo-rex").unwrap()).unwrap();
        handshake(&mut client, &mut server).expect("pre-upgrade client must seamlessly upgrade via HRR");
        assert_eq!(client.negotiated_key_exchange_group().unwrap().name(), rustls::NamedGroup::X25519MLKEM768);
        assert_eq!(client.negotiated_cipher_suite().unwrap().suite(), rustls::CipherSuite::TLS13_AES_256_GCM_SHA384);
    }

    /// General internet provider prefers X25519MLKEM768 + AES-256-GCM-SHA384
    /// ahead of classical groups and 128-bit suites.
    #[test]
    fn general_provider_prefers_pq_and_256bit() {
        let p = provider();
        assert_eq!(p.kx_groups[0].name(), rustls::NamedGroup::X25519MLKEM768);
        assert_eq!(p.cipher_suites[0].suite(), rustls::CipherSuite::TLS13_AES_256_GCM_SHA384);
        assert_eq!(p.cipher_suites[1].suite(), rustls::CipherSuite::TLS13_CHACHA20_POLY1305_SHA256);
    }
}

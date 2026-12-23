//! Post-quantum cryptography for Olo (NSA CNSA 2.0 / NIST FIPS 203 & 204):
//!
//! - [`tls`] (`tls` feature): `rustls` `CryptoProvider`s backed by `aws-lc-rs`
//!   that prefer hybrid/pure ML-KEM key exchange (`X25519MLKEM768`,
//!   `MLKEM1024`) and 256-bit AEAD suites (`TLS13_AES_256_GCM_SHA384`,
//!   `TLS13_CHACHA20_POLY1305_SHA256`), strict PQ-only providers for
//!   Olo-to-Olo links, and ephemeral NIST FIPS 204 **ML-DSA-87**
//!   self-signed X.509 v3 certificate generation.
//! - [`quic`] (`quic` feature): quinn configs for Olo-to-Olo QUIC links that
//!   use AES-128 for Initial packets alone, as rustls requires, and end a
//!   handshake that would use it for traffic.
//! - [`kem`] (`kem` feature): pure-Rust FIPS 203 **ML-KEM-1024** +
//!   HKDF-SHA-384 + 256-bit **XChaCha20-Poly1305** authenticated sessions for
//!   Olo's local Secret Service and keyring prompt exchanges.

#[cfg(feature = "tls")]
pub mod tls;

#[cfg(feature = "quic")]
pub mod quic;

#[cfg(feature = "kem")]
pub mod kem;

/// Minimum RSA key size (bits) recommended by CNSA 2.0 / post-quantum
/// transition guidance. Olo warns when smaller RSA keys are used without
/// blocking them.
pub const MIN_RSA_BITS: usize = 3072;

/// Whether an SSH key exchange algorithm name uses post-quantum key exchange
/// (NIST FIPS 203 ML-KEM hybrid or NTRU Prime hybrid).
pub fn is_pq_ssh_kex(name: &str) -> bool {
    matches!(name.trim(), "mlkem768x25519-sha256" | "mlkem768nistp256-sha256" | "mlkem1024nistp384-sha384" | "sntrup761x25519-sha512" | "sntrup761x25519-sha512@openssh.com")
}

/// Whether an SSH cipher provides 256-bit symmetric strength (128-bit
/// post-quantum Grover security).
pub fn is_strong_ssh_cipher(name: &str) -> bool {
    matches!(name.trim(), "chacha20-poly1305@openssh.com" | "aes256-gcm@openssh.com" | "aes256-ctr")
}

/// Exact bit length of a big-endian RSA modulus (ignoring leading zero bytes).
pub fn rsa_modulus_bits(n_bytes: &[u8]) -> usize {
    let Some(idx) = n_bytes.iter().position(|&b| b != 0) else {
        return 0;
    };
    let trimmed = &n_bytes[idx..];
    trimmed.len() * 8 - (trimmed[0].leading_zeros() as usize)
}

/// Human-readable label when an RSA key falls below [`MIN_RSA_BITS`].
pub fn weak_rsa_label(bits: usize) -> Option<String> {
    (bits < MIN_RSA_BITS).then(|| format!("RSA {bits}-bit"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssh_policy_classification_distinguishes_pq_and_legacy() {
        assert!(is_pq_ssh_kex("mlkem768x25519-sha256"));
        assert!(is_pq_ssh_kex("sntrup761x25519-sha512@openssh.com"));
        assert!(!is_pq_ssh_kex("curve25519-sha256"));
        assert!(!is_pq_ssh_kex("diffie-hellman-group14-sha256"));

        assert!(is_strong_ssh_cipher("chacha20-poly1305@openssh.com"));
        assert!(is_strong_ssh_cipher("aes256-gcm@openssh.com"));
        assert!(!is_strong_ssh_cipher("aes128-gcm@openssh.com"));
        assert!(!is_strong_ssh_cipher("aes128-ctr"));

        let mut mod2048 = vec![0u8; 257];
        mod2048[1] = 0x80;
        assert_eq!(rsa_modulus_bits(&mod2048), 2048);
        assert_eq!(weak_rsa_label(2048).as_deref(), Some("RSA 2048-bit"));
        assert_eq!(weak_rsa_label(3072), None);
        assert_eq!(weak_rsa_label(4096), None);
    }
}

use super::*;

#[test]
fn a_recognized_fingerprint_never_extends_the_certificate_dates() {
    // A DER leaf valid from January 2024 to January 2025. Only the
    // certificate verifier reads this fixture. No key or server is needed.
    let leaf = CertificateDer::from(&b"0H0;\x02\x01\x010\x05\x06\x03+ep0\x000\x1e\x17\r240101000000Z\x17\r250101000000Z0\x000\x0b0\x05\x06\x03+ep\x03\x02\x00\x010\x05\x06\x03+ep\x03\x02\x00\x01"[..]);
    let checker = ForApproval(crypto::aws_lc_rs::default_provider().signature_verification_algorithms);
    let server = ServerName::try_from("test.example").unwrap();
    let verify = |second| checker.verify_server_cert(&leaf, &[], &server, &[], UnixTime::since_unix_epoch(Duration::from_secs(second)));
    assert!(matches!(verify(1_704_067_199), Err(rustls::Error::InvalidCertificate(rustls::CertificateError::NotValidYet))));
    assert!(verify(1_704_067_200).is_ok());
    assert!(verify(1_735_689_600).is_ok());
    assert!(matches!(verify(1_735_689_601), Err(rustls::Error::InvalidCertificate(rustls::CertificateError::Expired))));
}

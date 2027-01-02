//! OTalk asks about the certificate before it sends even the RDP user name.
//! Each approval belongs to one sign-in attempt.

use std::{sync::Arc, time::Duration};

use ironrdp_connector::{
    ClientConnector, ClientConnectorState, Config, ConnectionResult, ConnectorErrorKind, ConnectorResult, Credentials, DesktopSize,
    credssp::{CredsspAuth, CredsspSequence},
    sspi::{credssp::NStatusCode, generator::NetworkRequest},
};
use ironrdp_core::WriteBuf;
use ironrdp_pdu::{
    gcc,
    nego::SecurityProtocol,
    rdp::capability_sets::{MajorPlatformType, RailSupportLevel},
};
use ironrdp_tokio::{NetworkClient, TokioFramed, Upgraded, connect_begin, connect_finalize, mark_as_upgraded, perform_credssp_with_context};
use rustls::{
    DigitallySignedStruct, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{self, WebPkiSupportedAlgorithms},
    pki_types::{CertificateDer, ServerName, UnixTime},
};
use sha2::{Digest as _, Sha256};
use socket2::{SockRef, TcpKeepalive};
use tokio::{io::AsyncReadExt as _, net::TcpStream, sync::oneshot, time};
use tokio_rustls::{TlsConnector, client::TlsStream};
use x509_cert::{Certificate, der::Decode as _};
use zeroize::{Zeroize as _, Zeroizing};

use crate::{Computer, Event, LoginTarget, Options, SignIn, check_password};

pub(crate) type Transport = TokioFramed<TlsStream<TcpStream>>;

struct Pending {
    stream: TlsStream<TcpStream>,
    connector: ClientConnector,
    upgraded: Upgraded,
}

impl Pending {
    fn certificate(&self) -> Result<&CertificateDer<'static>, String> {
        self.stream.get_ref().1.peer_certificates().and_then(|chain| chain.first()).ok_or_else(|| "The remote computer sent no certificate.".into())
    }
}

pub(crate) async fn connect(options: Options, emit: &mut dyn FnMut(Event)) -> Result<Option<(Transport, ConnectionResult)>, String> {
    let Options { computer, username, sign_in, authorization } = options;
    let pending = negotiate(&computer).await?;
    let certificate = pending.certificate()?.clone();
    let digest: [u8; 32] = Sha256::digest(certificate.as_ref()).into();
    let fingerprint = digest.iter().map(|byte| format!("{byte:02X}")).collect::<Vec<_>>().join(":");
    let (reply, decision) = oneshot::channel();
    emit(Event::Certificate { fingerprint, reply });
    let approved = async { if matches!(decision.await, Ok(true)) { Ok(Some(())) } else { Err("The certificate wasn’t accepted.") } };
    let Some((pending, ())) = review(pending, approved, &computer, &certificate).await? else { return Ok(None) };
    let cert = Certificate::from_der(&certificate).map_err(|_| "The remote computer’s certificate is invalid.")?;
    let check = || {
        valid_at(&cert, UnixTime::now()).map_err(|error| tls_problem(Some(&error)))?;
        if authorization.as_ref().is_some_and(|allowed| !allowed()) {
            return Err("This permission changed. Review it again.");
        }
        Ok(())
    };
    check()?;
    let public_key = cert.tbs_certificate().subject_public_key_info().subject_public_key.as_bytes().ok_or("The certificate has no usable public key.")?.to_vec();
    let (domain, user) = username.split_once('\\').unwrap_or(("", &username));
    let (pending, password) = match sign_in {
        SignIn::Typed(password) => (pending, password),
        SignIn::Choose(choose) => {
            let target = LoginTarget { hostname: computer.host.clone(), port: computer.port, domain: domain.to_owned(), user: user.to_owned(), certificate: digest };
            let Some((pending, login)) = review(pending, choose(target.clone()), &computer, &certificate).await? else { return Ok(None) };
            check()?;
            if login.target != target {
                return Err("Passwords couldn’t provide this login.".into());
            }
            let password = (login.take)()?;
            check_password(&password)?;
            (pending, password)
        }
    };

    emit(Event::Authenticating);
    check()?;
    time::timeout(Duration::from_secs(45), authenticate(pending, computer.host, domain, user, password, public_key)).await.map_err(|_| "The remote computer took too long to sign you in.")?.map(Some)
}

/// Olo's server allows 15 seconds for negotiation. Release the connection
/// during a long review of the certificate or login. A replacement TLS
/// connection must present the same certificate. Never retry after NLA starts.
async fn review<T>(
    mut pending: Pending,
    decision: impl Future<Output = Result<Option<T>, &'static str>>,
    computer: &Computer,
    certificate: &CertificateDer<'_>,
) -> Result<Option<(Pending, T)>, String> {
    tokio::pin!(decision);
    let mut byte = [0];
    tokio::select! {
        biased;
        _ = time::sleep(Duration::from_secs(10)) => {}
        _ = pending.stream.read(&mut byte) => {}
        answer = &mut decision => return Ok(answer?.map(|answer| (pending, answer))),
    }
    drop(pending);
    let Some(answer) = decision.await? else { return Ok(None) };
    let fresh = negotiate(computer).await?;
    if fresh.certificate()?.as_ref() != certificate.as_ref() {
        return Err("The remote computer’s certificate changed. Check its fingerprint before trying again.".into());
    }
    Ok(Some((fresh, answer)))
}

async fn negotiate(options: &Computer) -> Result<Pending, String> {
    time::timeout(Duration::from_secs(15), async {
        let name = ServerName::try_from(options.host.clone()).map_err(|_| "Enter a valid computer name or IP address.")?;
        let stream = TcpStream::connect((options.host.as_str(), options.port)).await.map_err(|_| "Check the computer name and port, then try again.")?;
        stream.set_nodelay(true).map_err(|err| err.to_string())?;
        // A server sends nothing for as long as its display updates are paused. These probes keep
        // firewalls from dropping the quiet connection, and find out when the computer is gone.
        let probes = TcpKeepalive::new().with_time(Duration::from_secs(60)).with_interval(Duration::from_secs(30));
        SockRef::from(&stream).set_tcp_keepalive(&probes).map_err(|err| err.to_string())?;
        let local = stream.local_addr().map_err(|err| err.to_string())?;
        let mut framed = TokioFramed::new(stream);
        let mut connector = ClientConnector::new(config(options.width, options.height), local);
        let upgrade = connect_begin(&mut framed, &mut connector).await.map_err(|_| "Remote Desktop requires TLS and Network Level Authentication.")?;
        let (stream, leftover) = framed.into_inner();
        if !leftover.is_empty() || !matches!(connector.state, ClientConnectorState::EnhancedSecurityUpgrade { selected_protocol: SecurityProtocol::HYBRID | SecurityProtocol::HYBRID_EX }) {
            return Err("Remote Desktop requires TLS and Network Level Authentication.".into());
        }
        let provider = Arc::new(crypto::aws_lc_rs::default_provider());
        let verifier = ForApproval(provider.signature_verification_algorithms);
        let mut tls = rustls::ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
            .map_err(|_| "OTalk couldn’t start TLS.")?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(verifier))
            .with_no_client_auth();
        tls.resumption = rustls::client::Resumption::disabled();
        let stream = TlsConnector::from(Arc::new(tls)).connect(name, stream).await.map_err(|error| tls_problem(error.get_ref().and_then(|e| e.downcast_ref::<rustls::Error>())))?;
        let upgraded = mark_as_upgraded(upgrade, &mut connector);
        Ok(Pending { stream, connector, upgraded })
    })
    .await
    .map_err(|_| "The remote computer took too long to connect.")?
}

fn tls_problem(error: Option<&rustls::Error>) -> &'static str {
    use rustls::{CertificateError, Error::InvalidCertificate};
    match error {
        Some(InvalidCertificate(CertificateError::Expired)) => "The certificate has expired.",
        Some(InvalidCertificate(CertificateError::NotValidYet)) => "The certificate is not valid yet.",
        Some(InvalidCertificate(_)) => "The remote computer’s certificate is invalid.",
        _ => "Couldn’t connect to the remote computer.",
    }
}

fn valid_at(cert: &Certificate, now: UnixTime) -> Result<(), rustls::Error> {
    let validity = cert.tbs_certificate().validity();
    if now.as_secs() < validity.not_before.to_unix_duration().as_secs() {
        return Err(rustls::CertificateError::NotValidYet.into());
    }
    if now.as_secs() > validity.not_after.to_unix_duration().as_secs() {
        return Err(rustls::CertificateError::Expired.into());
    }
    Ok(())
}

/// A self-signed RDP certificate gets its identity from the fingerprint
/// check in review(). Rustls still verifies the server's handshake signature.
#[derive(Debug)]
struct ForApproval(WebPkiSupportedAlgorithms);

impl ServerCertVerifier for ForApproval {
    fn verify_server_cert(&self, leaf: &CertificateDer<'_>, _: &[CertificateDer<'_>], _: &ServerName<'_>, _: &[u8], now: UnixTime) -> Result<ServerCertVerified, rustls::Error> {
        let cert = Certificate::from_der(leaf).map_err(|_| rustls::CertificateError::BadEncoding)?;
        valid_at(&cert, now)?;
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        crypto::verify_tls12_signature(message, cert, dss, &self.0)
    }

    fn verify_tls13_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        crypto::verify_tls13_signature(message, cert, dss, &self.0)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.supported_schemes()
    }
}

/// NTLM needs only the approved connection. Refuse any request for a
/// separate authentication service.
struct NoOtherServer;

impl NetworkClient for NoOtherServer {
    async fn send(&mut self, _: &NetworkRequest) -> ConnectorResult<Vec<u8>> {
        Err(ironrdp_connector::general_err!("Unexpected network request during sign-in"))
    }
}

async fn authenticate(pending: Pending, host: String, domain: &str, user: &str, mut password: Zeroizing<String>, public_key: Vec<u8>) -> Result<(Transport, ConnectionResult), String> {
    let Pending { stream, mut connector, upgraded } = pending;
    let mut transport = TokioFramed::new(stream);
    connector.config.domain = (!domain.is_empty()).then(|| domain.to_owned());
    connector.config.credentials = Credentials::UsernamePassword { username: user.to_owned(), password: std::mem::take(&mut *password) };
    let start = CredsspSequence::init_for_connector(&connector, (&host).into(), public_key.clone(), CredsspAuth::Ntlm);
    // IronRDP copies the config into every later display activation. Only
    // CredSSP needs the password, and it already has its own copy.
    if let Credentials::UsernamePassword { password, .. } = &mut connector.config.credentials {
        password.zeroize();
    }
    let (sequence, request) = start.map_err(|_| "OTalk couldn’t start sign-in. Check the user name and domain.")?;
    let sequence = perform_credssp_with_context(&mut transport, &mut NoOtherServer, &mut WriteBuf::new(), sequence, request).await.map_err(|err| match err.kind() {
        ConnectorErrorKind::AccessDenied => "The remote computer denied access to this account.",
        ConnectorErrorKind::Credssp(e) => match e.nstatus {
            Some(NStatusCode::LOGON_FAILURE | NStatusCode::NO_SUCH_USER | NStatusCode::WRONG_PASSWORD) => "Sign-in failed. Check the user name, domain and password.",
            Some(NStatusCode::PASSWORD_EXPIRED | NStatusCode::PASSWORD_MUST_CHANGE) => "Change your password on the remote computer before signing in.",
            Some(NStatusCode::ACCOUNT_LOCKED_OUT) => "The remote computer has locked this account.",
            _ => "The remote computer couldn’t verify this account.",
        },
        _ => "The connection failed during sign-in.",
    })?;
    connector.complete_credssp(sequence).map_err(|_| "OTalk couldn’t complete Network Level Authentication.")?;
    let outcome = connect_finalize(upgraded, connector, &mut transport, &mut NoOtherServer, host.into(), public_key, None).await.map_err(|_| "Couldn’t connect to the remote computer.")?;
    let connected = outcome.into_connected().map_err(|_| "The remote computer asked OTalk to connect to a different computer.")?;
    Ok((transport, connected))
}

#[expect(deprecated, reason = "IronRDP still requires enable_audio_playback in a Config literal")]
pub(crate) fn config(width: u16, height: u16) -> Config {
    Config {
        desktop_size: DesktopSize { width, height },
        monitor_layout: None,
        desktop_scale_factor: 0,
        desktop_physical_size: None,
        desktop_orientation: None,
        device_scale_factor: None,
        monitor_extended_layout: None,
        relative_mouse_input: false,
        // enable_tls offers the legacy TLS-only login. CredSSP includes TLS.
        enable_tls: false,
        enable_credssp: true,
        enable_standard_rdp_security: false,
        // A user name here would put it in the unencrypted X.224 cookie.
        credentials: Credentials::UsernamePassword { username: String::new(), password: String::new() },
        domain: None,
        client_build: 0,
        client_name: "OTalk".into(),
        keyboard_type: gcc::KeyboardType::IBM_ENHANCED,
        keyboard_subtype: 0,
        keyboard_functional_keys_count: 12,
        keyboard_layout: 0,
        connection_type: gcc::ConnectionType::Lan,
        ime_file_name: String::new(),
        bitmap: None,
        dig_product_id: String::new(),
        client_dir: String::new(),
        alternate_shell: String::new(),
        work_dir: String::new(),
        remote_application_mode: false,
        rail_support_level: RailSupportLevel::empty(),
        platform: MajorPlatformType::UNIX,
        hardware_id: None,
        request_data: None,
        autologon: false,
        enable_audio_playback: false,
        enable_audio_capture: false,
        redirect_multiple_audio_devices: false,
        audio_playback_mode: None,
        performance_flags: Default::default(),
        license_cache: None,
        timezone_info: Default::default(),
        dynamic_time_zone: None,
        compression_type: None,
        enable_server_pointer: true,
        pointer_software_rendering: true,
        multitransport_flags: None,
        support_dyn_vc_gfx_protocol: false,
        rdp_version: gcc::RdpVersion::V5_PLUS,
    }
}

#[cfg(test)]
mod tests;

//! One RDP server for each connection, so what a connection does is
//! known to be that address's: a wrong password is counted against the
//! address that gave it, and nothing is sent before the password has
//! passed (NLA: TLS, then CredSSP, before any of the desktop).

use std::{net::SocketAddr, sync::Arc, time::Duration};

use ironrdp_pdu::rdp::client_info::ClientInfoFlags;
use ironrdp_server::{ConnectionHandler, ConnectionInfo, Credentials, DesktopSize, RdpServer, ServerResult};

use crate::{
    clipboard::Clipboard,
    display::{Display, Gfx},
    input,
    session::{Session, SoundAt},
    sound::Sound,
};

/// The largest desktop a device may ask for.
const MOST: DesktopSize = DesktopSize { width: 3840, height: 2160 };

/// What a connection's server needs from the service.
pub struct Identity<'a> {
    pub tls: Arc<rustls::ServerConfig>,
    pub public_key: Vec<u8>,
    /// The account's user name and the password's NT hash.
    pub user: &'a str,
    pub credential: &'a str,
}

/// A server for one connection.
pub fn build(identity: &Identity, session: &Arc<Session>, negotiation: Duration) -> RdpServer {
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::clone(&identity.tls));
    let mut server = RdpServer::builder()
        // (Never bound: each connection's stream is accepted by the
        // service and handed over.)
        .with_addr(SocketAddr::from(([127, 0, 0, 1], 0)))
        .with_hybrid(acceptor, identity.public_key.clone())
        .with_input_handler(input::Handler::new(Arc::clone(session)))
        .with_display_handler(Display::new(Arc::clone(session)))
        .with_gfx_factory(Some(Box::new(Gfx { session: Arc::clone(session) })))
        // (Both offered whatever their boxes say, so ticking either during
        // the connection takes effect at once.)
        .with_sound_factory(Some(Box::new(Sound { session: Arc::clone(session) }) as Box<dyn ironrdp_server::SoundServerFactory>))
        .with_cliprdr_factory(Some(Box::new(Clipboard { session: Arc::clone(session) }) as Box<dyn ironrdp_server::CliprdrServerFactory>))
        .with_connection_handler(Some(Box::new(Connection { session: Arc::clone(session) })))
        .with_honor_client_desktop_size(Some(MOST))
        .with_negotiation_timeout(negotiation)
        .build();
    server.enable_redraw_pacing(ironrdp_server::DEFAULT_REDRAW_INTERVAL);
    server.set_credentials(Some(Credentials { username: identity.user.to_owned(), password: identity.credential.to_owned(), domain: None }));
    *session.events.lock().unwrap() = Some(server.event_sender().clone());
    server
}

/// What the connection says of the device.
struct Connection {
    session: Arc<Session>,
}

impl ConnectionHandler for Connection {
    fn on_client_info(&mut self, flags: ClientInfoFlags) -> ServerResult<()> {
        let at = if flags.contains(ClientInfoFlags::REMOTE_CONSOLE_AUDIO) {
            SoundAt::Computer
        } else if flags.contains(ClientInfoFlags::NO_AUDIO_PLAYBACK) {
            SoundAt::Nowhere
        } else {
            SoundAt::Device
        };
        self.session.sound_at.send_replace(at);
        Ok(())
    }

    fn on_connection_info(&mut self, info: &ConnectionInfo) {
        *self.session.scale.lock().unwrap() = info.desktop_scale_factor.filter(|s| (100..=500).contains(s));
    }
}

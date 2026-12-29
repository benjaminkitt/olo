//! Dial an explicit route through the authorized local Rex control socket.
//! The service owns its tailnet, paired devices and network plugins.
//! A refusal must never redirect a connection to ordinary TCP.

use super::{RexEndpoint, RexError, RexStream, authority_host, check_account, login_authority, user_label};
use std::{path::PathBuf, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RelayRoute {
    Tailnet { host: String, port: u16, tls: bool },
    Pairing { server: String },
    Plugin { address: String },
}

#[derive(Clone, Debug)]
pub struct Relay {
    socket: PathBuf,
    protocol: &'static str,
    route: RelayRoute,
    pub(super) account: Option<String>,
}

fn invalid() -> RexError {
    RexError::InvalidEndpoint("Check the relay address. Leave out passwords, invitations and query strings.".into())
}

fn clean(value: &str) -> bool {
    !value.is_empty() && value.len() <= 2048 && !value.contains(['?', '#', '\\', '@', '%']) && !value.chars().any(|c| c.is_control() || c.is_whitespace())
}

fn plugin(address: &str) -> bool {
    if !clean(address) {
        return false;
    }
    let Ok(url) = url::Url::parse(address) else { return false };
    !matches!(url.scheme(), "local" | "ssh" | "file" | "unix" | "http" | "https" | "pair" | "ws" | "wss")
        && url.host().is_some()
        && url.port() != Some(0)
        && url.username().is_empty()
        && url.password().is_none()
}

impl RelayRoute {
    fn protocol(&self, revision: u32) -> Result<&'static str, RexError> {
        let minimum = match self {
            Self::Pairing { server } if (1..=160).contains(&server.len()) && server.bytes().all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b)) => 34,
            Self::Tailnet { host, port, .. } if clean(host) && *port > 0 && url::Host::parse(&authority_host(host)).is_ok() => 32,
            Self::Plugin { address } if plugin(address) => 54,
            _ => return Err(invalid()),
        };
        if revision < minimum {
            return Err(RexError::InvalidEndpoint(format!("This route needs Rex API {minimum} or later on this computer.")));
        }
        Ok(if revision < 34 { "rex.tailnet.tcp.v1" } else { "rex.bytes.v1" })
    }

    fn request(&self) -> (String, String) {
        let mut query = url::form_urlencoded::Serializer::new(String::new());
        let (method, authority) = match self {
            Self::Pairing { server } => {
                query.append_pair("server", server);
                ("pairing", "localhost".to_owned())
            }
            Self::Tailnet { host, port, tls } => {
                query.append_pair("host", host).append_pair("port", &port.to_string());
                if *tls {
                    query.append_pair("tls", "1");
                }
                let name = authority_host(host);
                ("tailnet", if *tls && *port == 443 { name } else { format!("{name}:{port}") })
            }
            Self::Plugin { address } => {
                query.append_pair("address", address);
                ("net", "localhost".to_owned())
            }
        };
        (format!("/api/{method}/dial?{}", query.finish()), authority)
    }
}

impl RexEndpoint {
    /// Only explicit relay URLs use the local server. A MagicDNS name by
    /// itself keeps its normal verified HTTPS connection.
    pub fn parse_relay(raw: &str) -> Result<Option<(RelayRoute, Option<String>)>, RexError> {
        let Some((scheme, rest)) = raw.trim().split_once("://") else { return Ok(None) };
        if scheme != "pair" && !scheme.starts_with("net+") && !scheme.starts_with("tailnet+") {
            return Ok(None);
        }
        let (account, address) = login_authority(rest)?;
        if !clean(address) {
            return Err(invalid());
        }
        let route = match scheme {
            "pair" => RelayRoute::Pairing { server: address.to_owned() },
            "tailnet+http" | "tailnet+https" => {
                let tls = scheme == "tailnet+https";
                let (host, port) = match Self::parse(&format!("{}://{address}", if tls { "https" } else { "http" }), Default::default(), None)? {
                    Self::Https { host, port, .. } | Self::Http { host, port, .. } => (host, port),
                    _ => return Err(invalid()),
                };
                RelayRoute::Tailnet { host, port, tls }
            }
            _ => RelayRoute::Plugin { address: format!("{}://{address}", scheme.strip_prefix("net+").ok_or_else(invalid)?) },
        };
        route.protocol(u32::MAX)?;
        Ok(Some((route, account)))
    }

    /// The caller supplies the socket and revision of this computer's
    /// current control connection. Neither comes from the remote URL.
    pub fn via(socket: PathBuf, revision: u32, route: RelayRoute, account: Option<String>) -> Result<Self, RexError> {
        if !socket.is_absolute() {
            return Err(invalid());
        }
        if let Some(name) = &account {
            check_account(name)?;
        }
        let protocol = route.protocol(revision)?;
        Ok(Self::Via(Relay { socket, protocol, route, account }))
    }
}

impl Relay {
    pub(super) fn display(&self) -> String {
        let login = user_label(self.account.as_deref());
        match &self.route {
            RelayRoute::Tailnet { host, port, tls } => format!("tailnet+{}://{login}{}:{port}", if *tls { "https" } else { "http" }, authority_host(host)),
            RelayRoute::Pairing { server } => format!("pair://{login}{server}"),
            RelayRoute::Plugin { address } => format!("net+{}", address.replacen("://", &format!("://{login}"), 1)),
        }
    }

    pub(super) async fn connect(&self) -> Result<(RexStream, String), RexError> {
        tokio::time::timeout(Duration::from_secs(15), self.dial()).await.map_err(|_| RexError::Timeout)?
    }

    async fn dial(&self) -> Result<(RexStream, String), RexError> {
        let mut stream = UnixStream::connect(&self.socket).await?;
        let (path, host) = self.route.request();
        let request = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: Upgrade\r\nUpgrade: {}\r\n\r\n", self.protocol);
        stream.write_all(request.as_bytes()).await?;
        // Keep bytes already read past the end of the HTTP headers.
        let mut input = BufReader::new(stream).take(16 * 1024);
        let mut line = String::new();
        input.read_line(&mut line).await?;
        let mut status = line.split_whitespace();
        if status.next() != Some("HTTP/1.1") {
            return Err(RexError::Protocol("The local relay sent an invalid HTTP response.".into()));
        }
        match status.next().and_then(|s| s.parse::<u16>().ok()) {
            Some(101) => {}
            Some(code @ (401 | 403)) => return Err(RexError::InvalidEndpoint(format!("The local Rex service denied this route (HTTP {code})."))),
            Some(code) => return Err(RexError::ServerUnavailable(format!("The local relay could not open this route (HTTP {code})."))),
            None => return Err(RexError::Protocol("The local relay omitted the HTTP status.".into())),
        }
        let (mut connection, mut protocol) = (false, false);
        loop {
            line.clear();
            input.read_line(&mut line).await?;
            if line == "\r\n" {
                break;
            }
            let Some((name, value)) = line.strip_suffix("\r\n").and_then(|s| s.split_once(':')) else {
                return Err(RexError::Protocol("The local relay sent invalid or incomplete headers.".into()));
            };
            if name.eq_ignore_ascii_case("Connection") {
                connection |= value.split(',').any(|token| token.trim().eq_ignore_ascii_case("upgrade"));
            } else if name.eq_ignore_ascii_case("Upgrade") {
                if protocol || value.trim() != self.protocol {
                    return Err(RexError::Protocol("The local relay chose the wrong protocol.".into()));
                }
                protocol = true;
            }
        }
        if !connection || !protocol {
            return Err(RexError::Protocol("The local relay did not upgrade the connection.".into()));
        }
        Ok((RexStream::Boxed(Box::pin(input.into_inner())), host))
    }
}

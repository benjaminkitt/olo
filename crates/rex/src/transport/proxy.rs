//! An HTTP proxy sees the server authority only. TLS, the WebSocket
//! upgrade and the selected account stay inside the established tunnel.
use super::{RexError, TcpStream, authority_host};
use std::{env, net::IpAddr};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn no_proxy(host: &str, port: u16, exceptions: &str) -> bool {
    let host = host.trim_end_matches('.');
    let ip = host.parse::<IpAddr>().ok();
    if host.eq_ignore_ascii_case("localhost") || ip.is_some_and(|ip| ip.is_loopback()) {
        return true;
    }
    exceptions.split(',').map(str::trim).filter(|entry| !entry.is_empty()).any(|entry| {
        if entry == "*" {
            return true;
        }
        if let Some((network, width)) = entry.split_once('/') {
            let Ok(bits) = width.parse::<u32>() else { return false };
            return match (ip, network.parse::<IpAddr>()) {
                (Some(IpAddr::V4(addr)), Ok(IpAddr::V4(net))) if bits <= 32 => (u32::from(addr) ^ u32::from(net)).leading_zeros() >= bits,
                (Some(IpAddr::V6(addr)), Ok(IpAddr::V6(net))) if bits <= 128 => (u128::from(addr) ^ u128::from(net)).leading_zeros() >= bits,
                _ => false,
            };
        }
        let name = if entry.trim_matches(['[', ']']).parse::<IpAddr>().is_ok() && (!entry.starts_with('[') || entry.ends_with(']')) {
            entry
        } else if let Some((name, specified)) = entry.rsplit_once(':') {
            if specified.parse::<u16>() != Ok(port) {
                return false;
            }
            name
        } else {
            entry
        };
        let name = name.trim_matches(['[', ']']).trim_start_matches("*.").trim_matches('.');
        if let Some(addr) = ip {
            return name.parse::<IpAddr>().ok() == Some(addr);
        }
        !name.is_empty() && (host.eq_ignore_ascii_case(name) || host.to_ascii_lowercase().ends_with(&format!(".{}", name.to_ascii_lowercase())))
    })
}

fn from_environment(host: &str, port: u16, tls: bool) -> Result<Option<(String, u16)>, RexError> {
    let read = |key: &str| env::var(key).ok().filter(|s| !s.is_empty());
    let proxy = if tls { read("https_proxy").or_else(|| read("HTTPS_PROXY")) } else { read("http_proxy").or_else(|| if env::var_os("REQUEST_METHOD").is_none() { read("HTTP_PROXY") } else { None }) };
    let Some(proxy) = proxy else { return Ok(None) };
    if no_proxy(host, port, read("no_proxy").or_else(|| read("NO_PROXY")).as_deref().unwrap_or_default()) {
        return Ok(None);
    }
    let invalid = || RexError::InvalidEndpoint("Choose an HTTP proxy address without a password.".into());
    let parsed = url::Url::parse(&proxy).map_err(|_| invalid())?;
    if parsed.scheme() != "http" || parsed.path() != "/" || parsed.query().is_some() || parsed.fragment().is_some() || !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(invalid());
    }
    let server = parsed.host_str().ok_or_else(invalid)?.trim_matches(['[', ']']).to_owned();
    Ok(Some((server, parsed.port_or_known_default().ok_or_else(invalid)?)))
}

async fn establish(tcp: &mut TcpStream, host: &str, port: u16) -> Result<(), RexError> {
    let target = format!("{}:{port}", authority_host(host));
    if target.bytes().any(|b| b <= b' ' || b == b'@' || b == 127) {
        return Err(RexError::InvalidEndpoint("Check the HTTP server address.".into()));
    }
    tcp.write_all(format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n\r\n").as_bytes()).await?;
    // A response and the first bytes from the origin can share a read.
    let mut header = [0u8; 8192];
    let mut consumed = 0;
    let invalid = || RexError::Protocol("The proxy returned an incomplete HTTP response.".into());
    loop {
        if consumed == header.len() {
            return Err(invalid());
        }
        let count = tcp.peek(&mut header[consumed..]).await?;
        if count == 0 {
            return Err(invalid());
        }
        let start = consumed.saturating_sub(3);
        let end = header[start..consumed + count].windows(4).position(|row| row == b"\r\n\r\n").map(|e| start + e + 4);
        let next = end.unwrap_or(consumed + count);
        tcp.read_exact(&mut header[consumed..next]).await?;
        consumed = next;
        if end.is_some() {
            break;
        }
    }
    let line = header[..consumed].split(|&b| b == b'\n').next().ok_or_else(invalid)?;
    let mut fields = std::str::from_utf8(line).map_err(|_| invalid())?.split_ascii_whitespace();
    if !matches!(fields.next(), Some("HTTP/1.0" | "HTTP/1.1")) {
        return Err(invalid());
    }
    match fields.next().and_then(|x| x.parse::<u16>().ok()) {
        Some(200..=299) => Ok(()),
        Some(code @ (401 | 403 | 407)) => Err(RexError::InvalidEndpoint(format!("The proxy denied this connection (HTTP {code})."))),
        Some(code) => Err(RexError::ServerUnavailable(format!("The proxy could not connect to the server (HTTP {code})."))),
        None => Err(invalid()),
    }
}

pub(super) async fn dial(host: &str, port: u16, tls: bool, configured: bool) -> Result<TcpStream, RexError> {
    if configured && let Some(proxy) = from_environment(host, port, tls)? {
        let mut tcp = TcpStream::connect(proxy).await?;
        establish(&mut tcp, host, port).await?;
        Ok(tcp)
    } else {
        Ok(TcpStream::connect((host, port)).await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn excluded_hosts_match_a_domain_boundary_and_optional_port() {
        assert!(no_proxy("127.0.0.1", 7297, ""));
        assert!(no_proxy("a.example.org", 443, "localhost,.example.org"));
        assert!(!no_proxy("notexample.org", 443, "example.org"));
        assert!(!no_proxy("a.example.org", 443, "a.example.org:7297"));
        assert!(no_proxy("192.0.2.33", 443, "192.0.2.0/24"));
        assert!(no_proxy("2001:db8::1", 443, "[2001:db8::1]"));
        assert!(no_proxy("2001:db8::1", 443, "[2001:db8::1]:443"));
    }

    #[tokio::test]
    async fn each_proxy_connection_starts_with_a_fresh_authority_only() {
        let listen = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listen.local_addr().unwrap();
        let watching = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut tcp, _) = listen.accept().await.unwrap();
                let request = b"CONNECT example.org:443 HTTP/1.1\r\nHost: example.org:443\r\n\r\n";
                let mut packet = vec![0; request.len()];
                tcp.read_exact(&mut packet).await.unwrap();
                assert_eq!(packet.as_slice(), request);
                tcp.write_all(b"HTTP/1.1 200 OK\r\n\r\nfirst").await.unwrap();
            }
        });
        for _ in 0..2 {
            let mut tcp = TcpStream::connect(address).await.unwrap();
            establish(&mut tcp, "example.org", 443).await.unwrap();
            let mut data = [0u8; 5];
            tcp.read_exact(&mut data).await.unwrap();
            assert_eq!(&data, b"first");
        }
        watching.await.unwrap();
    }
}

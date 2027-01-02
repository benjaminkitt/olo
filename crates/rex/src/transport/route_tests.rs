use super::*;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

#[test]
fn a_login_account_is_separate_from_ssh_and_the_http_authority() {
    let parse = |raw| RexEndpoint::parse_login(raw, Arc::default(), None);
    let ep = parse("https://alice@[::1]:444/").unwrap();
    assert_eq!(ep.account(), Some("alice"));
    assert_eq!(ep.display(), "https://alice@[::1]:444");
    assert_eq!(offer("rex.control.v1", ep.account()).unwrap(), "rex.control.v1,rex.as.alice");
    assert_eq!(parse("alice@box.local").unwrap().account(), None);
    assert!(matches!(parse("alice@box.local"), Ok(RexEndpoint::Ssh { .. })));
    assert!(RexEndpoint::parse("https://alice@box", Arc::default(), None).is_err());
    for raw in ["http://alice:secret-42@host", "http://@host", "https://a@b@host", "https://a,b@host", "https://a%40b@host", "https://a@h/path", "https://a@h?token=foo", "ssh://a:secret-42@h"] {
        let failure = parse(raw).unwrap_err().to_string();
        assert!(!failure.contains("secret-42") && !failure.contains("token"), "{failure}");
    }
}

#[test]
fn only_an_explicit_relay_uses_the_local_service() {
    for raw in ["ssh://alice@host", "host.tail.ts.net", "https://host.tail.ts.net", "unix:///tmp/test"] {
        assert!(RexEndpoint::parse_relay(raw).unwrap().is_none());
    }
    for raw in [
        "pair://",
        "pair://host#secret",
        "pair://server?code=001",
        "tailnet+https://a:b@host",
        "tailnet+http://host:0",
        "net+ssh://somewhere",
        "net+custom://missing?secret",
        "net+custom://a:secret@host",
    ] {
        assert!(RexEndpoint::parse_relay(raw).is_err(), "{raw}");
    }
}

#[tokio::test]
async fn relay_preserves_upgrade_bytes_and_enforces_the_protocol_boundary() {
    use tokio::net::UnixListener;
    for (locator, rev, query, protocol) in [
        ("tailnet+http://alice@dev:7297", 32, "tailnet/dial?host=dev&port=7297", "rex.tailnet.tcp.v1"),
        ("tailnet+https://alice@dev", 34, "tailnet/dial?host=dev&port=443&tls=1", "rex.bytes.v1"),
        ("pair://alice@server:abc", 34, "pairing/dial?server=server%3Aabc", "rex.bytes.v1"),
        ("net+sample://alice@box:999/a", 54, "net/dial?address=sample%3A%2F%2Fbox%3A999%2Fa", "rex.bytes.v1"),
    ] {
        let (route, account) = RexEndpoint::parse_relay(locator).unwrap().unwrap();
        let scratch = crate::test_dir::with_limit("rx-", 107 - "/relay.sock".len());
        let path = scratch.path().join("relay.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let floor = match &route {
            RelayRoute::Tailnet { .. } => 32,
            RelayRoute::Pairing { .. } => 34,
            RelayRoute::Plugin { .. } => 54,
        };
        assert!(RexEndpoint::via(path.clone(), floor - 1, route.clone(), account.clone()).is_err());
        let ep = RexEndpoint::via(path, rev, route, account).unwrap();
        assert_eq!(ep.account(), Some("alice"));
        assert!(!ep.takes_a_flight());
        let peer = async {
            let (stream, _) = listener.accept().await.unwrap();
            let mut input = BufReader::new(stream);
            let mut request = String::new();
            while !request.ends_with("\r\n\r\n") {
                assert!(input.read_line(&mut request).await.unwrap() > 0);
            }
            assert!(request.starts_with(&format!("GET /api/{query} HTTP/1.1\r\n")), "{request}");
            assert!(!request.contains("alice"));
            assert!(request.contains(&format!("Upgrade: {protocol}\r\n")));
            input.get_mut().write_all(format!("HTTP/1.1 101 Switching Protocols\r\nUpgrade: {protocol}\r\nConnection: upgrade\r\n\r\nNEXT").as_bytes()).await.unwrap();
        };
        let (_, connected) = tokio::join!(peer, ep.connect_stream());
        let (mut stream, host) = connected.unwrap();
        assert!(!host.contains("alice"));
        let mut prefix = [0; 4];
        stream.read_exact(&mut prefix).await.unwrap();
        assert_eq!(&prefix, b"NEXT");
    }
}

#[tokio::test]
async fn control_terminal_resume_and_transfers_use_the_selected_account() {
    use crate::{CONTROL_SUBPROTOCOL, ClientIdentity, ControlClient, DATA_BYTES_SUBPROTOCOL, DATA_TERMINAL_SUBPROTOCOL, TerminalDataStream};
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::{
        accept_hdr_async,
        tungstenite::{
            Message,
            handshake::server::{Request, Response},
        },
    };
    for account in ["alice", "bo"] {
        let ep = RexEndpoint::parse_login(&format!("https://{account}@server"), Arc::default(), None).unwrap();
        for protocol in [CONTROL_SUBPROTOCOL, DATA_TERMINAL_SUBPROTOCOL, DATA_BYTES_SUBPROTOCOL] {
            let (local, remote) = tokio::io::duplex(8192);
            let peer = async {
                let mut ws = accept_hdr_async(remote, |request: &Request, mut response: Response| {
                    assert_eq!(request.headers()["Host"], "server");
                    assert_eq!(request.headers()["Sec-WebSocket-Protocol"].to_str().unwrap(), format!("{protocol},rex.as.{account}"));
                    assert_eq!(request.uri().path(), if protocol == CONTROL_SUBPROTOCOL { "/api/control" } else { "/api/data" });
                    assert!(request.uri().query().is_none());
                    response.headers_mut().insert("Sec-WebSocket-Protocol", protocol.parse().unwrap());
                    Ok(response)
                })
                .await
                .unwrap();
                match protocol {
                    CONTROL_SUBPROTOCOL => {
                        assert!(ws.next().await.unwrap().unwrap().is_text());
                        let welcome = serde_json::json!({"type":"welcome", "protocol":protocol, "api_revision":31, "api_server_revision":31, "limits":{"max_message_bytes":65536}});
                        ws.send(Message::Text(welcome.to_string().into())).await.unwrap();
                    }
                    DATA_TERMINAL_SUBPROTOCOL => {
                        let resume = ws.next().await.unwrap().unwrap().into_data();
                        assert_eq!(&resume[..], &crate::data::encode_resume(&[8; 16], 52)[..]);
                        let mut answer = vec![0u8; 32];
                        answer[0] = 0x81;
                        answer[24] = 1;
                        ws.send(Message::Binary(answer.into())).await.unwrap();
                    }
                    _ => {}
                }
            };
            let client = async {
                match protocol {
                    CONTROL_SUBPROTOCOL => {
                        let (control, _) = ControlClient::connect_as(local, "server", ClientIdentity::a_test(), None, ep.account()).await.unwrap();
                        assert_eq!(control.api_revision(), 31);
                    }
                    DATA_TERMINAL_SUBPROTOCOL => {
                        let stream = TerminalDataStream::connect_resume_as(local, "server", &[8; 16], 52, ep.account()).await.unwrap();
                        assert_eq!(stream.bytes_received, 52);
                    }
                    _ => {
                        crate::data::upgrade_data_ws_as(local, "server", protocol, ep.account()).await.unwrap();
                    }
                }
            };
            tokio::join!(peer, client);
        }
    }
}

#[tokio::test]
async fn a_denied_relay_does_not_reveal_the_response_body_or_redirect() {
    let scratch = crate::script_dir();
    let path = scratch.path().join("relay.sock");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let endpoint = RexEndpoint::via(path, 75, RelayRoute::Pairing { server: "device".into() }, None).unwrap();
    for response in [
        "HTTP/1.1 403 Forbidden\r\nContent-Length: 7\r\n\r\nprivate",
        "HTTP/1.1 302 Found\r\nLocation: http://private\r\n\r\n",
        "HTTP/1.1 101 Switching Protocols\r\nConnection: upgrade\r\nUpgrade: private\r\n\r\n",
    ] {
        let peer = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0; 512];
            assert_ne!(stream.read(&mut buf).await.unwrap(), 0, "the relay was sent no request");
            stream.write_all(response.as_bytes()).await.unwrap();
        };
        let (_, result) = tokio::join!(peer, endpoint.connect_stream());
        assert!(!result.err().unwrap().to_string().contains("private"));
    }
}

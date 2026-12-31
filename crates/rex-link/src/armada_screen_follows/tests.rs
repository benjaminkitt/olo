use olo_rex_link::screen_wire::{FollowEvent, HostScreen, HostScreenStatus, PROTO};
use serde_json::json;
use std::{io, time::Duration};
use tokio::{
    io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, DuplexStream, Lines, duplex},
    sync::{mpsc, oneshot},
    time::timeout,
};

async fn event(lines: &mut Lines<BufReader<DuplexStream>>, token: u64) -> FollowEvent {
    let line = lines.next_line().await.unwrap().expect("the relay closed before the next screen event");
    let (id, body) = line.split_once(' ').unwrap();
    assert_eq!(id, token.to_string());
    serde_json::from_str(body).unwrap()
}

#[tokio::test]
async fn each_watch_sees_only_its_run_and_listing_and_releases_its_relay() {
    let (mut control, input) = duplex(1024);
    let (output, from_host) = duplex(512);
    let mut lines = BufReader::new(from_host).lines();
    let (opened, mut relays) = mpsc::unbounded_channel();
    let server = super::serve(input, output, move |run| {
        if run == "retired" {
            return Err(io::Error::new(io::ErrorKind::NotFound, "run ended"));
        }
        let (writer, input) = duplex(4096);
        let (guard, closed) = oneshot::channel::<()>();
        opened.send((run.to_owned(), writer, closed)).unwrap();
        Ok((input, guard))
    });
    let client = async move {
        assert_eq!(lines.next_line().await.unwrap().as_deref(), Some("ready 1"));
        control.write_all(b"{\"watch\":1,\"run\":\"alpha\",\"names\":[\"work\"]}\n{\"watch\":2,\"run\":\"beta\",\"names\":[\"work\"]}\n").await.unwrap();
        let (first, mut a, a_closed) = relays.recv().await.unwrap();
        let (second, mut b, b_closed) = relays.recv().await.unwrap();
        assert_eq!((first.as_str(), second.as_str()), ("alpha", "beta"));

        let row: HostScreen = serde_json::from_value(json!({
            "name":"work", "state":"running", "width":1280, "height":800, "scale":1.5,
            "sound":true, "last_used":91, "actions":4, "controlled":true,
            "owner":{"host_key":"synthetic", "session_id":"session", "block_id":"second"},
            "started_by":{"session_id":"session", "block_id":"first"}
        }))
        .unwrap();
        let other = HostScreen { name: "elsewhere".into(), ..row.clone() };
        let status = HostScreenStatus { installed: Some("run-only".into()), ..Default::default() };
        let write = |event| format!("{}\n", serde_json::to_string(&event).unwrap());
        a.write_all(write(FollowEvent::Status { status: status.clone() }).as_bytes()).await.unwrap();
        a.write_all(write(FollowEvent::Snapshot { proto: PROTO, status: status.clone(), screens: vec![row.clone(), other.clone()] }).as_bytes()).await.unwrap();
        assert_eq!(event(&mut lines, 1).await, FollowEvent::Snapshot { proto: PROTO, status: HostScreenStatus::default(), screens: vec![row.clone()] });

        b.write_all(write(FollowEvent::Snapshot { proto: PROTO, status, screens: vec![other.clone()] }).as_bytes()).await.unwrap();
        assert_eq!(event(&mut lines, 2).await, FollowEvent::Snapshot { proto: PROTO, status: HostScreenStatus::default(), screens: Vec::new() });
        b.write_all(write(FollowEvent::Screen { screen: Box::new(other) }).as_bytes()).await.unwrap();
        b.write_all(write(FollowEvent::Gone { name: "elsewhere".into() }).as_bytes()).await.unwrap();
        b.write_all(write(FollowEvent::LastUsed { name: "elsewhere".into(), last_used: 77, actions: None }).as_bytes()).await.unwrap();
        let kept = FollowEvent::Screen { screen: Box::new(row) };
        b.write_all(write(kept.clone()).as_bytes()).await.unwrap();
        assert_eq!(event(&mut lines, 2).await, kept);

        // A new list for alpha replaces that relay. A late stop for the first
        // watch cannot reach the replacement or beta.
        control.write_all(b"{\"watch\":3,\"run\":\"alpha\",\"names\":[\"notes\"]}\n{\"stop\":1}\n{\"stop\":1}\n").await.unwrap();
        let (run, mut replacement, closed) = relays.recv().await.unwrap();
        assert_eq!(run, "alpha");
        a_closed.await.unwrap_err();
        control.write_all(b"{\"watch\":4,\"run\":\"retired\",\"names\":[\"notes\"]}\n").await.unwrap();
        assert_eq!(lines.next_line().await.unwrap().as_deref(), Some("4 end"));
        let gone = FollowEvent::Gone { name: "notes".into() };
        replacement.write_all(write(gone.clone()).as_bytes()).await.unwrap();
        assert_eq!(event(&mut lines, 3).await, gone);
        drop(replacement);
        assert_eq!(lines.next_line().await.unwrap().as_deref(), Some("3 end"));
        closed.await.unwrap_err();

        let activity = FollowEvent::LastUsed { name: "work".into(), last_used: 98, actions: None };
        b.write_all(write(activity.clone()).as_bytes()).await.unwrap();
        assert_eq!(event(&mut lines, 2).await, activity);
        control.write_all(b"{\"stop\":2}\n").await.unwrap();
        b_closed.await.unwrap_err();
        control.write_all(b"{\"watch\":5,\"run\":\"beta\",\"names\":[\"work\"]}\n").await.unwrap();
        let (_, _quiet, closed) = relays.recv().await.unwrap();
        drop(control);
        closed.await.unwrap_err();
    };
    timeout(Duration::from_secs(30), async {
        let (served, ()) = tokio::join!(server, client);
        served.unwrap();
    })
    .await
    .expect("the host stopped answering a screen watch or left a relay open");
}

#[tokio::test]
async fn a_malformed_watch_never_opens_a_relay() {
    let bad = b"{\"watch\":1,\"run\":\"alpha\",\"names\":[\"../work\"]}\n";
    let server = super::serve(&bad[..], tokio::io::sink(), |_| -> io::Result<(tokio::io::Empty, ())> { panic!("opened a relay for an invalid screen") });
    assert!(timeout(Duration::from_secs(10), server).await.expect("the invalid watch was not rejected").is_err());
}

#[tokio::test]
async fn a_blocked_ssh_writer_cannot_keep_a_screen_relay_alive() {
    use tokio::io::AsyncReadExt as _;

    timeout(Duration::from_secs(20), async {
        for before_ready in [true, false] {
            let (mut control, input) = duplex(256);
            let (output, mut from_host) = duplex(1);
            let (opened, mut relays) = mpsc::unbounded_channel();
            let server = super::serve(input, output, move |_| {
                let (writer, input) = duplex(256);
                let (guard, closed) = oneshot::channel::<()>();
                opened.send((writer, closed)).unwrap();
                Ok((input, guard))
            });
            let client = async move {
                // After one byte the host cannot finish even its greeting.
                from_host.read_exact(&mut [0]).await.unwrap();
                if !before_ready {
                    from_host.read_exact(&mut [0; 7]).await.unwrap();
                    control.write_all(b"{\"watch\":1,\"run\":\"alpha\",\"names\":[\"notes\"]}\n").await.unwrap();
                    let (mut relay, closed) = relays.recv().await.unwrap();
                    relay.write_all(b"{\"t\":\"gone\",\"name\":\"notes\"}\n").await.unwrap();
                    // Leave the reply unfinished while the caller drops this run.
                    from_host.read_exact(&mut [0]).await.unwrap();
                    control.write_all(b"{\"stop\":1}\n").await.unwrap();
                    closed.await.unwrap_err();
                }
                drop(control);
                // Keep the output pipe open and undrained until the server exits.
                from_host
            };
            let (served, _output) = tokio::join!(server, client);
            served.unwrap();
        }
    })
    .await
    .expect("the helper waited for a stalled SSH writer before reading cancellation");
}

use super::super::{Following, SshPumpChannel};
use super::{Watches, serve};
use olo_rex_link::screen_wire::{FollowEvent, MAX_JSON_LINE};
use russh::ChannelMsg;
use serde_json::Value;
use std::{
    collections::BTreeMap,
    sync::{Arc, Weak},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader, DuplexStream, Lines, duplex},
    sync::{mpsc, watch},
    time::timeout,
};

const DEADLINE: Duration = Duration::from_secs(30);

/// A single SSH session, with the host reading complete commands and
/// sending events in packets of its choice.
struct Session {
    received: mpsc::UnboundedReceiver<ChannelMsg>,
    sent: DuplexStream,
}

impl SshPumpChannel for Session {
    async fn next_msg(&mut self) -> Option<ChannelMsg> {
        self.received.recv().await
    }
    async fn send_data<'a>(&'a mut self, bytes: &'a [u8]) -> Result<(), ()> {
        self.sent.write_all(bytes).await.map_err(|_| ())
    }
    async fn send_eof(&mut self) -> Result<(), ()> {
        self.sent.shutdown().await.map_err(|_| ())
    }
}

fn data(bytes: impl Into<Vec<u8>>) -> ChannelMsg {
    ChannelMsg::Data { data: bytes.into().into() }
}

fn following(names: &[&str]) -> Arc<Following> {
    Arc::new(Following::for_names(names.iter().map(|s| (*s).to_owned()).collect()))
}

async fn command(lines: &mut Lines<BufReader<DuplexStream>>) -> Value {
    serde_json::from_str(&lines.next_line().await.unwrap().expect("SSH closed before the next watch command")).unwrap()
}

#[tokio::test]
async fn one_session_serves_a_fleet_and_ignores_late_events_after_a_run_retires() {
    timeout(DEADLINE, async {
        let mut want: Watches = (0..16).map(|i| (format!("run{i}"), following(&["work"]))).collect();
        let (change, updates) = watch::channel(want.clone());
        let (wire, received) = mpsc::unbounded_channel();
        let (sent, requests) = duplex(512);
        let mut commands = BufReader::new(requests).lines();
        let (tell, mut heard) = mpsc::unbounded_channel();
        let (ends, mut ended) = mpsc::unbounded_channel();
        let worker = tokio::spawn(serve(
            async move { Some(Session { received, sent }) },
            updates,
            move |from, run, event| {
                tell.send((from, run, event)).unwrap();
            },
            move || {
                ends.send(()).unwrap();
            },
        ));

        wire.send(data("rea")).unwrap();
        wire.send(data("dy 1\n")).unwrap();
        let mut ids = BTreeMap::new();
        let mut events = String::new();
        for _ in 0..want.len() {
            let request = command(&mut commands).await;
            let token = request["watch"].as_u64().unwrap();
            let run = request["run"].as_str().unwrap();
            assert!(token > 0 && want.contains_key(run) && !ids.values().any(|id| *id == token));
            assert!(ids.insert(run.to_owned(), token).is_none());
            assert_eq!(request["names"], serde_json::json!(["work"]));
            events.push_str(&format!("{token} {{\"t\":\"last_used\",\"name\":\"work\",\"last_used\":{token}}}\n"));
        }
        // Every run has a screen called work. Split the records in the middle
        // of fields and deliver several in the same SSH packet.
        for packet in events.as_bytes().chunks(117) {
            wire.send(data(packet)).unwrap();
        }
        let mut seen = std::collections::BTreeSet::new();
        for _ in 0..want.len() {
            let (from, run, event) = heard.recv().await.unwrap();
            assert!(Weak::ptr_eq(&from, &Arc::downgrade(&want[&run])));
            assert_eq!(event, FollowEvent::LastUsed { name: "work".into(), last_used: ids[&run], actions: None });
            assert!(seen.insert(run));
        }

        let (old, live) = (ids["run2"], ids["run7"]);
        let gone = |token, name| format!("{token} {{\"t\":\"gone\",\"name\":\"{name}\"}}\n");
        wire.send(data(format!("{old} end\n{}{}{}", gone(old, "work"), gone(live, "unlisted"), gone(live, "work")))).unwrap();
        let (_, run, event) = heard.recv().await.unwrap();
        assert_eq!((run.as_str(), event), ("run7", FollowEvent::Gone { name: "work".into() }));
        ended.recv().await.unwrap();
        assert!(want["run2"].is_ended());

        // An unrelated change must not restart the failed watch. Replacing
        // its owner explicitly gives the retry a fresh token.
        want.remove("run4");
        change.send(want.clone()).unwrap();
        assert_eq!(command(&mut commands).await, serde_json::json!({"stop":ids["run4"]}));
        for names in [&["work"][..], &["notes", "work"][..]] {
            want.insert("run2".into(), following(names));
            change.send(want.clone()).unwrap();
            let mut next = command(&mut commands).await;
            if next.get("stop").is_some() {
                assert_eq!(next["stop"], ids["run2"]);
                next = command(&mut commands).await;
            }
            assert_eq!(next["run"], "run2");
            assert_eq!(next["names"], serde_json::json!(names));
            let id = next["watch"].as_u64().unwrap();
            let retired = ids.insert("run2".to_owned(), id).unwrap();
            assert!(id > retired);
            wire.send(data(format!("{}{}{}", gone(retired, "work"), gone(id, "other"), gone(id, "work")))).unwrap();
            let (from, run, event) = heard.recv().await.unwrap();
            assert!(Weak::ptr_eq(&from, &Arc::downgrade(&want["run2"])));
            assert_eq!((run.as_str(), event), ("run2", FollowEvent::Gone { name: "work".into() }));
        }
        wire.send(ChannelMsg::Eof).unwrap();
        worker.await.unwrap();
        ended.recv().await.unwrap();
        assert!(ended.recv().await.is_none());
        assert!(commands.next_line().await.unwrap().is_none());
    })
    .await
    .expect("the single SSH session did not finish the subscription changes");
}

#[tokio::test]
async fn a_silent_relay_is_released_without_reopening_the_host() {
    timeout(DEADLINE, async {
        let run = following(&["work"]);
        let (_change, updates) = watch::channel(Watches::from([("run1".into(), run.clone())]));
        let (wire, received) = mpsc::unbounded_channel();
        let (sent, requests) = duplex(512);
        let mut commands = BufReader::new(requests).lines();
        let (notify, mut ended) = mpsc::unbounded_channel();
        let worker = tokio::spawn(async move {
            super::stream(
                async move { Some(Session { received, sent }) },
                updates,
                |_, _, _| panic!("no events sent"),
                &|| {
                    notify.send(()).unwrap();
                },
                Duration::ZERO,
            )
            .await;
        });
        wire.send(data("ready 1\n")).unwrap();
        let token = command(&mut commands).await["watch"].as_u64().unwrap();
        assert_eq!(command(&mut commands).await, serde_json::json!({"stop": token}));
        ended.recv().await.unwrap();
        assert!(run.is_ended());
        wire.send(ChannelMsg::Eof).unwrap();
        worker.await.unwrap();
        assert!(commands.next_line().await.unwrap().is_none());
    })
    .await
    .expect("one silent run stalled the session");
}

#[tokio::test]
async fn older_helpers_and_oversized_replies_never_get_subscription_commands() {
    timeout(DEADLINE, async {
        for answer in [b"ready 2\n".to_vec(), vec![b'x'; MAX_JSON_LINE + 22]] {
            let (_change, updates) = watch::channel(Watches::from([("run1".into(), following(&["work"]))]));
            let (wire, received) = mpsc::unbounded_channel();
            let (sent, mut requests) = duplex(512);
            wire.send(data(answer)).unwrap();
            let (failed, mut ended) = mpsc::unbounded_channel();
            serve(
                async move { Some(Session { received, sent }) },
                updates,
                |_, _, _| panic!("accepted an incompatible reply"),
                || {
                    failed.send(()).unwrap();
                },
            )
            .await;
            assert!(ended.try_recv().is_ok());
            assert_eq!(requests.read(&mut [0]).await.unwrap(), 0);
        }
    })
    .await
    .expect("the client waited for more bytes after refusing the header");
}

#[tokio::test]
async fn closing_a_host_releases_a_session_stalled_before_or_during_writes() {
    timeout(DEADLINE, async {
        for opening in [true, false] {
            let (_change, updates) = watch::channel(Watches::from([("run1".into(), following(&["work"]))]));
            let (wire, received) = mpsc::unbounded_channel();
            let (sent, mut requests) = duplex(1);
            let (started, entered) = tokio::sync::oneshot::channel();
            let open = async move {
                started.send(()).unwrap();
                if opening {
                    std::future::pending::<()>().await;
                }
                Some(Session { received, sent })
            };
            let worker = tokio::spawn(serve(open, updates, |_, _, _| panic!("no events sent"), || panic!("the pane closed")));
            entered.await.unwrap();
            if !opening {
                wire.send(data("ready 1\n")).unwrap();
                requests.read_exact(&mut [0]).await.unwrap();
            }
            worker.abort();
            assert!(worker.await.unwrap_err().is_cancelled());
            assert!(wire.is_closed(), "a stalled request kept its SSH session");
        }
    })
    .await
    .expect("the session stayed open after cancellation");
}

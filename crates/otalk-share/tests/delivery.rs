use std::{path::Path, thread};

use anyhow::Result;
use otalk_package::{Layer, Package, Registry};
use otalk_share::{Cancel, Phase, Station, inspect};

fn pair(root: &Path) -> Result<(Station, Station)> {
    let sender = Station::open(root.join("sender"))?;
    let recipient = Station::open(root.join("recipient"))?;
    let a = root.join("one.card");
    let b = root.join("two.card");
    let first = sender.card("Sam", &a)?;
    let second = recipient.card("Rae", &b)?;
    assert!(sender.pair("rae", &b, &first.fingerprint).is_err());
    assert!(sender.peers()?.is_empty());
    sender.pair("rae", &b, &second.fingerprint)?;
    recipient.pair("sam", &a, &first.fingerprint)?;
    Ok((sender, recipient))
}

#[test]
fn a_layer_reaches_only_the_selected_inbox_and_a_retry_gets_the_same_receipt() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let (sam, rae) = pair(root)?;
    let file = root.join("weekly.otpack");
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/otalk/layers/weekly-totals.otalk");
    let layer = Layer::open(source)?;
    layer.pack(&file)?;
    let offer = inspect(&file)?;
    let receiver = rae.listen("127.0.0.1:0".parse()?)?;
    for duplicate in [false, true] {
        thread::scope(|scope| -> Result<()> {
            let cancel = Cancel::new()?;
            let waiting = cancel.clone();
            let receiver = &receiver;
            let expected = offer.clone();
            let worker = scope.spawn(move || receiver.receive("sam", &waiting, |manifest| manifest == &expected, |_| {}));
            let mut events = vec![];
            let sent = sam.send("rae", receiver.addr()?, &file, &offer.inspection.sha256, &Cancel::new()?, |e| events.push(e));
            if sent.is_err() {
                cancel.cancel();
            }
            let received = worker.join().expect("receiving worker");
            let sent = sent?;
            let received = received?;
            assert_eq!(sent.sha256, received.sha256);
            assert_eq!(sent.duplicate, duplicate);
            assert_eq!(received.duplicate, duplicate);
            assert_eq!(events.last().unwrap().phase, Phase::Delivered);
            assert_eq!(events.last().unwrap().bytes, offer.bytes);
            Ok(())
        })?;
    }
    let restarted = Station::open(root.join("recipient"))?;
    assert_eq!(restarted.peers()?["sam"].name, "Sam");
    assert_eq!(restarted.inbox()?.len(), 1);
    let received = restarted.received(&offer.inspection.sha256)?;
    assert_eq!(Layer::open(&received)?, layer);
    assert!(Registry::new(root.join("recipient")).list()?.is_empty());
    assert!(sam.inbox()?.is_empty());
    restarted.forget("sam")?;
    assert!(receiver.receive("sam", &Cancel::new()?, |_| true, |_| {}).is_err());
    assert!(restarted.peers()?.is_empty());
    Ok(())
}

#[test]
fn offline_declined_stale_and_cancelled_transfers_leave_no_package() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let (sam, rae) = pair(tmp.path())?;
    let file = tmp.path().join("app.otpack");
    let mut package = Package::create("counter", "Counter", "workshop")?;
    package.manifest.assets.push("assets/meter.bin".into());
    package.files.insert("assets/meter.bin".into(), vec![255; 512 * 1024]);
    let hash = package.pack(&file)?.sha256;
    let mut states = Vec::new();
    let offline = "127.0.0.1:0".parse()?;
    assert!(sam.send("rae", offline, &file, &hash, &Cancel::new()?, |p| states.push(p.phase)).is_err());
    assert_eq!(states.last(), Some(&Phase::Offline));
    let receiver = rae.listen(offline)?;
    let bound = receiver.addr()?;
    assert!(sam.send("rae", bound, &file, "stale", &Cancel::new()?, |_| {}).is_err());
    for accept in [false, true] {
        thread::scope(|scope| -> Result<()> {
            let waiting = Cancel::new()?;
            let stop = waiting.clone();
            let receiver = &receiver;
            let worker = scope.spawn(move || {
                let mut copied = 0;
                let result = receiver.receive(
                    "sam",
                    &waiting,
                    |_| accept,
                    |event| {
                        if event.phase == Phase::Transferring {
                            copied = event.bytes;
                            waiting.cancel();
                        }
                    },
                );
                (result, copied)
            });
            let sent = sam.send("rae", bound, &file, &hash, &Cancel::new()?, |_| {});
            stop.cancel();
            let (received, copied) = worker.join().expect("receiving worker");
            assert!(sent.is_err() && received.is_err());
            assert_eq!(copied > 0, accept);
            assert!(copied < 512 * 1024);
            assert!(rae.inbox()?.is_empty());
            Ok(())
        })?;
    }
    let stopped = Cancel::new()?;
    let waiting = stopped.clone();
    thread::scope(|scope| {
        let worker = scope.spawn(|| receiver.receive("sam", &waiting, |_| true, |_| {}));
        stopped.cancel();
        assert!(worker.join().expect("waiting worker").is_err());
    });
    Ok(())
}

#[test]
fn a_different_recipient_cannot_accept_and_sender_stop_wins_on_a_small_file() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let (sam, rae) = pair(tmp.path())?;
    let lee = Station::open(tmp.path().join("third"))?;
    let sam_card = tmp.path().join("sam.card");
    let first = sam.card("Sam", &sam_card)?;
    lee.pair("sam", sam_card, &first.fingerprint)?;
    let file = tmp.path().join("small.otpack");
    let hash = Package::create("counter", "Counter", "workshop")?.pack(&file)?.sha256;
    for (recipient, expected) in [(&lee, false), (&rae, true)] {
        let receiver = recipient.listen("127.0.0.1:0".parse()?)?;
        let address = receiver.addr()?;
        thread::scope(|scope| -> Result<()> {
            let receive = Cancel::new()?;
            let stop = receive.clone();
            let worker = scope.spawn(move || receiver.receive("sam", &receive, |_| true, |_| {}));
            let send = Cancel::new()?;
            let mut offered = false;
            let result = sam.send("rae", address, &file, &hash, &send, |event| {
                if event.phase == Phase::Offered {
                    offered = true;
                }
                if event.phase == Phase::Transferring {
                    send.cancel();
                }
            });
            if !offered {
                stop.cancel();
            }
            let received = worker.join().expect("receiving worker");
            assert!(result.is_err() && received.is_err());
            assert_eq!(offered, expected);
            assert!(recipient.inbox()?.is_empty());
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn withdrawing_the_pairing_wakes_a_pending_sender_before_approval() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let (sam, rae) = pair(tmp.path())?;
    let file = tmp.path().join("counter.otpack");
    let hash = Package::create("counter", "Counter", "workshop")?.pack(&file)?.sha256;
    let receiver = rae.listen("127.0.0.1:0".parse()?)?;
    let address = receiver.addr()?;
    let (tx, rx) = std::sync::mpsc::channel();
    thread::scope(|scope| -> Result<()> {
        let sender = &sam;
        let send = scope.spawn(move || {
            let result = sender.send("rae", address, &file, &hash, &Cancel::new().unwrap(), |_| {});
            tx.send(()).unwrap();
            result
        });
        let mut stopped = false;
        let received = receiver.receive(
            "sam",
            &Cancel::new()?,
            |_| {
                sam.forget("rae").unwrap();
                stopped = rx.recv_timeout(std::time::Duration::from_secs(2)).is_ok();
                true
            },
            |_| {},
        );
        assert!(stopped, "Forget must stop a blocked send before the recipient approves");
        assert!(send.join().unwrap().is_err() && received.is_err());
        assert!(rae.inbox()?.is_empty());
        Ok(())
    })
}

#[test]
fn reusing_a_peer_alias_keeps_distinct_receipts_for_the_same_bytes() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let (sam, rae) = pair(root)?;
    let lee = Station::open(root.join("lee"))?;
    let third = lee.card("Lee", root.join("lee.card"))?;
    lee.pair("rae", root.join("two.card"), &sam.peers()?["rae"].fingerprint)?;
    let file = root.join("counter.otpack");
    let hash = Package::create("counter", "Counter", "workshop")?.pack(&file)?.sha256;
    let receiver = rae.listen("127.0.0.1:0".parse()?)?;
    for sender in [&sam, &lee] {
        for retry in [false, true] {
            thread::scope(|scope| -> Result<()> {
                let cancel = Cancel::new()?;
                let waiting = cancel.clone();
                let receiver = &receiver;
                let received = scope.spawn(move || receiver.receive("sam", &waiting, |_| true, |_| {}));
                let sent = sender.send("rae", receiver.addr()?, &file, &hash, &Cancel::new()?, |_| {});
                if sent.is_err() {
                    cancel.cancel();
                }
                assert_eq!(sent?.duplicate, retry);
                assert_eq!(received.join().unwrap()?.duplicate, retry);
                Ok(())
            })?;
        }
        rae.forget("sam")?;
        rae.pair("sam", root.join("lee.card"), &third.fingerprint)?;
    }
    let receipts = rae.inbox()?;
    assert_eq!(receipts.len(), 2);
    assert_ne!(serde_json::to_value(&receipts[0])?["peer_id"], serde_json::to_value(&receipts[1])?["peer_id"]);
    assert!(rae.received(&hash)?.is_file());
    Ok(())
}

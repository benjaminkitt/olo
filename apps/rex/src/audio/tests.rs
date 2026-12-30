use super::*;
use olo_rex_client::{ApiError, AudioProblem, AudioSource, SessionView};
use serde_json::json;

fn mic() -> Device {
    Device {
        name: "fixture".into(),
        description: "USB".into(),
        channels: 1,
        is_default: true,
        input_unavailable: false,
        private: true,
        bluetooth: None,
        volume: olo_system::audio::Volume { level: 1., muted: false },
    }
}

fn ready() -> AudioStatus {
    AudioStatus {
        flavor: "microphone".into(),
        ready: true,
        backend: "pipe_source".into(),
        device: Some("Rex".into()),
        listening: true,
        playing: false,
        source: Some(AudioSource { client_id: "fixture".into(), streaming: false }),
        problems: vec![],
    }
}

#[test]
fn status_distinguishes_startup_busy_denial_and_an_unavailable_backend() {
    let check = |s: &AudioStatus| check_status(s, Direction::Microphone, "fixture", true);
    let mut s = ready();
    assert_eq!(check(&s), Ok(true));
    s.source.as_mut().unwrap().streaming = true;
    assert_eq!(check(&s), Err(BUSY.into()));
    assert_eq!(check_status(&s, Direction::Microphone, "fixture", false), Ok(true));
    s.source = None;
    assert_eq!(check(&s), Err(LOST.into()));
    s.ready = false;
    s.problems.push(AudioProblem { code: "starting".into(), message: "Starting".into() });
    assert_eq!(check(&s), Ok(false));
    s.problems[0] = AudioProblem { code: "driver_not_installed".into(), message: "Install the host driver.".into() };
    assert_eq!(check(&s), Err("Install the host driver.".into()));
    for (code, reason) in [("not_owner", LOST), ("permission_denied", DENIED), ("device_busy", BUSY), ("device_unavailable", UNAVAILABLE)] {
        assert_eq!(rpc_error(RexError::Api(ApiError { code: code.into(), message: String::new(), status: 403 })), reason);
    }
    assert_eq!(rpc_error(RexError::DataRejected(DataRejectReason::AlreadyConnected)), BUSY);
}

#[test]
fn never_claim_a_forwarded_visible_or_busy_audio_block() {
    let direction = Direction::Microphone;
    let mut blocks = [ListedBlock { block_id: Some("mic".into()), flavor: direction.flavor().into(), creator_name: CREATOR.into(), host_id: "other".into(), ..Default::default() }];
    let select = |blocks: &[ListedBlock]| existing(blocks, direction, Some("here"), "fixture").map(|b| b.is_some());
    assert_eq!(select(&blocks), Ok(false));
    blocks[0].host_id = "here".into();
    blocks[0].owner = Some("other".into());
    assert_eq!(select(&blocks), Err(BUSY.into()));
    blocks[0].owner = None;
    blocks[0].window_id = Some("w".into());
    assert_eq!(select(&blocks), Err(BUSY.into()));
    blocks[0].window_id = None;
    assert_eq!(select(&blocks), Ok(true));
}

#[test]
fn a_stale_dialog_cannot_grant_access_and_losing_ownership_stops_a_pending_stream() {
    let hub = RexHub::test_offline(|_| {});
    hub.rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(4), async {
            let (ctrl, mut requests) = hub.test_requests_at(Some(75)).await;
            let (other, _unused) = hub.test_requests_at(Some(75)).await;
            let mut host = HostRuntime::test_connected("local", [("s".into(), SessionView { session_id: "s".into(), ..Default::default() })].into());
            host.control = Some(ctrl.clone());
            host.endpoint = Some(RexEndpoint::Unix("unused".into()));
            let select = |host: &HostRuntime| Target::selected(host, WinId(1), "s", Direction::Microphone);
            assert!(select(&host).is_none());
            let (loaded, _) = tokio::join!(ctrl.block_creator_list(), async {
                let (request, reply) = requests.recv().await.unwrap();
                assert_eq!(request["method"], "block_creator.list");
                reply.send(json!({"generation":1,"creators":[{"name":CREATOR,"flavors":[{"flavor":Direction::Microphone.flavor()}],"api":{"methods":{"status":{}}}}]})).unwrap();
            });
            loaded.unwrap();
            let target = select(&host).unwrap();
            assert!(Target::selected(&host, WinId(1), "s", Direction::Speaker).is_none());
            let stream = Run::new(target.clone(), mic());
            stream.connected.store(true, Ordering::Release);
            stream.update(1, ready());
            let mut live = ready();
            live.source.as_mut().unwrap().streaming = true;
            stream.update(3, live);
            stream.update(2, ready());
            assert!(!stream.capture.is_cancelled());
            stream.update(4, ready());
            assert!(stream.capture.is_cancelled());

            let pending = Arc::new(Run::new(target.clone(), mic()));
            pending.block.set("mic".into()).unwrap();
            host.audio.slots[0] = Some(pending.clone());
            host.audio.missed(&ctrl, Some("terminal"));
            host.audio.missed(&other, None);
            assert!(!pending.capture.is_cancelled());
            host.audio.missed(&ctrl, None);
            assert!(pending.capture.is_cancelled());
            host.audio = Devices::default();
            host.control = Some(other.clone());
            hub.state.lock().unwrap().hosts.insert("local".into(), host);
            assert_eq!(target.clone().start(&hub, mic()), Err(CHANGED));
            hub.state.lock().unwrap().hosts.get_mut("local").unwrap().control = Some(ctrl.clone());
            target.clone().start(&hub, mic()).unwrap();
            assert_eq!(target.start(&hub, mic()), Err(BUSY));
            let (request, reply) = requests.recv().await.unwrap();
            assert_eq!(request["method"], "session.list_blocks");
            reply.send(json!({"blocks":[{"block_id":"mic","placement":"detached","creator_name":CREATOR,"flavor":Direction::Microphone.flavor()}]})).unwrap();
            let (request, reply) = requests.recv().await.unwrap();
            assert_eq!(request["method"], "session.own_block");
            assert_eq!(request["payload"]["mode"], "request");
            reply.send(json!({"blocks":[{"block_id":"mic","owner":"fixture"}]})).unwrap();
            let (request, _status) = requests.recv().await.unwrap();
            assert_eq!(request["method"], "com.superlogical.audio.status");
            let changed = ControlEvent::parse(
                "session_event",
                json!({"session_id":"s","event":{
                "type":"block_owner_changed","payload":{"block_id":"mic","owner":"other"}}}),
            );
            let run = {
                let state = hub.state.lock().unwrap();
                let devices = &state.hosts["local"].audio;
                let run = active(&state, Direction::Microphone).unwrap().clone();
                assert!(!devices.event(&other, 1, &changed));
                assert!(!run.capture.is_cancelled());
                assert!(devices.event(&ctrl, 1, &changed));
                run
            };
            assert!(run.capture.is_cancelled());
            assert!(!run.live.load(Ordering::Acquire));
            let (request, reply) = requests.recv().await.unwrap();
            assert_eq!(request["method"], "session.disown_block");
            reply.send(json!({})).unwrap();
        })
        .await
        .unwrap();
    });
}

#[test]
fn releasing_a_claim_preserves_the_device_error_and_leaves_the_queue() {
    use crate::hub::HubNotice;
    let (send, mut said) = tokio::sync::mpsc::unbounded_channel();
    let hub = RexHub::test_offline(move |notice| {
        if let HubNotice::Said(text) = notice {
            let _ = send.send(text);
        }
    });
    hub.rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(4), async {
            let (ctrl, mut requests) = hub.test_requests_at(Some(75)).await;
            let mut host = HostRuntime::test_connected("local", [("s".into(), SessionView { session_id: "s".into(), ..Default::default() })].into());
            host.control = Some(ctrl.clone());
            host.endpoint = Some(RexEndpoint::Unix("unused".into()));
            let (loaded, _) = tokio::join!(ctrl.block_creator_list(), async {
                let (_, reply) = requests.recv().await.unwrap();
                reply.send(json!({"generation":1,"creators":[{"name":CREATOR,"flavors":[{"flavor":Direction::Microphone.flavor()}],"api":{"methods":{"status":{}}}}]})).unwrap();
            });
            loaded.unwrap();
            let target = Target::selected(&host, WinId(1), "s", Direction::Microphone).unwrap();
            hub.state.lock().unwrap().hosts.insert("local".into(), host);
            for (owner, reason) in [("fixture", "Install the host driver."), ("other", BUSY)] {
                target.clone().start(&hub, mic()).unwrap();
                let (request, reply) = requests.recv().await.unwrap();
                assert_eq!(request["method"], "session.list_blocks");
                reply.send(json!({"blocks":[{"block_id":"mic","placement":"detached","creator_name":CREATOR,"flavor":Direction::Microphone.flavor()}]})).unwrap();
                let (request, reply) = requests.recv().await.unwrap();
                assert_eq!(request["method"], "session.own_block");
                reply.send(json!({"blocks":[{"block_id":"mic","owner":owner}]})).unwrap();
                if owner == "fixture" {
                    let (request, reply) = requests.recv().await.unwrap();
                    assert_eq!(request["method"], "com.superlogical.audio.status");
                    reply
                        .send(json!({"flavor":"microphone","ready":false,"backend":"none","listening":false,
                        "problems":[{"code":"driver_not_installed","message":reason}]}))
                        .unwrap();
                }
                let (release, reply) = requests.recv().await.unwrap();
                assert_eq!(release["method"], "session.disown_block");
                hub.test_event(
                    &ctrl,
                    "session_event",
                    json!({"session_id":"s","event":{
                    "type":"block_owner_changed","payload":{"block_id":"mic","owner":null}}}),
                )
                .await;
                reply.send(json!({})).unwrap();
                assert_eq!(said.recv().await.unwrap(), reason);
            }
        })
        .await
        .unwrap();
    });
}

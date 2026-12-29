use super::*;
use olo_kit_base::promise;
use std::fs;
use tokio::time::{sleep, timeout};

fn offer(list: Value) -> oneshot::Receiver<Result<DragItems, String>> {
    let (send, receive) = oneshot::channel();
    assert!(send.send(items(&list).map(DragItems)).is_ok());
    receive
}

fn note() -> Value {
    json!({"kind":"file","name":"May notes.txt","data":"aGVsbG8=","size":5,"path":"/host/May notes.txt"})
}

fn later() -> Instant {
    Instant::now() + Duration::from_secs(30)
}

async fn cleaned(folder: &Path) {
    while folder.read_dir().unwrap().flatten().any(|entry| entry.file_name().to_string_lossy().starts_with(".rex-part-")) {
        sleep(Duration::from_millis(5)).await;
    }
}

#[test]
fn tracker_claims_one_private_drag_without_receiving_remote_paths() {
    const TEST: &str = "hub::files::provider::promised::tests::tracker_claims_one_private_drag_without_receiving_remote_paths";
    let mut scratch = None;
    if olo_kit::lint::own_program_with(TEST, |cmd| {
        let home = scratch.insert(crate::test_dir::with_limit("rex-offer-", 50));
        cmd.env_clear();
        for name in ["HOME", "TMPDIR", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME", "XDG_CACHE_HOME", "XDG_RUNTIME_DIR"] {
            cmd.env(name, home.path());
        }
        if let Some(path) = std::env::var_os("LD_LIBRARY_PATH") {
            cmd.env("LD_LIBRARY_PATH", path);
        }
    })
    .is_some()
    {
        return;
    }
    let home = olo_xdg::runtime_dir();
    assert_eq!(home, PathBuf::from(std::env::var_os("HOME").unwrap()));
    assert!(home.file_name().unwrap().to_string_lossy().starts_with("rex-offer-"));
    let hub = RexHub::test_offline(|_| {});
    hub.rt.block_on(async {
        let work = async {
            let (source, _peer) = crate::hub::files::tests::browser(&hub, "source").await;
            let (send, mut received) = tokio::sync::mpsc::unbounded_channel();
            let offered = source.promise_drag(move |path| send.send(path).unwrap()).unwrap().offer;
            let wire = serde_json::to_vec(&offered).unwrap();
            let promised = promise::Offer::read(&wire).unwrap();
            assert!(promised.socket.starts_with(&home) && promised.items.is_empty());
            let destination = home.join("Received");
            fs::create_dir(&destination).unwrap();
            let to = destination.clone();
            tokio::task::spawn_blocking(move || promise::claim(&promised, &to)).await.unwrap().unwrap();
            let folder = received.recv().await.unwrap();
            assert_eq!(folder.path, destination);
            assert!(destination.read_dir().unwrap().next().is_none());
            source.keep_drag(offer(json!([note()])), folder, later()).await.unwrap();
            cleaned(&destination).await;
            let copied = destination.join("May notes.txt");
            assert_eq!(fs::read(&copied).unwrap(), b"hello");
            assert_eq!(copied.metadata().unwrap().mode() & 0o077, 0);
            let to = destination.clone();
            assert!(tokio::task::spawn_blocking(move || promise::claim(&offered, &to)).await.unwrap().is_err());

            let (send, mut claimed) = tokio::sync::mpsc::unbounded_channel();
            let late = source.promise_drag(move |folder| send.send(folder).unwrap()).unwrap().offer;
            let to = destination.clone();
            tokio::task::spawn_blocking(move || promise::claim(&late, &to)).await.unwrap().unwrap();
            let folder = claimed.recv().await.unwrap();
            let moved = home.join("Moved");
            fs::rename(&destination, &moved).unwrap();
            fs::create_dir(&destination).unwrap();
            let reply = source.keep_drag(offer(json!([note()])), folder, later()).await;
            assert_eq!(reply.unwrap_err(), MOVED);
            assert!(destination.read_dir().unwrap().next().is_none());
            assert_eq!(fs::read(moved.join("May notes.txt")).unwrap(), b"hello");
        };
        timeout(Duration::from_secs(15), Box::pin(work)).await.unwrap();
    });
}

#[test]
fn stop_after_the_first_item_discards_the_unfinished_drop() {
    let hub = RexHub::test_offline(|_| {});
    let folder = crate::test_dir::new("rex-cancel-");
    let dir = folder.path();
    let claim = || DragFolder::open(dir.to_owned()).unwrap();
    hub.rt.block_on(async {
        let work = async {
            let (source, mut requests) = crate::hub::files::tests::browser(&hub, "source").await;
            let receive = offer(json!([note(), {"kind":"directory","name":"Drafts","ref":"drag:folder"}]));
            let stop = async {
                let (call, _reply) = requests.recv().await.unwrap();
                assert_eq!(call["method"], "data.connect");
                assert_eq!(call["payload"]["data_ref_id"], "drag:folder");
                assert!(!dir.join("May notes.txt").exists());
                hub.stop_transfer(&source.key, source.job_id().unwrap());
            };
            let (outcome, _) = tokio::join!(source.keep_drag(receive, claim(), later()), stop);
            assert_eq!(outcome.unwrap_err(), "Transfer cancelled.");
            cleaned(dir).await;
            assert!(dir.read_dir().unwrap().next().is_none());
            assert!(source.job_id().is_none() && source.block.lock().unwrap().upload_progress.is_none());
            source.keep_drag(offer(json!([note()])), claim(), later()).await.unwrap();
            let message = source.keep_drag(offer(json!([note()])), claim(), later()).await.unwrap_err();
            assert_eq!(message, CONFLICT);
            assert_eq!(fs::read(dir.join("May notes.txt")).unwrap(), b"hello");
            assert_eq!(source.keep_drag(offer(json!([note()])), claim(), Instant::now()).await.unwrap_err(), GONE);
            assert!(requests.try_recv().is_err());
        };
        timeout(Duration::from_secs(5), Box::pin(work)).await.unwrap();
    });
}

#[test]
fn an_incomplete_offer_cannot_publish_or_read_an_existing_path() {
    for list in [
        json!([note(), note()]),
        json!([{"kind":"file","name":"x","path":"/remote/x"}]),
        json!([{"kind":"file","name":"x","data":"YQ==","size":5}]),
        json!([{"kind":"directory","name":"x","data":"YQ=="}]),
        json!([{"kind":"file","name":"x","ref":"drop:wrong"}]),
        json!([{"kind":"file","name":"x","ref":"drag:one"},{"kind":"file","name":"y","ref":"drag:one"}]),
    ] {
        assert!(parts(DragItems(items(&list).unwrap())).is_err());
    }
}

#[test]
fn moved_destinations_and_late_conflicts_leave_the_whole_batch_unpublished() {
    let home = crate::test_dir::new("rex-publish-");
    let dir = home.path().join("Received");
    fs::create_dir(&dir).unwrap();
    for replace in [false, true] {
        let batch = Stage::new(DragFolder::open(dir.clone()).unwrap(), vec!["a".into(), "b".into()]).unwrap();
        fs::write(batch.contents().join("a"), b"First").unwrap();
        fs::write(batch.contents().join("b"), b"Second").unwrap();
        if replace {
            fs::rename(&dir, home.path().join("Moved")).unwrap();
            fs::create_dir(&dir).unwrap();
            assert_eq!(batch.publish().unwrap_err(), MOVED);
            assert!(home.path().join("Moved").read_dir().unwrap().next().is_none());
        } else {
            fs::write(dir.join("b"), b"Local").unwrap();
            assert_eq!(batch.publish().unwrap_err(), CONFLICT);
            assert_eq!(fs::read(dir.join("b")).unwrap(), b"Local");
            fs::remove_file(dir.join("b")).unwrap();
        }
        assert!(dir.read_dir().unwrap().next().is_none());
    }
}

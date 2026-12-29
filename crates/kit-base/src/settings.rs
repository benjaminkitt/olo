//! app_server's settings (what Preferences changes) for apps that follow
//! some of them. Outside Olo (no `$OLO_SOCKET`) there are none.

use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Mutex, mpsc},
    time::{Duration, Instant},
};

use olo_protocol::{Client, ClientError, Event, EventKind, PowerStatus, Reply, Request, Settings};

pub mod light_sites;

fn connect_for_snapshot() -> Option<Client> {
    Client::connect_until(Instant::now() + Duration::from_secs(3)).ok()
}

/// The settings now, asked once (a local round trip; fine at startup).
pub fn current() -> Option<Settings> {
    read_settings(&mut connect_for_snapshot()?)
}

/// Refresh file associations in a process without the kit's settings
/// feed. Call this at startup or on a worker before resolving a file.
pub fn refresh_app_visibility() {
    olo_xdg::experimental::set_otalk_enabled(current().is_some_and(|s| s.otalk_enabled()));
}

fn read_settings(client: &mut Client) -> Option<Settings> {
    match client.request(&Request::GetSettings).ok()? {
        Reply::Settings { settings } => Some(settings),
        _ => None,
    }
}

/// app_server's power status now, asked once (a local round trip).
pub fn power_now() -> Option<PowerStatus> {
    read_power(&mut connect_for_snapshot()?)
}

fn read_power(client: &mut Client) -> Option<PowerStatus> {
    match client.request(&Request::PowerStatus).ok()? {
        Reply::Power { status } => Some(status),
        _ => None,
    }
}

/// Call `f` with the settings on a thread: now, after every change, and
/// again after app_server restarts.
pub fn watch(f: impl Fn(Settings) + Send + 'static) {
    watch_with_snapshot(move |s, _| f(s));
}

/// Like [`watch`], with a flag for the first snapshot on each new
/// connection. A restarted server can send the same settings again.
pub fn watch_with_snapshot(f: impl Fn(Settings, bool) + Send + 'static) {
    watch_inner(move |settings, snapshot| {
        if let Some(s) = settings {
            f(s, snapshot);
        }
    });
}

/// Like [`watch`], also calling `f(None)` when subscribing or reading the
/// initial snapshot fails, before retrying.
pub fn watch_status(f: impl Fn(Option<Settings>) + Send + 'static) {
    watch_inner(move |s, _| f(s));
}

fn watch_inner(f: impl Fn(Option<Settings>, bool) + Send + 'static) {
    if olo_protocol::socket_path().is_none() {
        return;
    }
    std::thread::Builder::new()
        .name("settings-watch".into())
        .spawn(move || {
            loop {
                if let Some((client, s)) = subscribed_snapshot(EventKind::Settings, read_settings) {
                    f(Some(s), true);
                    for event in client.into_subscribed_events() {
                        if let Ok(Event::SettingsChanged { settings }) = event {
                            f(Some(settings), false);
                        }
                    }
                } else {
                    f(None, false);
                }
                std::thread::sleep(Duration::from_millis(500));
            }
        })
        .ok();
}

/// Call `f` on a thread with app_server's power status: now, after every
/// change (the screen locking, the displays sleeping, …), and again after
/// app_server restarts.
pub fn watch_power(f: impl Fn(PowerStatus) + Send + 'static) {
    if olo_protocol::socket_path().is_none() {
        return;
    }
    std::thread::Builder::new()
        .name("power-watch".into())
        .spawn(move || {
            loop {
                if let Some((client, status)) = power_feed() {
                    f(status);
                    for event in client.into_subscribed_events() {
                        if let Ok(Event::PowerChanged { status }) = event {
                            f(status);
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(500));
            }
        })
        .ok();
}

fn power_feed() -> Option<(Client, PowerStatus)> {
    subscribed_snapshot(EventKind::Power, read_power)
}

fn subscribed_snapshot<T>(kind: EventKind, read: impl FnOnce(&mut Client) -> Option<T>) -> Option<(Client, T)> {
    let mut client = connect_for_snapshot()?;
    match client.subscribe_to(&[kind]) {
        Ok(()) => {}
        Err(ClientError::Server(_)) => client.subscribe().ok()?,
        Err(_) => return None,
    }
    // On this socket the snapshot covers events that precede it.
    // Later events stay in the same reader for the watch loop.
    let snapshot = read(&mut client)?;
    client.clear_deadline().ok()?;
    Some((client, snapshot))
}

/// Whether `app_id`'s windows are grouped (share one frame, a tab each:
/// the default) in `settings`.
pub fn groups_windows(settings: &Settings, app_id: &str) -> bool {
    !settings.tiling.ungrouped_apps.iter().any(|a| a == app_id)
}

/// Group `app_id`'s windows, or not (Deskbar's and Tracker's Group
/// Windows), off the UI thread as `update`.
pub fn set_groups_windows(app_id: &str, on: bool) -> bool {
    let app = app_id.to_owned();
    update(move |s| {
        s.tiling.ungrouped_apps.retain(|a| *a != app);
        if !on {
            s.tiling.ungrouped_apps.push(app);
        }
    })
}

type Edit = Box<dyn FnOnce(&mut Settings) + Send>;

/// Queue a settings edit on this process's worker. Each edit reads fresh
/// settings after the previous write has replied or failed. Outside Olo,
/// the edit cannot be queued and this returns false.
pub fn update(edit: impl FnOnce(&mut Settings) + Send + 'static) -> bool {
    if olo_protocol::socket_path().is_none() {
        return false;
    }
    static WORKER: Mutex<Option<mpsc::Sender<Edit>>> = Mutex::new(None);
    let mut worker = WORKER.lock().unwrap_or_else(|e| e.into_inner());
    let mut edit: Edit = Box::new(edit);
    if let Some(queue) = worker.as_ref() {
        match queue.send(edit) {
            Ok(()) => return true,
            Err(mpsc::SendError(pending)) => edit = pending,
        }
    }

    let (queue, pending) = mpsc::channel();
    if std::thread::Builder::new().name("settings-update".into()).spawn(move || pending.into_iter().for_each(write_edit)).is_err() {
        return false;
    }
    let queued = queue.send(edit).is_ok();
    *worker = Some(queue);
    queued
}

fn write_edit(edit: Edit) {
    let Some(mut client) = connect_for_snapshot() else { return };
    let Some(mut settings) = read_settings(&mut client) else { return };
    let before = Box::new(settings.clone());
    // A panicking edit used to end only its own thread. Leave queued edits intact.
    if catch_unwind(AssertUnwindSafe(|| edit(&mut settings))).is_ok() {
        let _ = client.request(&Request::EditSettings { before, settings: Box::new(settings) });
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{BufRead, BufReader, Read, Write},
        os::{
            fd::AsRawFd,
            unix::net::{UnixListener, UnixStream},
        },
        sync::mpsc,
        time::Duration,
    };

    use olo_protocol::PasswordManager;

    use super::*;

    const HANG_GUARD: Duration = Duration::from_secs(75);

    fn settings_with(manager: PasswordManager) -> Settings {
        let mut s = Settings::default();
        s.security.passwords.manager = manager;
        s
    }

    fn send_reply(stream: &mut UnixStream, reply: &Reply) -> std::io::Result<()> {
        let mut bytes = serde_json::to_vec(reply).unwrap();
        bytes.push(b'\n');
        stream.write_all(&bytes)
    }

    fn read_request(stream: &UnixStream) -> Option<Request> {
        let mut line = String::new();
        let n = BufReader::new(stream).read_line(&mut line).ok()?;
        (n > 0).then(|| serde_json::from_str(&line).ok()).flatten()
    }

    fn run_in_child(child_env: &str, test_name: &str, body: impl FnOnce(&std::path::Path)) {
        let launch = crate::test_invocation::Invocation { marker: child_env, test: test_name, args: &["--exact", test_name, "--nocapture"] };
        if !launch.is_child() {
            let dir = crate::test_dir::new("settings-");
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .current_dir(dir.path())
                .env_clear()
                .env("HOME", dir.path())
                .env("TMPDIR", dir.path())
                .env("XDG_RUNTIME_DIR", dir.path())
                .env("OLO_SOCKET", "settings.sock");
            let output = launch.prepare(&mut command).output().unwrap();
            let report = String::from_utf8_lossy(&output.stdout);
            assert!(output.status.success() && report.contains("test result: ok. 1 passed;"), "{report}{}", String::from_utf8_lossy(&output.stderr));
            return;
        }
        std::thread::spawn(|| {
            std::thread::sleep(HANG_GUARD);
            std::process::exit(2);
        });
        let sock = olo_protocol::socket_path().expect("OLO_SOCKET set in child");
        body(&sock);
    }

    fn accept_settings_client(listener: &UnixListener) -> UnixStream {
        let (client, _) = listener.accept().unwrap();
        client.set_read_timeout(Some(Duration::from_secs(7))).unwrap();
        client
    }

    fn snapshot_for_edit(client: &mut UnixStream, settings: Settings) {
        assert!(matches!(read_request(client), Some(Request::GetSettings)));
        send_reply(client, &Reply::Settings { settings }).unwrap();
    }

    fn landed_edit(client: UnixStream) -> (UnixStream, Settings) {
        let Some(Request::EditSettings { settings, .. }) = read_request(&client) else { panic!("expected a settings edit") };
        (client, *settings)
    }

    #[test]
    fn file_helpers_see_otalk_only_while_the_desktop_allows_it() {
        run_in_child("OLO_TEST_FILE_HELPER_SETTINGS", std::thread::current().name().unwrap(), |sock| {
            let listener = UnixListener::bind(sock).unwrap();
            let server = std::thread::spawn(move || {
                for otalk_enabled in [None, Some(true), Some(false), Some(true)] {
                    let mut stream = accept_settings_client(&listener);
                    snapshot_for_edit(&mut stream, Settings { otalk_enabled, ..Settings::default() });
                }
            });
            for expected in [false, true, false, true] {
                refresh_app_visibility();
                assert_eq!(olo_xdg::experimental::otalk_enabled(), expected);
            }
            server.join().unwrap();
            refresh_app_visibility();
            assert!(!olo_xdg::experimental::otalk_enabled());
        });
    }

    #[test]
    fn an_edit_for_an_older_desktop_keeps_an_intervening_change() {
        run_in_child("OLO_TEST_SETTINGS_LEGACY_EDIT", std::thread::current().name().unwrap(), |sock| {
            let listener = UnixListener::bind(sock).unwrap();
            let mut initial = Settings::default();
            initial.clock.twenty_four_hour = false;
            assert!(update(|s| s.tip_delay_ms = 321));
            let mut client = accept_settings_client(&listener);
            snapshot_for_edit(&mut client, initial.clone());
            initial.clock.twenty_four_hour = true;
            let mut line = String::new();
            BufReader::new(&client).read_line(&mut line).unwrap();
            if serde_json::from_str::<serde_json::Value>(&line).unwrap()["type"] == "edit_settings" {
                let message = "bad request: unknown variant `edit_settings`, expected `get_settings` or `set_settings`".into();
                send_reply(&mut client, &Reply::Error { message }).unwrap();
                snapshot_for_edit(&mut client, initial);
                line.clear();
                BufReader::new(&client).read_line(&mut line).unwrap();
            }
            let Request::SetSettings { settings } = serde_json::from_str(&line).unwrap() else { panic!("no compatible settings write") };
            send_reply(&mut client, &Reply::Ok).unwrap();
            assert_eq!(settings.tip_delay_ms, 321);
            assert!(settings.clock.twenty_four_hour, "the edit erased the intervening clock change");
        });
    }

    #[test]
    fn settings_edits_wait_for_the_previous_write_before_taking_a_snapshot() {
        run_in_child("OLO_TEST_SETTINGS_EDIT_ORDER", std::thread::current().name().unwrap(), |sock| {
            let listener = UnixListener::bind(sock).unwrap();
            let initial = Settings { tip_delay_ms: 300, ..Settings::default() };
            assert!(update(|s| s.tip_delay_ms = 321));
            let mut first = accept_settings_client(&listener);
            snapshot_for_edit(&mut first, initial.clone());
            let (mut first, changed) = landed_edit(first);
            assert_eq!(changed.tip_delay_ms, 321);
            assert!(update(|s| s.clock.twenty_four_hour = true));

            let mut pending = libc::pollfd { fd: listener.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            // SAFETY: The listener stays open and `pending` is initialized.
            let ready = unsafe { libc::poll(&mut pending, 1, 1000) };
            assert!(ready >= 0);
            let overlapping = if ready == 0 {
                None
            } else {
                let mut client = accept_settings_client(&listener);
                snapshot_for_edit(&mut client, initial);
                Some(client)
            };
            send_reply(&mut first, &Reply::Ok).unwrap();
            let second = overlapping.unwrap_or_else(|| {
                let mut client = accept_settings_client(&listener);
                snapshot_for_edit(&mut client, changed);
                client
            });
            let (mut second, final_settings) = landed_edit(second);
            send_reply(&mut second, &Reply::Ok).unwrap();
            assert_eq!(final_settings.tip_delay_ms, 321, "the second edit replaced the first with an older snapshot");
            assert!(final_settings.clock.twenty_four_hour);
        });
    }

    #[test]
    fn a_settings_edit_can_write_when_the_accept_queue_fills_after_its_read() {
        run_in_child("OLO_TEST_SETTINGS_EDIT_FULL_QUEUE", std::thread::current().name().unwrap(), |sock| {
            let listener = UnixListener::bind(sock).unwrap();
            // SAFETY: The listener owns a live socket. Linux queues one connection with this backlog.
            assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 0) }, 0);
            assert!(update(|s| s.tip_delay_ms = 321));
            let mut client = accept_settings_client(&listener);
            assert!(matches!(read_request(&client), Some(Request::GetSettings)));
            let _queued = UnixStream::connect(sock).unwrap();
            send_reply(&mut client, &Reply::Settings { settings: Settings::default() }).unwrap();
            assert!(matches!(read_request(&client), Some(Request::EditSettings { settings, .. }) if settings.tip_delay_ms == 321), "the edit left the accepted socket before writing");
            send_reply(&mut client, &Reply::Ok).unwrap();
        });
    }

    #[test]
    fn a_silent_settings_write_releases_the_next_edit() {
        run_in_child("OLO_TEST_SETTINGS_EDIT_TIMEOUT", std::thread::current().name().unwrap(), |sock| {
            let listener = UnixListener::bind(sock).unwrap();
            assert!(update(|s| s.tip_delay_ms = 321));
            let mut first = accept_settings_client(&listener);
            snapshot_for_edit(&mut first, Settings::default());
            let (mut first, changed) = landed_edit(first);
            assert_eq!(changed.tip_delay_ms, 321);
            assert!(update(|s| s.clock.twenty_four_hour = true));
            assert_eq!(first.read(&mut [0]).expect("the settings writer waited forever for its reply"), 0);

            let mut second = accept_settings_client(&listener);
            snapshot_for_edit(&mut second, Settings { tip_delay_ms: 432, ..Settings::default() });
            let (mut second, recovered) = landed_edit(second);
            send_reply(&mut second, &Reply::Ok).unwrap();
            assert_eq!(recovered.tip_delay_ms, 432);
            assert!(recovered.clock.twenty_four_hour);
        });
    }

    #[test]
    fn settings_and_power_reads_report_a_full_socket_queue() {
        run_in_child("OLO_TEST_SETTINGS_QUEUE", std::thread::current().name().unwrap(), |sock| {
            let listener = UnixListener::bind(sock).unwrap();
            // SAFETY: The listener owns a live Unix socket. Linux queues one connection with this backlog.
            assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 0) }, 0);
            let _queued = UnixStream::connect(sock).unwrap();
            let (tx, rx) = mpsc::channel();
            let settings_tx = tx.clone();
            std::thread::spawn(move || {
                let _ = settings_tx.send(("current", current().is_none()));
            });
            let power_tx = tx.clone();
            std::thread::spawn(move || {
                let _ = power_tx.send(("power_now", power_now().is_none()));
            });
            watch_status(move |s| {
                let _ = tx.send(("watch_status", s.is_none()));
            });

            let deadline = Instant::now() + Duration::from_secs(7);
            let mut first = std::collections::BTreeMap::new();
            while first.len() < 3 {
                let remaining = deadline.checked_duration_since(Instant::now()).expect("a settings read blocked on a full accept queue");
                let (name, absent) = rx.recv_timeout(remaining).expect("a settings read blocked on a full accept queue");
                first.entry(name).or_insert(absent);
            }
            let seen = first.into_iter().collect::<Vec<_>>();
            assert_eq!(seen, [("current", true), ("power_now", true), ("watch_status", true)]);
        });
    }

    #[test]
    fn watch_status_starts_at_its_snapshot_and_keeps_the_buffered_change() {
        run_in_child("OLO_TEST_SETTINGS_WATCH_ORDER", std::thread::current().name().unwrap(), |sock| {
            let listener = UnixListener::bind(sock).unwrap();
            let server = std::thread::spawn(move || {
                let (mut subscribed, _) = listener.accept().unwrap();
                subscribed.set_read_timeout(Some(HANG_GUARD)).unwrap();
                assert!(matches!(read_request(&subscribed), Some(Request::SubscribeTo { events }) if events == [EventKind::Settings]));
                let sample = |tip_delay_ms| Settings { tip_delay_ms, ..Settings::default() };
                let changed = |tip_delay_ms| Reply::Event { event: Event::SettingsChanged { settings: sample(tip_delay_ms) } };
                send_reply(&mut subscribed, &Reply::Ok).unwrap();
                send_reply(&mut subscribed, &changed(301)).unwrap();

                let mut ready = [libc::pollfd { fd: subscribed.as_raw_fd(), events: libc::POLLIN, revents: 0 }, libc::pollfd { fd: listener.as_raw_fd(), events: libc::POLLIN, revents: 0 }];
                // SAFETY: Both sockets stay open and the array has two initialized entries.
                assert!(unsafe { libc::poll(ready.as_mut_ptr(), ready.len() as libc::nfds_t, HANG_GUARD.as_millis() as i32) } > 0);
                let snapshot = Reply::Settings { settings: sample(302) };
                if ready[0].revents & libc::POLLIN != 0 {
                    assert!(matches!(read_request(&subscribed), Some(Request::GetSettings)));
                    let mut batch = Vec::new();
                    for reply in [snapshot, changed(303)] {
                        serde_json::to_writer(&mut batch, &reply).unwrap();
                        batch.push(b'\n');
                    }
                    subscribed.write_all(&batch).unwrap();
                } else {
                    assert_ne!(ready[1].revents & libc::POLLIN, 0);
                    let (mut separate, _) = listener.accept().unwrap();
                    separate.set_read_timeout(Some(HANG_GUARD)).unwrap();
                    assert!(matches!(read_request(&separate), Some(Request::GetSettings)));
                    send_reply(&mut separate, &snapshot).unwrap();
                    send_reply(&mut subscribed, &changed(303)).unwrap();
                }
            });
            let (tx, rx) = mpsc::channel();
            watch_status(move |s| {
                let _ = tx.send(s.map(|s| s.tip_delay_ms));
            });
            server.join().unwrap();
            assert_eq!(rx.recv_timeout(HANG_GUARD).unwrap(), Some(302));
            assert_eq!(rx.recv_timeout(HANG_GUARD).unwrap(), Some(303), "the snapshot was followed by an older event");
        });
    }

    fn settings_subscription(listener: &UnixListener, legacy: bool) -> UnixStream {
        let (mut stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(HANG_GUARD)).unwrap();
        assert!(matches!(read_request(&stream), Some(Request::SubscribeTo { events }) if events == [EventKind::Settings]));
        if legacy {
            send_reply(&mut stream, &Reply::Error { message: "unknown subscribe_to".into() }).unwrap();
            assert!(matches!(read_request(&stream), Some(Request::Subscribe)));
        }
        send_reply(&mut stream, &Reply::Ok).unwrap();
        assert!(matches!(read_request(&stream), Some(Request::GetSettings)));
        stream
    }

    #[test]
    fn a_reconnected_watch_marks_even_an_unchanged_snapshot() {
        run_in_child("OLO_TEST_SETTINGS_WATCH_NEW_SERVER", std::thread::current().name().unwrap(), |sock| {
            let listener = UnixListener::bind(sock).unwrap();
            let server = std::thread::spawn(move || {
                let mut old = settings_subscription(&listener, true);
                send_reply(&mut old, &Reply::Settings { settings: Settings::default() }).unwrap();
                send_reply(&mut old, &Reply::Event { event: Event::SettingsChanged { settings: Settings::default() } }).unwrap();
                drop(old);
                let mut new = settings_subscription(&listener, false);
                send_reply(&mut new, &Reply::Settings { settings: Settings::default() }).unwrap();
            });
            let (tx, rx) = mpsc::channel();
            watch_with_snapshot(move |_, snapshot| {
                let _ = tx.send(snapshot);
            });
            for expected in [true, false, true] {
                assert_eq!(rx.recv_timeout(HANG_GUARD).unwrap(), expected);
            }
            server.join().unwrap();
        });
    }

    #[test]
    fn watch_follows_settings_from_a_server_with_only_the_legacy_subscription() {
        run_in_child("OLO_TEST_SETTINGS_WATCH_LEGACY", std::thread::current().name().unwrap(), |sock| {
            let listener = UnixListener::bind(sock).unwrap();
            let server = std::thread::spawn(move || {
                let mut stream = settings_subscription(&listener, true);
                send_reply(&mut stream, &Reply::Settings { settings: settings_with(PasswordManager::Olo) }).unwrap();
                send_reply(&mut stream, &Reply::Event { event: Event::SettingsChanged { settings: settings_with(PasswordManager::OnePassword) } }).unwrap();
            });
            let (tx, rx) = mpsc::channel();
            watch(move |s| {
                let _ = tx.send(s.security.passwords.manager);
            });
            server.join().unwrap();
            assert_eq!(rx.recv_timeout(HANG_GUARD).unwrap(), PasswordManager::Olo);
            assert_eq!(rx.recv_timeout(HANG_GUARD).unwrap(), PasswordManager::OnePassword);
        });
    }

    /// If the initial GetSettings snapshot fails, `watch` must drop the
    /// subscription and retry rather than sitting subscribed without an
    /// initial snapshot.
    #[test]
    fn watch_retries_when_initial_snapshot_fails() {
        run_in_child("OLO_TEST_SETTINGS_WATCH_RETRY", std::thread::current().name().unwrap(), |sock| {
            let listener = UnixListener::bind(sock).unwrap();
            let server = std::thread::spawn(move || {
                let mut wrong = settings_subscription(&listener, false);
                send_reply(&mut wrong, &Reply::Ok).unwrap();
                assert_eq!(wrong.read(&mut [0]).unwrap(), 0);

                let mut closed = settings_subscription(&listener, false);
                closed.shutdown(std::net::Shutdown::Write).unwrap();
                assert_eq!(closed.read(&mut [0]).unwrap(), 0);

                let mut stream = settings_subscription(&listener, false);
                send_reply(&mut stream, &Reply::Settings { settings: settings_with(PasswordManager::OnePassword) }).unwrap();
            });
            let (tx, rx) = mpsc::channel();
            watch_status(move |s| {
                let _ = tx.send(s.map(|s| s.security.passwords.manager));
            });
            server.join().unwrap();
            assert_eq!(rx.recv_timeout(HANG_GUARD).unwrap(), None);
            assert_eq!(rx.recv_timeout(HANG_GUARD).unwrap(), None);
            assert_eq!(rx.recv_timeout(HANG_GUARD).unwrap(), Some(PasswordManager::OnePassword));
        });
    }

    fn power_subscription(listener: &UnixListener) -> BufReader<UnixStream> {
        let (mut stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(HANG_GUARD)).unwrap();
        assert!(matches!(read_request(&stream), Some(Request::SubscribeTo { events }) if events == [EventKind::Power]));
        send_reply(&mut stream, &Reply::Ok).unwrap();
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert!(matches!(serde_json::from_str(&line).unwrap(), Request::PowerStatus));
        reader
    }

    #[test]
    fn power_watch_keeps_a_change_queued_after_the_snapshot() {
        run_in_child("OLO_TEST_POWER_WATCH_ORDER", std::thread::current().name().unwrap(), |sock| {
            let listener = UnixListener::bind(sock).unwrap();
            let server = std::thread::spawn(move || {
                let mut conn = power_subscription(&listener);
                let sample = |idle_seconds| PowerStatus { idle_seconds, ..PowerStatus::default() };
                for reply in [Reply::Event { event: Event::PowerChanged { status: sample(4) } }, Reply::Power { status: sample(5) }, Reply::Event { event: Event::PowerChanged { status: sample(6) } }]
                {
                    send_reply(conn.get_mut(), &reply).unwrap();
                }
            });
            let (tx, rx) = mpsc::channel();
            watch_power(move |status| {
                let _ = tx.send(status.idle_seconds);
            });
            server.join().unwrap();
            assert_eq!(rx.recv_timeout(HANG_GUARD).unwrap(), 5);
            assert_eq!(rx.recv_timeout(HANG_GUARD).unwrap(), 6);
        });
    }

    #[test]
    fn power_watch_drops_failed_snapshots_and_retries() {
        run_in_child("OLO_TEST_POWER_WATCH_RETRY", std::thread::current().name().unwrap(), |sock| {
            let listener = UnixListener::bind(sock).unwrap();
            let server = std::thread::spawn(move || {
                let mut wrong = power_subscription(&listener);
                send_reply(wrong.get_mut(), &Reply::Ok).unwrap();
                assert_eq!(wrong.read(&mut [0]).unwrap(), 0);

                let mut closed = power_subscription(&listener);
                closed.get_ref().shutdown(std::net::Shutdown::Write).unwrap();
                assert_eq!(closed.read(&mut [0]).unwrap(), 0);

                let mut silent = power_subscription(&listener);
                assert_eq!(silent.read(&mut [0]).unwrap(), 0);

                let mut recovered = power_subscription(&listener);
                let status = PowerStatus { locked: true, ..PowerStatus::default() };
                send_reply(recovered.get_mut(), &Reply::Power { status }).unwrap();
            });
            let (tx, rx) = mpsc::channel();
            watch_power(move |status| {
                let _ = tx.send(status);
            });
            server.join().unwrap();
            assert!(rx.recv_timeout(HANG_GUARD).unwrap().locked);
        });
    }

    #[test]
    fn power_watch_connecting_to_a_full_socket_queue_times_out() {
        run_in_child("OLO_TEST_POWER_WATCH_QUEUE", std::thread::current().name().unwrap(), |sock| {
            let listener = UnixListener::bind(sock).unwrap();
            // SAFETY: listener owns a live Unix socket. Linux allows one
            // connection to wait to be accepted with this backlog.
            assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 0) }, 0);
            let queued = UnixStream::connect(sock).unwrap();
            let (sent, result) = mpsc::channel();
            std::thread::spawn(move || {
                sent.send(power_feed().is_none()).unwrap();
            });
            assert!(result.recv_timeout(Duration::from_secs(7)).expect("power watch blocked on a full accept queue"));

            let (tx, rx) = mpsc::channel();
            watch_power(move |status| {
                let _ = tx.send(status);
            });
            drop(queued);
            drop(listener.accept().unwrap());
            let mut recovered = power_subscription(&listener);
            let status = PowerStatus { locked: true, ..PowerStatus::default() };
            send_reply(recovered.get_mut(), &Reply::Power { status }).unwrap();
            assert!(rx.recv_timeout(HANG_GUARD).unwrap().locked);
        });
    }

    #[test]
    fn power_watch_times_out_when_only_events_arrive() {
        run_in_child("OLO_TEST_POWER_WATCH_EVENTS", std::thread::current().name().unwrap(), |sock| {
            let listener = UnixListener::bind(sock).unwrap();
            let server = std::thread::spawn(move || {
                let mut flooding = power_subscription(&listener);
                let event = Reply::Event { event: Event::PowerChanged { status: PowerStatus::default() } };
                let closed = (0..7).any(|_| {
                    if send_reply(flooding.get_mut(), &event).is_err() {
                        return true;
                    }
                    std::thread::sleep(Duration::from_millis(650));
                    false
                });
                assert!(closed, "the power watch kept reading events after its snapshot deadline");
                let mut recovered = power_subscription(&listener);
                let status = PowerStatus { locked: true, ..PowerStatus::default() };
                send_reply(recovered.get_mut(), &Reply::Power { status }).unwrap();
            });
            let (tx, rx) = mpsc::channel();
            watch_power(move |status| {
                let _ = tx.send(status);
            });
            server.join().unwrap();
            assert!(rx.recv_timeout(HANG_GUARD).unwrap().locked);
        });
    }
}

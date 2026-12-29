//! The playback keys, pressed through the same key dispatch as a keyboard's
//! (an Apple keyboard's F7 to F9, a Logitech MX Keys' F8 to F10, a
//! Bluetooth headset's buttons): each reaches the player on the session
//! bus as its MPRIS command, and the window with the keyboard gets
//! neither its press nor its release. Where no players are followed, the
//! window gets both. And when Bluetooth headphones' own play and pause go
//! to those players.
use std::{collections::HashMap, sync::mpsc};

use olo_protocol::SyntheticEvent as Input;
use zbus::zvariant::{OwnedObjectPath, OwnedValue};

use super::touch_input_tests::Window;
use crate::{
    power::keys,
    test_panels::{HANG_GUARD, Rig, isolated},
};

/// A stand-in player, paused, saying what it was asked.
struct Player(mpsc::Sender<&'static str>);

#[zbus::interface(name = "org.mpris.MediaPlayer2.Player")]
impl Player {
    fn play_pause(&self) {
        let _ = self.0.send("PlayPause");
    }

    fn play(&self) {
        let _ = self.0.send("Play");
    }

    fn pause(&self) {
        let _ = self.0.send("Pause");
    }

    fn stop(&self) {
        let _ = self.0.send("Stop");
    }

    fn next(&self) {
        let _ = self.0.send("Next");
    }

    fn previous(&self) {
        let _ = self.0.send("Previous");
    }

    #[zbus(property)]
    fn playback_status(&self) -> String {
        "Paused".into()
    }
}

/// A stand-in for a Bluetooth adapter of BlueZ's, saying which connection
/// registers a player with it.
struct Adapter(mpsc::Sender<String>);

#[zbus::interface(name = "org.bluez.Media1")]
impl Adapter {
    fn register_player(&self, #[zbus(header)] header: zbus::message::Header<'_>, _player: OwnedObjectPath, _properties: HashMap<String, OwnedValue>) {
        let _ = self.0.send(header.sender().unwrap().to_string());
    }
}

/// The address of a bus of the test's own, for the rest of its process.
fn own_bus() -> String {
    let address = format!("unix:path={}", std::env::temp_dir().join("bus").display());
    let (listening, ready) = mpsc::channel();
    let socket = address.clone();
    std::thread::spawn(move || {
        async_io::block_on(async {
            let mut bus = olo_bus::bus::Bus::for_address(Some(&socket)).await.unwrap();
            listening.send(()).unwrap();
            bus.run().await.unwrap();
        })
    });
    ready.recv_timeout(HANG_GUARD).expect("private bus startup");
    address
}

fn tap(rig: &mut Rig, key: u32) {
    for pressed in [true, false] {
        assert!(rig.state.synthetic_input(Input::Key { key, pressed }));
    }
}

/// Before, the playback keys went only to the window with the keyboard,
/// which did nothing with them, so Apple Music playing in Chrome behind
/// it never heard them. Each now reaches the player as its MPRIS
/// command, over the lock screen too, and the window gets none of them.
/// Outside the person's session (an agent's screen) no players are
/// followed, and the window gets each key as it did before.
#[test]
fn the_playback_keys_reach_the_player_and_not_the_window() {
    isolated("input_handler::playback_key_tests::the_playback_keys_reach_the_player_and_not_the_window", || {
        let address = own_bus();
        let (asked, heard) = mpsc::channel();
        let _player = zbus::blocking::connection::Builder::address(address.as_str())
            .unwrap()
            .name("org.mpris.MediaPlayer2.standin")
            .unwrap()
            .serve_at("/org/mpris/MediaPlayer2", Player(asked))
            .unwrap()
            .build()
            .unwrap();

        let mut rig = Rig::start();
        let mut window = Window::framed(&mut rig, 0);
        let element = rig.state.all_windows().into_iter().find(|w| w.app_id() == "olo.test.touch-0").unwrap();
        rig.state.focus_window(&element);
        window.take_keys(&mut rig);
        // (A letter reaches it, so the keys below were kept from a window
        // that has the keyboard.)
        const KEY_A: u32 = 30;
        tap(&mut rig, KEY_A);
        assert_eq!(window.take_keys(&mut rig), [KEY_A, KEY_A]);

        let commands = [(keys::PREVIOUS_SONG, "Previous"), (keys::PLAY_PAUSE, "PlayPause"), (keys::NEXT_SONG, "Next"), (keys::PLAY_CD, "Play"), (keys::PLAY, "Play"), (keys::PAUSE_CD, "Pause"), (keys::STOP_CD, "Stop")];
        // (The test's backend is no session, so nothing follows players yet.)
        for (key, _) in commands {
            tap(&mut rig, key);
            assert_eq!(window.take_keys(&mut rig), [key, key], "outside the session");
        }

        rig.state.power.media = olo_system::media::Remote::start(move || zbus::blocking::connection::Builder::address(address.as_str())?.build());
        for (key, command) in commands {
            tap(&mut rig, key);
            assert!(window.take_keys(&mut rig).is_empty(), "the window got playback key {key}");
            assert_eq!(heard.recv_timeout(HANG_GUARD), Ok(command), "key {key}");
        }

        let _locker = rig.locker();
        rig.state.lock_screen();
        tap(&mut rig, keys::PLAY_PAUSE);
        assert_eq!(heard.recv_timeout(HANG_GUARD), Ok("PlayPause"), "over the lock screen");
    });
}

/// BlueZ gives headphones the first player registered. A session left in
/// the background (another person's, on another virtual terminal) kept
/// its own there, so headphones taken off went on playing the music of
/// the session in front, and their play button started music in the other.
#[test]
fn headphones_leave_a_session_that_loses_the_seat() {
    isolated("input_handler::playback_key_tests::headphones_leave_a_session_that_loses_the_seat", || {
        let address = own_bus();
        let (tell, registered) = mpsc::channel();
        let bluez = zbus::blocking::connection::Builder::address(address.as_str())
            .unwrap()
            .name("org.bluez")
            .unwrap()
            .serve_at("/", zbus::fdo::ObjectManager)
            .unwrap()
            .serve_at("/org/bluez/hci0", Adapter(tell))
            .unwrap()
            .build()
            .unwrap();

        let mut rig = Rig::start();
        rig.state.power.media = olo_system::media::Remote::start(move || zbus::blocking::connection::Builder::address(address.as_str())?.build());
        let seat = |rig: &mut Rig, has: bool| {
            rig.state.backend_data.has_the_seat = has;
            rig.state.headphones_settings();
        };
        seat(&mut rig, true);
        let player = registered.recv_timeout(HANG_GUARD).expect("a player registered in front");

        let bus = zbus::blocking::fdo::DBusProxy::new(&bluez).unwrap();
        let mut left = bus.receive_name_owner_changed_with_args(&[(0, player.as_str()), (2, "")]).unwrap();
        let (gone, heard) = mpsc::channel();
        std::thread::spawn(move || gone.send(left.next().is_some()));
        seat(&mut rig, false);
        assert_eq!(heard.recv_timeout(HANG_GUARD), Ok(true), "the player gone in the background");

        seat(&mut rig, true);
        registered.recv_timeout(HANG_GUARD).expect("a player registered in front again");
    });
}

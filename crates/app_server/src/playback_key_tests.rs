//! The playback keys, pressed through the same key dispatch as a keyboard's
//! (an Apple keyboard's F7 to F9, a Logitech MX Keys' F8 to F10, a
//! Bluetooth headset's buttons): each reaches the player on the session
//! bus as its MPRIS command, and the window with the keyboard gets
//! neither its press nor its release.
use std::sync::mpsc;

use olo_protocol::SyntheticEvent as Input;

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

fn tap(rig: &mut Rig, key: u32) {
    for pressed in [true, false] {
        assert!(rig.state.synthetic_input(Input::Key { key, pressed }));
    }
}

/// Before, the playback keys went only to the window with the keyboard,
/// which did nothing with them, so Apple Music playing in Chrome behind
/// it never heard them. Each now reaches the player as its MPRIS
/// command, over the lock screen too, and the window gets none of them.
#[test]
fn the_playback_keys_reach_the_player_and_not_the_window() {
    isolated("input_handler::playback_key_tests::the_playback_keys_reach_the_player_and_not_the_window", || {
        // A bus of the test's own, for the rest of its process.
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
        rig.state.power.media = Some(olo_system::media::Remote::start(move || zbus::blocking::connection::Builder::address(address.as_str())?.build()));
        let mut window = Window::framed(&mut rig, 0);
        let element = rig.state.all_windows().into_iter().find(|w| w.app_id() == "olo.test.touch-0").unwrap();
        rig.state.focus_window(&element);
        window.take_keys(&mut rig);
        // (A letter reaches it, so the keys below were kept from a window
        // that has the keyboard.)
        const KEY_A: u32 = 30;
        tap(&mut rig, KEY_A);
        assert_eq!(window.take_keys(&mut rig), [KEY_A, KEY_A]);

        let commands = [(keys::PREVIOUS_SONG, "Previous"), (keys::PLAY_PAUSE, "PlayPause"), (keys::NEXT_SONG, "Next"), (keys::PLAY_CD, "Play"), (keys::PAUSE_CD, "Pause"), (keys::STOP_CD, "Stop")];
        for (key, command) in commands {
            tap(&mut rig, key);
            assert_eq!(heard.recv_timeout(HANG_GUARD), Ok(command), "key {key}");
        }
        assert_eq!(window.take_keys(&mut rig), Vec::<u32>::new(), "the window got a playback key");

        let _locker = rig.locker();
        rig.state.lock_screen();
        tap(&mut rig, keys::PLAY_PAUSE);
        assert_eq!(heard.recv_timeout(HANG_GUARD), Ok("PlayPause"), "over the lock screen");
    });
}

//! A whole Browser window with no display and no engine, for a test of
//! what the window does with what a person or a page gives it.

use crate::{Browser, Home, Open, Profile, session};
use olo_kit::{Cx, WindowHandle, WindowOptions, lint};
use std::sync::{Arc, mpsc};

pub struct Opened {
    pub window: WindowHandle<Browser>,
    ended: mpsc::Receiver<()>,
}

/// Runs the test named `test` in a program and a home folder of its own.
/// There it answers the window. The first program gets None once the
/// other one has passed.
pub fn open(test: &str) -> Option<Opened> {
    let home = tempfile::tempdir().unwrap();
    lint::own_program_with(test, |child| {
        for name in ["HOME", "XDG_CONFIG_HOME", "XDG_CACHE_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME", "XDG_RUNTIME_DIR", "TMPDIR"] {
            child.env(name, home.path());
        }
        child.env_remove("OLO_SCREEN").env_remove("WAYLAND_DISPLAY").env_remove("DBUS_SESSION_BUS_ADDRESS");
    })
    .is_none()
    .then(|| {
        let (opened, window) = mpsc::channel();
        let ended = lint::program_that_ends(move |_| {
            let folder = Arc::new(Home::current().unwrap().select(None).unwrap());
            let profile = Profile::new(false, folder, &mut session::Writers::default(), Arc::default(), Arc::default());
            let window = olo_kit::open_window(WindowOptions::new("Browser", 570., 440.), move |cx| Browser::new(1, profile, Open::New(Vec::new(), None), cx));
            opened.send(window).unwrap();
        });
        Opened { window: window.recv_timeout(lint::HANG_GUARD).unwrap(), ended }
    })
}

impl Opened {
    pub fn with<R: Send + 'static>(&self, f: impl FnOnce(&mut Browser, &mut Cx<Browser>) -> R + Send + 'static) -> R {
        let (answer, answered) = mpsc::channel();
        self.window.update(move |browser, cx| answer.send(f(browser, cx)).unwrap());
        answered.recv_timeout(lint::HANG_GUARD).unwrap()
    }

    pub fn close(self) {
        self.window.close();
        self.ended.recv_timeout(lint::HANG_GUARD).unwrap();
    }
}

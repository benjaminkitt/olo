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
    open_with(test, |_| Open::pages(Vec::new()))
}

pub fn open_with(test: &str, launch: impl FnOnce(olo_browser::profiles::Folder) -> Open + Send + 'static) -> Option<Opened> {
    let home = tempfile::tempdir().unwrap();
    lint::own_program_with(test, |child| {
        for name in ["HOME", "XDG_CONFIG_HOME", "XDG_CACHE_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME", "XDG_RUNTIME_DIR", "TMPDIR"] {
            child.env(name, home.path());
        }
        child.env_remove("OLO_SCREEN").env_remove("WAYLAND_DISPLAY").env_remove("WAYLAND_SOCKET").env_remove("DBUS_SESSION_BUS_ADDRESS");
        child.env("OLO_SOCKET", home.path().join("absent")).env("OLO_BROWSER_ENGINE", home.path().join("no-engine")).env("OLO_LANGUAGE", "en");
    })
    .is_none()
    .then(|| {
        let (opened, window) = mpsc::channel();
        let ended = lint::program_that_ends(move |_| {
            let folder = Arc::new(Home::current().unwrap().select(None).unwrap());
            let open = launch((*folder).clone());
            let profile = Profile::new(false, folder, &mut session::Writers::default(), Arc::default(), Arc::default());
            let window = olo_kit::open_window(WindowOptions::new("Browser", 570., 440.), move |cx| Browser::new(1, profile, open, cx));
            opened.send(window).unwrap();
        });
        Opened { window: window.recv_timeout(lint::HANG_GUARD).unwrap(), ended }
    })
}

impl Opened {
    pub fn commit(&self, address: &'static str, title: &'static str) {
        use olo_browser_engine::{Change, Event, PageState};
        self.with(move |browser, cx| {
            browser.shown = true;
            browser.editing = false;
            let tab = browser.tab_mut();
            (tab.requested, tab.run) = (true, 3);
            let id = Some(tab.id);
            let state = PageState { url: address.into(), title: title.into(), document_space: 1, document_serial: 2, ..Default::default() };
            for change in [Change::State(state), Change::ViewTopLevelNavigationCommit] {
                browser.event(3, Event { id, view: 7, change }, cx);
            }
        });
    }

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

#[test]
fn panel_controls_keep_their_insets_in_a_third_or_a_quarter() {
    use crate::Panel;
    use olo_kit::{metrics, px, size};

    let Some(opened) = open("window_test::panel_controls_keep_their_insets_in_a_third_or_a_quarter") else { return };
    opened.commit("https://example.org/", "Ridge");
    let mut faults = Vec::new();
    for &scale in lint::SCALES {
        for (width, height) in [(417., 748.), (1270., 226.), (630., 358.)] {
            opened.with(move |_, cx| {
                cx.set_headless_scale(scale);
                cx.resize_window(size(px(width), px(height)));
            });
            lint::until_drawn(&opened.window, "the tiled Browser window", move |_, cx| {
                !cx.resize_pending() && cx.scale_factor() == scale && (f32::from(cx.viewport_size().width) - width).abs() < 1. && (f32::from(cx.viewport_size().height) - height).abs() < 1.
            });
            for (panel, title) in [
                (Panel::Downloads, "Downloads"),
                (Panel::History, "History"),
                (Panel::Bookmarks, "Bookmarks"),
                (Panel::Site, "Site Permissions"),
                (Panel::Recovery, "From your last session"),
                (Panel::Suggestions, "On this computer"),
            ] {
                opened.with(move |browser, cx| browser.show_panel(Some(panel), cx));
                let (left, right) = lint::drawn(&opened.window, move |cx| {
                    let close = olo_kit::agent::tree(cx).nodes.into_iter().find(|n| n.role == "Button" && n.name.as_deref() == Some("Close")).expect("the panel's Close button");
                    let heading = olo_kit::review::drawn_text(cx).into_iter().find(|line| line.label == title && line.baseline >= close.y).expect("the panel heading");
                    (heading.rect.left(), f32::from(cx.viewport_size().width) - close.x - close.width)
                });
                if left.min(right) < metrics::WINDOW_INSET - 1. {
                    faults.push(format!("{title} at {width} × {height}, {scale}× left {left:.1}, right {right:.1}"));
                }
            }
        }
    }
    opened.close();
    assert!(faults.is_empty(), "{}", faults.join("\n"));
}

#[test]
fn closing_a_profiles_last_window_shows_the_same_progress_as_downloads() {
    let Some(opened) = open("window_test::closing_a_profiles_last_window_shows_the_same_progress_as_downloads") else { return };
    let lines = || lint::drawn(&opened.window, |cx| olo_kit::review::drawn_lines(cx).into_iter().map(|(text, ..)| text).collect::<Vec<_>>().join(" "));
    opened.with(|browser, cx| {
        browser.perform("downloads", cx);
    });
    let empty = lines();
    opened.with(|browser, cx| {
        let mut file = crate::downloads::under_way(1);
        file.path = "/example/notes.txt".into();
        file.received = 13 << 19;
        file.total = Some(30 << 20);
        let transfers = &browser.profile.transfers;
        transfers.begin(7);
        transfers.update(7, file, false).unwrap();
        browser.downloads = transfers.seen();
        cx.invalidate();
    });
    let list = lines();
    opened.with(|browser, cx| {
        browser.perform("close-window", cx);
    });
    lint::until_drawn(&opened.window, "the download question", |v, _| v.prompt.is_some());
    // The alert exposes its wrapped text to agents as a single value.
    let alert = || lint::drawn(&opened.window, |cx| olo_kit::agent::tree(cx).nodes.into_iter().find(|n| n.role == "Alert").and_then(|n| n.value).unwrap());
    let question = alert();
    opened.with(|browser, cx| {
        browser.dismiss_prompt(cx);
        browser.perform("quit", cx);
    });
    let quit = alert();
    opened.with(|browser, cx| {
        browser.dismiss_prompt(cx);
        browser.profile.transfers.end();
    });
    opened.close();
    assert!(list.contains("6.5 of 30 MB") && question.contains("6.5 of 30 MB"), "{list}\n{question}");
    assert!(question.contains("Closing this window") && !question.contains("Closing Browser"), "{question}");
    assert!(quit.contains("Closing Browser"), "{quit}");
    assert!(empty.contains("No downloads to show."), "{empty}");
}

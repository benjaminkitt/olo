//! The strip under Rescue's heading while an app may capture the keyboard
//! (`olo_protocol::keyboard_capture`): which one does, and End Keyboard
//! Capture. Once capture has ended the strip stays and says so, so that
//! nothing moves under the pointer.

use olo_kit::{
    Cx, Element, IntoElement as _, ParentElement as _, Proxy, Styled as _, div, metrics as m, px,
    widgets::{Banner, Button, Tone},
};
use olo_protocol::{
    Client, Event, EventKind,
    keyboard_capture::{App, State, shown},
};

use crate::{Screen, ScreenMsg};

/// Two lines and a margin.
const HEIGHT: f32 = 66.0;

/// The apps that asked for the keyboard, now and as they change.
pub struct Asked(pub Vec<App>);

/// Follows them on a connection of its own: an app_server from before
/// there was keyboard capture refuses it, and the displays are followed
/// all the same.
pub fn watch(proxy: Proxy) {
    let spawned = std::thread::Builder::new().name("rescue-capture".into()).spawn(move || {
        let Ok(events) = Client::connect().and_then(|c| c.into_events_of(&[EventKind::KeyboardCapture])) else { return };
        for event in events.map_while(Result::ok) {
            if let Event::KeyboardCapture { apps } = event {
                proxy.send(Asked(apps));
            }
        }
    });
    if let Err(e) = spawned {
        tracing::error!("Rescue can't follow keyboard capture: {e}");
    }
}

#[derive(Clone, Default)]
pub enum Strip {
    /// No app may capture the keyboard, and none could since Rescue began.
    #[default]
    None,
    /// These may.
    On(Vec<App>),
    /// These could until End Keyboard Capture. None of them: the last one
    /// quit.
    Ended(Vec<App>),
}

impl Strip {
    pub fn now(&mut self, apps: Vec<App>) {
        // (A program names itself: a long name leaves room for the button.)
        let named = apps.into_iter().map(|a| App { name: shown(&a.name), ..a });
        let (on, off): (Vec<App>, Vec<App>) = named.partition(|a| a.state.allowed());
        if !on.is_empty() {
            *self = Strip::On(on);
        } else if let Strip::On(had) = self {
            *self = Strip::Ended(off.into_iter().filter(|a| a.state == State::Refused && had.iter().any(|h| h.pid == a.pid)).collect());
        }
    }

    /// Its title and what it says.
    fn words(&self) -> Option<(String, String)> {
        let its = "While its window is in front, the keys you press go to it. The keyboard works as usual in Rescue.";
        let theirs = "While one of their windows is in front, the keys you press go to it. The keyboard works as usual in Rescue.";
        // (An app that draws its own title bar has no tab to choose it in.)
        let tabs = |apps: &[App]| apps.iter().all(|a| a.has_tab);
        let named = |a: &App| if a.name.is_empty() { "An app".to_owned() } else { format!("“{}”", a.name) };
        Some(match self {
            Strip::None => return None,
            Strip::On(apps) => match &apps[..] {
                [app] => (format!("{} captures the keyboard", named(app)), its.to_owned()),
                [a, b] if !a.name.is_empty() && !b.name.is_empty() => (format!("{} and {} capture the keyboard", named(a), named(b)), theirs.to_owned()),
                apps => (format!("{} apps capture the keyboard", apps.len()), theirs.to_owned()),
            },
            Strip::Ended(apps) => (
                "Keyboard capture has ended".to_owned(),
                match &apps[..] {
                    [] => String::new(),
                    [app] => {
                        let app = if app.name.is_empty() { "The app".to_owned() } else { named(app) };
                        let menu = if tabs(apps) { ", or choose Keyboard Capture in its tab's menu" } else { "" };
                        format!("{app} can't capture the keyboard again until you quit it and open it again{menu}.")
                    }
                    apps if tabs(apps) => "These apps can't capture the keyboard again until you quit them and open them again, or choose Keyboard Capture in a tab's menu.".to_owned(),
                    _ => "These apps can't capture the keyboard again until you quit them and open them again.".to_owned(),
                },
            ),
        })
    }

    pub fn element(&self, cx: &mut Cx<Screen>) -> Option<Element> {
        let (title, says) = self.words()?;
        let mut strip = Banner::inline(Tone::Note, title, says);
        if let Strip::On(_) = self {
            let end = Button::new("End Keyboard Capture").id("end-keyboard-capture").on_click(cx.msg(ScreenMsg::EndCapture));
            // (In the middle of the strip, whose row begins a margin down.)
            strip = strip.trailing(div().pt(px((HEIGHT - m::CONTROL_HEIGHT) / 2.0 - m::SPACING)).child(end));
        }
        Some(strip.into_element().min_h(px(HEIGHT)).flex_shrink_0())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Someone who came to Rescue to get the keyboard back reads who has
    /// it, and once they ended that, how it could come again. An app that
    /// quit meanwhile isn't said to be waiting for it.
    #[test]
    fn it_says_who_has_the_keyboard_and_that_it_ended() {
        let app = |pid, name: &str, state| App { name: name.into(), app_id: "org.example.App".into(), pid: Some(pid), window_title: String::new(), state, has_tab: true };
        let no_tab = |pid, name: &str, state| App { has_tab: false, ..app(pid, name, state) };
        let (vm, viewer) = ("Virtual Machines", "Remote Desktop Viewer");
        let mut strip = Strip::default();
        let mut said = |apps: Vec<App>| {
            strip.now(apps);
            (strip.words().map(|(title, says)| (title, says.split(". ").next().unwrap().to_owned())), matches!(strip, Strip::On(_)))
        };
        let words = |title: &str, says: &str| Some((title.to_owned(), says.to_owned()));
        assert_eq!(said(vec![app(1, vm, State::Refused), app(2, viewer, State::Asking)]), (None, false));
        assert_eq!(said(vec![app(1, vm, State::Paused)]), (words("“Virtual Machines” captures the keyboard", "While its window is in front, the keys you press go to it"), true));
        let theirs = "While one of their windows is in front, the keys you press go to it";
        assert_eq!(said(vec![app(1, vm, State::Released), app(2, viewer, State::Paused)]).0, words("“Virtual Machines” and “Remote Desktop Viewer” capture the keyboard", theirs));
        assert_eq!(said(vec![app(1, vm, State::Paused), app(2, "", State::Paused)]).0, words("2 apps capture the keyboard", theirs));
        assert_eq!(
            said(vec![app(2, viewer, State::Paused), app(3, vm, State::Refused)]).0,
            words("“Remote Desktop Viewer” captures the keyboard", "While its window is in front, the keys you press go to it")
        );
        let ended = "“Remote Desktop Viewer” can't capture the keyboard again until you quit it and open it again, or choose Keyboard Capture in its tab's menu.";
        assert_eq!(said(vec![app(2, viewer, State::Refused), app(3, vm, State::Refused)]), (words("Keyboard capture has ended", ended), false));
        assert_eq!(said(vec![app(3, vm, State::Refused)]).0, words("Keyboard capture has ended", ended), "it moved under the pointer");
        let long = said(vec![app(3, &"n".repeat(60), State::Paused)]).0.unwrap().0;
        assert_eq!(long, format!("“{}…” captures the keyboard", "n".repeat(40)));
        assert_eq!(said(vec![]).0, words("Keyboard capture has ended", ""));

        // Nobody is sent to the menu of a tab that an app hasn't.
        let mut ended = |apps: [App; 2]| {
            said(apps.iter().map(|a| App { state: State::Paused, ..a.clone() }).collect());
            said(apps.into()).0.unwrap().1
        };
        let elsewhere = app(9, "", State::Asking);
        assert_eq!(ended([no_tab(1, viewer, State::Refused), elsewhere.clone()]), "“Remote Desktop Viewer” can't capture the keyboard again until you quit it and open it again.");
        assert_eq!(ended([no_tab(1, "", State::Refused), elsewhere]), "The app can't capture the keyboard again until you quit it and open it again.");
        let both = "These apps can't capture the keyboard again until you quit them and open them again";
        assert_eq!(ended([app(1, vm, State::Refused), no_tab(2, viewer, State::Refused)]), format!("{both}."));
        assert_eq!(ended([app(1, vm, State::Refused), app(2, viewer, State::Refused)]), format!("{both}, or choose Keyboard Capture in a tab's menu."));
    }
}

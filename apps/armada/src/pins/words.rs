//! A pin's words that may hold links (`pin_view::links`): a label as before where they hold
//! none, which is almost always; else the kit's `LinkText`, one kept for each place.

use olo_armada_proto::PinInfo;
use olo_armada_proto::pin_view::links::{self, Left, Linked, Target};
use olo_armada_proto::pin_view::outline;
use olo_kit::widgets::{LinkKind, LinkLook, LinkTextEvent, StringView, Words, WordsLink, link_text};
use olo_kit::{Cx, Element, Hsla, IntoElement as _, SharedString, metrics as m, style};
use serde_json::Value;

use super::{PinHost, PinsMsg, PinsPane, shown};

/// The sizes a pin's words are set in and how far apart its blocks are: every pin's, or a
/// compact one's (`oa pin set --density compact`), smaller and closer. Its controls, its
/// tables and its charts are the same in both.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Set {
    pub plain: f32,
    pub small: f32,
    /// Between two of its blocks.
    pub between: f32,
}

impl Default for Set {
    fn default() -> Set {
        Set { plain: style::PLAIN_SIZE, small: style::SMALL_SIZE, between: m::STACK }
    }
}

impl Set {
    pub(super) fn of(pin: &PinInfo) -> Set {
        if pin.density.as_deref() == Some("compact") { Set { plain: style::DETAIL_SIZE, small: 10.0, between: m::TIGHT } } else { Set::default() }
    }

    /// Whether it is the smaller and closer of the two.
    pub(super) fn compact(self) -> bool {
        self.plain < style::PLAIN_SIZE
    }

    /// Words in its plain size.
    pub(super) fn words(self, text: impl Into<SharedString>) -> StringView {
        StringView::new(text).size(self.plain)
    }

    /// Words in its small size.
    pub(super) fn note(self, text: impl Into<SharedString>) -> StringView {
        StringView::new(text).size(self.small)
    }

    /// How tall a line of its plain words is, as a paragraph sets it.
    pub(super) fn line(self) -> f32 {
        self.plain * style::LINE_HEIGHT
    }

    /// How wide `text` is in its plain size, in whole points.
    pub(super) fn width(self, text: &str) -> f32 {
        f32::from(style::text_width(SharedString::from(text.to_owned()), self.plain, style::ui_font(olo_kit::FontWeight::NORMAL))).ceil()
    }
}

/// How a pin's words look, as a label that wraps is told.
#[derive(Clone, Copy, Default)]
pub(super) struct Look {
    pub small: bool,
    pub dim: bool,
    pub bold: bool,
    pub mono: bool,
    /// Its words' ink, where it isn't the panel's.
    pub ink: Option<Hsla>,
    /// What is under them, where it isn't the panel: the link ink is read against it.
    pub surface: Option<olo_theme::Rgba>,
}

impl Look {
    pub(super) fn small_dim() -> Look {
        Look { small: true, dim: true, ..Look::default() }
    }

    fn size(self, set: Set) -> f32 {
        if self.small { set.small } else { set.plain }
    }

    fn label(self, text: String, set: Set) -> Element {
        let mut view = StringView::new(text).size(self.size(set)).wrap(true).dim(self.dim).bold(self.bold).mono(self.mono);
        if let Some(ink) = self.ink {
            view = view.color(ink);
        }
        view.into_element()
    }
}

/// Where a place's words are in a pin: its block's place among the pin's blocks (0: no
/// block's, a file's note under the pin's blocks), and which of the block's words.
pub(super) type WordsAt = (usize, u32);

impl PinsPane {
    /// `raw`'s links found for `pin` (its words cleaned and cut to `most` characters, `lines`
    /// keeping its line ends), spent of what the pin may still link.
    pub(super) fn linked(&mut self, pin: &PinInfo, raw: &str, most: usize, lines: bool) -> Linked {
        // (In a block whose words are the app's, none: as `pin_view::links::each_place` has it.)
        if self.no_links {
            let (text, hidden, cut) = shown(raw, most, lines);
            return Linked { text, hidden, cut, ..Linked::default() };
        }
        let project = self.project.clone();
        let known = links::known_in(pin, &project);
        links::linked(raw, most, lines, &mut self.left.links, &known)
    }

    /// What `raw` makes of the pin's links where it isn't drawn (a list's items folded away,
    /// a section folded): a link after it is the same link folded or open.
    pub(super) fn spend_words(&mut self, pin: &PinInfo, raw: &str, most: usize, lines: bool) {
        if self.left.links > 0 && links::may_link(raw) {
            self.linked(pin, raw, most, lines);
        }
    }

    /// What the pin has left after `block`, a section the person has folded, which is being
    /// drawn after `before` blocks: what is in it takes as many links as it would open.
    pub(super) fn left_after(&self, pin: &PinInfo, block: &Value, before: usize, depth: usize) -> Left {
        let mut left = self.left;
        if left.links > 0 {
            let stands = links::Stands { before, depth, path: &self.path, cell: self.row.is_some() };
            links::spend(block, self.binding(pin), &pin.files, stands, &|section, cell| self.has_folded(pin, section, cell), &mut left, &links::known_in(pin, &self.project));
        }
        left
    }

    /// `pin`'s words `raw` at `place`, `width` across, cut to `most` characters (`lines`:
    /// its line ends kept): a label that wraps, or with links in them the kit's `LinkText`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn words<H: PinHost>(&mut self, cx: &mut Cx<H>, pin: &PinInfo, place: WordsAt, raw: &str, most: usize, lines: bool, look: Look, width: f32) -> Element {
        if self.left.links == 0 || self.no_links || !links::may_link(raw) {
            return look.label(shown(raw, most, lines).0, self.set);
        }
        let linked = self.linked(pin, raw, most, lines);
        self.linked_words(cx, pin, place, linked, look, width)
    }

    /// Words already found for links ([`Self::linked`]), drawn as [`Self::words`] draws them.
    pub(super) fn linked_words<H: PinHost>(&mut self, cx: &mut Cx<H>, pin: &PinInfo, place: WordsAt, linked: Linked, look: Look, width: f32) -> Element {
        if linked.links.is_empty() && linked.sites.is_empty() {
            return look.label(linked.text, self.set);
        }
        let words = self.words_of(pin, linked);
        let key = (pin.name.clone(), place.0, place.1);
        if !self.link_views.contains_key(&key) {
            let view = link_text(cx, format!("pin {} words {} {}", pin.name, place.0, place.1));
            let from = pin.name.clone();
            cx.subscribe(&view, move |this, event: &LinkTextEvent, cx| {
                let LinkTextEvent::Go { target, keyboard } = event;
                this.message(H::pin_msg(PinsMsg::Go(from.clone(), target.to_string(), *keyboard)), cx);
            });
            let scroll = self.scroll.clone();
            view.update(cx, |v, _| v.reveal_in(&scroll));
            self.link_views.insert(key.clone(), view);
        }
        let link = LinkLook { dim: look.dim, bold: look.bold, mono: look.mono, size: Some(look.size(self.set)), ink: look.ink, surface: look.surface, width, unlabelled: false };
        let view = &self.link_views[&key];
        view.update(cx, |v, cx| v.set(words, link, cx));
        view.element()
    }

    /// Words found for links, as the kit draws them: each link where it goes and its tip.
    fn words_of(&self, pin: &PinInfo, linked: Linked) -> Words {
        let links = linked
            .links
            .into_iter()
            .map(|link| {
                let (target, tip, kind) = match &link.target {
                    Target::Web { opens, written, host, idn } => (opens.clone(), web_tip(written, host, *idn), LinkKind::Web),
                    place => (place.said(), self.place_tip(pin, place), LinkKind::Place),
                };
                WordsLink { range: link.range, target: target.into(), tip: tip.into(), kind, written: link.written }
            })
            .collect();
        Words { text: linked.text, links, quiet: linked.sites, code: Vec::new() }
    }

    /// Where a link to a place goes, in words: its section and its pin by their titles.
    fn place_tip(&self, pin: &PinInfo, place: &Target) -> String {
        let Target::Place { pin: to, section } = place else { return String::new() };
        let there = match to.as_deref() {
            None => Some(pin),
            Some(name) if name == pin.name => Some(pin),
            Some(name) => self.project.iter().find(|p| p.name == name),
        };
        let Some(there) = there else { return place.said() };
        let here = std::ptr::eq(there, pin) || there.name == pin.name;
        let title = shown(&there.title, olo_armada_proto::pin_view::MOST_LABEL, false).0;
        match section.as_deref().map(|id| outline::section_title(there, id).unwrap_or_else(|| id.to_owned())) {
            Some(section) if here => olo_kit::tr!("Goes to “{}” in this pin", section),
            Some(section) => olo_kit::tr!("Goes to “{}” in the pin “{}”", section, title),
            None => olo_kit::tr!("Goes to the pin “{}”", title),
        }
    }
}

/// A web link's tip: where it opens, and under that the address as its agent wrote it, cut
/// in its middle past 120 characters with its scheme and host whole, then its host in ASCII
/// where it was written otherwise.
pub(crate) fn web_tip(written: &str, host: &str, idn: bool) -> String {
    let cut = olo_kit::links::cut_address(written, 24, |s: &str| s.chars().count() <= 120);
    let opens = olo_kit::words::tr("Opens in your browser");
    if idn { format!("{opens}\n{cut} ({host})") } else { format!("{opens}\n{cut}") }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;
    use std::time::Duration;

    use olo_kit::{WindowOptions, point, px};
    use olo_kit_base::commands::UiNode;
    use serde_json::Value;

    use super::super::pin_files::tests::in_a_home_of_its_own;
    use super::super::tests::{WAIT, ask, named, on_pins, pin, until_nodes};

    /// Nodes of every window the test has open, its alerts' too: each window's own.
    fn every_window() -> Vec<Vec<UiNode>> {
        olo_kit::ask_windows(WAIT, |cx| Some(olo_kit::agent::tree(cx).nodes))
    }

    /// A pin's links as the person and agents meet them: a `Link` to agents with its
    /// address, what isn't one shown as written, Tab going to each in turn, Return opening
    /// it in the person's browser, and an address nothing here opens saying so in an alert
    /// whose Copy Link copies the address and leaves the alert open. In a home of its own,
    /// its browser a stand-in that writes down what it opened, and nothing for `http`.
    /// Faults caught: a `file:` address made clickable, Tab passing a link by, Return doing
    /// nothing or opening the wrong address, a failed open said nowhere, Copy Link closing
    /// the alert or copying other words.
    #[test]
    fn a_pins_links_open_from_the_keyboard_and_say_when_they_cant() {
        let Some(home) = in_a_home_of_its_own("pins::words::tests::a_pins_links_open_from_the_keyboard_and_say_when_they_cant") else { return };
        // (The entries go where Olo reads them: today `$HOME/.local/share/applications`,
        // not `$XDG_DATA_HOME`'s.)
        let apps = olo_xdg::desktop_entry::app_dirs().into_iter().next().expect("a folder for the person's apps");
        let (opened, browser, choices) = (home.join("opened"), home.join("browser"), home.join("config/olo"));
        std::fs::create_dir_all(&apps).unwrap();
        std::fs::create_dir_all(&choices).unwrap();
        std::fs::write(&browser, format!("#!/bin/sh\nprintf '%s' \"$1\" > '{0}.part' && /usr/bin/mv '{0}.part' '{0}'\n", opened.display())).unwrap();
        std::fs::set_permissions(&browser, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(apps.join("olo-test-browser.desktop"), format!("[Desktop Entry]\nType=Application\nName=Test Browser\nExec={} %u\nMimeType=x-scheme-handler/https;\n", browser.display())).unwrap();
        // (`http`'s app is one that isn't there: its open fails, and nothing else is tried.)
        std::fs::write(apps.join("olo-test-gone.desktop"), format!("[Desktop Entry]\nType=Application\nName=Gone\nExec={} %u\nMimeType=x-scheme-handler/http;\n", home.join("gone").display())).unwrap();
        std::fs::write(choices.join("default-apps.list"), "[Default Applications]\nx-scheme-handler/https=olo-test-browser.desktop;\nx-scheme-handler/http=olo-test-gone.desktop;\n").unwrap();
        // (Before any key: each address goes to this test's own entry, never to a browser
        // of the account's.)
        for (kind, id) in [("x-scheme-handler/https", "olo-test-browser"), ("x-scheme-handler/http", "olo-test-gone")] {
            let handler = olo_xdg::open::handler(kind);
            assert!(matches!(&handler, Some(olo_xdg::open::Handler::Entry(e)) if e.id == id), "{kind} would open in {:?}, not the test's own entry", handler.map(|h| h.name()));
        }

        let _lint = olo_kit::lint::Lint::new();
        let view = serde_json::json!({ "type": "column", "children": [
            { "type": "text", "text": "Read [the guide](https://example.org/guide), not file:///etc/hosts." },
            { "type": "text", "text": "The old mirror is http://mirror.example.org/ still." },
        ]});
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1060.0, 760.0), move |cx| on_pins(vec![pin("links", "Links", false, view, Value::Null, 1)], None, cx));
        let nodes = until_nodes(&window, "the links drawn", |nodes| named(nodes, "Link", "the guide").len() == 1);
        assert_eq!(named(&nodes, "Link", "the guide")[0].value.as_deref(), Some("https://example.org/guide"));
        assert!(!nodes.iter().any(|n| n.role == "Link" && n.value.as_deref().is_some_and(|v| v.starts_with("file:"))), "a file address made a link");
        assert!(nodes.iter().filter_map(|n| n.name.as_deref()).any(|t| t.contains("file:///etc/hosts")), "the file address isn't shown as written");

        // (Tab until `name` has the keyboard.)
        let tab_to = |name: &'static str| {
            let mut tabs = 0;
            while !named(&olo_kit::lint::nodes(&window), "Link", name).first().is_some_and(|n| n.focused) {
                assert!(tabs < 60, "Tab never reached the link “{name}”");
                ask(&window, |_, cx| cx.headless_key("tab")).recv_timeout(WAIT).expect("the display thread takes the key");
                ask(&window, |_, _| ());
                tabs += 1;
            }
        };
        let opened_guide = || {
            let until = std::time::Instant::now() + WAIT;
            while !opened.exists() {
                assert!(std::time::Instant::now() < until, "the browser never received the link");
                std::thread::sleep(Duration::from_millis(20));
            }
            assert_eq!(std::fs::read_to_string(&opened).unwrap(), "https://example.org/guide");
            std::fs::remove_file(&opened).unwrap();
        };
        tab_to("the guide");
        ask(&window, |_, cx| cx.headless_key("enter")).recv_timeout(WAIT).expect("the display thread takes the key");
        opened_guide();

        let mirror = "http://mirror.example.org/";
        tab_to(mirror);
        let guide = named(&nodes, "Link", "the guide")[0];
        let click = |x| {
            let at = point(px(x), px(guide.y + guide.height / 2.));
            ask(&window, move |_, cx| cx.headless_click(at)).recv_timeout(WAIT).expect("the display took the press");
            olo_kit::lint::settle(&window);
            assert!(named(&olo_kit::lint::nodes(&window), "Link", mirror)[0].focused, "the click took the keyboard from the mirror");
        };
        click(guide.x - 10.); // Inside the word “Read”.
        assert!(!opened.exists());
        click(guide.x + guide.width / 2.);
        opened_guide();
        ask(&window, |_, cx| cx.headless_key("enter")).recv_timeout(WAIT).expect("the display thread takes the key");
        let alert = |nodes: &Vec<UiNode>| nodes.iter().any(|n| n.name.as_deref() == Some("The link couldn’t be opened."));
        let until = std::time::Instant::now() + WAIT;
        while !every_window().iter().any(alert) {
            assert!(std::time::Instant::now() < until, "no alert said the link couldn't be opened");
            std::thread::sleep(Duration::from_millis(20));
        }
        // (Copy Link, in the alert's window.)
        let pressed = olo_kit::ask_windows(WAIT, |cx| {
            let nodes = olo_kit::agent::tree(cx).nodes;
            let copy = nodes.iter().find(|n| n.role == "Button" && n.name.as_deref() == Some("Copy Link"))?;
            cx.headless_click(point(px(copy.x + copy.width / 2.0), px(copy.y + copy.height / 2.0)));
            Some(())
        });
        assert_eq!(pressed.len(), 1, "no Copy Link to press");
        let (tx, rx) = std::sync::mpsc::channel();
        let until = std::time::Instant::now() + WAIT;
        loop {
            let tx = tx.clone();
            olo_kit::clipboard::paste_item(move |item| {
                let _ = tx.send(item.and_then(|i| i.text()));
            });
            if rx.recv_timeout(WAIT).expect("the clipboard answers").as_deref() == Some("http://mirror.example.org/") {
                break;
            }
            assert!(std::time::Instant::now() < until, "Copy Link copied nothing of the address");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(every_window().iter().any(alert), "Copy Link closed the alert");
        window.close();
    }
}

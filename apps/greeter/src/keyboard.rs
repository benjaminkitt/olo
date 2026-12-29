//! The keyboard layout the password is typed on: the computer's own, named
//! under the panel, or a choice of them where it has several.

use std::time::{Duration, Instant};

use olo_kit::{SharedString, widgets::NONE_CHOSEN, words};
use olo_protocol::{Client, ClientError, ComputerLayout, KeyboardLayouts, Reply, Request};
use olo_system::xkb_registry;
use serde::{Deserialize, Serialize};

/// How long app_server has to answer. The field takes nothing while it
/// changes the layout, for this long at the most.
const PATIENCE: Duration = Duration::from_secs(5);

/// How long after it was asked it is asked again, where it went instead.
const AGAIN: Duration = Duration::from_secs(1);

/// A layout as xkb names it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Layout {
    layout: String,
    #[serde(default)]
    variant: String,
}

/// What names a layout.
type Name = Box<dyn Fn(&Layout) -> String + Send>;

/// The layouts there are to type with. Until app_server has said: none.
///
/// app_server is told of a change by a thread ([`Change::make`]) and says
/// which layout is in use after it. That is the one shown, so a change that
/// failed can be made again.
#[derive(Default)]
pub struct Keyboard {
    layouts: Vec<Layout>,
    /// What each is called.
    names: Vec<SharedString>,
    name: Option<Name>,
    in_use: usize,
    /// app_server didn't say what the change to this one came to: any may be
    /// in use.
    unknown: Option<usize>,
    /// It is as anybody would expect: English (US), and nothing else asked
    /// for.
    expected: bool,
    /// app_server is being told of a change to this one.
    changing: Option<usize>,
    /// Chosen meanwhile.
    next: Option<usize>,
    /// A password is being typed or checked.
    typing: bool,
    /// The last login's layout, until it is in use again. It comes while
    /// nothing is typed: a password goes on as it began.
    again: Option<usize>,
}

/// A layout for app_server to type with.
#[derive(Debug, Clone, PartialEq)]
pub struct Change {
    to: Layout,
    /// It is the last login's, which nobody chose now.
    pub again: bool,
}

/// What a [`Change`] came to.
#[derive(Debug, Clone, PartialEq)]
pub enum Came {
    /// app_server types with this now.
    To(Layout),
    /// It was never asked: a password had been begun.
    Waits,
    /// It was never asked: it doesn't answer, or the panel has gone.
    Unasked,
    /// It was asked, and didn't say.
    Unknown,
}

/// Ask app_server which there are, and what each is called. Blocks: it
/// waits for the answer, and reads xkb's names. An answer that doesn't come
/// is asked for again, also of an app_server that was started again and may
/// have said half of it.
pub fn read() -> Option<Keyboard> {
    let ask = || Client::connect_until(Instant::now() + PATIENCE)?.request(&Request::KeyboardLayouts);
    let cut_off = |e: &ClientError| match e {
        ClientError::Io(_) | ClientError::Closed => true,
        ClientError::Json(e) => e.is_eof(),
        _ => false,
    };
    let told = loop {
        let asked = Instant::now();
        match ask() {
            Ok(Reply::KeyboardLayouts(told)) => break told,
            Err(e) if cut_off(&e) => std::thread::sleep(AGAIN.saturating_sub(asked.elapsed())),
            _ => return None,
        }
    };
    let names = xkb_registry::entries(&xkb_registry::Places::here(), words::current().locale, words::tr("English (US)"));
    Some(Keyboard::of(&told, Box::new(move |l| xkb_registry::called(&names, &l.layout, &l.variant))))
}

impl Change {
    /// Have app_server type with it, and ask which layout is in use then.
    /// `may` is asked right before, until when it is given: it has the field
    /// take nothing, and says whether the layout may change (None: nobody
    /// knows). Blocks, and from then for [`PATIENCE`] in all.
    pub fn make(self, may: impl FnOnce(Instant) -> Option<bool>) -> Came {
        let Some((mut app_server, change)) = self.ready() else { return Came::Unasked };
        let until = Instant::now() + PATIENCE;
        match may(until) {
            Some(true) => {}
            Some(false) => return Came::Waits,
            None => return Came::Unasked,
        }
        app_server.set_deadline(until);
        // (It may refuse the change, and says what is in use then too.)
        match app_server.request(&change) {
            Ok(_) | Err(ClientError::Server(_)) => {}
            Err(_) => return Came::Unknown,
        }
        match app_server.request(&Request::KeyboardLayouts) {
            Ok(Reply::KeyboardLayouts(told)) => Came::To(told.in_use.into()),
            _ => Came::Unknown,
        }
    }

    /// What to ask app_server for, and the connection to ask on.
    fn ready(self) -> Option<(Client, Request)> {
        let mut app_server = Client::connect_until(Instant::now() + PATIENCE).ok()?;
        let Reply::Settings { mut settings } = app_server.request(&Request::GetSettings).ok()? else { return None };
        let had = settings.keyboard.clone();
        let keyboard = &mut settings.keyboard;
        (keyboard.layout, keyboard.variant) = (self.to.layout, self.to.variant);
        keyboard.layout_from_computer = Some(false);
        // (One it was to have already, and couldn't load.)
        let change = if *keyboard == had { Request::LoadKeyboardLayout } else { Request::SetSettings { settings } };
        Some((app_server, change))
    }
}

impl From<(String, String)> for Layout {
    fn from((layout, variant): (String, String)) -> Layout {
        Layout { layout, variant }
    }
}

impl Keyboard {
    /// The computer's layouts, on the one in use, which is among them
    /// whatever the computer says. With none that types A to Z, English (US)
    /// comes first: a password needs Latin letters.
    pub fn of(told: &KeyboardLayouts, name: Name) -> Keyboard {
        let of = |l: &ComputerLayout| Layout { layout: l.layout.clone(), variant: l.variant.clone() };
        let ours = Layout { layout: "us".into(), variant: String::new() };
        let mut layouts: Vec<Layout> = told.login.iter().filter(|l| l.loads).map(of).collect();
        let followed = ComputerLayout::followed(&told.login).map_or_else(|| ours.clone(), of);
        if !layouts.contains(&followed) {
            layouts.insert(0, followed);
        }
        let mut keyboard = Keyboard { names: layouts.iter().map(|l| name(l).into()).collect(), layouts, name: Some(name), ..Default::default() };
        keyboard.in_use = keyboard.row_of(told.in_use.clone().into());
        // (One that doesn't load is a reason to say which this is instead.)
        keyboard.expected = keyboard.layouts == [ours] && told.login.iter().all(|l| l.loads);
        keyboard
    }

    /// Where `layout` is among them: after the others if it wasn't there.
    fn row_of(&mut self, layout: Layout) -> usize {
        self.layouts.iter().position(|l| *l == layout).unwrap_or_else(|| {
            self.names.extend(self.name.as_ref().map(|name| name(&layout).into()));
            self.layouts.push(layout);
            self.layouts.len() - 1
        })
    }

    // Each of these says which change to `make` now, if any.

    /// They have been `read`, and `last` is the one of the last login.
    pub fn arrived(&mut self, read: Keyboard, last: Option<&Layout>) -> Option<Change> {
        let again = read.layouts.iter().position(|l| Some(l) == last);
        *self = Keyboard { typing: self.typing, again, ..read };
        self.last_again()
    }

    /// The person chose the `i`th.
    pub fn choose(&mut self, i: usize) -> Option<Change> {
        self.again = None;
        if self.changing.is_some() {
            self.next = Some(i);
            return None;
        }
        self.change_to(i, false)
    }

    fn change_to(&mut self, i: usize, again: bool) -> Option<Change> {
        let to = self.layouts.get(i).filter(|_| i != self.in_use || self.unknown.is_some())?.clone();
        self.changing = Some(i);
        Some(Change { to, again })
    }

    /// What the change made last came to.
    pub fn changed(&mut self, came: Came) -> Option<Change> {
        let asked = self.changing.take();
        let waits = came == Came::Waits;
        match came {
            Came::To(layout) => (self.in_use, self.unknown, self.again) = (self.row_of(layout), None, None),
            Came::Waits => {}
            Came::Unasked if self.unknown.is_none() => {}
            // (The last login's isn't tried again by itself: the field would
            // be held each time it is empty.)
            Came::Unasked | Came::Unknown => (self.unknown, self.again) = (asked, None),
        }
        match self.next.take() {
            Some(i) => self.choose(i),
            None if waits => self.last_again(),
            None => None,
        }
    }

    /// Whether there is a password in the field, or sent and not answered.
    pub fn typing(&mut self, typing: bool) -> Option<Change> {
        self.typing = typing;
        self.last_again()
    }

    fn last_again(&mut self) -> Option<Change> {
        self.again.filter(|_| !self.typing && self.changing.is_none()).and_then(|i| self.change_to(i, true))
    }

    /// The one to come back to at the next login, where there is a choice:
    /// the last one asked for, or the one in use.
    pub fn choice(&self) -> Option<&Layout> {
        let asked = self.next.or(self.changing).or(self.unknown).or(self.again);
        self.layouts.get(asked.unwrap_or(self.in_use)).filter(|_| self.layouts.len() > 1)
    }

    /// The names to show and which is in use ([`NONE_CHOSEN`]: nobody
    /// knows). No names for a keyboard that is as expected, until a password
    /// was `refused` (it may be why).
    pub fn shown(&self, refused: bool) -> (Vec<SharedString>, usize) {
        let in_use = if self.unknown.is_some() { NONE_CHOSEN } else { self.in_use };
        if self.expected && !refused { Default::default() } else { (self.names.clone(), in_use) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keyboard(login: &[(&str, bool, bool)], in_use: &str) -> Keyboard {
        let login = login.iter().map(|(layout, loads, latin)| ComputerLayout { layout: layout.to_string(), variant: String::new(), loads: *loads, latin: *latin }).collect();
        Keyboard::of(&KeyboardLayouts { login, in_use: (in_use.into(), String::new()), ..Default::default() }, Box::new(|l| l.layout.clone()))
    }

    fn layout(layout: &str) -> Layout {
        Layout { layout: layout.into(), variant: String::new() }
    }

    fn chosen(to: &str) -> Option<Change> {
        Some(Change { to: layout(to), again: false })
    }

    fn row(keyboard: &Keyboard, refused: bool) -> (String, usize) {
        let (names, chosen) = keyboard.shown(refused);
        (names.join(" "), chosen)
    }

    /// The row says nothing of a plain US keyboard until a password is
    /// refused, always offers one that types Latin letters, and says so
    /// when the computer's own didn't load, or isn't the one in use.
    #[test]
    fn the_row_shows_what_the_password_is_typed_on() {
        let us = keyboard(&[("us", true, true)], "us");
        assert_eq!((row(&us, false), row(&us, true)), (("".into(), 0), ("us".into(), 0)));
        assert_eq!(row(&keyboard(&[], "us"), true), ("us".into(), 0));
        assert_eq!(row(&keyboard(&[("de", true, true)], "de"), false), ("de".into(), 0));
        assert_eq!(row(&keyboard(&[("ru", true, false), ("de", true, true)], "de"), false), ("ru de".into(), 1));
        assert_eq!(row(&keyboard(&[("ru", true, false)], "us"), false), ("us ru".into(), 0));
        assert_eq!(row(&keyboard(&[("xx", false, false)], "us"), false), ("us".into(), 0));
        // The computer lists German no more, and it is typed with still.
        let mut german = keyboard(&[("us", true, true)], "de");
        assert_eq!(row(&german, false), ("us de".into(), 1));
        assert_eq!(german.choose(0), chosen("us"));
        assert_eq!(german.changed(Came::To(layout("us"))), None);
        assert_eq!(row(&german, false), ("us de".into(), 0));
    }

    /// A change app_server didn't make leaves the menu on the layout the
    /// password is typed on, and can be made again. After one it said
    /// nothing of, no layout is shown as the one in use, any can be chosen,
    /// and the next login comes back to the one asked for.
    #[test]
    fn the_menu_shows_the_layout_in_use() {
        let mut keys = keyboard(&[("de", true, true), ("fr", true, true), ("es", true, true)], "de");
        assert_eq!(keys.choose(0), None);
        for app_server in [Came::Unasked, Came::To(layout("de"))] {
            assert_eq!(keys.choose(1), chosen("fr"));
            assert_eq!((keys.shown(false).1, keys.choice()), (0, Some(&layout("fr"))), "before it is known");
            assert_eq!(keys.changed(app_server), None);
            assert_eq!((keys.shown(false).1, keys.choice()), (0, Some(&layout("de"))), "it failed");
        }
        // Another chosen before the answer is next.
        assert_eq!(keys.choose(1), chosen("fr"));
        assert_eq!(keys.choose(2), None);
        assert_eq!(keys.changed(Came::To(layout("fr"))), chosen("es"));
        assert_eq!(keys.changed(Came::Unknown), None);
        assert_eq!((keys.shown(false).1, keys.choice()), (NONE_CHOSEN, Some(&layout("es"))));
        assert_eq!(keys.choose(0), chosen("de"));
        assert_eq!(keys.changed(Came::Unasked), None);
        assert_eq!((keys.shown(false).1, keys.choice()), (NONE_CHOSEN, Some(&layout("de"))), "Spanish may be in use still");
        assert_eq!(keys.choose(1), chosen("fr"), "it was in use before");
        assert_eq!(keys.changed(Came::To(layout("fr"))), None);
        assert_eq!((keys.shown(false).1, keys.choice().cloned()), (1, Some(layout("fr"))));
    }

    /// The last login's layout comes back by itself, but never under a
    /// password that is being typed: that would be refused for its second
    /// half.
    #[test]
    fn the_last_logins_layout_waits_for_a_password_that_was_begun() {
        let again = |to: &str| Some(Change { to: layout(to), again: true });
        let read = || keyboard(&[("de", true, true), ("fr", true, true)], "de");
        let last = layout("fr");
        assert_eq!(Keyboard::default().arrived(read(), Some(&last)), again("fr"), "nothing typed");
        assert_eq!(Keyboard::default().arrived(read(), Some(&layout("es"))), None, "the computer has it no more");

        let mut keys = Keyboard::default();
        keys.typing(true);
        assert_eq!(keys.arrived(read(), Some(&last)), None);
        assert_eq!(keys.choice(), Some(&last), "signed in with that password: still the one to come back to");
        assert_eq!(keys.typing(false), again("fr"), "refused");
        // Begun again meanwhile, and refused again.
        assert_eq!(keys.typing(true), None);
        assert_eq!(keys.changed(Came::Waits), None);
        assert_eq!(keys.choice(), Some(&last));
        assert_eq!(keys.typing(false), again("fr"));
        assert_eq!(keys.changed(Came::To(last.clone())), None);
        assert_eq!((keys.typing(false), keys.shown(false).1), (None, 1));

        // app_server didn't say: it isn't tried each time the field is empty.
        let mut keys = Keyboard::default();
        assert_eq!(keys.arrived(read(), Some(&last)), again("fr"));
        assert_eq!(keys.changed(Came::Unknown), None);
        keys.typing(true);
        assert_eq!((keys.typing(false), keys.shown(false).1, keys.choice()), (None, NONE_CHOSEN, Some(&last)));

        // Their own choice since is the one.
        let mut keys = Keyboard::default();
        keys.typing(true);
        keys.arrived(read(), Some(&last));
        assert_eq!(keys.choose(0), None);
        assert_eq!(keys.typing(false), None);
    }

    /// An answer that is lost at the start is asked for again, of an
    /// app_server that hangs up, before it answers or in the middle of its
    /// answer, and of one that says nothing: the screen said nothing of its
    /// keyboard from then on. What a change came to is what app_server says
    /// is in use, after a refusal too. If it says nothing, nobody knows;
    /// where it was never told of the change, it types as before. It isn't
    /// told once the time the field is held for is over.
    #[test]
    fn app_server_says_which_layout_is_in_use() {
        use olo_kit::lint;
        use olo_protocol::SOCKET_ENV;
        use std::{
            io::{BufRead, BufReader, Write},
            os::unix::net::UnixListener,
            sync::mpsc,
        };

        let home = crate::test_dir::with_limit("greeter-keys-", 107 - "/app_server.sock".len());
        let ran = lint::own_program_with("keyboard::tests::app_server_says_which_layout_is_in_use", |command| {
            command.env(SOCKET_ENV, home.path().join("app_server.sock")).env("HOME", home.path());
        });
        if ran.is_some() {
            return;
        }
        let french = || Change { to: layout("fr"), again: true };
        assert_eq!(french().make(|_| panic!("it isn't told")), Came::Unasked, "no app_server");

        // What a stand-in for it answers on each connection, before it hangs
        // up. (It drops the first, says half of it on the second, and keeps
        // the third and says nothing.)
        let listener = UnixListener::bind(std::env::var_os(SOCKET_ENV).unwrap()).unwrap();
        let german = || Reply::KeyboardLayouts(KeyboardLayouts { in_use: ("de".into(), String::new()), ..Default::default() });
        let settings = || Reply::Settings { settings: Default::default() };
        let refused = || Reply::Error { message: "no".into() };
        let changed = || vec![settings(), Reply::Ok, german()];
        let scripts = [vec![german()], vec![], vec![settings()], vec![settings()], changed(), vec![settings(), refused(), german()], vec![settings(), Reply::Ok], changed()];
        let (heard, hears) = mpsc::channel();
        std::thread::spawn(move || {
            drop(listener.accept().unwrap());
            // (With the question unread, it would be an error of the socket's.)
            let (stream, _) = listener.accept().unwrap();
            BufReader::new(&stream).lines().next();
            let answer = serde_json::to_string(&german()).unwrap();
            (&stream).write_all(&answer.as_bytes()[..answer.len() / 2]).unwrap();
            drop(stream);
            let _silent = listener.accept().unwrap();
            for script in scripts {
                let (stream, _) = listener.accept().unwrap();
                let mut requests = BufReader::new(&stream).lines();
                for reply in script {
                    let Some(Ok(request)) = requests.next() else { break };
                    heard.send(serde_json::from_str::<Request>(&request).unwrap()).unwrap();
                    writeln!(&stream, "{}", serde_json::to_string(&reply).unwrap()).unwrap();
                }
                // (Whatever is asked next.)
                requests.next();
            }
        });
        assert_eq!(read().unwrap().choice(), Some(&layout("de")), "asked again");
        assert_eq!(french().make(|_| panic!("it isn't told")), Came::Unasked, "no answer to what it has");
        assert_eq!(french().make(|_| None), Came::Unasked, "no panel");
        assert_eq!(french().make(|_| Some(false)), Came::Waits);
        // (The panel took all the time there is.)
        let late = |until: Instant| {
            std::thread::sleep(until.saturating_duration_since(Instant::now()));
            Some(true)
        };
        assert_eq!(french().make(late), Came::Unknown);
        let came: Vec<_> = (0..3).map(|_| french().make(|_| Some(true))).collect();
        assert_eq!(came, [Came::To(layout("de")), Came::Unknown, Came::To(layout("de"))]);
        let told = hears.iter().filter(|r| matches!(r, Request::SetSettings { .. })).count();
        assert_eq!(told, 3);
    }
}

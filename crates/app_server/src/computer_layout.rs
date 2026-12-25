//! The computer's own keyboard layout: the one set outside Olo
//! ([`host_keyboard`](olo_system::host_keyboard)), which a first start of
//! the desktop and the login screen type with.
//!
//! The first of its layouts that types A to Z is the one Olo goes by. Olo
//! can't switch between two yet, and with Russian alone nobody could type a
//! password in Latin letters. With none like it the keyboard is a US one.
//!
//! Someone who used Olo before it read these has had `us` from Olo without
//! a word about it. They keep it, and where the computer's keyboard types
//! something else a notice offers that one, once.

use std::{path::Path, rc::Rc, sync::mpsc};

use olo_kit_base::{
    notify::{self, Note, NoteEvent, NoteId, Notifier},
    tr, words,
};
use olo_protocol::{ComputerLayout, KeyboardLayouts, KeyboardSettings, Reply, Settings, letters::Letters, shortcuts::CommandShortcut};
use olo_system::{
    host_keyboard::{Layout, Places, sources},
    xkb_registry,
};
use smithay::reexports::calloop::channel::{self, Event};
use tracing::{info, warn};

use crate::{
    desktop::{greeter_session, load_commands, save_settings, tidy_settings_soon, xkb_config},
    letters::build,
    state::{AnvilState, Backend},
};

/// How many times the loop has taken in what a thread or the notice said of
/// the computer's layout (for tests: where it changes nothing, nothing else
/// tells that it came).
#[cfg(test)]
pub(crate) static TAKEN_IN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Where the computer's layouts are read from: the login screen's (nobody
/// has signed in there), or the person's too. Only in a `session`: a test's
/// desktop and an Agent Screen keep `us`, but for a test's own tree
/// (`OLO_KEYBOARD_ROOT`).
fn places(login: bool, session: bool) -> Option<Places> {
    match std::env::var_os("OLO_KEYBOARD_ROOT").filter(|root| !root.is_empty()) {
        Some(root) => Some(Places::under(Path::new(&root), !login)),
        None if !session => None,
        None if login => Some(Places::computer()),
        None => Some(Places::person()),
    }
}

/// `layout` with what xkb makes of it. None for a console keymap's name
/// that is no layout of xkb's.
fn known(Layout { layout, variant, guess }: Layout) -> Option<ComputerLayout> {
    let keyboard = KeyboardSettings { layout, variant, ..Default::default() };
    let typed = build(&xkb_config(&keyboard));
    let (loads, latin) = (typed.is_some(), typed.is_some_and(|t| olo_protocol::letters::is_latin(&t)));
    (loads || !guess).then_some(ComputerLayout { layout: keyboard.layout, variant: keyboard.variant, loads, latin })
}

/// The computer's layouts, as far as the first place that has one Olo can
/// go by.
fn listed(places: &Places) -> Vec<ComputerLayout> {
    let mut found: Vec<ComputerLayout> = Vec::new();
    for layouts in sources(places) {
        for layout in layouts.into_iter().filter_map(known) {
            if !found.contains(&layout) {
                found.push(layout);
            }
        }
        if ComputerLayout::followed(&found).is_some() {
            break;
        }
    }
    found
}

/// The one Olo goes by. (The rest aren't looked at.)
fn followed(places: &Places) -> Option<ComputerLayout> {
    sources(places).into_iter().flatten().filter_map(known).find(|l| l.latin)
}

/// The computer's layout in `keyboard`, where it goes by it. The login
/// screen always does, whatever its settings hold, so a change there is
/// seen the next time it shows.
pub(crate) fn follow(keyboard: &mut KeyboardSettings, session: bool) {
    let login = greeter_session();
    if !login && !keyboard.layout_from_computer() {
        return;
    }
    let Some(places) = places(login, session) else { return };
    let ours = KeyboardSettings::default();
    (keyboard.layout, keyboard.variant) = followed(&places).map_or((ours.layout, ours.variant), |l| (l.layout, l.variant));
    info!(layout = keyboard.layout, variant = keyboard.variant, "the computer's keyboard layout");
}

/// `layout_from_computer` in `new`, a client's, from what's `old`. A client
/// from before it leaves it out. Any client may send a layout of its own
/// with the rest as it was read: that is a choice, unless it is the
/// computer's own. Asked for anew, the layout is the computer's as it is
/// now. Either is for a thread to find out: whether to ask one
/// ([`AnvilState::ask_the_computer`]).
///
/// The same layout as before changes nothing, though the computer's is
/// another by now: whoever sent it changed something else.
fn settle_choice(new: &mut KeyboardSettings, old: &KeyboardSettings) -> bool {
    if new.same_layout(old) {
        if new.layout_from_computer != Some(false) && (new.layout_from_computer.is_none() || old.layout_from_computer()) {
            new.layout_from_computer = old.layout_from_computer;
            return false;
        }
        return new.layout_from_computer();
    }
    *new.layout_from_computer.get_or_insert(false)
}

/// How shortcuts name the keys of `keyboard`'s layout. None where xkb can't
/// load it.
pub(crate) fn letters(keyboard: &KeyboardSettings) -> Option<Letters> {
    build(&xkb_config(keyboard)).map(Letters::of)
}

/// Settings from a release that knew nothing of the computer's layout
/// ([`KeyboardSettings::from_before_letters`]), and the command shortcuts.
/// Of someone on `us`, [`AnvilState::offer_computer_layout`] looks at the
/// rest.
///
/// An older release still kept those in the settings file (`raw`: its
/// `keyboard`). A thread does the same to that file ([`tidy_settings_soon`]):
/// a backup may be restored since it was read.
pub(crate) fn upgrade(settings: &mut Settings, raw: &str) -> Vec<CommandShortcut> {
    let from_before = settings.keyboard.from_before_letters(letters);
    let commands = load_commands(&settings.keyboard, raw, letters);
    tidy_settings_soon(from_before);
    commands
}

/// The layout, the variant, and whether they are the computer's.
pub(crate) type Choice = (String, String, bool);

pub(crate) fn choice(keyboard: &KeyboardSettings) -> Choice {
    (keyboard.layout.clone(), keyboard.variant.clone(), keyboard.layout_from_computer())
}

/// The computer's layout, offered in a notice for as long as nobody has
/// chosen one since.
pub struct ComputerOffer {
    theirs: ComputerLayout,
    /// What the person had, and has while this stands.
    had: Choice,
    /// The notice, once it is known to have been shown.
    notice: Option<(Notifier, NoteId)>,
}

impl std::fmt::Debug for ComputerOffer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ComputerOffer").field("theirs", &self.theirs).field("had", &self.had).finish_non_exhaustive()
    }
}

/// What came of offering the computer's layout.
enum Offer {
    /// The computer's keyboard types what Olo's does.
    Same,
    /// It has this one. Is there still something to offer?
    Another(ComputerLayout, mpsc::Sender<()>),
    Shown(Notifier, NoteId),
    /// The person's answer.
    Use,
    /// The notice was clicked.
    Open,
    Gone,
}

/// The computer's layout and what it is called, where it types something
/// other than Olo's `us`.
fn another(places: &Places, locale: &str) -> Option<(ComputerLayout, String)> {
    let theirs = followed(places)?;
    let types = |l: &ComputerLayout| build(&xkb_config(&KeyboardSettings { layout: l.layout.clone(), variant: l.variant.clone(), ..Default::default() }));
    let ours = KeyboardSettings::default();
    if types(&theirs) == build(&xkb_config(&ours)) {
        return None;
    }
    let names = xkb_registry::entries(&xkb_registry::Places::here(), locale, words::tr("English (US)"));
    let name = xkb_registry::called(&names, &theirs.layout, &theirs.variant);
    Some((theirs, name))
}

fn on_a_thread(name: &str, work: impl FnOnce() + Send + 'static) {
    if let Err(e) = std::thread::Builder::new().name(name.into()).spawn(work) {
        warn!("no thread for {name}: {e}");
    }
}

impl<B: Backend + 'static> AnvilState<B> {
    /// The person's own keyboard settings, in Rescue too.
    fn own_keyboard(&self) -> &KeyboardSettings {
        &self.rescue.as_ref().map_or(&self.settings, |r| &r.real).keyboard
    }

    /// A client's `settings`, with whose layout theirs is settled as far as
    /// it can be here.
    pub(crate) fn put_choice(&mut self, mut settings: Settings) {
        let own = self.own_keyboard();
        let followed = own.layout_from_computer();
        let asks = settle_choice(&mut settings.keyboard, own);
        let places = if asks { places(greeter_session(), B::IS_SESSION) } else { None };
        if asks && places.is_none() && followed {
            settings.keyboard.layout_from_computer = Some(false);
        }
        self.put_settings(settings);
        if let Some(places) = places {
            self.ask_the_computer(places, followed);
        }
    }

    /// `Request::LoadKeyboardLayout`: the layout there is was chosen again.
    /// (So nothing comes of what was asked before.)
    pub(crate) fn load_layout(&mut self) {
        self.layout_choice += 1;
        if self.own_keyboard().layout_from_computer()
            && let Some(places) = places(greeter_session(), B::IS_SESSION)
        {
            self.ask_the_computer(places, false);
        }
        if self.layout_refused.take().is_some() {
            self.apply_input_settings();
            // (Shortcuts may have waited for it.)
            save_settings(self.rescue.as_ref().map_or(&self.settings, |r| &r.real));
        }
        self.ipc.broadcast(olo_protocol::Event::SettingsChanged { settings: self.told_settings() });
    }

    /// The settings say their layout is the computer's: have a thread find
    /// out. Where they `followed` it before, a layout that isn't its is the
    /// person's own choice; else Olo takes the computer's.
    fn ask_the_computer(&mut self, places: Places, followed: bool) {
        self.computers_layout(places, move |state, theirs| {
            let mut settings = state.told_settings();
            let keyboard = &mut settings.keyboard;
            let theirs = theirs.map(|l| (l.layout, l.variant));
            if theirs.as_ref().is_some_and(|(layout, variant)| (layout, variant) == (&keyboard.layout, &keyboard.variant)) {
                return;
            }
            if followed {
                keyboard.layout_from_computer = Some(false);
            } else {
                let ours = KeyboardSettings::default();
                (keyboard.layout, keyboard.variant) = theirs.unwrap_or((ours.layout, ours.variant));
            }
            state.put_settings(settings);
        });
    }

    /// `then`, on the loop, with the computer's layout once a thread has
    /// read it at `places`, for whoever has chosen a layout now. Nothing
    /// comes of it, or of what was asked before, once they choose again.
    fn computers_layout(&mut self, places: Places, then: impl FnOnce(&mut Self, Option<ComputerLayout>) + 'static) {
        self.layout_choice += 1;
        let choice = self.layout_choice;
        let (tx, rx) = channel::channel();
        let mut then = Some(then);
        let _ = self.handle.insert_source(rx, move |event, _, state| {
            if let Event::Msg(theirs) = event
                && let Some(then) = then.take()
            {
                if state.layout_choice == choice {
                    then(state, theirs);
                }
                #[cfg(test)]
                TAKEN_IN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        });
        on_a_thread("computer-layout", move || {
            let _ = tx.send(followed(&places));
        });
    }

    /// Offer someone who has Olo's `us` from before it read the computer's
    /// layout that one, in a notice, where it types something else. Nothing
    /// changes by itself, and once it has been shown it isn't again. The
    /// reading, and the wait for the notifications service (which starts
    /// after app_server), are a thread's.
    pub(crate) fn offer_computer_layout(&mut self) {
        if self.settings.keyboard.layout_from_computer.is_some() || greeter_session() || crate::rescue::active() {
            return;
        }
        let Some(places) = places(false, B::IS_SESSION) else { return };
        let (tx, rx) = channel::channel();
        let had = choice(&self.settings.keyboard);
        let _ = self.handle.insert_source(rx, move |event, _, state| {
            let Event::Msg(offer) = event else { return };
            match offer {
                Offer::Same => state.offered(),
                Offer::Another(theirs, stands) => {
                    let own = state.own_keyboard();
                    if own.layout_from_computer.is_none() && choice(own) == had {
                        state.computer_offer = Some(ComputerOffer { theirs, had: had.clone(), notice: None });
                        let _ = stands.send(());
                    }
                }
                Offer::Shown(notes, id) => {
                    // (Answered, or another layout chosen, meanwhile.)
                    match &mut state.computer_offer {
                        Some(offer) => offer.notice = Some((notes, id)),
                        None => notes.close(id),
                    }
                    state.offered();
                }
                Offer::Use => state.take_offer(),
                Offer::Open => state.spawn_program("olo-preferences", &["keyboard"]),
                Offer::Gone => state.computer_offer = None,
            }
            #[cfg(test)]
            TAKEN_IN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        });
        let locale = words::current().locale;
        on_a_thread("computer-layout", move || {
            let Some((layout, name)) = another(&places, locale) else {
                let _ = tx.send(Offer::Same);
                return;
            };
            if !notify::service_comes() {
                return;
            }
            let (stands, still) = mpsc::channel();
            if tx.send(Offer::Another(layout, stands)).is_err() || still.recv().is_err() {
                return;
            }
            let answers = tx.clone();
            let notes = Notifier::with_events("Preferences", "olo-preferences", move |event| {
                let _ = answers.send(match event {
                    NoteEvent::Action { key, .. } if key == "use" => Offer::Use,
                    NoteEvent::Action { key, .. } if key == "default" => Offer::Open,
                    NoteEvent::Closed { .. } => Offer::Gone,
                    _ => return,
                });
            });
            let note = Note::new(tr!("This computer’s keyboard is {}", name))
                .body(tr!("Olo is set to English (US)."))
                .action("default", words::tr("Show"))
                .shows(["keyboard"])
                .action("keep", tr!("Keep English (US)"))
                .action("use", tr!("Use {}", name))
                .answers();
            let id = notes.show(None, note);
            if notes.sync(std::time::Duration::from_secs(30)) {
                let _ = tx.send(Offer::Shown(notes, id));
            }
        });
    }

    /// The person said yes to the layout they were offered. It is the
    /// computer's where the computer still has it, and otherwise the one
    /// they chose by its name.
    fn take_offer(&mut self) {
        let Some(offer) = self.computer_offer.take() else { return };
        let Some(places) = places(false, B::IS_SESSION) else { return };
        self.computers_layout(places, move |state, now| {
            let mut settings = state.told_settings();
            let keyboard = &mut settings.keyboard;
            keyboard.layout_from_computer = Some(now.as_ref() == Some(&offer.theirs));
            (keyboard.layout, keyboard.variant) = (offer.theirs.layout, offer.theirs.variant);
            state.put_settings(settings);
        });
    }

    /// The person has been told of the computer's layout, or needn't be.
    fn offered(&mut self) {
        let settings = self.rescue.as_mut().map_or(&mut self.settings, |r| &mut r.real);
        settings.keyboard.layout_from_computer.get_or_insert(false);
        self.settings_changed();
    }

    /// The settings are others: the offer goes, and its notice, where the
    /// layout has been chosen some other way.
    pub(crate) fn check_offer(&mut self) {
        if self.computer_offer.as_ref().is_some_and(|offer| offer.had != choice(self.own_keyboard()))
            && let Some(ComputerOffer { notice: Some((notes, id)), .. }) = self.computer_offer.take()
        {
            notes.close(id);
        }
    }

    /// Answer `Request::KeyboardLayouts` on `conn`, once a thread has read
    /// the computer's files and tried what they name. Whoever asks meanwhile
    /// has the same answer: on a disk that hangs, someone who gives up and
    /// asks again would leave one more thread waiting each time.
    pub(crate) fn tell_keyboard_layouts(&mut self, conn: Rc<crate::ipc::Conn>) {
        if let Some(asked) = &mut self.ipc.layouts_asked {
            asked.retain(|conn| conn.still_waiting());
            asked.push(conn);
            return;
        }
        let (tx, rx) = channel::channel::<KeyboardLayouts>();
        // (The thread sends once and then hangs up.)
        let mut reading = true;
        let answers = self.handle.insert_source(rx, move |event, _, state| {
            if !std::mem::take(&mut reading) {
                return;
            }
            let read = if let Event::Msg(read) = event { read } else { Default::default() };
            let keyboard = &state.settings.keyboard;
            let [layout, variant, _] = state.layout_in_use.clone();
            let told = Reply::KeyboardLayouts(KeyboardLayouts { set: (keyboard.layout.clone(), keyboard.variant.clone()), in_use: (layout, variant), ..read });
            for conn in state.ipc.layouts_asked.take().into_iter().flatten() {
                conn.send(&told);
            }
        });
        if let Err(e) = answers {
            warn!("could not listen for the computer's keyboard layouts: {e}");
            return;
        }
        self.ipc.layouts_asked = Some(vec![conn]);
        on_a_thread("keyboard-layouts", move || {
            let read = |login| places(login, B::IS_SESSION).map(|p| listed(&p)).unwrap_or_default();
            let _ = tx.send(KeyboardLayouts { computer: read(greeter_session()), login: read(true), ..Default::default() });
        });
    }
}

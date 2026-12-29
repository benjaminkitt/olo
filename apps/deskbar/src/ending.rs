//! Log Out, Restart and Shut Down in Deskbar. app_server asks every
//! program first (`Request::EndSession`) and tells Deskbar how it goes
//! (`Event::SessionEnding`): the notice shows which program it waits
//! for, with its Cancel, from the first program that asks the person
//! something. Once every program agrees to a restart or a shut down,
//! Deskbar asks the system for it, and only on the seat's own session.

use olo_kit::notify::{Note, NoteEvent, NoteId, Notifier};
use olo_protocol::{Client, ClientError, Request, SessionEndState, SessionEndWhy, SessionEnding, Waiting};

/// A test desktop's Deskbar that offers Restart and Shut Down
/// (`OLO_DESKBAR_POWER_DRY_RUN=1`, for pictures and tests): every program
/// is asked as usual, and once all agree Deskbar says what it would do
/// and asks the system for nothing.
pub(crate) fn dry_run() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("OLO_DESKBAR_POWER_DRY_RUN").is_some_and(|v| v == "1"))
}

/// Asks app_server to end the session for `why`, off the UI thread. An
/// app_server from before the request runs `older`: what Deskbar did
/// then.
pub(crate) fn ask(why: SessionEndWhy, older: impl FnOnce() + Send + 'static) {
    let dry_run = dry_run();
    let spawned = std::thread::Builder::new().name("deskbar-end-session".into()).spawn(move || {
        let Ok(mut c) = Client::connect() else { return };
        match c.request(&Request::EndSession { why, dry_run }) {
            Ok(_) => {}
            Err(ClientError::Server(message)) if message.starts_with("bad request") => older(),
            Err(e) => tracing::warn!("ending the session ({why:?}): {e}"),
        }
    });
    if let Err(e) = spawned {
        tracing::warn!("ending the session ({why:?}): {e}");
    }
}

/// A request to app_server, off the UI thread.
pub(crate) fn tell_server(req: Request) {
    std::thread::spawn(move || {
        if let Ok(mut c) = Client::connect()
            && let Err(e) = c.request(&req)
        {
            tracing::warn!("{req:?}: {e}");
        }
    });
}

/// Without a window, app_server reports the executable name instead
/// of an app id. The notice and its Quit button use the same name.
fn program_name(id: &str, name: &mut impl FnMut(&str) -> String) -> String {
    let label = id.strip_prefix("olo-").and_then(olo_xdg::apps::our_app).map_or_else(|| name(id), |(label, _)| label.to_owned());
    if label.trim().is_empty() { olo_kit::words::tr("An app").to_owned() } else { olo_kit::style::one_line(&label).into_owned() }
}

/// A restart or a shut down every program agreed to, asked of the system
/// once for its act. app_server tells `Agreed` again for the same act (a
/// second Restart chosen meanwhile, Deskbar's events followed again):
/// the system isn't asked twice, and the act isn't cancelled while the
/// system answers. Its answer ends that act, by its serial.
#[derive(Default)]
pub(crate) struct PowerAct {
    /// The act whose restart or shut down the system is being asked for.
    asking: Option<u32>,
    /// The act the system has answered, told `Agreed` again until
    /// app_server has its cancel: not asked for again, its cancel sent
    /// again instead.
    answered: Option<u32>,
}

impl PowerAct {
    /// app_server told Deskbar how act `act` goes: an act the system
    /// answered is forgotten once app_server tells anything else of it
    /// or tells of another act (app_server, started again, numbers its
    /// acts from 1 again).
    pub(crate) fn told(&mut self, act: &SessionEnding) {
        let agreed_again = matches!(act.state, SessionEndState::Agreed { .. });
        if self.answered.is_some_and(|serial| serial != act.serial || !agreed_again) {
            self.answered = None;
        }
    }

    /// Act `serial` agreed. `ask` asks the system (false: it is busy with
    /// another request), None where nothing is asked (a dry run, a
    /// desktop not the seat's); `server` takes a request to app_server.
    /// Told again once the system has answered, the cancel goes again:
    /// the one before may never have reached app_server.
    pub(crate) fn agreed(&mut self, serial: u32, ask: Option<impl FnOnce() -> bool>, server: impl FnOnce(Request)) {
        if self.asking == Some(serial) {
            return;
        }
        if self.answered == Some(serial) {
            return server(Request::CancelEndSession { serial });
        }
        if let Some(ask) = ask.filter(|_| self.asking.is_none())
            && ask()
        {
            self.asking = Some(serial);
        } else {
            server(Request::CancelEndSession { serial });
        }
    }

    /// The system answered: the act it was asked for ends (refused, every
    /// program carries on).
    pub(crate) fn answered(&mut self, server: impl FnOnce(Request)) {
        if let Some(serial) = self.asking.take() {
            self.answered = Some(serial);
            server(Request::CancelEndSession { serial });
        }
    }
}

/// The notice's summary: what is under way.
fn summary(why: SessionEndWhy) -> &'static str {
    match why {
        SessionEndWhy::LogOut => olo_kit::tr!("Logging out…"),
        SessionEndWhy::Restart => olo_kit::tr!("Restarting…"),
        SessionEndWhy::ShutDown => olo_kit::tr!("Shutting down…"),
    }
}

/// The notice's Cancel.
fn cancel_label(why: SessionEndWhy) -> &'static str {
    match why {
        SessionEndWhy::LogOut => olo_kit::tr!("Cancel Log Out"),
        SessionEndWhy::Restart => olo_kit::tr!("Cancel Restart"),
        SessionEndWhy::ShutDown => olo_kit::tr!("Cancel Shut Down"),
    }
}

/// What the notice says once a program ended before it answered.
fn cancelled_summary(why: SessionEndWhy) -> &'static str {
    match why {
        SessionEndWhy::LogOut => olo_kit::tr!("Log out cancelled"),
        SessionEndWhy::Restart => olo_kit::tr!("Restart cancelled"),
        SessionEndWhy::ShutDown => olo_kit::tr!("Shut down cancelled"),
    }
}

/// The session's notice, while an act waits for a program. Its buttons'
/// keys name the act, and Quit's the turn too (`quit:SERIAL:TURN`,
/// `cancel:SERIAL`): a button pressed after its act or turn is over asks
/// app_server for that one, which ends nothing.
#[derive(Default)]
pub(crate) struct Notice {
    notes: Option<Notifier>,
    shown: Option<NoteId>,
}

impl Notice {
    fn notes(&mut self) -> &Notifier {
        self.notes.get_or_insert_with(|| {
            Notifier::with_events("Olo", "olo-deskbar", |event| {
                if let NoteEvent::Action { key, .. } = event {
                    super::tell(super::Msg::EndingNotice(key));
                }
            })
        })
    }

    /// Where the act is now: the notice shown, changed or taken down.
    /// `name` gives an app's name from its id.
    pub(crate) fn follow(&mut self, act: &SessionEnding, mut name: impl FnMut(&str) -> String) {
        match &act.state {
            SessionEndState::Asking { waiting: Some(waiting) } => {
                let note = Self::waiting_note(act.serial, act.why, waiting, name);
                let id = self.shown;
                self.shown = Some(self.notes().show(id, note));
            }
            // (Nothing asked yet: a log out with nothing unsaved shows
            // nothing.)
            SessionEndState::Asking { waiting: None } => {}
            SessionEndState::Cancelled { stopped: Some(app_id) } => {
                let note = Note::new(cancelled_summary(act.why)).body(olo_kit::tr!("{} stopped before it answered.", program_name(app_id, &mut name)));
                let id = self.shown.take();
                self.notes().show(id, note);
            }
            SessionEndState::Cancelled { stopped: None } | SessionEndState::Agreed { .. } | SessionEndState::Ended => self.close(),
        }
    }

    fn waiting_note(serial: u32, why: SessionEndWhy, waiting: &Waiting, mut name: impl FnMut(&str) -> String) -> Note {
        let app = program_name(&waiting.app_id, &mut name);
        let body = if waiting.unanswering {
            olo_kit::tr!("{} isn’t answering.", app)
        } else {
            match &waiting.next {
                Some(next) => olo_kit::tr!("Waiting for your answer in {0}. {1} is next.", app, program_name(next, &mut name)),
                None => olo_kit::tr!("Waiting for your answer in {}.", app),
            }
        };
        let mut note = Note::new(summary(why)).body(body).no_close().answers();
        note.silent = true;
        // (Its Quit before its Cancel, so Cancel stays where it was.)
        if waiting.quit {
            let quit = if waiting.app_id.trim().is_empty() { olo_kit::words::tr("Quit").to_owned() } else { olo_kit::tr!("Quit {}", app) };
            note = note.action(format!("quit:{serial}:{}", waiting.turn), quit);
        }
        note.action(format!("cancel:{serial}"), cancel_label(why))
    }

    /// The notice taken down.
    pub(crate) fn close(&mut self) {
        if let Some(id) = self.shown.take() {
            self.notes().close(id);
        }
    }

    /// A button on the notice was chosen: its key says which act, and
    /// for Quit which turn, it was shown for.
    pub(crate) fn chosen(&mut self, key: &str) {
        let mut parts = key.split(':');
        let (word, serial, turn) = (parts.next(), parts.next().and_then(|s| s.parse().ok()), parts.next().and_then(|t| t.parse().ok()));
        match (word, serial, turn) {
            (Some("cancel"), Some(serial), None) => tell_server(Request::CancelEndSession { serial }),
            (Some("quit"), Some(serial), Some(turn)) => tell_server(Request::EndUnanswering { serial, turn }),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_out_names_a_windowless_program_in_the_notice_and_its_quit_button() {
        crate::test_language::in_language("en", || {
            let mut deskbar = crate::Deskbar::new(Vec::new(), crate::Spot::TopRight, Default::default(), Default::default(), crate::sni::Host::none());
            for (id, expected, quit) in [("olo-styled-edit", "StyledEdit", "Quit StyledEdit"), ("olo.styled-edit", "StyledEdit", "Quit StyledEdit"), ("", "An app", "Quit")] {
                let waiting = Waiting { turn: 5, app_id: id.into(), next: None, unanswering: true, quit: true };
                let note = Notice::waiting_note(2, SessionEndWhy::LogOut, &waiting, |id| deskbar.app_name(id).0);
                assert_eq!(note.body, format!("{expected} isn’t answering."));
                assert_eq!(note.actions[0], ("quit:2:5".to_string(), quit.to_string()));
            }
        });
    }

    /// A restart every program agreed to, told again while the system is
    /// being asked for it (the person pressed Restart again, Deskbar's
    /// events were followed again): one request to the system, and no
    /// cancel until it answers, which ends that act and no later one.
    /// Told again once the system has answered, the cancel goes again,
    /// and the system isn't asked. Before, the second `Agreed` cancelled
    /// the act while the system's answer was still to come, and once the
    /// system had answered a lost cancel left the act waiting for good.
    #[test]
    fn an_act_agreed_twice_asks_the_system_once() {
        let mut act = PowerAct::default();
        let (mut asked, mut told) = (0, Vec::new());
        for _ in 0..2 {
            act.agreed(
                5,
                Some(|| {
                    asked += 1;
                    true
                }),
                |r| told.push(r),
            );
        }
        assert_eq!((asked, told.len()), (1, 0), "asked the system {asked} times, and told app_server {told:?}");
        // (Another act agreed while the system is asked: it ends, and the
        // first goes on.)
        act.agreed(6, Some(|| unreachable!("the system asked for a second act")), |r| told.push(r));
        assert_eq!(told, [Request::CancelEndSession { serial: 6 }]);
        act.answered(|r| told.push(r));
        assert_eq!(told[1..], [Request::CancelEndSession { serial: 5 }], "the system's answer ended another act");
        // Told again after the system answered, app_server not having
        // the cancel (lost on its way, or not there yet; a Restart chosen
        // again, Deskbar's events followed again): the system isn't asked
        // again, done or refused, and the cancel is sent again.
        act.agreed(5, Some(|| unreachable!("the system asked again for an act it answered")), |r| told.push(r));
        assert_eq!(told[2..], [Request::CancelEndSession { serial: 5 }], "an act the system answered was left waiting when its cancel was lost");
        // The act cancelled, and app_server started again, numbering its
        // acts from 1 again: a new act 5 is asked for.
        act.told(&SessionEnding { serial: 5, why: SessionEndWhy::Restart, state: SessionEndState::Cancelled { stopped: None } });
        act.agreed(
            5,
            Some(|| {
                asked += 1;
                true
            }),
            |r| told.push(r),
        );
        assert_eq!((asked, told.len()), (2, 3), "a new act with an answered act's number was never asked for: {told:?}");
    }
}

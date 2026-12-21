//! Log Out, Restart and Shut Down ask each of Olo's programs before the
//! session ends (olo-session-end-v1; app_server's session_end.rs). The
//! program is asked on its looper ([`on_session_ending`]): one with
//! unsaved work asks the person and answers when the person has; one
//! without a handler agrees at once. app_server then says the session
//! ends now, and the program ends with its compositor rather than wait
//! to reconnect ([`session_ended`]).

use std::sync::atomic::{AtomicU32, Ordering};

/// What ends the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionEnd {
    LogOut,
    Restart,
    ShutDown,
}

/// A program's answer to the session's end ([`SessionEnding`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionEndAnswer {
    Asking,
    Agreed,
    Refused,
    Withdrew,
}

/// What the session tells the program, on its looper
/// ([`on_session_ending`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionEndEvent {
    /// The program's turn: answer with [`SessionEnding`]. Comes again
    /// with the same serial to a program that agreed, as the last check
    /// before the session ends: it agrees at once if nothing changed
    /// since, and asks again if something did.
    Ending { serial: u32, why: SessionEnd },
    /// The act stopped (the person cancelled, a program refused or
    /// stopped): nothing ends, and what the program was told to discard
    /// is kept after all.
    Cancelled { serial: u32 },
}

/// The act that asks the program, by which it answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionEnding {
    serial: u32,
    why: SessionEnd,
}

impl SessionEnding {
    pub fn new(serial: u32, why: SessionEnd) -> SessionEnding {
        SessionEnding { serial, why }
    }

    pub fn serial(&self) -> u32 {
        self.serial
    }

    pub fn why(&self) -> SessionEnd {
        self.why
    }

    /// The program shows the person a question: the session waits for
    /// it however long it takes, and its notice names the program.
    pub fn asking(&self) {
        answer(self.serial, SessionEndAnswer::Asking);
    }

    /// Nothing unsaved is left that the person wants kept.
    pub fn agree(&self) {
        answer(self.serial, SessionEndAnswer::Agreed);
    }

    /// The person cancelled, or a save failed: the act stops for every
    /// program.
    pub fn refuse(&self) {
        answer(self.serial, SessionEndAnswer::Refused);
    }

    /// The program agreed, and then something changed in it: it is asked
    /// again, right after the program asked now.
    pub fn withdraw(&self) {
        answer(self.serial, SessionEndAnswer::Withdrew);
    }

    /// Any of the four answers.
    pub fn answer(&self, answer: SessionEndAnswer) {
        self::answer(self.serial, answer);
    }
}

/// The act app_server said ends the session (0: none).
static ENDED: AtomicU32 = AtomicU32::new(0);

/// app_server's `ended`: the session ends now. On the display thread.
pub(crate) fn ended(serial: u32) {
    ENDED.store(serial.max(1), Ordering::Release);
}

/// app_server's `cancelled`: an act said to end the session no longer
/// does (a restart the system refused). On the display thread.
pub(crate) fn cancelled(serial: u32) {
    let _ = ENDED.compare_exchange(serial.max(1), 0, Ordering::AcqRel, Ordering::Acquire);
}

/// Whether app_server said the session ends now, every program having
/// agreed: when the compositor's connection goes, the program ends
/// rather than start again to reconnect.
pub fn session_ended() -> bool {
    ENDED.load(Ordering::Acquire) != 0
}

fn answer(serial: u32, answer: SessionEndAnswer) {
    #[cfg(target_os = "linux")]
    crate::display::display().post(move |_| crate::platform::session_end_answer(serial, answer));
    #[cfg(not(target_os = "linux"))]
    let _ = (serial, answer);
}

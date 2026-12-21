//! Olo: the client side of olo-session-end-v1 (`protocols/`). Log Out,
//! Restart and Shut Down ask the program before the session ends
//! (`on_session_ending`). Binding the global is what tells app_server the
//! program answers; it is asked in turn, the front program first.

use wayland_client::{Connection, Dispatch, QueueHandle, WEnum};

use super::client::WaylandClientStatePtr;
use crate::{SessionEnd, SessionEndAnswer, SessionEndEvent};

/// Olo's own protocol, as wayland-scanner makes it.
#[allow(non_upper_case_globals, non_camel_case_types, unused_imports, dead_code, missing_docs, clippy::all)]
pub(crate) mod protocol {
    use wayland_client::{self, protocol::*};
    pub mod __interfaces {
        use wayland_client::{backend as wayland_backend, protocol::__interfaces::*};
        wayland_scanner::generate_interfaces!("protocols/olo-session-end-v1.xml");
    }
    use self::__interfaces::*;
    wayland_scanner::generate_client_code!("protocols/olo-session-end-v1.xml");
}

pub(crate) use protocol::olo_session_end_manager_v1::OloSessionEndManagerV1;
use protocol::olo_session_end_manager_v1::{Event, Why};

impl Dispatch<OloSessionEndManagerV1, ()> for WaylandClientStatePtr {
    fn event(this: &mut Self, _: &OloSessionEndManagerV1, event: Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        let event = match event {
            Event::Ending { serial, why } => {
                let why = match why {
                    WEnum::Value(Why::Restart) => SessionEnd::Restart,
                    WEnum::Value(Why::ShutDown) => SessionEnd::ShutDown,
                    // (A reason this program doesn't know is a log out:
                    // the session ends either way.)
                    _ => SessionEnd::LogOut,
                };
                SessionEndEvent::Ending { serial, why }
            }
            Event::Cancelled { serial } => {
                crate::session_end::cancelled(serial);
                SessionEndEvent::Cancelled { serial }
            }
            // (Heard here, on the display thread: the connection going
            // after it must find the program ending, whatever its looper
            // is doing.)
            Event::Ended { serial } => return crate::session_end::ended(serial),
        };
        this.session_end_event(event);
    }
}

/// Olo: the program's answer, sent at once ([`crate::SessionEnding`]).
pub(crate) fn answer(manager: &OloSessionEndManagerV1, serial: u32, answer: SessionEndAnswer) {
    match answer {
        SessionEndAnswer::Asking => manager.asking(serial),
        SessionEndAnswer::Agreed => manager.agreed(serial),
        SessionEndAnswer::Refused => manager.refused(serial),
        SessionEndAnswer::Withdrew => manager.withdrew(serial),
    }
}

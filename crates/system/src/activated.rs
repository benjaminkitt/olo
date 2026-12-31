//! What D-Bus starts for a name that one of the session's services takes,
//! while the service doesn't have it: `PROGRAM --activated`, which
//! olo-session names for the bus (its graphical.rs). It waits for the
//! service and takes nothing itself.

use zbus::names::BusName;

use crate::Result;

/// Wait for the session's service `program` to take `name`: true once it
/// has it, so the bus gives it what was asked meanwhile. False if it isn't
/// coming, so the bus says so to whoever asked: it was stopped, it ended
/// too often, or the session is over.
pub fn wait_for(name: &str, program: &'static str) -> bool {
    // (Without one limit for it all: a first login takes what it takes.)
    let (tx, rx) = std::sync::mpsc::channel();
    let owned = (|| -> Result<bool> {
        let conn = zbus::blocking::connection::Builder::session()?.build()?;
        let dbus = zbus::blocking::fdo::DBusProxy::new(&conn)?;
        // (Listened for before looking, so the moment it's taken isn't missed.)
        let changes = dbus.receive_name_owner_changed_with_args(&[(0, name)])?;
        let taken = tx.clone();
        std::thread::spawn(move || {
            let mut owners = changes.into_iter().filter_map(|c| Some(c.args().ok()?.new_owner().is_some()));
            let _ = taken.send(owners.any(|owned| owned));
        });
        Ok(dbus.name_has_owner(BusName::try_from(name)?)?)
    })();
    match owned {
        Ok(true) => return true,
        Ok(false) => {}
        Err(e) => {
            tracing::warn!("{program}: couldn't wait for {name}: {e}");
            return false;
        }
    }
    std::thread::spawn(move || {
        while_it_runs(program);
        let _ = tx.send(false);
    });
    rx.recv().unwrap_or(false)
}

/// Returns once the session doesn't run `program`, and won't again by
/// itself. (Asleep until its services change.)
fn while_it_runs(program: &str) {
    use olo_protocol::services::{Ask, Said, State, socket_path};
    use std::io::{BufRead as _, Write as _};
    // (Asked again where the connection ended and the session didn't: an
    // upgrade that couldn't keep it. A session that keeps ending it without
    // a word isn't answering.)
    let mut unanswered = 0;
    while unanswered < 3
        && let Some(display) = olo_xdg::session::real_display()
    {
        unanswered += 1;
        let Ok(mut session) = std::os::unix::net::UnixStream::connect(socket_path(&olo_xdg::runtime_dir(), &display)) else { return };
        let Ok(mut ask) = serde_json::to_vec(&Ask::Watch) else { return };
        ask.push(b'\n');
        if session.write_all(&ask).is_err() {
            continue;
        }
        for line in std::io::BufReader::new(session).lines().map_while(std::io::Result::ok) {
            let Ok(Said::Services { services }) = serde_json::from_str(&line) else { return };
            if !services.iter().any(|s| s.program == program && s.state == State::Running) {
                return;
            }
            unanswered = 0;
        }
    }
}

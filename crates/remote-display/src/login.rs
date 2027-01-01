//! Passwords serves the native connection worker. A saved login never
//! enters the text field, the view's events or the window snapshot.

use std::{
    net::Shutdown,
    os::unix::net::UnixStream,
    sync::{Arc, Mutex},
};

use olo_keychain::app_login::{self, Error, Owner, Purpose, Scope};
use olo_kit::app_access::InstalledApp;
use olo_rdp_client::{LoginTarget, SavedLogin};

const CHANGED: &str = "This permission changed. Review it again.";
const UNAVAILABLE: &str = "Passwords couldn’t provide this login.";

enum Request {
    Starting,
    Waiting(UnixStream),
    Finished,
}

// Dropping the RDP client also cancels a pending chooser, even if the
// worker has yet to open the connection to Passwords.
struct Cancel(Arc<Mutex<Request>>);

impl Drop for Cancel {
    fn drop(&mut self) {
        let previous = std::mem::replace(&mut *self.0.lock().unwrap(), Request::Finished);
        if let Request::Waiting(stream) = previous {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }
}

fn problem(error: Error) -> &'static str {
    match error {
        Error::Locked => "Passwords is locked.",
        Error::Stale => CHANGED,
        _ => UNAVAILABLE,
    }
}

pub(super) async fn choose(app: InstalledApp, target: LoginTarget, active: impl Fn() -> bool + Send + 'static) -> Result<Option<SavedLogin>, &'static str> {
    let cancel = Cancel(Arc::new(Mutex::new(Request::Starting)));
    let request = Arc::clone(&cancel.0);
    let answer = tokio::task::spawn_blocking(move || {
        if !app.refresh() || !active() {
            return Err(CHANGED);
        }
        let scope = Scope {
            owner: Owner { installation: app.installation(), epoch: app.epoch(), app_id: app.app_id().to_owned(), app: app.app().to_owned() },
            hostname: target.hostname.clone(),
            port: target.port,
            user: target.user.clone(),
            purpose: Purpose::RemoteDesktop { domain: target.domain.clone(), certificate: target.certificate },
        };
        let login = app_login::use_once(scope.clone(), |socket| {
            let mut state = request.lock().unwrap();
            if matches!(*state, Request::Finished) {
                let _ = socket.shutdown(Shutdown::Both);
            } else {
                *state = Request::Waiting(socket);
            }
        });
        // A retired control must not display even a late refusal.
        if !app.refresh() || !active() {
            return Ok(None);
        }
        let credential = match login {
            Ok(credential) => credential,
            Err(Error::Canceled) => return Ok(None),
            Err(error) => return Err(problem(error)),
        };
        if credential.scope() != &scope {
            return Err(CHANGED);
        }
        Ok(Some(SavedLogin::new(target, move || {
            // A slow choice may have required another TLS connection.
            // Check the installation again on this worker before use.
            if !app.refresh() || !active() {
                return Err(CHANGED);
            }
            credential.into_password().map_err(problem)
        })))
    })
    .await
    .map_err(|_| UNAVAILABLE)?;
    // The credential keeps the original connection for revocation.
    // Drop the cancellation copy without shutting down that connection.
    *cancel.0.lock().unwrap() = Request::Finished;
    answer
}

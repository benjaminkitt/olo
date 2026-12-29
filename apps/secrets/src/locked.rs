//! Never locked in silence (Ben, 2026-11-15: "it should never just
//! silently fail like this something should tell me that it needs
//! unlocking and let me do it"). While Olo's keyring is locked
//! (the password not given, or something went wrong opening it), a
//! notification says so, with Unlock (shown again each time it stays
//! locked), until it's open. And anyone can ask
//! for it to be opened, over the session bus:
//!
//! ```text
//! busctl --user call org.olo.Secrets1 /org/olo/Secrets1 org.olo.Secrets1 Unlock b true
//! ```
//!
//! `Unlock(asked_by_person)` asks for the login password (Olo's
//! prompter) if the keyring is locked and answers whether it's open.
//! Passwords' Unlock button and the notification's ask as the person
//! (true): always asked. A program's request for a secret, through Olo's
//! stand-in for the keyring (`activated.rs`), asks as a program (false):
//! asked unless the person said Not Now in the last two minutes, so a
//! program asking again and again doesn't bring the prompt back each
//! time. An agent can read whether it's locked in the status
//! (`olo-secrets --status`: `locked`) and ask; the person types the
//! password. Each `Unlock` says `Asked` once it waits its turn (with the
//! password asked for, or to be): what waits for it, an agent or a test,
//! waits on that, never a moment of its own.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, mpsc},
    time::Duration,
};

use zbus::zvariant::Value;

/// What olo-secrets' loop is told.
pub enum Msg {
    /// Open it, if it's locked; whether it's open is sent on `reply`.
    Unlock { asked_by_person: bool, reply: Option<mpsc::Sender<bool>> },
}

pub const NAME: &str = "org.olo.Secrets1";
const PATH: &str = "/org/olo/Secrets1";

/// How long after a Not Now a program's request doesn't ask again.
pub const QUIET_AFTER_NOT_NOW: Duration = Duration::from_secs(120);

struct Unlocker {
    tx: Mutex<mpsc::Sender<Msg>>,
}

#[zbus::interface(name = "org.olo.Secrets1")]
impl Unlocker {
    /// Open Olo's keyring if it's locked, asking for the login password;
    /// whether it's open. Waits as long as the person takes.
    async fn unlock(&self, asked_by_person: bool, #[zbus(signal_emitter)] emitter: zbus::object_server::SignalEmitter<'_>) -> bool {
        let (reply, answer) = mpsc::channel();
        if self.tx.lock().unwrap_or_else(|e| e.into_inner()).send(Msg::Unlock { asked_by_person, reply: Some(reply) }).is_err() {
            return false;
        }
        // (Waiting its turn now: said, for whoever waits on that; Astra's
        // review, 2026-11-28, #38.)
        let _ = Self::asked(&emitter).await;
        blocking::unblock(move || answer.recv().unwrap_or(false)).await
    }

    /// An `Unlock` is waiting its turn: it has the answer of the password
    /// being asked for, or asks it next.
    #[zbus(signal)]
    async fn asked(emitter: &zbus::object_server::SignalEmitter<'_>) -> zbus::Result<()>;
}

/// Answer `Unlock` on the session bus (its own connection, kept for the
/// life of the process). The next version takes the name over.
pub fn serve(tx: mpsc::Sender<Msg>) {
    let served = (|| -> zbus::Result<zbus::blocking::Connection> {
        let conn = zbus::blocking::connection::Builder::session()?.serve_at(PATH, Unlocker { tx: Mutex::new(tx) })?.build()?;
        conn.request_name_with_flags(NAME, zbus::fdo::RequestNameFlags::ReplaceExisting | zbus::fdo::RequestNameFlags::AllowReplacement)?;
        Ok(conn)
    })();
    match served {
        Ok(conn) => std::mem::forget(conn),
        Err(e) => tracing::warn!("secrets: couldn't offer {NAME} on the bus: {e}"),
    }
}

/// Ask the session's olo-secrets to open the keyring (the stand-in, as a
/// program asked): whether it's open. Waits as long as the person takes.
pub fn ask_to_unlock(conn: &zbus::blocking::Connection, asked_by_person: bool) -> zbus::Result<bool> {
    let p = zbus::blocking::Proxy::new(conn, NAME, PATH, NAME)?;
    p.call("Unlock", &(asked_by_person,))
}

/// The notification that says it's locked.
pub struct Note {
    conn: Option<zbus::blocking::Connection>,
    /// The service's id for it while it's shown (0: not shown).
    id: Arc<Mutex<u32>>,
    /// What to put back if the upgraded program cannot start.
    why: Option<String>,
}

const NOTIFICATIONS: &str = "org.freedesktop.Notifications";
const NOTIFICATIONS_PATH: &str = "/org/freedesktop/Notifications";

impl Note {
    /// Ready to show it; its Unlock sends an `Unlock` as the person on `tx`.
    pub fn new(tx: mpsc::Sender<Msg>) -> Note {
        let conn = zbus::blocking::connection::Builder::session().and_then(|b| b.method_timeout(Duration::from_secs(10)).build()).ok();
        let id = Arc::new(Mutex::new(0));
        // Subscribe before the first Notify. A click can reach us before
        // even the method reply that tells us which notice it was.
        if let Some(actions) = conn.as_ref().and_then(|c| zbus::blocking::Proxy::new(c, NOTIFICATIONS, NOTIFICATIONS_PATH, NOTIFICATIONS).ok()?.receive_signal("ActionInvoked").ok()) {
            let ours = id.clone();
            std::thread::Builder::new()
                .name("note actions".into())
                .spawn(move || {
                    for m in actions {
                        let Ok((id, key)) = m.body().deserialize::<(u32, String)>() else { continue };
                        // (Only ours: the signal may be everyone's.)
                        let shown = *ours.lock().unwrap_or_else(|e| e.into_inner());
                        if shown != 0 && id == shown && (key == "unlock" || key == "default") && tx.send(Msg::Unlock { asked_by_person: true, reply: None }).is_err() {
                            return;
                        }
                    }
                })
                .ok();
        }
        Note { conn, id, why: None }
    }

    /// Name the next step without putting a service error in notification history.
    pub fn show(&mut self, why: &str) {
        use olo_kit_base::words::{self, tr};

        let Some(conn) = &self.conn else { return };
        let settings = olo_kit_base::settings::current();
        words::start(settings.as_ref().map_or_else(|| words::current().code, |s| s.language.as_str()));
        let title = tr("Programs’ secrets are locked");
        let body = match why {
            crate::NOT_GIVEN => tr("Programs can’t read their sign-ins, keys and Wi-Fi passwords until you unlock them with your login password."),
            crate::NOT_ASKED => tr("Olo can’t ask for your login password because Authentication isn’t running. Start it in Preferences ▸ Services."),
            _ => tr("Olo couldn’t open the keyring. See Preferences ▸ Security ▸ Codes & Secrets for details."),
        };
        let mut hints: HashMap<&str, Value<'_>> = HashMap::new();
        hints.insert(olo_protocol::notifications::hint::TYPE, Value::from("important"));
        // (Not resident: Unlock closes it, as the prompt comes up where it
        // was; still locked after, it's shown again.)
        hints.insert("urgency", Value::from(2u8));
        let actions = vec!["default", "", "unlock", tr("Unlock…")];
        // Keep the listener from checking an early click against the old id.
        let mut shown = self.id.lock().unwrap_or_else(|e| e.into_inner());
        let sent: zbus::Result<u32> = zbus::blocking::Proxy::new(conn, NOTIFICATIONS, NOTIFICATIONS_PATH, NOTIFICATIONS)
            .and_then(|p| p.call("Notify", &("Programs’ Secrets", *shown, "key", title, olo_kit_base::notify::escape(body), actions, hints, 0i32)));
        match sent {
            Ok(id) => {
                *shown = id;
                self.why = Some(why.to_owned());
            }
            Err(e) => tracing::warn!("secrets: couldn't say the keyring is locked: {e}"),
        }
    }

    /// Withdraw the notice and return the reason it was shown.
    pub fn close(&mut self) -> Option<String> {
        let conn = self.conn.as_ref()?;
        let id = std::mem::take(&mut *self.id.lock().unwrap_or_else(|e| e.into_inner()));
        if id != 0 {
            let _ = zbus::blocking::Proxy::new(conn, NOTIFICATIONS, NOTIFICATIONS_PATH, NOTIFICATIONS).and_then(|p| p.call::<_, _, ()>("CloseNotification", &(id,)));
        }
        self.why.take()
    }
}

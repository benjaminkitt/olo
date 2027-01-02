//! Which client of this host's Rex server a command asks when it needs
//! the Olo desktop. One desktop can have more than one client attached
//! here: Olo Rex Client and a personal OTalk app with Rex in it, or both
//! Rex clients of an older Olo. They do the same things, so the host asks
//! one of them. It asks none when two desktops are attached, because only
//! the person knows which one they mean. They say it with `REX_CLIENT`.
//!
//! `olo agent` and `olo-op` use this module. The other `olo` commands run
//! in Rex's own Lua and have a copy of it, in `apps/rex/src/bridge_olo.lua`.
//! `tests/desktop.rs` gives both the same clients and compares the answers.

use serde_json::Value;

/// The entry of a client's action catalog that says which desktop the
/// client is of. Nobody performs it. It has no title, so no palette shows
/// it, and the server keeps it for whoever asks (`client.inspect`).
pub const ENTRY: &str = "olo.desktop";

/// That entry's `keywords`. `serving` is the Unix time at which this client
/// took the names that the desktop's programs look for, and 0 if it doesn't
/// have them. A reader passes over a word it doesn't know.
pub fn words(desktop: &str, serving: u64) -> String {
    if serving == 0 { format!("desktop:{desktop}") } else { format!("desktop:{desktop} serving:{serving}") }
}

/// The Olo clients that could take a request from `session`, by their IDs in
/// the order they connected, of what `client.list` answered. `wanted` is
/// `REX_CLIENT`: one client's ID, or a label that several can have.
pub fn attached<'a>(list: &'a Value, session: Option<&str>, wanted: Option<&str>) -> Vec<&'a str> {
    let olo = |c: &&Value| c["connection_state"] == "connected" && c["info"]["kind"] == "app" && c["info"]["name"] == "Olo Rex";
    let meant = |c: &&Value| wanted.is_none_or(|id| c["client_id"] == id || !id.starts_with("client:") && c["info"]["label"] == id);
    let here = |c: &&Value| {
        let mut ids = c["session_ids"].as_array().into_iter().flatten().filter_map(Value::as_str);
        ids.any(|id| !id.is_empty() && session.is_none_or(|s| s == id))
    };
    let clients = list["clients"].as_array().into_iter().flatten();
    clients.filter(olo).filter(meant).filter(here).filter_map(|c| c["client_id"].as_str()).filter(|id| !id.is_empty()).collect()
}

/// The one to ask, of several. `clients` has what `client.inspect` answered
/// for each, in the order they connected. None: they aren't known to be of
/// one desktop, and the command is refused.
pub fn choose(clients: &[Value]) -> Option<&str> {
    // (A client attaches with its hello and declares its actions one round
    // trip later. One without any is still connecting.)
    let ready: Vec<_> = clients.iter().filter(|c| c["actions"].as_array().is_some_and(|a| !a.is_empty())).collect();
    if let [only] = ready[..] {
        return only["client"]["client_id"].as_str();
    }
    let said = ready.into_iter().map(Said::read).collect::<Option<Vec<_>>>()?;
    if said.windows(2).any(|two| (&two[0].account, two[0].desktop) != (&two[1].account, two[1].desktop)) {
        return None;
    }
    // Two can say that they serve. Only one client at a time can, so the
    // earlier one has gone and the server hasn't noticed yet. If none does,
    // or they say the same second, the last to connect is asked.
    said.into_iter().max_by_key(|c| c.serving).map(|c| c.id)
}

/// What one client says of itself, and the account the server knows it by.
struct Said<'a> {
    id: &'a str,
    account: String,
    desktop: &'a str,
    serving: u64,
}

impl<'a> Said<'a> {
    fn read(c: &'a Value) -> Option<Self> {
        let entry = c["actions"].as_array()?.iter().find(|a| a["name"] == ENTRY)?;
        let words = entry["keywords"].as_str()?;
        let word = |name: &str| words.split_whitespace().find_map(|w| w.strip_prefix(name)).filter(|w| !w.is_empty());
        Some(Self {
            id: c["client"]["client_id"].as_str()?,
            account: account(&c["client"]["principal"])?,
            desktop: word("desktop:")?,
            serving: word("serving:").and_then(|t| t.parse().ok()).unwrap_or(0),
        })
    }
}

/// The account the server let a client in as. A client can copy another
/// one's catalog, but not this. So a false claim to be of somebody's
/// desktop counts only from a program that has that account already, and it
/// could type in every terminal here before.
fn account(who: &Value) -> Option<String> {
    let kind = who["kind"].as_str()?;
    if let Some(uid) = who["uid"].as_u64() {
        return Some(format!("{kind} {uid}"));
    }
    // (All of a Tailscale network's tagged machines have one user ID.)
    if who["tags"].as_array().is_some_and(|tags| !tags.is_empty()) {
        return None;
    }
    who["user_id"].as_str().filter(|id| !id.is_empty()).map(|id| format!("{kind} {id}"))
}

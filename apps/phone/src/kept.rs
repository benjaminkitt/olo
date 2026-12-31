//! What the service keeps of a phone between its runs: its
//! conversations, which messages it has seen, and its contacts, so
//! they're there the moment the service starts again (an upgrade, a
//! restart, the next login), before the phone has been asked anything,
//! and while it's out of reach. An iPhone gives only its inbox's latest,
//! and keeps nothing of what was sent through it: what was sent from
//! here would otherwise be gone with the service.
//!
//! One file, the person's alone (`~/.local/state/olo/phone/kept.json`,
//! readable by them only, in a folder of the same), for the one phone in
//! use: another phone's replaces it, and a phone unpaired has it
//! removed. What a message says is in it, as in the phone's own store.

use std::path::PathBuf;

use olo_protocol::phone::{Conversation, Person};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Kept {
    /// Whose: the phone's Bluetooth address.
    pub phone: String,
    /// Direct names and group participants come from the messages.
    /// Older files could store a contact match in their place.
    pub message_names: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub database: Option<[u8; 16]>,
    pub threads: Vec<Conversation>,
    /// The handles of the messages seen (one not among them is new).
    pub seen: Vec<String>,
    /// Those whose text is known whole (asked of the phone itself, not
    /// taken from a listing, which has only a message's beginning).
    pub whole: Vec<String>,
    /// Older versions could mark two sent replies with the same
    /// preview as one. False until the service checks the sent folder.
    pub replies_checked: bool,
    pub contacts: Vec<Person>,
}

/// Where it's kept (`OLO_PHONE_KEPT`: elsewhere, for a test).
pub fn path() -> PathBuf {
    std::env::var_os("OLO_PHONE_KEPT").map(PathBuf::from).unwrap_or_else(|| olo_xdg::state_dir().join("phone").join("kept.json"))
}

/// What was kept of `phone` (its address): none if nothing was, or it
/// was another phone's.
pub fn load(phone: &str) -> Option<Kept> {
    let kept: Kept = serde_json::from_str(&std::fs::read_to_string(path()).ok()?).ok()?;
    (!phone.is_empty() && kept.phone == phone).then_some(kept)
}

/// Keep it: written whole beside the file and moved over it, so a
/// reader never finds half of it.
pub fn save(kept: &Kept) -> std::io::Result<()> {
    use std::{
        io::Write,
        os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    };
    let path = path();
    if let Some(dir) = path.parent() {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    }
    let beside = path.with_extension("json.new");
    let mut file = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&beside)?;
    file.write_all(&serde_json::to_vec(kept).map_err(std::io::Error::other)?)?;
    drop(file);
    std::fs::rename(&beside, &path)
}

/// The phone was unpaired: nothing of it stays.
pub fn forget() {
    let _ = std::fs::remove_file(path());
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use olo_protocol::phone::{GroupMessage, Message, Participant};

    use super::*;

    /// The service loads only this phone’s messages, keeps the file
    /// private and removes it when the phone is unpaired.
    #[test]
    fn kept_for_its_phone_and_the_person_alone() {
        let test = std::thread::current().name().unwrap().to_owned();
        if !olo_kit::lint::own_program_in_own_state(&test, |child| {
            child.env_remove("OLO_PHONE_KEPT");
        }) {
            return;
        }
        let dir = olo_kit::lint::own_state_dir();
        assert_eq!(path(), dir.join("phone/kept.json"));
        assert_eq!(load("02:00:00:00:F0:01"), None);
        // An older file has no database ID or message envelopes.
        // Give it an existing history before saving the new fields.
        let mut kept = Kept {
            phone: "02:00:00:00:F0:01".into(),
            message_names: true,
            database: Some([1; 16]),
            threads: vec![Conversation {
                key: "+14155550134".into(),
                name: "Mira Kovač".into(),
                address: "+1 (415) 555-0134".into(),
                messages: vec![
                    Message { handle: "20".into(), text: "Order me a flat white?".into(), at: 1_794_700_000, outgoing: false, read: false, ..Default::default() },
                    Message { text: "On it".into(), at: 1_794_700_060, outgoing: true, read: true, ..Default::default() },
                ],
            }],
            seen: vec!["20".into()],
            whole: vec!["20".into()],
            replies_checked: true,
            contacts: vec![Person { name: "Mira Kovač".into(), phones: vec!["+1 (415) 555-0134".into()], emails: Vec::new() }],
        };
        let old = r#"{"phone":"02:00:00:00:F0:01","threads":[{"key":"+14155550134","name":"Mira Kovač","address":"+1 (415) 555-0134","messages":[
            {"handle":"20","text":"Order me a flat white?","at":1794700000,"outgoing":false,"read":false},
            {"handle":"","text":"On it","at":1794700060,"outgoing":true,"read":true}]}],"seen":["20"],"whole":["20"]}"#;
        save(&Kept::default()).unwrap();
        std::fs::write(path(), old).unwrap();
        let previous = load(&kept.phone).unwrap();
        assert_eq!(previous.threads, kept.threads);
        assert_eq!(previous.database, None);
        let group = GroupMessage {
            sender: Some(Participant { name: "Mira".into(), address: "+14155550134".into() }),
            recipients: vec![Participant { address: "+12025550111".into(), name: "Rowan".into() }, Participant { address: "+12025550112".into(), ..Default::default() }],
            conversation_id: Some([3; 16]),
            ..Default::default()
        };
        kept.threads.push(Conversation {
            key: "group:11".into(),
            name: "Rowan, +12025550112, Mira".into(),
            messages: vec![Message { handle: "21".into(), text: "Lunch?".into(), group: Some(group), ..Default::default() }],
            ..Default::default()
        });
        kept.seen.push("21".into());
        save(&kept).unwrap();
        let restored = load("02:00:00:00:F0:01").unwrap();
        assert_eq!(restored, kept);
        assert!(restored.threads[1].is_group());
        assert_eq!(restored.threads[1].members().len(), 3);
        assert_eq!(load("02:00:00:00:F0:02"), None, "another phone's");
        assert_eq!(load(""), None);
        assert_eq!(std::fs::metadata(path()).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::metadata(dir.join("phone")).unwrap().permissions().mode() & 0o777, 0o700);
        // Kept again: the file whole, nothing left beside it.
        save(&Kept { seen: Vec::new(), ..kept }).unwrap();
        assert_eq!(std::fs::read_dir(dir.join("phone")).unwrap().count(), 1);
        forget();
        assert_eq!(load("02:00:00:00:F0:01"), None);
    }
}

//! The pairings kept: for each receiver paired with, who it is and the
//! keys that prove us to each other ([`crate::pairing::Credentials`]), in
//! a file of the person's own that only they can read
//! (`airplay/pairings.json` in Olo's state folder). A receiver is known
//! by its id, which stays the same when it's renamed.
//!
//! A Chromecast has no pairing (any sender on its network may use it):
//! one is kept here when the person adds it, with no keys, so the menus
//! list the ones they use and not every one a neighbour's Wi-Fi shows.
//!
//! (A pairing's key lets its holder send to that receiver, nothing
//! more; it's kept as others keep theirs, and could move into
//! Passwords.)

use std::{io, path::PathBuf};

use olo_protocol::airplay::{CAST_NAME, Speaks, Written, key_of, legible};
use serde::{Deserialize, Serialize};

use crate::{older, pairing::Credentials};

/// What proves this computer to an AirPlay receiver it's paired with, by
/// how they were paired.
#[derive(Debug, Clone, PartialEq)]
pub enum Proof {
    HomeKit(Credentials),
    /// One from before AirPlay 2.
    Older(older::Credentials),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(from = "Written", into = "Written")]
pub struct Kept {
    /// The receiver's id as it announces it ("AA:BB:CC:DD:EE:FF").
    pub device_id: String,
    /// Its name when it was paired with (it may have been renamed).
    pub name: String,
    /// [`Credentials::to_line`], or [`older::Credentials::to_line`];
    /// nothing for a Chromecast, nor for an AirPlay receiver whose keys
    /// the file has lost, which is to be paired with again.
    pub credentials: String,
    pub speaks: Speaks,
}

// Olo before Cast rewrites every row with just its ID, name and key
// string. Empty means Cast to later readers. A dash keeps a damaged
// AirPlay pairing identifiable and cannot parse as either type of key.
const MISSING_KEY: &str = "-";

impl From<Written> for Kept {
    fn from(w: Written) -> Kept {
        let speaks = w.speaks();
        let credentials = w.credentials.filter(|key| !speaks.is_airplay() || key != MISSING_KEY).unwrap_or_default();
        Kept { speaks, name: legible(&w.name), device_id: w.device_id, credentials }
    }
}

impl From<Kept> for Written {
    fn from(k: Kept) -> Written {
        // (A pairing with its keys is written as it was before
        // Chromecasts; without them it has to say what it is.)
        let speaks = (!k.speaks.is_airplay() || k.credentials.is_empty()).then_some(k.speaks);
        let key = if k.speaks.is_airplay() && k.credentials.is_empty() { MISSING_KEY.to_owned() } else { k.credentials };
        Written { device_id: k.device_id, name: k.name, credentials: Some(key), speaks }
    }
}

impl Kept {
    pub fn proof(&self) -> Option<Proof> {
        let older = || older::Credentials::from_line(&self.credentials).map(Proof::Older);
        Credentials::from_line(&self.credentials).map(Proof::HomeKit).or_else(older)
    }

    /// This pairing needs an explicit `--at older:HOST:PORT`.
    pub fn address_only(&self) -> bool {
        olo_protocol::airplay::address_only(self.speaks, &self.device_id, &self.credentials)
    }

    /// Whether one that answers has to prove it's this one. A Chromecast
    /// never does, nor does a receiver from before AirPlay 2 that kept its
    /// key to itself as it was paired with: any other could be let in for
    /// it.
    pub fn proves(&self) -> bool {
        self.speaks.is_airplay() && !matches!(self.proof(), Some(Proof::Older(older::Credentials { receiver_key: None, .. })))
    }
}

pub fn path() -> PathBuf {
    olo_protocol::airplay::pairings_path()
}

/// Those kept; none where the file can't be read ([`written`] says why).
pub fn all() -> Vec<Kept> {
    written().unwrap_or_default()
}

/// Those the file has: none before there is one. One that's there and
/// can't be read is an error, never an empty list, which written again
/// would take every pairing with it.
pub fn written() -> io::Result<Vec<Kept>> {
    match std::fs::read_to_string(path()) {
        Ok(text) => read(&text),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

fn read(text: &str) -> io::Result<Vec<Kept>> {
    serde_json::from_str(text).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{} is damaged ({e})", olo_xdg::display_path(&path()))))
}

/// Those of `all` that `which` names, in any case: the one of that id,
/// else all of that name, or of them those spelled as it is ("Den" isn't
/// "den" where both are kept). `cast:NAME` is a Chromecast's only and by
/// its name only, and the one kept without an id where there is one:
/// that's its key (`olo_protocol::airplay::key_of`), and another has its
/// id for one.
pub fn among(mut all: Vec<Kept>, which: &str) -> Vec<Kept> {
    let (cast, name) = which.strip_prefix(CAST_NAME).map_or((false, which), |name| (true, name));
    let by_id = |k: &Kept| k.device_id.eq_ignore_ascii_case(which);
    if !cast && !which.is_empty() && all.iter().any(by_id) {
        all.retain(by_id);
        return all;
    }
    let lower = name.to_lowercase();
    let mut all: Vec<Kept> = all.into_iter().filter(|k| k.name.to_lowercase() == lower && (!cast || k.speaks == Speaks::Cast)).collect();
    let mut rather = |better: &dyn Fn(&Kept) -> bool| {
        if all.iter().any(better) {
            all.retain(better);
        }
    };
    rather(&|k| k.name == name);
    if cast {
        rather(&|k| k.device_id.is_empty());
    }
    all
}

/// A menu key must name one saved receiver. The prefix `cast:` marks
/// a whole Chromecast name, even if an id happens to look like one.
pub fn under<'a>(all: &'a [Kept], key: &str) -> Option<&'a Kept> {
    let mut these = all.iter().filter(|k| !k.address_only()).filter(|k| if k.device_id.is_empty() { key_of(k.speaks, "", &k.name) == key } else { k.device_id.eq_ignore_ascii_case(key) });
    let one = these.next()?;
    if key.starts_with(CAST_NAME) && (!one.device_id.is_empty() || one.speaks != Speaks::Cast) {
        return None;
    }
    these.next().is_none().then_some(one)
}

/// Those of `all` whose name begins as `which`, in any case.
pub fn beginning(mut all: Vec<Kept>, which: &str) -> Vec<Kept> {
    let which = which.to_lowercase();
    all.retain(|k| k.name.to_lowercase().starts_with(&which));
    all
}

/// The receiver of this id that's kept, or (it announced none) of this
/// name, among those that speak `speaks`. (An AirPlay receiver of the
/// name and another id is tried: it has to prove who it is. One that
/// proves nothing ([`Kept::proves`]), as a Chromecast, isn't: of another
/// id, or saying none where one is kept, it's another.)
pub fn of(speaks: Speaks, device_id: &str, name: &str) -> Option<Kept> {
    known(all(), speaks, device_id, name)
}

/// The same among `all`.
pub fn known(mut all: Vec<Kept>, speaks: Speaks, device_id: &str, name: &str) -> Option<Kept> {
    all.retain(|k| k.speaks == speaks && !k.address_only());
    let by_name = |k: &&Kept| k.name == name && (k.device_id.is_empty() || k.proves());
    all.iter().find(|k| !device_id.is_empty() && k.device_id.eq_ignore_ascii_case(device_id)).or_else(|| all.iter().find(by_name)).cloned()
}

/// The id kept for the AirPlay receiver that has just proved itself with
/// `new` as it paired, whatever it's named and wherever it is: the one
/// that called itself the same, or (from before AirPlay 2) gave the same
/// key.
pub fn id_of(new: &Proof) -> Option<String> {
    let same = |old: Proof| match (new, &old) {
        (Proof::HomeKit(new), Proof::HomeKit(old)) => new.receiver_id == old.receiver_id,
        (Proof::Older(new), Proof::Older(old)) => new.receiver_key.is_some() && new.receiver_key == old.receiver_key,
        _ => false,
    };
    all().into_iter().find(|k| k.speaks.is_airplay() && k.proof().is_some_and(same)).map(|k| k.device_id)
}

/// Keep a pairing, in place of any with the same receiver ([`replaces`]).
/// Nothing is written over a file that can't be read.
pub fn keep(new: Kept) -> io::Result<()> {
    let _alone = alone()?;
    let mut all = written()?;
    // An address-only pairing has no other selector for --at or
    // unpair. Check names and IDs under the same lock as the write.
    let by_address = new.address_only();
    // Reading a saved name strips control characters. Reject an alias
    // that would change on disk or select a Chromecast instead.
    let name = legible(&new.name);
    let invalid = by_address && (name != new.name || name.trim().is_empty() || name.starts_with(CAST_NAME));
    let lower = name.to_lowercase();
    let conflicts = all.iter().any(|old| {
        if by_address && old.address_only() && replaces(&new, old) {
            return false;
        }
        if by_address {
            name.eq_ignore_ascii_case(&old.device_id) || lower == old.name.to_lowercase()
        } else {
            old.address_only() && (old.name.eq_ignore_ascii_case(&new.device_id) || old.name.to_lowercase() == lower)
        }
    });
    if invalid || conflicts {
        return Err(io::Error::new(io::ErrorKind::AlreadyExists, "choose another name for the receiver paired by address"));
    }
    all.retain(|k| !replaces(&new, k));
    all.push(new);
    write(&all)
}

/// Whether `new` is the receiver kept as `old`: the one of its id, or one
/// kept by the same name and no id. Two receivers that share a name and
/// differ in id are two, and one that says no id is none of those that
/// have one.
fn replaces(new: &Kept, old: &Kept) -> bool {
    new.speaks == old.speaks && if old.device_id.is_empty() { old.name == new.name } else { old.device_id.eq_ignore_ascii_case(&new.device_id) }
}

/// Forget the one of this id, or (it was kept without one) of this name,
/// among those that speak `speaks`, and no other: a television kept both
/// ways has two of one name. False: it isn't kept (any more).
pub fn forget(speaks: Speaks, device_id: &str, name: &str) -> io::Result<bool> {
    let _alone = alone()?;
    let (mut all, name) = (written()?, legible(name));
    let is = |k: &Kept| k.speaks == speaks && k.device_id.eq_ignore_ascii_case(device_id) && (!device_id.is_empty() || k.name == name);
    let Some(at) = all.iter().position(is) else { return Ok(false) };
    all.remove(at);
    write(&all)?;
    Ok(true)
}

/// A typed command can name either protocol. Under the writer's lock,
/// check that it still selects exactly the pairing the command saw.
pub fn forget_selected(which: &str, selected: &Kept) -> io::Result<bool> {
    let _alone = alone()?;
    let mut all = written()?;
    if among(all.clone(), which).as_slice() != std::slice::from_ref(selected) {
        return Ok(false);
    }
    all.retain(|k| k != selected);
    write(&all)?;
    Ok(true)
}

/// The file's to change, by no one else till this is dropped: what two
/// programs add at once is all kept. (A file of its own is locked: the
/// list's is another each time it's written.)
fn alone() -> io::Result<std::fs::File> {
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
    let path = path();
    let dir = path.parent().expect("a folder");
    std::fs::create_dir_all(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    let lock = std::fs::OpenOptions::new().write(true).create(true).truncate(false).mode(0o600).open(path.with_extension("lock"))?;
    lock.lock()?;
    Ok(lock)
}

/// (With the file [`alone`]'s.)
fn write(all: &[Kept]) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let path = path();
    // The lock covers the temporary file too. Discard a leftover file
    // before creating the private one, since mode() only applies on creation.
    let tmp = path.with_extension("json.new");
    if let Err(e) = std::fs::remove_file(&tmp)
        && e.kind() != io::ErrorKind::NotFound
    {
        return Err(e);
    }
    {
        use std::io::Write as _;
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
        f.write_all(serde_json::to_string_pretty(all).unwrap_or_else(|_| "[]".into()).as_bytes())?;
    }
    std::fs::rename(tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kept(id: &str, name: &str) -> Kept {
        Kept { device_id: id.into(), name: name.into(), credentials: "aa:bb".into(), speaks: Speaks::AirPlay }
    }

    #[test]
    fn only_an_explicit_address_can_use_an_older_pairing_without_a_key_or_id() {
        let mut k = kept("", "Screen");
        k.credentials = format!("older::{}:30343531", "ab".repeat(32));
        let all = vec![k.clone()];
        assert!(under(&all, "Screen").is_none());
        assert!(known(all.clone(), Speaks::AirPlay, "12", "Screen").is_none());
        assert!(known(all.clone(), Speaks::AirPlay, "", "Screen").is_none());
        assert_eq!(among(all, "Screen"), [k]);
    }

    #[test]
    fn one_receiver_is_one_by_its_id_whatever_its_called() {
        assert!(replaces(&kept("AA:BB", "Front Room"), &kept("aa:bb", "Den")));
        assert!(!replaces(&kept("AA:BB", "Front Room"), &kept("CC:DD", "Front Room")));
        // Kept by its name alone, it's the one of that name; one that has
        // an id isn't taken for one that says none.
        assert!(replaces(&kept("CC:DD", "Front Room"), &kept("", "Front Room")));
        assert!(!replaces(&kept("", "Front Room"), &kept("CC:DD", "Front Room")));
        assert!(!replaces(&kept("", "Front Room"), &kept("", "Den")));
        // A television kept both ways is two, whatever its name.
        assert!(!replaces(&cast("0123abcd", "Front Room"), &kept("", "Front Room")));
    }

    fn cast(id: &str, name: &str) -> Kept {
        Kept { credentials: String::new(), speaks: Speaks::Cast, ..kept(id, name) }
    }

    /// An AirPlay pairing is written as it was before Chromecasts, and a
    /// Chromecast with every field that Olo asks for; written again by
    /// that Olo, it's a Chromecast still.
    #[test]
    fn an_olo_from_before_chromecasts_reads_and_writes_the_file() {
        #[derive(Serialize, Deserialize)]
        struct Before {
            device_id: String,
            name: String,
            credentials: String,
        }
        let missing: Kept = serde_json::from_str(r#"{"device_id":"AA:CC","name":"Hall"}"#).unwrap();
        assert_eq!(missing.speaks, Speaks::AirPlay);
        assert!(missing.proof().is_none());
        let all = [kept("AA:BB", "Front Room"), cast("0123abcd", "Den"), missing];
        let text = serde_json::to_string(&all).unwrap();
        assert_eq!(read(&text).unwrap(), all);
        let before: Vec<Before> = serde_json::from_str(&text).unwrap();
        assert!(Credentials::from_line(&before[2].credentials).is_none());
        assert!(older::Credentials::from_line(&before[2].credentials).is_none());
        let text = serde_json::to_string(&before).unwrap();
        let menus: Vec<olo_protocol::airplay::Paired> = serde_json::from_str(&text).unwrap();
        assert_eq!(menus[2].speaks, Speaks::AirPlay);
        let back = read(&text).unwrap();
        assert_eq!(back[2].speaks, Speaks::AirPlay, "a lost key turned Hall into a Chromecast");
        assert!(back[2].proof().is_none());
        assert_eq!(back, all);
    }

    /// A receiver there is the one kept by its id; by its name alone
    /// where that proves enough.
    #[test]
    fn which_one_answered() {
        let all = vec![kept("AA:BB", "Den"), cast("0123abcd", "Den"), cast("", "Attic")];
        let of = |speaks, id: &str, name: &str| known(all.clone(), speaks, id, name);
        assert_eq!(of(Speaks::AirPlay, "cc:dd", "Den"), Some(all[0].clone()));
        assert_eq!(of(Speaks::Cast, "0123ABCD", "Renamed"), Some(all[1].clone()));
        assert_eq!((of(Speaks::Cast, "99", "Den"), of(Speaks::Cast, "", "Den"), of(Speaks::Cast, "aa:bb", "Den")), (None, None, None));
        assert_eq!((of(Speaks::Cast, "99", "Attic"), of(Speaks::Cast, "", "Attic")), (Some(all[2].clone()), Some(all[2].clone())));
        // One from before AirPlay 2 that gave its key proves who it is, as
        // any AirPlay receiver does; one that kept it to itself can't, so
        // of its name another isn't it.
        let old = |receiver_key| older::Credentials { receiver_key, our_secret: [9; 32], code: "0042".into() }.to_line();
        for (key, proves) in [(Some([7; 32]), true), (None, false)] {
            let one = Kept { credentials: old(key), ..kept("AA:BB", "Den") };
            assert_eq!(one.proves(), proves);
            let of = |id: &str, name: &str| known(vec![one.clone()], Speaks::AirPlay, id, name).is_some();
            assert_eq!((of("aa:bb", "Renamed"), of("cc:dd", "Den"), of("", "Den")), (true, proves, proves));
        }
        let begun = |which: &str| beginning(all.clone(), which);
        assert_eq!((begun("D"), begun("attics")), (all[..2].to_vec(), vec![]));
    }

    /// A television kept both ways, told apart by its ids or as a
    /// Chromecast; its name alone is both.
    #[test]
    fn which_is_named() {
        let all = vec![kept("AA:BB", "Den"), cast("0123abcd", "Den"), cast("", "Attic")];
        let of = |which: &str| among(all.clone(), which);
        assert_eq!((of("aa:bb"), of("0123ABCD"), of("cast:den")), (vec![all[0].clone()], vec![all[1].clone()], vec![all[1].clone()]));
        assert_eq!((of("den"), of("cast:Attic"), of("Kitchen"), of("")), (all[..2].to_vec(), all[2..].to_vec(), vec![], vec![]));
    }
}

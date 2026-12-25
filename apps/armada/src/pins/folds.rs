//! The folds of a project's pins that this window keeps itself, where their host can't: a
//! list's with no id and what folds in a grid's cell, by their places, and with an older host
//! those it doesn't keep. They are the project's: left with it, and back as it is chosen
//! again. One kept by its place goes with what it folds as its pin changes.

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use olo_armada_proto::PinInfo;
use olo_armada_proto::pin_view::moved::{Moved, fold_at};
use olo_armada_proto::pin_view::section_ids;
use serde_json::Value;

use super::{PinsPane, find, rows};

/// A project's folds that the window keeps ([`PinsPane::sections_here`],
/// [`PinsPane::opened_here`]), and the pins they are of where it has those no more
/// ([`PinsPane::folds_of`]).
#[derive(Default)]
pub(crate) struct FoldsHere {
    sections: HashMap<(String, String), bool>,
    opened: HashSet<(String, String)>,
    of: Option<Vec<PinInfo>>,
}

/// A project's pins by name.
pub(super) fn by_name(pins: &[PinInfo]) -> HashMap<&str, &PinInfo> {
    pins.iter().map(|p| (p.name.as_str(), p)).collect()
}

impl PinsPane {
    /// The project's folds, as it is left: the next one's pins may have the same names.
    pub(crate) fn folds_left(&mut self) -> FoldsHere {
        FoldsHere { sections: std::mem::take(&mut self.sections_here), opened: std::mem::take(&mut self.opened_here), of: self.folds_of.take() }
    }

    /// Those of the project chosen, as they were left.
    pub(crate) fn folds_back(&mut self, folds: FoldsHere) {
        (self.sections_here, self.opened_here, self.folds_of) = (folds.sections, folds.opened, folds.of);
    }

    /// Whether the person has `pin`'s section `section` folded, whatever Find holds open; in a
    /// grid's cell, by its path there.
    pub(super) fn has_folded(&self, pin: &PinInfo, section: &Value, cell: Option<&[usize]>) -> bool {
        match cell {
            None => self.own_section_folded(pin, section),
            Some(path) => self.own_cell_folded(pin, section, path),
        }
    }

    /// The project's pins came: `now`, and `was` before, by name, those of `changed` changed since.
    /// The folds of a pin that is gone go with it (made again by that name, it is folded as
    /// its agent folds it), and each kept by its place is where what it folds is now, Find's
    /// too. What came there in its place is folded as its view says.
    pub(super) fn folds_placed(&mut self, was: &HashMap<&str, &PinInfo>, now: &HashMap<&str, &PinInfo>, changed: &HashSet<String>) {
        if self.sections_here.is_empty() && self.opened_here.is_empty() && self.find.is_none() {
            return;
        }
        self.sections_here.retain(|(pin, _), _| now.contains_key(pin.as_str()));
        let mut ids: HashMap<String, HashSet<String>> = HashMap::new();
        self.opened_here.retain(|(name, part)| {
            let Some(pin) = now.get(name.as_str()) else { return false };
            if part.is_empty() || part.starts_with(rows::LOCAL_FOLD) {
                return true;
            }
            match ids.entry(name.clone()) {
                Entry::Occupied(ids) => ids.into_mut(),
                Entry::Vacant(unread) => unread.insert(section_ids(&pin.view).into_iter().collect()),
            }
            .contains(part)
        });
        let mut kept: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for (pin, part) in self.sections_here.keys().chain(&self.opened_here).filter(|(pin, part)| part.starts_with(rows::LOCAL_FOLD) && changed.contains(pin)) {
            kept.entry(pin.clone()).or_default().insert(part.clone());
        }
        let finds = self.find.as_ref().and_then(find::PinFind::places).filter(|(pin, parts)| changed.contains(*pin) && !parts.is_empty());
        let finds = finds.map(|(pin, parts)| (pin.to_owned(), parts));
        if let Some((pin, parts)) = &finds {
            kept.entry(pin.clone()).or_default().extend(parts.iter().cloned());
        }
        for (name, parts) in kept {
            let Some(pin) = now.get(name.as_str()) else { continue };
            // (What of the pin moved where, looked for once for all of its folds.)
            let before = was.get(name.as_str()).copied();
            let mut moved = before.map(|p| Moved::new((&p.view, &p.data), (&pin.view, &pin.data)));
            let placed: HashMap<String, Option<String>> = parts
                .into_iter()
                .map(|part| {
                    let to = place_now(before.zip(moved.as_mut()), pin, &part);
                    (part, to)
                })
                .collect();
            // (All taken out, then put where they are: one may go where another was.)
            let mut taken = Vec::new();
            for (part, to) in placed.iter().filter(|(part, to)| to.as_ref() != Some(part)) {
                let key = (name.clone(), part.clone());
                taken.push((self.sections_here.remove(&key), self.opened_here.remove(&key), to));
            }
            for (folded, opened, to) in taken {
                let Some(to) = to else { continue };
                let key = (name.clone(), to.clone());
                if opened {
                    self.opened_here.insert(key.clone());
                }
                if let Some(folded) = folded {
                    self.sections_here.insert(key, folded);
                }
            }
            if let Some(find) = self.find.as_mut().filter(|_| finds.as_ref().is_some_and(|(pin, _)| *pin == name)) {
                find.placed = placed;
            }
        }
    }
}

/// What the fold of `pin` kept by its place as `part` is kept by now, by where what it folds
/// went since the pin was `before`: none where that is gone. (One not of the pin as it was is of
/// what is there now: opened as the pin was on its way.)
fn place_now(before: Option<(&PinInfo, &mut Moved)>, pin: &PinInfo, part: &str) -> Option<String> {
    let path = rows::local_path(part)?;
    let to = match before.filter(|(was, _)| fold_at(&was.view, &was.data, &path).is_some()) {
        Some((_, moved)) => moved.to(&path)?,
        None => path,
    };
    fold_at(&pin.view, &pin.data, &to).map(|fold| find::fold_key(&fold)).filter(|key| key.starts_with(rows::LOCAL_FOLD))
}

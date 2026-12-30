//! What the person told Olo Doctor to leave alone (Ben, 2026-11-07:
//! "each item can be ignored which puts it into an ignored section and
//! also has a button for each ignored item to still fix it if the user
//! changes their mind but it won't alert about ignored items or draw
//! attention to them"), any kind of finding, a suggestion as much as a
//! critical one. Kept by finding id, in the config folder: a look sets
//! what's ignored aside (`Report::set_aside`), so the counts, what's
//! checked, the tray's bag and the notifications leave it out, and the
//! window lists it last, quietly, with its fix and "Stop Ignoring".
//!
//! The file had two lists while Olo Suggestions was an app of its own
//! (`doctor`, `suggestions`): both are read as one, and the next change
//! writes them as one (`doctor`).

use std::{
    collections::BTreeSet,
    io,
    os::unix::fs::OpenOptionsExt as _,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Ignored {
    pub doctor: BTreeSet<String>,
    /// Olo Suggestions' own, from before it was folded into Doctor.
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub suggestions: BTreeSet<String>,
}

pub fn path() -> PathBuf {
    olo_xdg::config_dir().join("doctor-ignored.json")
}

pub fn load() -> Ignored {
    read(&path()).unwrap_or_default()
}

/// A scan can show every finding if the list is unreadable. An edit
/// must preserve the existing list, including both older sections.
fn read(path: &Path) -> io::Result<Ignored> {
    match std::fs::File::options().read(true).custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY).open(path) {
        Ok(file) if file.metadata()?.is_file() => Ok(serde_json::from_reader(io::BufReader::new(file))?),
        Ok(_) => Err(io::ErrorKind::InvalidInput.into()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Ignored::default()),
        Err(e) => Err(e),
    }
}

impl Ignored {
    /// Its ids, the two lists as one.
    fn ids(&self) -> BTreeSet<String> {
        self.doctor.union(&self.suggestions).cloned().collect()
    }

    /// With `id` ignored (`on`) or not, as one list.
    fn with(&self, id: &str, on: bool) -> Ignored {
        let mut ids = self.ids();
        if on {
            ids.insert(id.to_owned())
        } else {
            ids.remove(id)
        };
        Ignored { doctor: ids, suggestions: BTreeSet::new() }
    }
}

/// The ids ignored.
pub fn all() -> BTreeSet<String> {
    load().ids()
}

/// Ignore finding `id` (`on`), or stop.
pub fn set(id: &str, on: bool) -> io::Result<()> {
    let path = path();
    let old = read(&path)?;
    let new = old.with(id, on);
    if new == old {
        return Ok(());
    }
    olo_kit_base::store::write(&path, &serde_json::to_vec_pretty(&new)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Suggestions' list, from before, is read with Doctor's and written
    /// into it.
    #[test]
    fn the_two_lists_are_one() {
        let old: Ignored = serde_json::from_str(r#"{"doctor":["rtkit"],"suggestions":["tool:mise"]}"#).unwrap();
        assert_eq!(old.ids(), ["rtkit".to_owned(), "tool:mise".to_owned()].into());
        // Brought back, a suggestion leaves both lists.
        let new = old.with("tool:mise", false);
        assert_eq!(serde_json::to_string(&new).unwrap(), r#"{"doctor":["rtkit"]}"#);
        let new = old.with("brush-shell", true);
        assert_eq!(serde_json::to_string(&new).unwrap(), r#"{"doctor":["brush-shell","rtkit","tool:mise"]}"#);
    }
}

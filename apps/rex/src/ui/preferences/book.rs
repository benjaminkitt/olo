//! The workspace owns the presentation. Only the settings engine can
//! bind an item to a value, validate it and apply a change.

use super::{
    otalk::{self, Kind, Setting},
    panel,
};
use std::collections::{HashMap, HashSet};

/// An evaluated PreferenceBook. The order of both vectors is significant.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Book {
    pub title: String,
    /// "all" or the ID of the initial section to search.
    pub search: String,
    pub sections: Vec<Section>,
}

/// One search and reset scope. The ID stays the same across languages.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Section {
    pub id: String,
    pub title: String,
    /// Heading over related pages. An empty heading keeps the menu flat.
    pub category: String,
    pub items: Vec<Item>,
}

/// A label and an editor for one registered client.setting.* action.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    pub id: String,
    pub label: String,
    pub editor: Editor,
    pub keywords: String,
    pub detail: String,
}

/// PreferenceItem editor names. A palette editor can open the file picker
/// only for a light or dark terminal palette.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Editor {
    Switch,
    Choice,
    Slider,
    TabIcons,
    Text,
    Palette,
    Channels,
}

impl TryFrom<&str> for Editor {
    type Error = String;

    fn try_from(name: &str) -> Result<Self, Self::Error> {
        match name {
            "switch" => Ok(Self::Switch),
            "choice" => Ok(Self::Choice),
            "slider" => Ok(Self::Slider),
            "tab_icons" => Ok(Self::TabIcons),
            "text" => Ok(Self::Text),
            "palette" => Ok(Self::Palette),
            "channels" => Ok(Self::Channels),
            _ => Err("Unknown preference editor.".into()),
        }
    }
}

impl Editor {
    fn accepts(self, s: &Setting) -> bool {
        match (self, s.kind) {
            (Self::Switch, Kind::Switch(_)) | (Self::Choice, Kind::Choice(..)) | (Self::Slider, Kind::Number(..)) | (Self::Text, Kind::Text(_)) | (Self::Channels, Kind::Status(_)) => true,
            (Self::TabIcons, Kind::Number(..)) => s.id == "client.setting.interface.tabs.count",
            (Self::Palette, Kind::Text(_)) => matches!(s.id, "client.setting.themes.light.palette" | "client.setting.themes.dark.palette"),
            _ => false,
        }
    }
}

/// Install the built-in workspace's evaluated book. Pass an error if
/// evaluation failed or the book is missing. Invalid input withdraws
/// the old presentation. No preference values are read or changed.
pub fn install(book: Result<Book, String>) -> Result<(), String> {
    panel::install(book)
}

pub(super) struct Layout {
    pub source: Book,
    pub initial: Option<usize>,
    pub entries: Vec<Entry>,
}

pub(super) struct Entry {
    pub setting: &'static Setting,
    pub section: usize,
    item: usize,
}

fn caption(text: &str) -> bool {
    !text.trim().is_empty() && text.len() <= 512 && !text.chars().any(char::is_control)
}

fn optional(text: &str) -> bool {
    text.is_empty() || caption(text)
}

impl Book {
    fn bind(&self) -> Result<Vec<Entry>, String> {
        if !caption(&self.title) || self.sections.is_empty() || self.sections.len() > otalk::SETTINGS.len() {
            return Err("Preferences needs a title and sections.".into());
        }
        let mut pending: HashMap<_, _> = otalk::SETTINGS.iter().map(|s| (s.id, s)).collect();
        let mut sections = HashSet::new();
        let mut entries = Vec::with_capacity(pending.len());
        for (section, group) in self.sections.iter().enumerate() {
            if !caption(&group.id) || group.id == "all" || !sections.insert(group.id.as_str()) || !caption(&group.title) || !optional(&group.category) || group.items.is_empty() {
                return Err("Each preference section needs a unique ID, a title and at least one setting.".into());
            }
            for (item, row) in group.items.iter().enumerate() {
                let setting = pending.remove(row.id.as_str()).ok_or("Unknown or repeated preference ID.")?;
                if !caption(&row.label) || !optional(&row.keywords) || !optional(&row.detail) || !row.editor.accepts(setting) {
                    return Err(format!("Check the text and editor for {}.", setting.id));
                }
                entries.push(Entry { setting, section, item });
            }
        }
        // Existing layers can still supply the original 88-setting book.
        pending.remove(otalk::UNDO_LIMIT);
        if !pending.is_empty() {
            return Err("The workspace omits a client preference.".into());
        }
        if self.search != "all" && !sections.contains(self.search.as_str()) {
            return Err("The initial preference section is missing.".into());
        }
        Ok(entries)
    }

    /// Check every binding before mounting a workspace or offering a live edit.
    pub fn validate(&self) -> Result<(), String> {
        self.bind().map(|_| ())
    }
}

impl Layout {
    pub fn new(source: Book) -> Result<Self, String> {
        let entries = source.bind()?;
        let initial = source.sections.iter().position(|g| g.id == source.search);
        Ok(Self { source, initial, entries })
    }

    pub fn position(&self, id: &str) -> Option<usize> {
        self.entries.iter().position(|row| row.setting.id == id)
    }

    pub fn item(&self, index: usize) -> &Item {
        let row = &self.entries[index];
        &self.source.sections[row.section].items[row.item]
    }

    pub fn section(&self, index: usize) -> &Section {
        &self.source.sections[self.entries[index].section]
    }

    pub fn group(&self, index: usize) -> &[Entry] {
        let first = index - self.entries[index].item;
        &self.entries[first..first + self.section(index).items.len()]
    }
}

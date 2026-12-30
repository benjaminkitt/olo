//! The app chooses controls and their order. The vault owns all commands,
//! picker identities, selection and confirmation text.

use super::Page;
use olo_kit::parts::Part;
use std::collections::HashSet;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Tool {
    New,
    Passwords,
    Edit,
    Delete,
    Share,
    Access,
    ReviewAccess,
    Revoke,
    Sync,
    Pause,
    Resume,
    Hosts,
    History,
    SelectAll,
    SelectNone,
    Invert,
    Accept,
    Dismiss,
    Stop,
}

impl Tool {
    fn named(action: &str, rex: bool) -> Option<Self> {
        Some(match action {
            "new" => Self::New,
            "passwords" => Self::Passwords,
            "edit" => Self::Edit,
            "delete" => Self::Delete,
            "share" if rex => Self::Share,
            "access" if rex => Self::Access,
            "revoke" if rex => Self::Revoke,
            "sync" => Self::Sync,
            "hosts" if rex => Self::Hosts,
            "history" => Self::History,
            "select-all" => Self::SelectAll,
            "select-none" => Self::SelectNone,
            "invert" => Self::Invert,
            _ => return None,
        })
    }
}

/// The rows that appear on the entry page. The picker and grant controls
/// describe other pages and never take a place in this list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VaultSection {
    Search,
    Tools,
    Entries,
    Status,
}

impl VaultSection {
    /// The sample and the private view both follow the app's order.
    pub fn order<'a>(kinds: impl Iterator<Item = &'a str>) -> Vec<Self> {
        kinds
            .filter_map(|kind| match kind {
                "VaultSearch" => Some(Self::Search),
                "VaultTools" => Some(Self::Tools),
                "VaultEntries" => Some(Self::Entries),
                "VaultStatus" => Some(Self::Status),
                _ => None,
            })
            .collect()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Layout {
    pub(super) rex: bool,
    pub(crate) link_at_bottom: bool,
    pub(super) tools: Vec<Tool>,
    pub(super) pages: Vec<Page>,
    pub(super) sections: Vec<VaultSection>,
    pub(super) source: bool,
    pub(super) accounts: bool,
    pub(super) all_hosts: bool,
    pub(super) minutes: Vec<u64>,
    pub(super) always: bool,
    pub(super) custom: bool,
}

impl Layout {
    pub fn read(part: &Part) -> Result<Self, String> {
        let rex = part.kind == "RexVault";
        if !rex && part.kind != "VaultModel" {
            return Err("Choose VaultModel or RexVault.".into());
        }
        let mut link_at_bottom = true;
        let mut names = HashSet::new();
        let mut tools = vec![];
        let mut pages = vec![];
        let mut minutes = vec![];
        for child in &part.children {
            if !names.insert(child.kind.as_str()) {
                return Err(format!("Use one {} in the vault.", child.kind));
            }
            match child.kind.as_str() {
                "VaultLink" if rex => {
                    if let Some(position) = child.props.get("position") {
                        link_at_bottom = match position.as_str() {
                            Some("bottom") => true,
                            Some("top") => false,
                            _ => return Err("Choose bottom or top for VaultLink.".into()),
                        };
                    }
                }
                "VaultNavigation" => {
                    let order = child.props.get("pages").and_then(|v| v.as_array()).ok_or("Give VaultNavigation a list of pages.")?;
                    for name in order {
                        let page = name.as_str().and_then(Page::named).ok_or("Choose entries, access, hosts or history for VaultNavigation.")?;
                        if !rex && !matches!(page, Page::Entries | Page::History) {
                            return Err("VaultModel offers only entries and history.".into());
                        }
                        if pages.contains(&page) {
                            return Err("Use each vault page once.".into());
                        }
                        pages.push(page);
                    }
                    if !pages.contains(&Page::Entries) {
                        return Err("Include entries in VaultNavigation.".into());
                    }
                }
                "VaultScope" if rex => {}
                "VaultLifetime" if rex => {
                    for n in child.props.get("minutes").and_then(|v| v.as_array()).into_iter().flatten() {
                        let minute = n.as_u64().filter(|value| (1..=525600).contains(value)).ok_or("Choose a lifetime from 1 to 525600 minutes.")?;
                        if minutes.len() == 8 || minutes.contains(&minute) {
                            return Err("Offer up to eight different lifetimes.".into());
                        }
                        minutes.push(minute);
                    }
                }
                "VaultTools" => {
                    for entry in &child.children {
                        let tool = Tool::named(entry.string("action"), rex).ok_or("Choose a supported vault action.")?;
                        if tools.contains(&tool) {
                            return Err("Offer each vault action once.".into());
                        }
                        tools.push(tool);
                    }
                }
                "VaultEntries" | "VaultSearch" | "VaultStatus" | "PasswordPicker" => {}
                _ => return Err(format!("Move {} out of the vault.", child.kind)),
            }
        }
        if !names.contains("VaultEntries") || !names.contains("VaultStatus") || rex && !names.contains("VaultLink") {
            return Err("Include VaultEntries and VaultStatus. RexVault also needs VaultLink.".into());
        }
        if tools.contains(&Tool::Passwords) && !names.contains("PasswordPicker") {
            return Err("Include PasswordPicker to choose items from Passwords.".into());
        }
        if tools.contains(&Tool::Share) && (minutes.is_empty() || !names.contains("VaultScope") || !tools.contains(&Tool::Revoke) || !tools.contains(&Tool::Access)) {
            return Err("Sharing needs VaultScope, VaultLifetime, access and revoke.".into());
        }
        for (page, action) in [(Page::Access, Tool::Access), (Page::History, Tool::History), (Page::Hosts, Tool::Hosts)] {
            if pages.contains(&page) && !tools.contains(&action) {
                return Err(format!("Include a VaultAction for the {} page.", page.title()));
            }
        }
        let mut sections = VaultSection::order(part.children.iter().map(|child| child.kind.as_str()));
        if !names.contains("VaultTools") {
            // The host still needs room for Review Access, Stop and selection actions.
            let at = usize::from(sections.first() == Some(&VaultSection::Search));
            sections.insert(at, VaultSection::Tools);
        }
        let flag = |kind, key| part.find(kind).is_some_and(|p| p.flag(key));
        Ok(Self {
            rex,
            link_at_bottom,
            tools,
            pages,
            sections,
            source: flag("VaultEntries", "source"),
            accounts: flag("PasswordPicker", "account"),
            all_hosts: flag("VaultScope", "all_hosts"),
            minutes,
            always: flag("VaultLifetime", "always"),
            custom: flag("VaultLifetime", "custom"),
        })
    }
}

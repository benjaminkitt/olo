//! A saved check can switch to a page the opening preview never saw.
//! Check the app's declared choices on that page. The native host still
//! validates the full tree and owns every permission and private action.

use super::{J, Node, Res, stop};

pub(super) fn check(model: &Node) -> Res<()> {
    let rex = model.kind == "RexVault";
    let mut parts = Vec::new();
    let mut actions = Vec::new();
    let mut navigation = None;
    for part in &model.children {
        let kind = part.kind.as_str();
        if parts.contains(&kind) {
            return stop(format!("Use one {kind} in the vault."));
        }
        parts.push(kind);
        match kind {
            "VaultEntries" | "VaultSearch" | "VaultStatus" | "PasswordPicker" => {}
            "VaultNavigation" => {
                if !part.callbacks.is_empty() || part.props.keys().any(|k| !matches!(k.as_str(), "id" | "pages")) {
                    return stop("Give VaultNavigation only pages and an optional id.");
                }
                navigation = Some(part);
            }
            "VaultLink" if rex => {
                if part.props.get("position").is_some_and(|edge| !matches!(edge.as_str(), Some("bottom" | "top"))) {
                    return stop("Choose `bottom` or `top` for `VaultLink`.");
                }
            }
            "VaultScope" if rex => {}
            "VaultLifetime" if rex => {
                let choices = part.props.get("minutes").and_then(J::as_array).map(Vec::as_slice).unwrap_or_default();
                if choices.is_empty() || choices.len() > 8 || choices.iter().enumerate().any(|(i, m)| !m.as_u64().is_some_and(|v| (1..=525600).contains(&v)) || choices[..i].contains(m)) {
                    return stop("Give VaultLifetime one to eight different durations from 1 to 525600 minutes.");
                }
            }
            "VaultTools" => {
                if part.children.is_empty() {
                    return stop("Add a VaultAction or omit VaultTools.");
                }
                for button in &part.children {
                    if button.kind != "VaultAction" {
                        return stop("Put only VaultAction controls inside VaultTools.");
                    }
                    let command = button.props.get("action").and_then(J::as_str).unwrap_or_default();
                    match command {
                        "new" | "passwords" | "edit" | "delete" | "sync" | "history" | "select-all" | "select-none" | "invert" => {}
                        "share" | "access" | "revoke" | "hosts" if rex => {}
                        _ if rex => return stop("Choose a supported Rex command from guide VaultAction."),
                        _ => return stop("In VaultModel choose new, passwords, edit, delete, sync, history, select-all, select-none or invert."),
                    }
                    if actions.contains(&command) {
                        return stop("Offer each vault action once.");
                    }
                    actions.push(command);
                }
            }
            _ => return stop(format!("Move {kind} out of {}.", model.kind)),
        }
    }
    if !parts.contains(&"VaultEntries") || !parts.contains(&"VaultStatus") || rex && !parts.contains(&"VaultLink") {
        return stop("Include VaultEntries and VaultStatus. RexVault also needs VaultLink.");
    }
    if let Some(navigation) = navigation {
        if model.unavailable() || model.children.iter().any(|part| part.unavailable() || part.children.iter().any(Node::unavailable)) {
            return stop("Keep the vault controls and actions visible and enabled with VaultNavigation.");
        }
        let pages = navigation.props.get("pages").and_then(J::as_array).map(Vec::as_slice).unwrap_or_default();
        if !(1..=4).contains(&pages.len()) {
            return stop("Give VaultNavigation one to four pages including entries.");
        }
        let mut entries = false;
        for (i, page) in pages.iter().enumerate() {
            if pages[..i].contains(page) {
                return stop("Use each VaultNavigation page once.");
            }
            let name = page.as_str().unwrap_or_default();
            match name {
                "entries" => entries = true,
                "access" | "hosts" if !rex => return stop("VaultModel offers only entries and history in VaultNavigation."),
                "access" | "hosts" | "history" => {
                    if !actions.contains(&name) {
                        return stop(format!("Add a visible VaultAction for {name} or remove that page from VaultNavigation."));
                    }
                }
                _ => return stop("Choose entries, access, hosts or history for VaultNavigation."),
            }
        }
        if !entries {
            return stop("Include entries in VaultNavigation.");
        }
    }
    if actions.contains(&"passwords") && !parts.contains(&"PasswordPicker") {
        return stop("Include PasswordPicker to choose items from Passwords.");
    }
    if actions.contains(&"share") && (!parts.contains(&"VaultScope") || !parts.contains(&"VaultLifetime") || !actions.contains(&"access") || !actions.contains(&"revoke")) {
        return stop("Sharing needs VaultScope, VaultLifetime, access and revoke.");
    }
    Ok(())
}

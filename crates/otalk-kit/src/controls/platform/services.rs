//! Validate service layouts on the worker. The script receives ordinary
//! selection and progress events. Native controls own paths, credentials,
//! process identities and any operation that needs the user's approval.

use super::{Foundation, Node, Props as _};
use anyhow::{Result, ensure};
use olo_kit::parts::Part;

use std::{collections::HashSet, sync::Arc};

pub(super) fn provider(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "FolderModel" => "tracker",
        "MonitorModel" => "activity",
        "DisplayModel" => "rdp",
        "VaultModel" => "vault",
        "UsageModel" | "VolumePicker" => "diskusage",
        "CapturePreview" | "CaptureDestination" | "CaptureCaption" | "CaptureActions" | "CopyScreenshot" | "ScreenRecording" | "TakeScreenshot" | "SaveScreenshot" => "screenshot",
        _ => return None,
    })
}

pub(super) fn foundation(id: &str) -> Option<Foundation> {
    Some(match id {
        "tracker" => Foundation::Files,
        "activity" => Foundation::Activity,
        "rdp" => Foundation::RemoteDisplay,
        "diskusage" => Foundation::Storage,
        "screenshot" => Foundation::Capture,
        _ => return None,
    })
}

pub(crate) fn service_model(node: &Node) -> Option<Result<Arc<Part>>> {
    let id = provider(&node.kind)?;
    if id == "screenshot" && node.kind != "CapturePreview" {
        return None;
    }
    Some(read(node, id).map(Arc::new))
}

pub(crate) fn rex_vault(node: &Node) -> Result<olo_rex::vault_controls::Layout, String> {
    let tree = read(node, "vault").map_err(|e| e.to_string())?;
    olo_rex::vault_controls::Layout::read(&tree)
}

fn read(node: &Node, id: &str) -> Result<Part> {
    let kind = node.kind.as_str();
    if id == "vault" {
        ensure!(
            node.callbacks.is_empty() && node.props.keys().all(|key| matches!(key.as_str(), "grow" | "id") || kind == "RexVault" && key == "preview"),
            "Vault controls cannot read or send values."
        );
    }
    ensure!(node.callbacks.keys().all(|k| k == "change") && !node.flag("away") && !node.flag("hidden") && !node.flag("disabled"), "Keep {kind} visible and attach only its change handler.");
    for (k, v) in &node.props {
        let ok = match (kind, k.as_str()) {
            (_, "id" | "name" | "value") => v.as_str().is_some_and(|s| s.len() <= 1024 && !s.chars().any(char::is_control)),
            ("RexVault", "preview") => v.is_boolean(),
            (_, "grow") => v.as_f64().is_some_and(|g| (0.0..=1000.0).contains(&g)),
            (_, "hidden" | "away" | "disabled") => v == false,
            ("FolderModel", "mode") => matches!(v.as_str(), Some("list" | "icons" | "mini" | "columns")),
            ("FolderModel", "navigator") | ("UsageModel", "collector") | ("DisplayModel", "fit") | ("CapturePreview", "window" | "pointer" | "border") => v.is_boolean(),
            ("MonitorModel", "section") => v.as_str().is_some_and(|s| s.len() <= 64),
            ("MonitorModel", "sections") => v.as_array().is_some_and(|a| a.len() <= 32 && a.iter().all(|v| v.as_str().is_some_and(|s| s.len() <= 64))),
            ("UsageModel" | "VolumePicker", "action") => matches!(v.as_str(), Some("" | "volumes" | "up" | "scan-folder" | "stop" | "rescan")),
            ("DisplayModel", "resolution") => v.as_str().is_some_and(|s| otalk_lang::library::REMOTE_RESOLUTIONS.contains(&s)),
            ("CapturePreview", "delay" | "format") => v.is_i64(),
            ("CapturePreview", "filename") => v.is_string(),
            _ => false,
        };
        ensure!(ok, "Check {k} on {kind}.");
    }
    let mut count = 0;
    let mut seen = HashSet::new();
    let mut tree = read_part(node, id, &mut count, &mut seen, 0)?;
    tree.props.insert("provider".into(), id.into());
    match kind {
        "FolderModel" => ensure!(seen.contains("FolderItems"), "Include FolderItems in FolderModel."),
        "DisplayModel" => ensure!(olo_remote_display::valid_composition(&tree), "Keep the sign-in fields in order and include the computer name and Disconnect button."),
        "UsageModel" => ensure!(
            if tree.find("UsageSplit").is_some() {
                !tree.children.iter().any(|p| matches!(p.kind.as_str(), "UsageRings" | "UsageList"))
            } else {
                !(seen.contains("UsageList") && seen.contains("UsageRings"))
            },
            "Place UsageRings and UsageList together inside UsageSplit."
        ),
        "VaultModel" => {
            olo_rex::vault_controls::Layout::read(&tree).map_err(anyhow::Error::msg)?;
        }
        "MonitorModel" => olo_activity::validate_monitor(&tree).map_err(anyhow::Error::msg)?,
        _ => {}
    }
    Ok(tree)
}

fn read_part<'a>(node: &'a Node, provider: &str, count: &mut usize, seen: &mut HashSet<&'a str>, level: usize) -> Result<Part> {
    *count += 1;
    ensure!(level <= 6 && *count <= 128, "Use at most six levels and 128 controls in a monitor or desktop service.");
    let kind = node.kind.as_str();
    if level > 0 {
        ensure!(node.callbacks.is_empty(), "{kind} belongs to the native service. Put callbacks on the model.");
        ensure!(provider == "activity" || kind == "VaultAction" || seen.insert(kind), "Use {kind} once per service.");
        for (name, value) in &node.props {
            let ok = match (kind, name.as_str()) {
                (_, "id") => value.as_str().is_some_and(|s| s.len() <= 256 && !s.chars().any(char::is_control)),
                ("RemoteScreen", "view_only") | ("FolderLocation", "editable") | ("FolderItems", "fixed") | ("FolderCount", "selection") | ("UsageList", "files") | ("UsageCollector", "compact") => {
                    value.is_boolean()
                }
                ("VaultLink", "position") | ("VaultAction", "action") => value.is_string(),
                ("VaultEntries", "source") | ("PasswordPicker", "account") | ("VaultScope", "all_hosts") | ("VaultLifetime", "always" | "custom") => value.is_boolean(),
                ("VaultNavigation", "pages") => value.as_array().is_some_and(|a| (1..=4).contains(&a.len()) && a.iter().all(|v| v.is_string())),
                ("VaultLifetime", "minutes") => value.as_array().is_some_and(|a| !a.is_empty() && a.len() <= 8),
                ("UsageRings", "depth") => value.as_i64().is_some_and(|i| (1..=5).contains(&i)),
                _ => {
                    provider == "activity"
                        && match otalk_lang::bindings::Control::lookup(kind) {
                            Some(control) => {
                                let e = control.element();
                                e.args.iter().take(e.own).any(|a| a.name.as_ref() == name)
                            }
                            None => false,
                        }
                }
            };
            ensure!(ok, "Check {name} on the {kind} service control.");
        }
    }
    let allowed: &[&str] = match kind {
        "VaultModel" => &["VaultNavigation", "VaultTools", "VaultEntries", "VaultSearch", "VaultStatus", "PasswordPicker"],
        "RexVault" => &["VaultLink", "VaultNavigation", "VaultTools", "VaultEntries", "VaultSearch", "VaultStatus", "PasswordPicker", "VaultScope", "VaultLifetime"],
        "VaultTools" => &["VaultAction"],
        "FolderModel" => &["FolderItems", "FolderNavigator", "FolderStatus"],
        "FolderNavigator" => &["FolderBack", "FolderForward", "FolderUp", "FolderHome", "FolderLocation", "FolderRefresh", "FolderQuickLook", "FolderInfo"],
        "FolderStatus" => &["FolderCount", "FolderFreeSpace"],
        "UsageModel" => &["UsagePath", "UsageSplit", "UsageRings", "UsageList", "UsageDetails", "UsageStatus", "UsageGuide", "UsageCollector"],
        "UsageSplit" => &["UsageRings", "UsageList"],
        _ => &[],
    };
    if !allowed.is_empty() {
        ensure!(!node.children.is_empty(), "Put at least one control inside {kind}.");
    }
    let mut children = Vec::with_capacity(node.children.len().min(128));
    for child in &node.children {
        ensure!(matches!(provider, "rdp" | "activity") || allowed.contains(&child.kind.as_str()), "Move {} out of {kind}.", child.kind);
        children.push(read_part(child, provider, count, seen, level + 1)?);
    }
    Ok(Part { key: node.key.clone(), kind: kind.to_owned(), props: if level == 0 { Default::default() } else { node.props.clone() }, children })
}

/// A native child may emit only a selection from its public vocabulary.
/// In particular, never forward a path as the current selection.
pub(super) fn accepts(kind: &str, event: &str) -> bool {
    match kind {
        "FolderModel" => matches!(event, "columns" | "list" | "mini" | "icons" | "navigator-on" | "navigator-off" | "navigated"),
        "MonitorModel" => olo_activity::monitor_section(event),
        "DisplayModel" => matches!(event, "idle" | "connecting" | "certificate" | "authenticating" | "connected" | "failed"),
        "UsageModel" | "VolumePicker" => matches!(event, "handled" | "show-collector" | "volumes" | "scanning" | "scanning-inside" | "ready" | "ready-inside" | "busy"),
        "CapturePreview" => true,
        _ => false,
    }
}

pub(crate) fn capture_layout(view: &super::View) -> bool {
    fn walk(parent: &str, node: &Node, seen: &mut HashSet<String>) -> bool {
        let kind = node.kind.as_str();
        if node.flag("away") {
            return true;
        }
        if provider(kind) == Some("screenshot") {
            if !seen.insert(node.kind.clone()) {
                return false;
            }
            let button = matches!(kind, "TakeScreenshot" | "CopyScreenshot" | "SaveScreenshot" | "ScreenRecording");
            if button || kind == "CaptureCaption" {
                if parent != if button { "ActionBar" } else { "Panel" } || !node.children.is_empty() || !node.callbacks.is_empty() || node.props.keys().any(|p| p != "id") {
                    return false;
                }
            }
        }
        node.children.iter().all(|n| walk(kind, n, seen))
    }
    let mut seen = HashSet::new();
    view.nodes.iter().all(|n| walk("", n, &mut seen))
        && !(seen.contains("CaptureActions") && ["TakeScreenshot", "CopyScreenshot", "SaveScreenshot", "ScreenRecording"].iter().any(|k| seen.contains(*k)))
}

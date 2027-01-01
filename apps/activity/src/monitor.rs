//! Meter and process controls subscribe to the same sampling service.
//! OTalk owns the choice and order of controls. Only page changes cross
//! into the app. Samples and the process selection stay with this window.

use crate::{Activity, Section};
use olo_kit::{Cx, parts::Part};
use std::{collections::HashSet, sync::Arc};

pub fn monitor_section(name: &str) -> bool {
    Section::ALL.iter().any(|page| page.name() == name)
}

/// The standalone monitor requests a whole page. An OTalk layout
/// requests exactly the cards visible on the current page.
#[derive(Clone, Copy, Default)]
pub(super) struct Selection<'a>(pub Option<&'a Part>);

impl Selection<'_> {
    pub fn wants(self, kind: &str) -> bool {
        self.0.is_none_or(|part| part.kind == kind)
    }
    pub fn enabled(self, key: &str) -> bool {
        self.0.is_none_or(|part| enabled(part, key))
    }
}

pub(super) fn enabled(part: &Part, key: &str) -> bool {
    !part.props.contains_key(key) || part.flag(key)
}

pub(super) fn group(kind: &str) -> Option<Section> {
    Some(match kind {
        "ResourceGraph" | "ResourceValue" | "BusyProcesses" | "ResourceTile" | "ReadingGrid" => Section::Overview,
        "ProcessTools" | "ProcessList" | "ProcessStatus" | "ProcessActions" => Section::Processes,
        "ProcessorUse" | "ProcessorCores" | "ProcessorSpeeds" | "IdleStates" | "SystemLoad" => Section::Cpu,
        "MemoryUse" | "CompressedSwap" | "MemoryPressure" | "MemoryCounters" => Section::Memory,
        "DriveActivity" | "VolumeSpace" | "StoragePressure" => Section::Disks,
        "NetworkLinks" | "NetworkPrograms" | "NetworkConnections" => Section::Network,
        "GraphicsLoad" | "GraphicsReadings" | "GraphicsPrograms" => Section::Gpu,
        "DisplayFrames" | "FrameCapture" => Section::Displays,
        "PointerReports" | "TouchpadReports" | "InputCounts" => Section::Inputs,
        "CommandSuggestions" | "SuggestionLatency" | "SuggestionTraining" => Section::Ai,
        "BatteryLevel" | "FanSpeeds" | "SensorReadings" => Section::Sensors,
        "ComputerInfo" | "ResourcePressure" | "KernelSettings" => Section::System,
        "SupervisorStatus" | "SupervisorFindings" | "BackgroundJobs" => Section::Supervisor,
        "GraphCollection" => Section::Graphs,
        _ => return None,
    })
}

fn unit(source: &str) -> Option<crate::sample::Unit> {
    use crate::sample::Unit::*;
    Some(match source {
        "cpu" | "cpu-user" | "cpu-system" | "cpu-iowait" | "gpu-busy" | "battery" | "psi-cpu" | "psi-memory" | "psi-memory-full" | "psi-io" | "psi-io-full" => Percent,
        "memory" | "cached" | "swap" => Bytes,
        "net-rx" | "net-tx" | "disk-read" | "disk-write" => Rate,
        "battery-power" | "gpu-power" => Watts,
        "cpu-freq" => Megahertz,
        "load" => Load,
        _ => return None,
    })
}

fn range(p: &Part, key: &str, from: f32, to: f32) -> Result<(), String> {
    if p.number(key).is_some_and(|v| !(from..=to).contains(&v)) {
        return Err(format!("Choose {key} from {from} to {to} for {}.", p.kind));
    }
    Ok(())
}

pub fn validate_monitor(tree: &Part) -> Result<(), String> {
    let mut names = HashSet::new();
    let mut tiles = HashSet::new();
    let mut count = 0;
    let mut check_tile = |p: &Part| {
        let source = p.string("source");
        if p.kind != "ResourceTile" || !p.children.is_empty() || !matches!(source, "CPU" | "Memory" | "Network" | "Disks" | "GPU" | "Sensors") {
            return Err("Choose CPU, Memory, Network, Disks, GPU or Sensors for ResourceTile.".to_owned());
        }
        if !tiles.insert(source.to_owned()) {
            return Err(format!("Use one ResourceTile for {source}."));
        }
        Ok(())
    };
    for p in &tree.children {
        let kind = p.kind.as_str();
        if !matches!(kind, "ResourceTile" | "ResourceGraph" | "ResourceValue" | "ReadingGrid") && !names.insert(kind) {
            return Err(format!("Use one {kind} in a monitor."));
        }
        if kind == "MonitorNavigation" {
            range(p, "width", 132., 296.)?;
            continue;
        }
        count += 1;
        let Some(_) = group(kind) else { return Err(format!("{kind} cannot go directly in MonitorModel.")) };
        match kind {
            "ReadingGrid" => {
                range(p, "columns", 1., 4.)?;
                if p.children.is_empty() {
                    return Err("Put ResourceTile controls in ReadingGrid.".into());
                }
                for child in &p.children {
                    check_tile(child)?
                }
            }
            "ResourceTile" => check_tile(p)?,
            "ResourceGraph" => {
                range(p, "height", 36., 420.)?;
                let keys = p.props.get("sources").and_then(|v| v.as_array()).ok_or("Choose a list of sources for ResourceGraph.")?;
                if !(1..=8).contains(&keys.len()) {
                    return Err("Choose one to eight readings for ResourceGraph.".into());
                }
                let mut unique = HashSet::new();
                let mut scale = None;
                for key in keys {
                    let source = key.as_str().unwrap_or_default();
                    let u = unit(source).ok_or_else(|| format!("Unknown monitor reading “{source}”."))?;
                    if scale.replace(u).is_some_and(|prev| prev != u) || !unique.insert(source) {
                        return Err("Use different readings with the same unit in a ResourceGraph.".into());
                    }
                }
            }
            "ResourceValue" if unit(p.string("source")).is_none() => return Err("Choose a known source for ResourceValue.".into()),
            "BusyProcesses" => range(p, "rows", 1., 12.)?,
            "ProcessTools" | "ProcessActions" => {
                for c in &p.children {
                    if !matches!(
                        (kind, c.kind.as_str()),
                        ("ProcessTools", "ProcessSearch" | "ProcessFilters" | "ProcessTree") | ("ProcessActions", "InspectProcess" | "QuitProcess" | "ForceQuitProcess")
                    ) || !names.insert(&c.kind)
                        || !c.children.is_empty()
                    {
                        return Err(format!("Check {} in {kind}.", c.kind));
                    }
                }
            }
            _ if !p.children.is_empty() => return Err(format!("{kind} takes no child controls.")),
            _ => {}
        }
    }
    if count == 0 {
        return Err("Add a reading, graph or process list to MonitorModel.".into());
    }
    if names.contains("GraphCollection") && count != 1 {
        return Err("Give GraphCollection the whole content area. Use ResourceGraph alongside other readings.".into());
    }
    if (names.contains("ProcessActions") || names.contains("ProcessTools")) && !names.contains("ProcessList") {
        return Err("Show ProcessList with its controls.".into());
    }
    Ok(())
}

impl Activity {
    pub fn set_composition(&mut self, tree: Option<Arc<Part>>, cx: &mut Cx<Self>) {
        let Some(browser) = &mut self.browser else { return };
        if browser.tree == tree {
            return;
        }
        browser.card_scrolls.clear();
        browser.tree = tree;
        self.wants_changed();
        cx.invalidate();
    }

    pub(super) fn layout(&self) -> Option<&Part> {
        self.browser.as_ref()?.tree.as_deref()
    }

    pub(super) fn wants_section(&self, section: Section) -> bool {
        self.layout().map_or_else(|| self.settings.section == section, |layout| layout.children.iter().any(|p| group(&p.kind) == Some(section)))
    }
}

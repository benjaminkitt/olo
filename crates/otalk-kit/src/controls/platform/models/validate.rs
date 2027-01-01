//! Validate the complete model on the worker before changing a live
//! editor. Only the outer mode callback stays in OTalk. A part describes
//! a control and never carries a callback, a path or a command to run.

use super::catalog::{PROVIDERS, Provider};
use crate::{Foundation, controls::Props as _};
use anyhow::{Result, bail, ensure};
use olo_kit::parts::Part;
use otalk_lang::{
    bindings::Control,
    library::{Children, check_document_mode, valid_context_label},
};
use otalk_runtime::Node;
use serde_json::Value;
use std::{collections::HashSet, sync::Arc};

pub(super) fn provider(node: &Node) -> Option<&'static Provider> {
    (node.kind == "DocumentModel").then(|| PROVIDERS.iter().find(|p| p.id == node.string("provider"))).flatten()
}

fn integer(value: &Value, min: i32, max: i32) -> bool {
    value.as_f64().is_some_and(|v| v.fract() == 0.0 && (f64::from(min)..=f64::from(max)).contains(&v))
}

fn word(value: &str) -> bool {
    (1..=64).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

// A part's own arguments come from its language signature. Common
// layout modifiers are opt-in. Negative offsets, overlapping controls,
// gestures and arbitrary colors cannot disguise a native command.
fn property(kind: &str, key: &str, value: &Value) -> bool {
    match (kind, key) {
        (_, "id") => value.as_str().is_some_and(|s| s.len() <= 256 && !s.chars().any(char::is_control)),
        ("ToolButton", "command" | "icon") => value.is_string(),
        ("ToolButton", "toggle") => value.is_boolean(),
        ("ToolButton" | "SavedLogin", _) => false,
        (_, "name") => value.as_str().is_some_and(valid_context_label),
        (_, "grow") => value.as_f64().is_some_and(|n| (0.0..=64.0).contains(&n)),
        ("DocumentModel" | "Row" | "Column", "gap") => integer(value, 0, 64),
        ("Row", "wrap") => value.is_boolean(),
        ("Text", "content") => value.as_str().is_some_and(|s| s.len() <= 1024 && !s.chars().any(|c| c.is_control() && c != '\n')),
        ("Text", "emphasis" | "mono" | "digits") => value.is_boolean(),
        ("Text", "style") => matches!(value.as_str(), Some("body" | "heading" | "caption" | "title" | "figure")),
        ("Icon", "icon") => value.as_str().is_some_and(word),
        ("ToolStrip", "scope") => matches!(value.as_str(), Some("" | "field" | "selection")),
        ("ToolStrip" | "Row" | "Column" | "Space" | "Line" | "Text" | "Icon", _) => false,
        ("ConnectionPicker", "span") => integer(value, 96, 480),
        ("SqlEditor", "lines") => integer(value, 1, 16),
        ("BitmapSwatches", "rows") | ("FontProof", "columns") => integer(value, 1, 4),
        ("SelectionGain", "db") => integer(value, -36, 24),
        ("EqualizerBand", "db") => integer(value, -24, 24),
        ("CompressorThreshold", "db") => integer(value, -60, 0),
        ("CompressorRatio", "ratio") => integer(value, 1, 20),
        ("NoiseFloor", "db") => integer(value, -90, -12),
        ("SilenceDuration", "ms") => integer(value, 100, 3000) && value.as_f64().is_some_and(|ms| ms % 50. == 0.),
        _ => Control::lookup(kind).is_some_and(|c| {
            let spec = c.element();
            spec.args[..spec.own].iter().any(|a| a.name.as_ref() == key) && (value.is_boolean() || value.as_str().is_some_and(word))
        }),
    }
}

const AUDIO_ACTIONS: &str = "new-recording open import save save-as export trim show-input devices clear-clipping new-track remove-track fade-in fade-out gain normalize tone compress noise silence route reset-fx go marker remove-marker next-marker previous-marker library-folder refresh-library open-recording transcribe split join cut copy paste delete undo redo zoom-in zoom-out zoom-fit zoom-selection";
const SHEET_ACTIONS: &str = "bold italic underline borders align-left align-center align-right general number currency percent date apply-format clear-format rename-sheet duplicate-sheet add-sheet delete-sheet define-name remove-name resize-cells freeze unfreeze freeze-row freeze-column insert-rows delete-rows row-up row-down hide-rows show-rows insert-columns delete-columns column-left column-right hide-columns show-columns sort-asc sort-desc filter clear-filter rules pivot apply-rule remove-rule find-again find-previous replace replace-all create-pivot refresh-pivot add-chart change-chart remove-chart use-area apply-page print export-pdf fill-down fill-right recalculate";

// A list of panel pages or channels may repeat. Two views of the same
// native editor or field cannot safely share focus or a drag.
fn identity<'a>(provider: &Provider, n: &'a Node) -> Result<&'a str> {
    let choice = |arg: &str, words: &str| -> Result<&'a str> {
        let val = n.string(arg);
        ensure!(words.split_ascii_whitespace().any(|word| word == val), "Choose a supported {arg} for {}.", n.kind);
        Ok(val)
    };
    match n.kind.as_str() {
        "VectorTool" => choice("tool", "select rectangle ellipse diamond line arrow text pen nodes elbow pan library guides"),
        "VectorPanel" => choice("section", "properties layers pages history shapes templates"),
        "VectorSymbols" => choice("collection", "flowchart network architecture"),
        "VectorTemplate" => choice("preset", "approval office web mountain flower"),
        "AudioButton" => choice("command", AUDIO_ACTIONS),
        "EqualizerBand" => choice("band", "low middle high"),
        "ChannelRouting" => Ok(if n.flag("selection") { "selection" } else { "track" }),
        "FormulaAction" => choice("function", "sum average count min max"),
        "SheetCommand" => choice("command", SHEET_ACTIONS),
        "ComparisonSource" => choice("side", "left right base"),
        "DiffEditor" => choice("side", "left right result"),
        "MergeChoice" => choice("choice", "left right both base"),
        "ComparedImage" => choice("side", "left right both"),
        "ComparisonSetting" => choice("option", "ignore-spaces ignore-case ignore-endings words syntax numbers sync-scroll changes-only automatic fold"),
        "ComparisonPattern" => choice("kind", "ignore include exclude"),
        "GitRevision" | "FolderCopyPreview" => choice("side", "left right"),
        "DataGrid" => {
            choice("source", "records columns results")?;
            Ok("")
        }
        "FontPanel" => choice("page", "families typography collections pins history filters"),
        "BitmapPanel" => choice("section", "layers brush color effects history navigator"),
        "BitmapTool" => choice("tool", "brush pixel line box erase fill pick select move ellipse lasso wand color gradient airbrush clone smudge text pan"),
        "InkChannel" => choice("channel", "hue saturation value"),
        "BitmapAction" => {
            let cmd = n.string("command");
            ensure!(provider.tools.iter().any(|&(name, _, _)| name == cmd), "Choose a supported Paint action.");
            Ok(cmd)
        }
        _ => Ok(""),
    }
}

struct Tree<'a> {
    provider: &'static Provider,
    path: Vec<&'a str>,
    leaves: HashSet<(&'a str, &'a str, bool)>,
    count: usize,
    strips: usize,
}

impl<'a> Tree<'a> {
    // Check the parent as well as the provider. Putting the page inside
    // a collapsible inspector, for example, could hide the only editor.
    fn placement(&self, n: &Node) -> bool {
        let kind = n.kind.as_str();
        let direct = self.path.last().copied().unwrap_or("DocumentModel");
        let owner = self.path.iter().rev().copied().find(|p| !matches!(*p, "Row" | "Column")).unwrap_or("DocumentModel");
        if self.provider.host == Foundation::WaveEditor {
            if direct == "AudioTransport" {
                return matches!(kind, "RecordButton" | "PlaybackButton" | "StopButton" | "PauseRecording" | "RepeatPlayback" | "PlaybackSpeed" | "RecordingLevels" | "AudioButton" | "Space");
            }
            if direct == "AudioWorkspace" {
                return matches!(kind, "TrackTimeline" | "AudioInspector");
            }
            if kind == "AudioWorkspace" {
                return owner == "DocumentModel"
                    && match n.children.as_slice() {
                        [t] => t.kind == "TrackTimeline",
                        [i, t] => i.kind == "AudioInspector" && t.kind == "TrackTimeline",
                        _ => false,
                    };
            }
            if matches!(kind, "AudioTransport" | "ToolStrip" | "RecordingStatus" | "AudioNotice" | "AudioZoom") {
                return owner == "DocumentModel";
            }
            if matches!(kind, "RecordButton" | "PlaybackButton" | "StopButton" | "PauseRecording" | "RepeatPlayback" | "PlaybackSpeed" | "RecordingLevels" | "TrackTimeline" | "AudioInspector") {
                return false;
            }
            if self.provider.controls.contains(&kind) {
                return owner == "AudioInspector";
            }
        }
        match kind {
            "ToolStrip" => (owner == "DocumentModel" || direct == "VectorPickers") && (n.string("scope").is_empty() || direct == "VectorPickers"),
            "VectorPage" => owner == "DocumentModel" || direct == "VectorDesk",
            "VectorPickers" | "VectorDesk" | "VectorStatus" | "BitmapDesk" | "BitmapStatus" | "ComparisonArea" | "SheetSplit" | "FontSplit" | "DatabaseSplit" => owner == "DocumentModel",
            "VectorInspector" | "VectorPalette" => direct == "VectorDesk",
            "VectorPanel" => direct == "VectorInspector",
            "VectorTool" => direct == "VectorPalette",
            "VectorStroke" | "VectorWidth" | "VectorFill" | "VectorZoom" => direct == "VectorPickers",
            "ArtboardPicker" | "VectorFileStatus" | "VectorDimensions" => direct == "VectorStatus",
            "VectorGeometry" | "VectorColors" | "VectorEffects" | "VectorType" | "VectorLayers" | "VectorLayerOrder" | "VectorObjects" | "ArtboardSize" | "ArtboardOrder" | "ArtboardGuides"
            | "VectorHistory" | "VectorSymbols" | "VectorTemplate" => owner == "VectorPanel",
            "BitmapSurface" => owner == "DocumentModel" || direct == "BitmapDesk",
            "BitmapInspector" | "BitmapToolbox" => direct == "BitmapDesk",
            "BitmapPanel" => direct == "BitmapInspector",
            "BitmapTool" => direct == "BitmapToolbox",
            "SheetGrid" => matches!(owner, "DocumentModel" | "SheetSplit"),
            "SheetInspector" => direct == "SheetSplit",
            "FontProof" => matches!(owner, "DocumentModel" | "FontSplit"),
            "FontPanel" => direct == "FontSplit",
            "DatabaseStart" => n.children.is_empty() || n.flag("server") && matches!(n.children.as_slice(), [choice] if choice.kind == "SavedLogin"),
            "SavedLogin" => direct == "DatabaseStart",
            "DataGrid" => matches!(owner, "DocumentModel" | "DatabaseSplit"),
            "ComparisonInspector" => direct == "ComparisonArea",
            "DiffEditor" | "FolderEntries" | "DiffLines" | "ComparedImage" => owner == "ComparisonArea",
            _ => true,
        }
    }

    fn part(&mut self, n: &'a Node) -> Result<Part> {
        self.count += 1;
        ensure!(self.count <= 256 && self.path.len() < 16, "Use a smaller set of document controls.");
        ensure!(n.callbacks.is_empty(), "Keep script callbacks outside DocumentModel.");
        let kind = n.kind.as_str();
        ensure!(self.placement(n), "Check where {kind} appears in the {} document.", self.provider.id);
        let strip = self.path.last() == Some(&"ToolStrip");
        if strip {
            ensure!(matches!(kind, "ToolButton" | "Line" | "Space"), "Use only ToolButton, Space and Line in a ToolStrip.");
        }
        let group = match kind {
            "Row" | "Column" => true,
            "Text" | "Icon" | "Space" | "Line" => false,
            "ToolStrip" => {
                self.strips += 1;
                ensure!(self.strips <= 4 && n.children.len() <= 64, "Use up to four toolbars of at most 64 controls each.");
                let mut buttons = HashSet::new();
                for button in n.children.iter().filter(|b| b.kind == "ToolButton") {
                    ensure!(buttons.insert(button.string("command")) && buttons.len() <= 32, "Use up to 32 different commands on a toolbar.");
                }
                true
            }
            "ToolButton" => {
                let tool = (n.string("command"), n.string("icon"), n.flag("toggle"));
                ensure!(strip && self.provider.tools.contains(&tool), "Choose a tool, icon and toggle setting offered by this editor.");
                false
            }
            _ => {
                ensure!(self.provider.controls.contains(&kind), "{} does not belong to this document model.", kind);
                let footer = matches!(kind, "BitmapDimensions" | "BitmapAction") && self.path.contains(&"BitmapStatus");
                ensure!(self.leaves.insert((kind, identity(self.provider, n)?, footer)), "This editor already has that {kind}.");
                let Some(control) = Control::lookup(kind) else { bail!("Unknown document part {kind}.") };
                control.element().children == Children::View
            }
        };
        ensure!(group || n.children.is_empty(), "Keep {kind} free of child controls.");
        for (key, v) in &n.props {
            ensure!(property(kind, key, v), "Check the {key} setting on {kind}.");
        }
        self.path.push(kind);
        let children = n.children.iter().map(|child| self.part(child)).collect::<Result<_>>()?;
        self.path.pop();
        Ok(Part { kind: n.kind.clone(), key: n.key.clone(), props: n.props.clone(), children })
    }
}

pub(super) fn read(root: &Node) -> Result<Arc<Part>> {
    let Some(p) = provider(root) else { bail!("Choose a supported document provider.") };
    check_document_mode(p.id, root.string("mode")).map_err(anyhow::Error::msg)?;
    ensure!(
        root.callbacks.len() == 1 && root.callbacks.contains_key("change") && !root.flag("hidden") && !root.flag("away") && !root.flag("disabled"),
        "A document needs one visible model with a change callback."
    );
    for (k, v) in &root.props {
        ensure!(matches!(k.as_str(), "provider" | "mode" | "value" | "away" | "hidden" | "disabled") || property("DocumentModel", k, v), "Check the {k} setting on DocumentModel.");
    }
    let mut tree = Tree { provider: p, path: vec![], leaves: HashSet::new(), count: 0, strips: 0 };
    let children = root.children.iter().map(|child| tree.part(child)).collect::<Result<Vec<_>>>()?;
    let present = |part: &str| tree.leaves.iter().any(|(k, _, _)| *k == part);
    ensure!(present(p.primary), "Include one {} in the {} model.", p.primary, p.id);
    if p.host == Foundation::WaveEditor {
        ensure!(!present("RecordButton") || present("StopButton"), "Keep StopButton available with RecordButton.");
    }
    let props = root.props.iter().filter(|(k, _)| matches!(k.as_str(), "provider" | "name" | "gap" | "grow")).map(|(k, v)| (k.clone(), v.clone())).collect();
    Ok(Arc::new(Part { kind: root.kind.clone(), key: root.key.clone(), props, children }))
}

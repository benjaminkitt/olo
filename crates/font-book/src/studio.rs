//! The specimen is a draft. Its history and recovery record contain no
//! file names, installation requests, font bytes or user library changes.

use std::{path::PathBuf, sync::Arc};

use olo_kit::{
    Cx, ScrollHandle, WindowCx, tr, undo,
    widgets::{Front, SidePane},
    words,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{Workspace, library::Font, preview, text::Options};

pub const ROLES: [&str; 4] = ["Heading", "Paragraph", "Interface", "Code"];
pub const EXAMPLES: [&str; 4] =
    [preview::SAMPLE, "From the ferry we could see the whole city. Sunlight reflected off the upper floors and the last of the fog lifted from the bay.", "Open Recent", "let total = price * 1.08;"];
pub const PANELS: [&str; 6] = ["Families", "Typography", "Collections", "Compare", "History", "Filters"];
pub const MAX_TEXT: usize = 1024;
pub const LANGUAGE_SAMPLE: &str = "Café Αθήνα Москва 東京";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Pin {
    pub key: String,
    pub title: String,
    pub weight: u16,
    pub options: Options,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Draft {
    pub samples: [String; 4],
    pub role: usize,
    pub size: u16,
    pub ui_size: u16,
    pub body_size: u16,
    pub weight: u16,
    pub options: Options,
    pub pins: Vec<Pin>,
}

impl Default for Draft {
    fn default() -> Self {
        Self { samples: Default::default(), role: 0, size: 28, ui_size: 14, body_size: 16, weight: 400, options: Options::default(), pins: Vec::new() }
    }
}

fn valid_text(s: &str, limit: usize) -> bool {
    s.chars().count() <= limit && !s.chars().any(char::is_control)
}

fn valid_options(options: &Options) -> bool {
    let tag = |s: &str| s.len() == 4 && s.bytes().all(|b| b.is_ascii_graphic() || b == b' ');
    options.axes.len() <= 32
        && options.axes.iter().all(|(k, v)| tag(k) && v.is_finite() && v.abs() <= 65536.)
        && (options.alternate.is_empty() || tag(&options.alternate))
        && (options.numerals.is_empty() || tag(&options.numerals))
}

impl Draft {
    pub fn size_for(&self, mode: preview::Mode) -> u16 {
        match mode {
            preview::Mode::Interface => self.ui_size,
            preview::Mode::Pair if self.role == 1 => self.body_size,
            _ => self.size,
        }
    }

    pub fn set_size(&mut self, mode: preview::Mode, size: u16) {
        match mode {
            preview::Mode::Interface => self.ui_size = size,
            preview::Mode::Pair if self.role == 1 => self.body_size = size,
            _ => self.size = size,
        }
    }

    pub fn decode(value: &Value) -> Option<Self> {
        if !value["samples"].is_array() {
            return None;
        }
        let draft: Self = serde_json::from_value(value.clone()).ok()?;
        if draft.role >= ROLES.len()
            || ![draft.size, draft.ui_size, draft.body_size].iter().all(|n| preview::SIZES.contains(n))
            || !(1..=1000).contains(&draft.weight)
            || !draft.samples.iter().all(|s| valid_text(s, MAX_TEXT))
            || !valid_options(&draft.options)
            || draft.pins.len() > 3
            || draft.pins.iter().any(|p| p.key.len() > 72 || !valid_text(&p.title, 340) || !valid_options(&p.options) || !(1..=1000).contains(&p.weight))
        {
            return None;
        }
        Some(draft)
    }

    pub fn pin(&self, font: &Font) -> Pin {
        Pin { key: font.key.clone(), title: format!("{} {}", font.family, font.style), weight: self.weight, options: self.options.clone() }
    }

    pub fn text(&self, role: usize) -> &str {
        if self.samples[role].is_empty() { words::tr(EXAMPLES[role]) } else { &self.samples[role] }
    }
}

/// A layer can ask for a proof. Only Use Sample writes it into the draft.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Preset {
    Languages,
    Figures,
    Editorial,
}

impl Preset {
    pub fn parse(mode: &str) -> Option<Self> {
        match mode {
            "compare:languages" => Some(Self::Languages),
            "compare:figures" => Some(Self::Figures),
            "pair:editorial" => Some(Self::Editorial),
            _ => None,
        }
    }

    pub fn mode(self) -> preview::Mode {
        match self {
            Self::Editorial => preview::Mode::Pair,
            _ => preview::Mode::Compare,
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::Languages => "Compare Languages",
            Self::Figures => "Tabular Numbers",
            Self::Editorial => "36 pt / 16 pt",
        }
    }

    pub fn apply(self, draft: &mut Draft) {
        draft.role = 0;
        match self {
            Self::Languages => {
                draft.samples[0] = LANGUAGE_SAMPLE.to_owned();
                draft.size = 24;
            }
            Self::Figures => {
                draft.samples[0] = "11.11   88.88   62.49".to_owned();
                draft.size = 24;
                draft.options.numerals = "tnum".to_owned();
                for pin in &mut draft.pins {
                    pin.options.numerals = "tnum".to_owned();
                }
            }
            Self::Editorial => {
                draft.samples[0] = words::tr("The night ferry").to_owned();
                draft.size = 36;
                draft.body_size = 16;
            }
        }
    }
}

pub struct Studio {
    pub preset: Option<(Preset, preview::Mode)>,
    pub draft: Draft,
    pub history: undo::History<Arc<Draft>>,
    pub pane: SidePane,
    pub panel: usize,
    pub scroll: ScrollHandle,
    pub clean_view: bool,
    pub revision: u64,
    pub recovered: bool,
}

impl Default for Studio {
    fn default() -> Self {
        Self {
            draft: Draft::default(),
            preset: None,
            history: undo::History::default(),
            pane: SidePane::new(248., 218.).first(Front::Rest),
            panel: 0,
            scroll: ScrollHandle::new(),
            clean_view: false,
            revision: 0,
            recovered: false,
        }
    }
}

impl Studio {
    pub fn edit(&mut self, name: &str, group: Option<&str>, update: impl FnOnce(&mut Draft)) {
        let previous = self.draft.clone();
        update(&mut self.draft);
        if previous != self.draft {
            if let Some(group) = group {
                self.history.done_merging(group, name, Arc::new(previous), |_, _| {});
            } else {
                self.history.done(name, Arc::new(previous));
            }
            self.revision = self.revision.wrapping_add(1);
        }
    }

    fn step(&mut self, redo: bool) -> bool {
        let (step, purpose) = if redo { (self.history.take_redo(), undo::Purpose::Redo) } else { (self.history.take_undo(), undo::Purpose::Undo) };
        let Some(step) = step else { return false };
        let previous = std::mem::replace(&mut self.draft, Arc::unwrap_or_clone(step.change));
        self.history.record(purpose, step.name, Arc::new(previous));
        self.revision = self.revision.wrapping_add(1);
        true
    }
}

impl Workspace {
    pub fn document_paths(&self) -> Vec<PathBuf> {
        self.opened.first().map(|f| f.path.clone()).into_iter().collect()
    }

    pub fn recovery_revision(&self, _cx: &WindowCx) -> Option<u64> {
        (self.studio.recovered || self.studio.history.can_undo()).then_some(self.studio.revision)
    }

    pub fn recovery(&self, _cx: &WindowCx) -> Box<dyn FnOnce() -> Value + Send> {
        let draft = self.studio.draft.clone();
        let face = self.selected.as_ref().or(self.hidden.as_ref()).map(|f| f.key.clone());
        Box::new(move || json!({"draft":draft,"face":face}))
    }

    pub fn recover(&mut self, state: &Value, cx: &mut Cx<Self>) -> bool {
        let Some(draft) = Draft::decode(&state["draft"]) else { return false };
        self.studio.draft = draft;
        self.studio.recovered = true;
        self.studio.revision = self.studio.revision.wrapping_add(1);
        self.studio.history.clear();
        if let Some(key) = state["face"].as_str().filter(|s| s.len() <= 72) {
            self.wanted = Some(crate::Wanted::Identity(key.to_owned(), self.studio.draft.weight));
            self.filter(cx);
        }
        self.sync_sample(cx);
        true
    }

    pub fn distraction_free(&mut self, enabled: bool, cx: &mut Cx<Self>) {
        self.studio.clean_view = enabled;
        cx.invalidate();
    }

    pub(super) fn finish_preset(&mut self, apply: bool, cx: &mut Cx<Self>) {
        let Some((preset, previous)) = self.studio.preset.take() else {
            return;
        };
        if apply {
            self.studio.edit("Use Sample", None, |draft| preset.apply(draft));
            self.sync_sample(cx);
        } else {
            self.mode = previous;
            self.scroll = ScrollHandle::new();
            cx.invalidate();
        }
        cx.emit(self.mode.id().to_owned());
    }

    pub(super) fn sync_sample(&mut self, cx: &mut Cx<Self>) {
        if self.studio.preset.is_none() && self.mode == preview::Mode::Pair && self.studio.draft.role > 1 {
            self.studio.draft.role = 0;
        }
        let role = self.studio.draft.role;
        let value = self.studio.draft.samples[role].clone();
        self.sample.update(cx, |f, cx| {
            f.set_text(value, cx);
            f.set_hint(EXAMPLES[role], cx);
        });
        self.scroll = ScrollHandle::new();
        cx.invalidate();
    }

    pub(super) fn history_steps(&mut self, redo: bool, count: usize, cx: &mut Cx<Self>) {
        for _ in 0..count {
            if !self.studio.step(redo) {
                break;
            }
        }
        self.sync_sample(cx);
    }

    pub(super) fn toggle_pin(&mut self, cx: &mut Cx<Self>) {
        let Some(font) = &self.selected else { return };
        let pin = self.studio.draft.pin(font);
        let matching = self.studio.draft.pins.iter().position(|p| *p == pin);
        if matching.is_none() && self.studio.draft.pins.len() == 3 {
            self.notice = Some(tr!("Unpin a face before adding another.").into());
        } else if let Some(i) = matching {
            self.studio.edit("Unpin Face", None, |d| {
                d.pins.remove(i);
            });
        } else {
            self.studio.edit("Pin Face", None, |d| d.pins.push(pin));
        }
        cx.invalidate();
    }

    /// An approval belongs to one file, face and specimen role. Switching
    /// to Interface changes the size field even with an untouched draft.
    pub fn agent_revision(&self, cx: &WindowCx) -> u64 {
        let draft = &self.studio.draft;
        let face = self.selected.as_ref().map(|f| (&f.key, &f.path, f.stamp));
        let target = (self.mode.id(), self.studio.preset.map(|(p, _)| p.title()), face, self.page, self.marked);
        let text = (draft.role, draft.weight, draft.size_for(self.mode), self.sample.read(cx).written());
        olo_kit::style::key((self.studio.revision, target, text)) & ((1_u64 << 53) - 1)
    }

    pub fn agent_document(&mut self, request: &Value, cx: &mut Cx<Self>) -> Result<Value, String> {
        let bad = || tr!("Choose a supported specimen edit.").to_string();
        match request["action"].as_str() {
            Some("inspect") => {}
            Some("edit") => {
                if let Some(revision) = request.get("revision")
                    && revision.as_u64() != Some(self.agent_revision(cx))
                {
                    return Err("The specimen changed. Inspect it again.".into());
                }
                match request["op"].as_str() {
                    Some("sample") => {
                        let role = match request.get("role") {
                            None => self.studio.draft.role,
                            Some(value) => ROLES.iter().position(|r| value.as_str().is_some_and(|s| s.eq_ignore_ascii_case(r))).ok_or_else(bad)?,
                        };
                        let text = request["text"].as_str().filter(|t| valid_text(t, MAX_TEXT)).ok_or_else(bad)?;
                        self.studio.edit("Edit Specimen", None, |d| {
                            d.role = role;
                            d.samples[role] = text.into();
                        });
                    }
                    Some("size") => {
                        let size = preview::SIZES.iter().find(|&&n| request["size"].as_u64() == Some(u64::from(n))).copied().ok_or_else(bad)?;
                        self.studio.edit("Change Size", None, |d| d.set_size(self.mode, size));
                    }
                    Some("axis") => {
                        let tag = request["tag"].as_str().ok_or_else(bad)?;
                        let axis = self.selected.as_ref().and_then(|f| f.axes.iter().find(|a| a.tag == tag)).ok_or_else(bad)?;
                        let value = request["value"].as_f64().ok_or_else(bad)? as f32;
                        if !(axis.min..=axis.max).contains(&value) {
                            return Err(bad());
                        }
                        self.studio.edit("Adjust Axis", None, |d| {
                            if tag == "wght" {
                                d.weight = value.round() as u16;
                            } else {
                                d.options.axes.insert(tag.to_owned(), value);
                            }
                        });
                    }
                    Some("ligatures") => {
                        let on = request["enabled"].as_bool().ok_or_else(bad)?;
                        self.studio.edit("Ligatures", None, |d| d.options.ligatures = on);
                    }
                    Some("undo") if self.studio.history.can_undo() => self.history_steps(false, 1, cx),
                    Some("redo") if self.studio.history.can_redo() => self.history_steps(true, 1, cx),
                    _ => return Err(bad()),
                }
                self.sync_sample(cx);
            }
            _ => return Err(bad()),
        }
        let missing = self.sheet.as_ref().map(|sheet| sheet.missing.iter().map(|(ch, fallback)| json!({"character":ch,"name":preview::unicode(*ch),"fallback":fallback})).collect::<Vec<_>>());
        let face = self
            .selected
            .as_ref()
            .map(|f| json!({"family":f.family,"style":f.style,"axes":f.axes,"features":f.features,"glyphs":f.glyphs,"class":f.class,"issues":f.issues,"fileChanged":self.outdated_preview()}));
        let mut specimen = json!({"revision":self.agent_revision(cx),"view":self.mode.id(),"proof":self.studio.preset.map(|(p,_)|p.title()),"missing":missing,"face":face,
            "roles":ROLES,"sizes":preview::SIZES,"activeSize":self.studio.draft.size_for(self.mode),"draft":self.studio.draft,
            "undo":self.studio.history.can_undo(),"redo":self.studio.history.can_redo(),
            "operations":["sample","size","axis","ligatures","undo","redo"]});
        if request["action"] == "inspect"
            && let Some(limit) = request["limit"].as_u64()
            && limit > 0
        {
            let offset = request["offset"].as_u64().unwrap_or(0) as usize;
            let families: Vec<_> = self.families.iter().skip(offset).take(limit.min(100) as usize).map(|f| json!({"name":f.name,"styles":f.styles.len()})).collect();
            specimen["familyCount"] = self.families.len().into();
            specimen["families"] = families.into();
        }
        Ok(specimen)
    }
}

impl Workspace {
    /// The host keeps only these choices in the current OTalk profile.
    pub fn layout_preferences(&self) -> Value {
        json!({"paneWidth":self.studio.pane.width(),"collapsed":self.studio.pane.collapsed(),"panel":self.studio.panel})
    }

    pub fn restore_layout_preferences(&mut self, state: &Value, cx: &mut Cx<Self>) {
        if let Some(panel) = state["panel"].as_u64().filter(|i| *i < PANELS.len() as u64) {
            self.studio.panel = panel as usize;
        }
        let width = state["paneWidth"].as_f64().map(|w| w.clamp(218., 800.) as f32);
        let collapsed = state["collapsed"].as_bool().unwrap_or_else(|| self.studio.pane.collapsed());
        self.studio.pane = self.studio.pane.clone().restored(width, collapsed);
        cx.invalidate();
    }
}

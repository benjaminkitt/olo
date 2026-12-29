//! Transport controls follow the order in the app. Keep Stop within reach
//! even if a layer puts it after playback speed or editing shortcuts.

use crate::{Activity, Workspace};
use olo_kit::{
    Cx, Element, FontWeight, IntoElement as _, MenuItem, ParentElement as _, Styled as _, View, div, metrics as m,
    parts::Part,
    px, style,
    widgets::{Button, CheckBox, check_box_width},
};
use std::sync::atomic::Ordering;

/// Standard button text before translation. The edit menu can
/// supply a more specific Undo or Redo label.
pub fn audio_button_label(command: &str, at_marker: bool) -> Option<&'static str> {
    Some(match command {
        "open" => "Open…",
        "show-input" => "Input",
        "save" => "Save",
        "export" => "Export…",
        "trim" => "Trim",
        "new-track" => "Add Track",
        "remove-track" | "remove-marker" => "Remove",
        "devices" => "Refresh Inputs",
        "clear-clipping" => "Clear Clipping",
        "gain" => "Apply Gain",
        "tone" => "Apply EQ",
        "fade-in" => "Fade In",
        "fade-out" => "Fade Out",
        "normalize" => "Normalize",
        "reset-fx" => "Remove Effects",
        "compress" => "Compress",
        "noise" => "Reduce Noise",
        "silence" => "Remove Silence",
        "route" => "Apply Routing",
        "transcribe" => "Transcribe…",
        "go" => "Go",
        "marker" => {
            if at_marker {
                "Rename"
            } else {
                "Add"
            }
        }
        "next-marker" => "Next",
        "previous-marker" => "Previous",
        "library-folder" => "Choose Folder…",
        "refresh-library" => "Refresh",
        "open-recording" => "Open Recording",
        "new-recording" => "New Recording",
        "import" => "Add Audio Track…",
        "save-as" => "Save As…",
        "split" => "Split",
        "join" => "Join Clips",
        "cut" => "Cut",
        "copy" => "Copy",
        "paste" => "Paste",
        "delete" => "Delete",
        "undo" => "Undo",
        "redo" => "Redo",
        "zoom-in" => "Zoom In",
        "zoom-out" => "Zoom Out",
        "zoom-fit" => "Fit Project",
        "zoom-selection" => "Zoom to Selection",
        _ => return None,
    })
}

impl Workspace {
    pub(super) fn audio_button(&self, command: &str, cx: &Cx<Self>) -> Option<Button> {
        let idle = self.idle();
        let doc = self.doc.as_ref().filter(|_| idle);
        let sound = doc.is_some_and(|d| d.scene.end() > 0);
        let marker = doc.is_some_and(|d| d.scene.markers.iter().any(|m| m.at == d.edit.cursor));
        let label = audio_button_label(command, marker)?;
        let enabled = match command {
            "open" | "devices" | "library-folder" => idle,
            "show-input" if self.supports_inspector() => true,
            "show-input" => return None,
            "save" => doc.is_some(),
            "trim" => doc.is_some_and(|d| d.edit.can_trim()),
            "new-track" => doc.is_some_and(|d| d.room()),
            "remove-track" => doc.is_some_and(|d| d.scene.tracks.len() > 1),
            "clear-clipping" => {
                let Activity::Recording { stop, .. } = &self.activity else { return None };
                stop.levels().clipped.iter().any(|v| *v)
            }
            "export" | "gain" | "tone" | "fade-in" | "fade-out" | "normalize" | "reset-fx" | "compress" | "noise" | "silence" | "route" | "transcribe" => sound,
            "go" => doc.is_some_and(|d| self.inspector.frame(d, cx).is_some()),
            "marker" => doc.is_some_and(|d| self.inspector.can_mark(d, cx)),
            "remove-marker" => marker,
            "next-marker" | "previous-marker" => doc.is_some_and(|d| !d.scene.markers.is_empty()),
            "refresh-library" => idle && self.inspector.folder.is_some(),
            "open-recording" => idle && self.inspector.selected_recording(cx).is_some(),
            _ => {
                let a = self.menus(cx).into_iter().flat_map(|m| m.items).find_map(|item| match item {
                    MenuItem::Action(a) if a.command.as_str() == command => Some(a),
                    _ => None,
                })?;
                return Some(Button::new(a.label).enabled(a.enabled).on_click(cx.listener(move |w, _, cx| {
                    w.command(&a.command, cx);
                })));
            }
        };
        let name = command.to_owned();
        let button = Button::new(label).enabled(enabled).on_click(cx.listener(move |w, _, cx| {
            w.command(&name, cx);
        }));
        Some(match command {
            "normalize" => button.tip("Set peak to −1 dB"),
            "transcribe" => button.tip("Choose a local Whisper model"),
            _ => button,
        })
    }

    pub(super) fn transport(&self, part: &Part, width: f32, cx: &Cx<Self>) -> Option<Element> {
        let compact = width < 580.;
        let gap = if compact { m::TIGHT } else { m::SPACING };
        let button = |b: Button, priority: u8| {
            let b = if compact { b.small().beside(style::PLAIN_SIZE) } else { b };
            (priority, b.natural_width(), b.into_element())
        };
        let action = |label: &'static str, cmd: &'static str, enabled: bool| {
            Button::new(label).enabled(enabled).on_click(cx.listener(move |w, _, cx| {
                w.command(cmd, cx);
            }))
        };
        let playing = matches!(self.activity, Activity::Playing(_));
        let recording = if let Activity::Recording { stop, .. } = &self.activity { Some(stop) } else { None };
        let editing = self.idle() || matches!(self.activity, Activity::Dialog);
        let audio = self.doc.as_ref().is_some_and(|d| d.scene.end() > 0);
        let mut items = Vec::new();
        for child in &part.children {
            if child.flag("away") || child.flag("hidden") {
                continue;
            }
            let item = match child.kind.as_str() {
                "StopButton" => match &self.activity {
                    Activity::File { stop, .. } => button(action("Cancel", "stop", !stop.load(Ordering::Acquire)), 0),
                    Activity::Recording { stop, .. } => button(action("Stop", "stop", !stop.requested()), 0),
                    Activity::Playing(_) => button(action("Stop", "stop", true), 0),
                    _ => continue,
                },
                "RecordButton" if editing && self.can_record() => {
                    let record = Button::new("Record")
                        .tip("Record a new track at the cursor")
                        .enabled(self.idle() && self.devices.available(&self.setup.source) && self.doc.as_ref().is_none_or(|d| d.room()))
                        .on_click(cx.listener(|w, _, cx| w.record(cx)));
                    button(record, 1)
                }
                "PlaybackButton" if editing => button(action("Play", "play", self.idle() && audio).tip("Play the selection or start at the cursor"), 2),
                "PauseRecording" => {
                    let Some(stop) = recording else { continue };
                    button(action(if stop.levels().paused { "Resume" } else { "Pause" }, "pause", !stop.requested()), 1)
                }
                "RecordingLevels" => {
                    let Some(stop) = recording else { continue };
                    (2, 100., self.meter(stop.levels()))
                }
                "RepeatPlayback" if audio && (playing || editing) => {
                    let repeat =
                        CheckBox::new("Loop", self.repeat).height(if compact { m::SMALL_BUTTON_HEIGHT } else { m::CONTROL_HEIGHT }).on_toggle(cx.listener(|w, on: &bool, cx| w.repeat(*on, cx)));
                    (3, check_box_width("Loop"), repeat.into_element())
                }
                "PlaybackSpeed" if audio && (playing || editing) && width >= 590. && self.room.height > px(188.) => {
                    let speed = self.playback_speed(cx);
                    let font = style::ui_font(FontWeight::NORMAL);
                    let title = style::text_width(speed.title().unwrap_or_default(), style::PLAIN_SIZE, font.clone());
                    let value = style::text_width("2.00×", style::PLAIN_SIZE, font);
                    let size = (f32::from(title + value) + m::SPACING + m::TIGHT).ceil().max(132.);
                    (4, size, div().w(px(size)).child(speed))
                }
                "AudioButton" if editing => {
                    let cmd = child.string("command");
                    if self.doc.is_some() && matches!(cmd, "open" | "show-input") || self.doc.is_none() && matches!(cmd, "trim" | "export" | "save") {
                        continue;
                    }
                    let Some(b) = self.audio_button(cmd, cx) else { continue };
                    button(b, 5)
                }
                "Space" if editing => (6, 0., div().min_w_0().flex_1()),
                _ => continue,
            };
            items.push(item);
        }
        let mut shown = vec![false; items.len()];
        let mut spare = width + gap;
        for priority in 0..=6 {
            for (i, (order, size, _)) in items.iter().enumerate().rev() {
                if *order == priority && (priority == 0 || spare >= *size + gap) {
                    shown[i] = true;
                    spare -= *size + gap;
                }
            }
        }
        if !shown.iter().zip(&items).any(|(visible, (order, _, _))| *visible && *order != 6) {
            return None;
        }
        let mut row = div().flex().w_full().min_h(px(m::CONTROL_HEIGHT)).flex_shrink_0().items_center().gap(px(gap));
        for (visible, (_, _, item)) in shown.into_iter().zip(items) {
            if visible {
                row = row.child(item)
            }
        }
        Some(row)
    }
}

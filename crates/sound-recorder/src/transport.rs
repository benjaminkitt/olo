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

impl Workspace {
    pub(super) fn audio_button(&self, command: &str, cx: &Cx<Self>) -> Option<Button> {
        let idle = self.idle();
        let doc = self.doc.as_ref().filter(|_| idle);
        let sound = doc.is_some_and(|d| d.scene.end() > 0);
        let marker = doc.is_some_and(|d| d.scene.markers.iter().any(|m| m.at == d.edit.cursor));
        let (label, enabled) = match command {
            "open" => ("Open…", idle),
            "show-input" if self.supports_inspector() => ("Input", true),
            "save" => ("Save", doc.is_some()),
            "export" => ("Export…", sound),
            "trim" => ("Trim", doc.is_some_and(|d| d.edit.can_trim())),
            "new-track" => ("Add Track", doc.is_some_and(|d| d.room())),
            "remove-track" => ("Remove", doc.is_some_and(|d| d.scene.tracks.len() > 1)),
            "devices" => ("Refresh Inputs", idle),
            "clear-clipping" => {
                let Activity::Recording { stop, .. } = &self.activity else { return None };
                ("Clear Clipping", stop.levels().clipped.iter().any(|v| *v))
            }
            "gain" => ("Apply Gain", sound),
            "tone" => ("Apply EQ", sound),
            "fade-in" => ("Fade In", sound),
            "fade-out" => ("Fade Out", sound),
            "normalize" => ("Normalize", sound),
            "reset-fx" => ("Remove Effects", sound),
            "compress" => ("Compress", sound),
            "noise" => ("Reduce Noise", sound),
            "silence" => ("Remove Silence", sound),
            "route" => ("Apply Routing", sound),
            "transcribe" => ("Transcribe…", sound),
            "go" => ("Go", doc.is_some_and(|d| self.inspector.frame(d, cx).is_some())),
            "marker" => (if marker { "Rename" } else { "Add" }, doc.is_some_and(|d| self.inspector.can_mark(d, cx))),
            "remove-marker" => ("Remove", marker),
            "next-marker" => ("Next", doc.is_some_and(|d| !d.scene.markers.is_empty())),
            "previous-marker" => ("Previous", doc.is_some_and(|d| !d.scene.markers.is_empty())),
            "library-folder" => ("Choose Folder…", idle),
            "refresh-library" => ("Refresh", idle && self.inspector.folder.is_some()),
            "open-recording" => ("Open Recording", idle && self.inspector.selected_recording(cx).is_some()),
            "new-recording" | "import" | "save-as" | "split" | "join" | "cut" | "copy" | "paste" | "delete" | "undo" | "redo" | "zoom-in" | "zoom-out" | "zoom-fit" | "zoom-selection" => {
                let a = self.menus(cx).into_iter().flat_map(|m| m.items).find_map(|item| match item {
                    MenuItem::Action(a) if a.command.as_str() == command => Some(a),
                    _ => None,
                })?;
                return Some(Button::new(a.label).enabled(a.enabled).on_click(cx.listener(move |w, _, cx| {
                    w.command(&a.command, cx);
                })));
            }
            _ => return None,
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

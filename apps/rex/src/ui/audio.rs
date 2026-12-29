//! A local dialog grants one stream. The host cannot accept the dialog.

use super::*;
use crate::audio::{self as sound, Direction, Target as AudioTarget};
use olo_kit::{Cx, SharedString};
use olo_system::audio::Device;

impl RexWindow {
    pub(super) fn stop_audio(&self) {
        if self.role == WinRole::Workspace
            && let Some(hub) = HUB.get()
        {
            sound::window_closed(&hub.state.lock().unwrap_or_else(|e| e.into_inner()), self.id);
        }
    }

    fn audio_target(&self, state: &HubState, direction: Direction) -> Option<AudioTarget> {
        if self.role != WinRole::Workspace || self.active_screen.is_some() {
            return None;
        }
        AudioTarget::selected(state.hosts.get(&self.active_host)?, self.id, self.active_session.as_deref()?, direction)
    }

    pub(super) fn with_audio(&self, hosts: Menu) -> Menu {
        let state = the_hub().state.lock().unwrap_or_else(|e| e.into_inner());
        let mut audio = Menu::new("Audio");
        let mut visible = false;
        for direction in Direction::BOTH {
            let (start, choose, stop, end) = match direction {
                Direction::Microphone => ("Share Microphone…", "audio.mic.choose", "Stop Sharing Microphone", "audio.mic.stop"),
                Direction::Speaker => ("Listen to Host Audio…", "audio.speaker.choose", "Stop Listening", "audio.speaker.stop"),
            };
            let active = sound::description(&state, direction);
            if active.is_none() && self.audio_target(&state, direction).is_none() {
                continue;
            }
            if visible {
                audio = audio.separator();
            }
            visible = true;
            if let Some(label) = active {
                audio = audio.item(label, "").enabled(false);
                if let Some(details) = sound::details(&state, direction) {
                    audio = audio.item(details, "").enabled(false);
                }
                audio = audio.item(stop, end);
            } else {
                audio = audio.item(start, choose);
            }
        }
        if visible { hosts.submenu(audio) } else { hosts }
    }

    pub(super) fn audio_command(&self, command: &str, cx: &mut Cx<Self>) -> bool {
        let (direction, start) = match command {
            "audio.mic.choose" => (Direction::Microphone, true),
            "audio.speaker.choose" => (Direction::Speaker, true),
            "audio.mic.stop" => (Direction::Microphone, false),
            "audio.speaker.stop" => (Direction::Speaker, false),
            _ => return false,
        };
        let state = the_hub().state.lock().unwrap_or_else(|e| e.into_inner());
        if !start {
            sound::stop(&state, direction);
            return true;
        }
        let target = self.audio_target(&state, direction);
        drop(state);
        if let Some(target) = target {
            open(target);
        } else {
            widgets::open_alert(cx, "Audio", "warning", "This session does not offer that audio device.", &["OK"], |_, _| {});
        }
        true
    }

    pub(super) fn start_audio(&self, target: AudioTarget, device: Device, cx: &mut Cx<Self>) {
        let result = if target.window == self.id && self.active_host == target.host && self.active_session.as_ref() == Some(&target.session) && self.active_screen.is_none() {
            target.start(the_hub(), device)
        } else {
            Err("The selected session changed. Choose the device again.")
        };
        if let Err(reason) = result {
            widgets::open_alert(cx, "Audio", "warning", reason, &["OK"], |_, _| {});
        }
    }
}

enum Msg {
    Devices(Result<Vec<Device>, String>),
    Cancel,
    Accept,
}

struct Picker {
    target: AudioTarget,
    choices: Vec<Device>,
    selected: usize,
    status: String,
}

fn devices(direction: Direction) -> Result<Vec<Device>, String> {
    let devices = olo_system::audio::devices().map_err(|_| "Rex could not reach the sound server.")?;
    match direction {
        Direction::Microphone if devices.inputs.is_empty() => Err("No microphone is available on this computer.".into()),
        Direction::Microphone => Ok(devices.inputs),
        Direction::Speaker if devices.no_output => Err("Choose a sound output in Sound preferences first.".into()),
        Direction::Speaker if devices.outputs.is_empty() => Err("No sound output is available on this computer.".into()),
        Direction::Speaker => Ok(devices.outputs),
    }
}

fn open(target: AudioTarget) {
    let direction = target.direction;
    let title = match direction {
        Direction::Microphone => "Share Microphone",
        Direction::Speaker => "Listen to Host Audio",
    };
    olo_kit::open_window(WindowOptions::new(title, 420., 1.).dialog().fits_content(), move |cx| {
        olo_kit::agent::protect(cx, true);
        cx.work(move || devices(direction), Msg::Devices);
        Picker { target, choices: Vec::new(), selected: 0, status: "Finding sound devices…".into() }
    });
}

impl View for Picker {
    type Message = Msg;

    fn message(&mut self, msg: Msg, cx: &mut Cx<Self>) {
        match msg {
            Msg::Devices(result) => {
                match result {
                    Ok(devices) => {
                        self.selected = devices.iter().position(|device| device.is_default).unwrap_or(0);
                        self.choices = devices;
                    }
                    Err(error) => self.status = error,
                }
                cx.invalidate();
            }
            Msg::Cancel => cx.request_close(),
            Msg::Accept => {
                if let Some(device) = self.choices.get(self.selected)
                    && let Some(slot) = wins().map.get(&self.target.window)
                {
                    slot.handle.messenger().send(WinMsg::AudioChosen(Box::new((self.target.clone(), device.clone()))));
                }
                self.choices.clear();
                cx.request_close();
            }
        }
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let (label, warning, action) = match self.target.direction {
            Direction::Microphone => ("Microphone", "Programs on this host can record your microphone until you stop sharing or close the workspace.", "Share Microphone"),
            Direction::Speaker => ("Output", "Rex will play audio from this host on the selected device until you stop listening or close the workspace.", "Listen"),
        };
        let mut body = div()
            .flex()
            .flex_col()
            .p(px(m::WINDOW_INSET))
            .gap(px(m::SECTION))
            .bg(style::c(theme::palette().panel_background))
            .on_key_down(cx.listener(|_: &mut Self, event: &KeyDownEvent, cx| {
                if event.keystroke.key == "escape" {
                    cx.stop_propagation();
                    cx.send(Msg::Cancel);
                }
            }))
            .child(StringView::new(self.target.destination.clone()).bold(true).wrap(true))
            .child(StringView::new(warning).wrap(true));
        if self.choices.is_empty() {
            body = body.child(StringView::new(self.status.clone()).wrap(true));
        } else {
            let labels: Vec<SharedString> = self
                .choices
                .iter()
                .map(|d| {
                    if self.choices.iter().filter(|other| other.description == d.description).nth(1).is_some() {
                        format!("{} ({})", d.description, d.name).into()
                    } else {
                        d.description.clone().into()
                    }
                })
                .collect();
            body = body.child(widgets::MenuField::new("rex-audio-device", labels, self.selected).label(label).on_change(cx.listener(|picker: &mut Self, index: &usize, cx| {
                picker.selected = *index;
                cx.invalidate();
            })));
        }
        body.child(
            div()
                .flex()
                .items_center()
                .justify_end()
                .gap(px(m::SPACING))
                .child(Button::new("Cancel").on_click(cx.msg_with(|_| Msg::Cancel)))
                .child(Button::new(action).enabled(self.selected < self.choices.len()).on_click(cx.msg_with(|_| Msg::Accept))),
        )
    }
}

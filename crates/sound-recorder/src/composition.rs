//! Layout and gesture boundaries for the recorder's document controls.
//! The OTalk tree contains no audio, device names, paths or callbacks.

use crate::{Activity, Workspace};
use olo_kit::{
    Bounds, Cx, Element, InteractiveElement as _, ParentElement as _, Pixels, Styled as _, View, div, metrics as m,
    parts::Part,
    px, style, theme,
    widgets::{Panes, StringView, ToolBar, side_divider_within},
};
use std::sync::Arc;

impl Workspace {
    pub fn set_composition(&mut self, tree: Option<Arc<Part>>, cx: &mut Cx<Self>) {
        let had_inspector = self.parts.find("AudioInspector").is_some();
        self.legacy = tree.is_none();
        self.parts = tree.unwrap_or_else(|| legacy(self.panel));
        if matches!(self.activity, Activity::Recording { .. }) && !self.can_record() || matches!(self.activity, Activity::Playing(_)) && self.parts.find("StopButton").is_none() {
            self.stop(cx);
        }
        if had_inspector != self.parts.find("AudioInspector").is_some() {
            self.switch_parts(self.panel);
        }
        self.inspector.presets(&self.parts);
        cx.invalidate();
    }

    pub(super) fn can_record(&self) -> bool {
        self.parts.find("AudioTransport").is_some_and(|bar| bar.find("StopButton").is_some() && bar.find("RecordButton").is_some())
    }

    pub(super) fn switch_parts(&mut self, panel: &'static str) {
        if self.legacy {
            self.parts = legacy(panel);
        }
        self.inspector.switch(self.parts.find("AudioInspector").is_some());
    }

    pub(super) fn controls(&mut self, cx: &mut Cx<Self>) -> Element {
        let tree = self.parts.clone();
        let width = f32::from(self.room.width);
        let height = f32::from(self.room.height);
        let tools = !self.hide && self.doc.is_some() && height > 246.;
        let zoom = if tools && tree.find("AudioZoom").is_some() { Some(self.zoom_picker()) } else { None };
        let mut after_transport = false;
        let bar = tree.render(&mut |part| {
            Some(match part.kind.as_str() {
                "AudioNotice" => {
                    let why = self.error.as_ref()?;
                    let text = StringView::new(why.clone()).height(style::line_row(style::PLAIN_SIZE)).color(style::c(theme::palette().failure)).cut(true);
                    olo_kit::tip::on(div().w_full().child(text), "recorder-error", why.clone())
                }
                "RecordingStatus" if height > 100. && (self.doc.is_some() || !self.idle()) => self.info(width),
                "AudioTransport" => {
                    let controls = self.transport(part, width, cx)?;
                    after_transport = self.doc.is_some() && self.idle();
                    controls
                }
                "AudioWorkspace" => {
                    let area = self.audio_workspace(part, cx);
                    // Leave a section between Save and the top of the plot
                    // even when the marker band and ruler are switched off.
                    if after_transport { area.mt(px(m::SECTION - m::TIGHT)) } else { area }
                }
                "ToolStrip" if tools => {
                    let extra = zoom.as_ref().map_or(0., |(_, size)| size + 3. * m::TIGHT);
                    let bar = ToolBar::new(
                        part.key.clone(),
                        "Recording tools",
                        cx.listener(|w, name: &str, cx| {
                            w.command(name, cx);
                        }),
                    )
                    .length((width - extra).max(1.))
                    .at_foot();
                    div().flex_1().min_w_0().child(part.append_toolbar(bar).menus(&self.menus(cx)))
                }
                "AudioZoom" => {
                    let (label, size) = zoom.as_ref()?;
                    let menu = self.zoom_menu("Zoom");
                    let bar = ToolBar::new(
                        "recorder-zoom",
                        "Zoom",
                        cx.listener(|w, name: &str, cx| {
                            w.command(name, cx);
                        }),
                    )
                    .length(*size + 2. * m::TIGHT)
                    .at_foot()
                    .picker("Zoom", label.clone(), *size, move |_| menu.clone())
                    .enabled(self.idle());
                    div().w(px(*size + 2. * m::TIGHT)).flex_shrink_0().child(bar)
                }
                _ => return None,
            })
        });
        let mut view = div().size_full().min_w_0().min_h_0().flex().flex_col().overflow_hidden().on_bounds_changed(cx.listener(|w, b: &Bounds<Pixels>, cx| {
            if w.room != b.size {
                w.room = b.size;
                cx.invalidate();
            }
        }));
        if let Some(content) = bar {
            view = view.child(content)
        }
        view
    }

    fn audio_workspace(&mut self, part: &Part, cx: &mut Cx<Self>) -> Element {
        let width = f32::from(self.area.width);
        let height = f32::from(self.area.height);
        let mut area = div().relative().flex().w_full().flex_1().min_h_0().overflow_hidden().on_bounds_changed(cx.listener(|w, b: &Bounds<Pixels>, cx| {
            if w.area != b.size {
                w.area = b.size;
                cx.invalidate();
            }
        }));
        let inspector = part.find("AudioInspector").filter(|_| !self.hide);
        let pane = inspector.map_or(Panes::Rest, |_| self.inspector.side.panes(width, 324.));
        if let Some(controls) = inspector {
            let room = match pane {
                Panes::Pane => width,
                Panes::Both(w) => w,
                Panes::Rest => 0.,
            };
            if room > 0. {
                area = area.child(self.inspector_view(controls, cx, room, height));
            }
        }
        if !matches!(pane, Panes::Pane)
            && let Some(timeline) = part.find("TrackTimeline")
        {
            area = area.child(self.timeline(timeline, cx, height));
        }
        if inspector.is_some() && !self.inspector.side.alone() {
            area = area.child(side_divider_within(
                &self.inspector.side,
                pane.width(),
                "Inspector",
                cx.listener(|w, _, cx| {
                    if w.inspector.side.collapsed() && !w.inspector.side.dragging() {
                        w.show("tracks", cx);
                    }
                    cx.invalidate();
                }),
            ));
        }
        area
    }
}

/// A saved WaveEditor layout predates composition. Dispatch its controls
/// through the same parts as an OTalk document.
pub(super) fn legacy(panel: &str) -> Arc<Part> {
    fn p(kind: &str) -> Part {
        Part { kind: kind.to_owned(), ..Default::default() }
    }
    fn group(kind: &str, children: Vec<Part>) -> Part {
        Part { children, ..p(kind) }
    }
    fn button(command: &str) -> Part {
        let mut part = p("AudioButton");
        part.props.insert("command".into(), command.into());
        part
    }
    fn row(children: Vec<Part>) -> Part {
        group("Row", children)
    }
    fn heading(text: &str) -> Part {
        let mut part = p("Text");
        part.props.insert("content".into(), text.into());
        part.props.insert("emphasis".into(), true.into());
        part
    }
    fn band(name: &str) -> Part {
        let mut part = p("EqualizerBand");
        part.props.insert("band".into(), name.into());
        part
    }
    let mut tools = vec![];
    for (command, icon) in [
        ("new-recording", "new-document"),
        ("open", "folder-open"),
        ("save", "save-document"),
        ("", ""),
        ("undo", "undo"),
        ("redo", "redo"),
        ("", ""),
        ("cut", "cut"),
        ("copy", "copy"),
        ("paste", "paste"),
        ("", ""),
        ("show-input", "microphone"),
        ("show-mixer", "sound"),
        ("show-markers", "ruler"),
        ("show-transcript", "text"),
    ] {
        if command.is_empty() {
            tools.push(p("Line"));
            continue;
        }
        let mut item = p("ToolButton");
        item.props.insert("command".into(), command.into());
        item.props.insert("icon".into(), icon.into());
        item.props.insert("toggle".into(), command.starts_with("show-").into());
        tools.push(item);
    }
    let mut strip = group("ToolStrip", tools);
    strip.key = "recording-tools".to_owned();
    let mut workspace = vec![];
    let controls = match panel {
        "input" => vec![p("RecordingSource"), row(vec![button("devices"), p("StereoInput")]), p("InputGain"), p("HeadphoneMonitor"), button("clear-clipping")],
        "mixer" => vec![
            p("TrackSelector"),
            p("TrackName"),
            row(vec![p("TrackMute"), p("TrackSolo")]),
            p("ChannelRouting"),
            p("TrackVolume"),
            p("StereoPan"),
            p("MasterVolume"),
            row(vec![button("new-track"), button("remove-track")]),
        ],
        "effects" => {
            let mut route = p("ChannelRouting");
            route.props.insert("selection".into(), true.into());
            vec![
                heading("Level"),
                row(vec![button("fade-in"), button("fade-out")]),
                p("SelectionGain"),
                row(vec![button("gain"), button("normalize")]),
                heading("Equalizer"),
                band("low"),
                band("middle"),
                band("high"),
                button("tone"),
                heading("Compressor"),
                p("CompressorThreshold"),
                p("CompressorRatio"),
                button("compress"),
                heading("Noise and silence"),
                p("NoiseFloor"),
                button("noise"),
                p("SilenceDuration"),
                button("silence"),
                heading("Channels"),
                route,
                button("route"),
                button("reset-fx"),
            ]
        }
        "markers" => vec![
            row(vec![p("MarkerName"), button("marker")]),
            row(vec![p("FramePosition"), button("go")]),
            row(vec![button("previous-marker"), button("next-marker"), button("remove-marker")]),
            p("MarkerList"),
        ],
        "transcript" => vec![button("transcribe"), p("TranscriptList"), p("TranscriptDetail")],
        "library" => vec![p("RecordingMetadata"), p("RecordingFolder"), p("RecordingSearch"), p("RecordingList"), button("open-recording")],
        "history" => vec![p("AudioHistory")],
        _ => vec![],
    };
    if !controls.is_empty() {
        let mut inspector = group("AudioInspector", controls);
        inspector.props.insert("scroll".into(), matches!(panel, "input" | "mixer" | "effects").into());
        workspace.push(inspector);
    }
    workspace.push(p("TrackTimeline"));
    Arc::new(group(
        "DocumentModel",
        vec![
            p("AudioNotice"),
            row(vec![strip, p("AudioZoom")]),
            p("RecordingStatus"),
            group("AudioWorkspace", workspace),
            group(
                "AudioTransport",
                vec![
                    p("RecordButton"),
                    p("PlaybackButton"),
                    p("StopButton"),
                    p("PauseRecording"),
                    p("RecordingLevels"),
                    p("RepeatPlayback"),
                    p("PlaybackSpeed"),
                    p("Space"),
                    button("show-input"),
                    button("open"),
                    button("trim"),
                    button("export"),
                    button("save"),
                ],
            ),
        ],
    ))
}

//! Window-local appearance. A temporary header lies over the pane so
//! moving the pointer never changes the terminal's row count.

use super::*;
use olo_rex_term::settings::{MotionStyle, PaddingFill, PaneStyle};
use olo_rex_vt::Rgb;

#[derive(Default)]
pub(in crate::ui) struct Headers {
    pub(in crate::ui) hovered: Option<BlockKey>,
    pub(in crate::ui) revealed: Option<BlockKey>,
    ticket: u64,
}

impl Headers {
    pub(in crate::ui) fn hover(&mut self, pane: &BlockKey, over: bool) -> bool {
        match (over, self.hovered.as_ref() == Some(pane)) {
            (true, false) => self.hovered = Some(pane.clone()),
            (false, true) => self.hovered = None,
            _ => return false,
        }
        true
    }

    pub(super) fn reveal(window: &mut RexWindow, cx: &mut olo_kit::Cx<RexWindow>) -> ProviderRun {
        let Some(key) = window.focused_block_key().filter(|_| window.shows_terminals(f32::from(cx.viewport_size().width))) else {
            return ProviderRun::refused("Select a terminal pane first.");
        };
        let state = cx.window_state::<Headers>();
        state.revealed = Some(key);
        state.ticket = state.ticket.wrapping_add(1);
        let ticket = state.ticket;
        window.redraw_panes(cx);
        cx.after_do(Duration::from_secs(3), move |window, cx| {
            let state = cx.window_state::<Headers>();
            if state.ticket == ticket {
                state.revealed = None;
                window.redraw_panes(cx);
            }
        });
        ProviderRun::done(Value::Null)
    }
}

pub(in crate::ui) fn border(model: &SettingsModel, theme: &TerminalTheme) -> Option<olo_kit::Hsla> {
    let opacity = model.number("client.setting.interface.active_panes.active_border_opacity");
    if !model.flag("client.setting.interface.active_panes.active_border") || opacity == 0.0 {
        return None;
    }
    let index = match model.text("client.setting.interface.active_panes.active_border_color") {
        "red" => 1,
        "green" => 2,
        "yellow" => 3,
        "blue" => 4,
        "magenta" => 5,
        "cyan" => 6,
        "text" => return Some(hsla(theme.foreground).opacity(opacity)),
        _ => return Some(style::c(theme::palette().keyboard_navigation).opacity(opacity)),
    };
    Some(hsla(theme.palette.get(index).copied().unwrap_or(theme.foreground)).opacity(opacity))
}

#[derive(Clone, Copy)]
pub(in crate::ui) struct TabIcons<'a> {
    pub(in crate::ui) limit: usize,
    color: &'a str,
    tint: Option<olo_kit::Hsla>,
}

impl<'a> TabIcons<'a> {
    pub(in crate::ui) fn new(model: &'a SettingsModel, theme: &TerminalTheme) -> Self {
        let tint = match model.text("client.setting.interface.tabs.shell_icon_theme") {
            "theme" => Some(hsla(theme.foreground)),
            "theme_accent" => Some(style::c(theme::palette().keyboard_navigation)),
            _ => None,
        };
        Self { limit: model.number("client.setting.interface.tabs.count") as usize, color: model.text("client.setting.interface.tabs.color"), tint }
    }

    fn colored(self, active: bool, focused: bool) -> bool {
        match self.color {
            "always" => true,
            "active_tabs" => active,
            "active_panes" => active && focused,
            _ => false,
        }
    }

    pub(in crate::ui) fn icon(self, active: bool, focused: bool, agent: bool, activity: AgentActivity, help: crate::agent::Help) -> widgets::strip::PaintFn {
        let colored = self.colored(active, focused);
        let tint = self.tint;
        Rc::new(move |g, bounds| {
            // Activity and approval marks keep their own colors.
            if activity != AgentActivity::Idle || help.keep_going || help.auto_approve {
                paint_activity_icon_of(g, bounds, activity, &help, agent);
            } else if !colored {
                icons::paint_grey(g, bounds, if agent { AGENT_ICON } else { "terminal" });
            } else if !agent && let Some(color) = tint {
                icons::paint_tinted(g, bounds, "terminal", color);
            } else {
                paint_activity_icon_of(g, bounds, activity, &help, agent);
            }
        })
    }
}

// Show the active tab in both positions without creating clickable tabs.
// Reserve each strip’s full width so the labels stay put during a drag.
pub(super) fn tab_preview(model: &SettingsModel) -> Element {
    use crate::ui::pane_controls::tab_preview_counts;
    const ICON: f32 = 16.;
    let theme = model.preview(&Settings::default(), &theme::palette());
    let fill = hsla(theme.background);
    let icons = TabIcons::new(model, &theme);
    let focused = icons.icon(true, true, false, AgentActivity::Idle, Default::default());
    let other = icons.icon(true, false, false, AgentActivity::Idle, Default::default());
    let counts = tab_preview_counts(icons.limit);
    let caps = tab_preview_counts(usize::MAX);
    let sample = |label: &'static str, index: usize| {
        let name = olo_kit::words::tr(label);
        let count = counts[index];
        let mut marks = div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .gap(px(m::TIGHT))
            .w(px(caps[index] as f32 * (ICON + m::TIGHT)))
            .h(px(m::CONTROL_HEIGHT))
            .bg(fill)
            .agent("Image", name)
            .agent_value(count.to_string());
        if count == 0 {
            marks = marks.child(StringView::new("0").color(hsla(theme.foreground)).unlabelled());
        }
        for i in 0..count {
            let paint = if i == 0 { focused.clone() } else { other.clone() };
            marks = marks.child(canvas(move |g, b| widgets::strip::drawn_on(fill, || paint(g, b))).size(px(ICON)));
        }
        div().flex().items_center().gap(px(m::TIGHT)).child(StringView::new(name.to_owned()).size(style::DETAIL_SIZE).unlabelled()).child(marks)
    };
    div().flex().flex_shrink_0().items_center().gap(px(m::STACK)).child(sample("Top", 0)).child(sample("Left", 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn split() -> olo_rex_client::WindowView {
        serde_json::from_value(serde_json::json!({
            "window_id":"work", "focused_block_id":"a",
            "layers":[{"layer_id":"main","kind":"tiled","blocks":[{"block_id":"a"},{"block_id":"b"}],
                "layout":{"split":{"split_id":"s","direction":"horizontal","ratio":0.5,"before":{"block_id":"a"},"after":{"block_id":"b"}}}}]
        }))
        .unwrap()
    }

    #[test]
    fn the_same_fade_reaches_both_panes_and_does_not_restart_on_resize() {
        let mut view = split();
        let mut focus = Focus::default();
        let start = Instant::now();
        let ms = Duration::from_millis;
        for duration in [ms(100), ms(200)] {
            let motion = Motion::Fade(duration);
            view.focused_block_id = Some("a".into());
            focus.select("local", "setup", &view, "a", motion, start);
            assert!(focus.transfer_for("a").is_none());
            view.focused_block_id = Some("b".into());
            focus.select("local", "setup", &view, "b", motion, start);
            let quarter = start + duration / 4;
            view.layers[0].layout.as_mut().unwrap().split.as_mut().unwrap().ratio = 0.57;
            focus.select("local", "setup", &view, "b", motion, quarter);
            for id in ["a", "b"] {
                let transfer = focus.transfer_for(id).unwrap();
                assert_eq!(transfer.start, start);
                assert_eq!(transfer.progress(quarter), 0.25);
                assert_eq!(transfer.progress(start + duration), 1.);
                assert_eq!(transfer.progress(start + duration * 3), 1.);
            }
            assert!(focus.transfer_for("c").is_none());
            focus.select("local", "setup", &view, "b", motion, start + duration);
            assert!(focus.transfer.is_none());
            focus = Focus::default();
        }
    }

    #[test]
    fn a_reversal_uses_the_visible_opacity_and_never_follows_a_different_tab() {
        let mut view = split();
        let mut focus = Focus::default();
        let start = Instant::now();
        let ms = Duration::from_millis;
        let fade = Motion::Fade(ms(200));
        focus.select("local", "s", &view, "a", fade, start);
        view.focused_block_id = Some("b".into());
        focus.select("local", "s", &view, "b", fade, start);
        view.focused_block_id = Some("a".into());
        focus.select("local", "s", &view, "a", fade, start + ms(50));
        let back = focus.transfer_for("a").unwrap();
        assert_eq!(back.progress(start + ms(50)), 0.75);
        assert_eq!(back.progress(start + ms(100)), 1.);
        view.window_id = "another".into();
        focus.select("local", "s", &view, "a", fade, start + ms(60));
        assert!(focus.transfer.is_none());
        view.focused_block_id = Some("b".into());
        focus.select("local", "s", &view, "b", Motion::Move(MotionStyle::Snappy), start + ms(70));
        assert!(focus.transfer_for("a").is_none());
        assert!(focus.transfer_for("b").is_some());
        view.layers[0].blocks.remove(0);
        focus.select("local", "s", &view, "b", Motion::Move(MotionStyle::Snappy), start + ms(80));
        assert!(focus.transfer.is_none());
    }

    #[test]
    fn the_outline_glides_between_both_measured_panes_and_tracks_a_resize() {
        let rect = |x, y, right, bottom| Bounds::from_corners(point(px(x), px(y)), point(px(right), px(bottom)));
        let left = rect(244., 62., 662., 679.);
        let right = rect(663., 62., 1080., 679.);
        let glide = Glide::default();
        glide.from.set(Some(left));
        assert_eq!(glide.frame(0.), None);
        glide.to.set(Some(right));
        assert_eq!(glide.frame(0.), Some(left));
        assert_eq!(glide.frame(0.5), Some(rect(453.5, 62., 871., 679.)));
        assert_eq!(glide.frame(1.), Some(right));
        let lower = rect(45., 310.5, 395., 507.);
        glide.from.set(Some(rect(45., 35., 395., 310.)));
        glide.to.set(Some(lower));
        assert_eq!(glide.frame(0.5), Some(rect(45., 172.75, 395., 408.5)));
        assert_eq!(glide.frame(1.), Some(lower));
        glide.from.set(None);
        assert_eq!(glide.frame(0.25), Some(lower));
    }

    #[test]
    fn natural_overshoots_once_inside_the_split_and_snappy_never_does() {
        let glide = Glide::default();
        let rect = |x, w| Bounds::new(point(px(x), px(0.)), olo_kit::size(px(w), px(200.)));
        let start = Instant::now();
        for width in [400., 9.] {
            let a = rect(0., 600.);
            let b = rect(601., width);
            for (from, to) in [(a, b), (b, a)] {
                glide.from.set(Some(from));
                glide.to.set(Some(to));
                for style in [MotionStyle::Snappy, MotionStyle::Natural] {
                    let transfer = Transfer { start, motion: Motion::Move(style), reversed: false };
                    let mut past = false;
                    let mut last = 0.;
                    for i in 0..=100 {
                        let at = start + style.duration() * i / 100;
                        let distance = transfer.distance(transfer.progress(at));
                        let bounds = glide.frame(distance).unwrap();
                        assert!(bounds.left() >= a.left() && bounds.right() <= b.right());
                        assert!(bounds.size.width > px(0.) && distance <= 1.044);
                        if past {
                            assert!(distance >= 1.);
                        } else {
                            assert!(distance >= last);
                        }
                        if distance > 1.02 {
                            assert_ne!(bounds, to);
                            past = true;
                        }
                        last = distance;
                    }
                    assert_eq!(last, 1.);
                    assert_eq!(past, style == MotionStyle::Natural);
                }
            }
        }
    }

    #[test]
    fn reversing_a_move_reuses_the_intermediate_position() {
        let mut view = split();
        let mut focus = Focus::default();
        let now = Instant::now();
        let ms = Duration::from_millis;
        let motion = Motion::Move(MotionStyle::Natural);
        focus.select("local", "s", &view, "a", motion, now);
        view.focused_block_id = Some("b".into());
        focus.select("local", "s", &view, "b", motion, now);
        let turn = now + ms(50);
        let forward = focus.transfer_for("b").unwrap();
        let outward = forward.progress(turn);
        focus.glide = Some(Rc::default());
        view.focused_block_id = Some("a".into());
        focus.select("local", "s", &view, "a", motion, turn);
        assert!(focus.glide.is_none());
        let back = focus.transfer_for("a").unwrap();
        assert_eq!(back.progress(turn), 1. - outward);
        assert_eq!(back.distance(back.progress(turn)), 1. - forward.distance(outward));
        assert_eq!(back.progress(turn + ms(50)), 1.);
    }

    #[test]
    fn reduce_motion_overrides_both_border_styles_without_changing_the_book() {
        let test = "ui::preferences::appearance::tests::reduce_motion_overrides_both_border_styles_without_changing_the_book";
        if !crate::ui::client_tests::isolated(test, false) {
            return;
        }
        let mut model = SettingsModel::from_native(&Settings::default());
        let style = "client.setting.interface.animation.style";
        let outline = "client.setting.interface.active_panes.active_border_animation";
        for animation in ["snappy", "natural"] {
            model.apply(style, &serde_json::json!({"value":animation})).unwrap();
            for choice in ["move", "fade"] {
                model.apply(outline, &serde_json::json!({"value":choice})).unwrap();
                let selected = Motion::read(&model).unwrap();
                olo_kit::set_reduce_motion(true);
                assert_eq!(Motion::read(&model), None);
                assert_eq!(model.text(style), animation);
                assert_eq!(model.text(outline), choice);
                olo_kit::set_reduce_motion(false);
                assert_eq!(Motion::read(&model), Some(selected));
            }
        }
    }

    #[test]
    fn either_off_switch_stops_the_transition() {
        let mut model = SettingsModel::from_native(&Settings::default());
        let animation = "client.setting.interface.animation.style";
        let outline = "client.setting.interface.active_panes.active_border_animation";
        model.apply(outline, &serde_json::json!({"value":"fade"})).unwrap();
        model.apply(animation, &serde_json::json!({"value":"off"})).unwrap();
        assert_eq!(Motion::read(&model), None);
        for (style, ms) in [("snappy", 100), ("natural", 200)] {
            model.apply(animation, &serde_json::json!({"value":style})).unwrap();
            assert_eq!(Motion::read(&model), Some(Motion::Fade(Duration::from_millis(ms))));
        }
        model.apply(outline, &serde_json::json!({"value":"off"})).unwrap();
        assert_eq!(Motion::read(&model), None);
        model.apply(outline, &serde_json::json!({"value":"move"})).unwrap();
        assert_eq!(Motion::read(&model), Some(Motion::Move(MotionStyle::Natural)));
        model.apply("client.setting.interface.active_panes.active_border_opacity", &serde_json::json!({"value":0.0})).unwrap();
        assert_eq!(Motion::read(&model), None);
    }

    #[test]
    fn an_inactive_window_dims_the_configured_opacity_once() {
        for opacity in [0., 0.25, 0.5, 1.] {
            let color = style::c([184, 29, 74, 255]).opacity(opacity);
            assert_eq!(window_border(color, true), color);
            assert_eq!(window_border(color, false), color.opacity(0.5));
        }
    }

    #[test]
    fn the_header_follows_the_program_only_while_the_padding_does() {
        let mut style = PaneStyle { program_background: true, ..Default::default() };
        for fill in [PaddingFill::Off, PaddingFill::Always, PaddingFill::Automatic] {
            style.padding_fill = fill;
            assert_eq!(follows_program(&style), fill != PaddingFill::Off);
        }
        style.program_background = false;
        assert!(!follows_program(&style));
        let mut block = crate::hub::BlockRuntime::new(40, 12, &TerminalTheme::default());
        assert_eq!(program_background(&block, PaddingFill::Automatic), None);
        for (bytes, expected) in [(b"\x1b[2J".as_slice(), None), (b"\x1b]11;#721f53\x07", Some(Rgb::new(114, 31, 83))), (b"ordinary output", Some(Rgb::new(114, 31, 83))), (b"\x1b]111\x07", None)] {
            block.terminal.vt_write(bytes);
            let _ = block.frame.capture(&mut block.render_state, &block.terminal).unwrap();
            assert_eq!(program_background(&block, PaddingFill::Automatic), expected);
            assert_eq!(program_background(&block, PaddingFill::Always), expected);
            assert_eq!(program_background(&block, PaddingFill::Off), None);
        }
        block.terminal.vt_write(b"\x1b[48;2;114;31;83m\x1b[2J\x1b[H");
        let _ = block.frame.capture(&mut block.render_state, &block.terminal).unwrap();
        assert_eq!(program_background(&block, PaddingFill::Automatic), None);
        assert_eq!(program_background(&block, PaddingFill::Always), Some(Rgb::new(114, 31, 83)));
        block.terminal.vt_write(b"\x1b[0mx");
        let _ = block.frame.capture(&mut block.render_state, &block.terminal).unwrap();
        assert_eq!(program_background(&block, PaddingFill::Always), None);
    }

    #[test]
    fn bars_follow_the_terminal_theme_only_when_tint_is_enabled() {
        let key = "client.setting.interface.appearance.tint";
        let mut model = SettingsModel::from_native(&Settings::default());
        let p = olo_theme::Palette::light();
        let mut theme = TerminalTheme { selection_bg: Some(Rgb::new(64, 0, 0)), ..Default::default() };
        let plain = Bars::new(&model, &theme).ground(&p);
        model.apply(key, &serde_json::json!({})).unwrap();
        let red = Bars::new(&model, &theme).ground(&p);
        theme.selection_bg = Some(Rgb::new(0, 0, 64));
        let blue = Bars::new(&model, &theme).ground(&p);
        assert!(red[0] > blue[0] && red[2] < blue[2]);
        model.apply(key, &serde_json::json!({})).unwrap();
        assert_eq!(Bars::new(&model, &theme).ground(&p), plain);
    }

    #[test]
    fn header_tints_preserve_contrast_in_both_palettes() {
        for p in [olo_theme::Palette::light(), olo_theme::Palette::dark()] {
            for tint in [None, Some(Rgb::new(60, 90, 130))] {
                let bars = Bars { tint, ..Default::default() };
                let base = bars.ground(&p);
                for bg in [Rgb::new(0, 0, 0), Rgb::new(255, 255, 255), Rgb::new(114, 31, 83)] {
                    let tinted = bars.with_program(Some(bg));
                    let fill = tinted.ground(&p);
                    assert_ne!(fill, base);
                    assert!(olo_theme::contrast(p.panel_text, fill) >= 4.5);
                    assert!(olo_theme::contrast(p.control_text, fill) >= 4.5);
                    assert_eq!(tinted.with_program(None).ground(&p), base);
                }
            }
        }
    }

    #[test]
    fn the_last_hover_exit_does_not_hide_another_panes_header() {
        let root = BlockKey { host_key: "one".into(), session_id: "s".into(), block_id: "a".into() };
        let next = BlockKey { host_key: "two".into(), ..root.clone() };
        let mut headers = Headers::default();
        assert!(headers.hover(&root, true));
        assert!(headers.hover(&next, true));
        assert!(!headers.hover(&root, false));
        assert_eq!(headers.hovered, Some(next.clone()));
        assert!(headers.hover(&next, false));
        assert!(headers.hovered.is_none());
    }

    #[test]
    fn tab_color_distinguishes_the_active_tab_from_its_focused_pane() {
        for (color, expected) in [("never", [false, false, false]), ("active_panes", [false, false, true]), ("active_tabs", [false, true, true]), ("always", [true, true, true])] {
            let icons = TabIcons { limit: 1, color, tint: None };
            assert_eq!([icons.colored(false, true), icons.colored(true, false), icons.colored(true, true)], expected);
        }
    }
}

pub(in crate::ui) fn follows_program(style: &PaneStyle) -> bool {
    style.program_background && style.padding_fill != PaddingFill::Off
}

pub(in crate::ui) fn program_background(block: &crate::hub::BlockRuntime, fill: PaddingFill) -> Option<Rgb> {
    olo_rex_term::terminal_pane::padding_background(&block.frame, fill).filter(|&rgb| rgb != block.current_theme.background)
}

#[derive(Default, Clone, Copy, Hash)]
pub(in crate::ui) struct Bars {
    tint: Option<Rgb>,
    gloss: bool,
    program: Option<Rgb>,
}

impl Bars {
    pub(in crate::ui) fn new(model: &SettingsModel, theme: &TerminalTheme) -> Self {
        let accent = theme.selection_bg.or(theme.cursor).unwrap_or(theme.foreground);
        let tint = model.flag("client.setting.interface.appearance.tint").then_some(accent);
        Self { tint, gloss: model.text("client.setting.interface.appearance.style") == "glass", program: None }
    }

    pub(in crate::ui) fn with_program(self, program: Option<Rgb>) -> Self {
        Self { program, ..self }
    }

    pub(in crate::ui) fn tinted_by_program(self) -> bool {
        self.program.is_some()
    }

    pub(in crate::ui) fn ground(self, p: &olo_theme::Palette) -> olo_theme::Rgba {
        let mut panel = p.panel_background;
        // A terminal can use a dark theme on a light desktop or vice versa.
        for (color, share) in [(self.tint, 0.10), (self.program, 0.20)] {
            let Some(rgb) = color else { continue };
            for weight in [share, share * 0.5, share * 0.25] {
                let fill = olo_theme::mix(panel, [rgb.r, rgb.g, rgb.b, 255], weight);
                if olo_theme::contrast(p.panel_text, fill) >= 4.5 && olo_theme::contrast(p.control_text, fill) >= 4.5 {
                    panel = fill;
                    break;
                }
            }
        }
        panel
    }

    pub(in crate::ui) fn paint(self, g: &mut Painter, b: Bounds<Pixels>, p: &olo_theme::Palette) {
        let base = style::c(self.ground(p));
        style::fill_rect(g, b, base);
        if self.gloss && p.gloss[3] > 0 {
            let shine = style::c(p.gloss);
            style::vgradient(g, b, shine, shine.opacity(0.0));
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Motion {
    Fade(Duration),
    Move(MotionStyle),
}

impl Motion {
    fn read(model: &SettingsModel) -> Option<Self> {
        if olo_kit::reduce_motion() {
            return None;
        }
        let style = model.animation_style()?;
        if !model.flag("client.setting.interface.active_panes.active_border") || model.number("client.setting.interface.active_panes.active_border_opacity") == 0. {
            return None;
        }
        match model.text("client.setting.interface.active_panes.active_border_animation") {
            "fade" => Some(Self::Fade(style.duration())),
            "move" => Some(Self::Move(style)),
            _ => None,
        }
    }

    fn duration(self) -> Duration {
        match self {
            Self::Move(style) => style.duration(),
            Self::Fade(d) => d,
        }
    }
}

#[derive(Clone, Copy)]
struct Transfer {
    start: Instant,
    motion: Motion,
    reversed: bool,
}

impl Transfer {
    fn distance(self, progress: f32) -> f32 {
        let Motion::Move(style) = self.motion else { return progress };
        if self.reversed { 1. - style.travel(1. - progress) } else { style.travel(progress) }
    }

    fn progress(self, now: Instant) -> f32 {
        let elapsed = now.saturating_duration_since(self.start);
        (elapsed.as_secs_f32() / self.motion.duration().as_secs_f32()).min(1.)
    }
}

#[derive(Default)]
struct Focus {
    host: String,
    session: String,
    tab: String,
    layer: String,
    selected: String,
    previous: String,
    transfer: Option<Transfer>,
    glide: Option<Rc<Glide>>,
}

impl Focus {
    fn select(&mut self, host: &str, session: &str, window: &olo_rex_client::WindowView, id: &str, motion: Motion, now: Instant) {
        let Some(surface) = crate::workspace::surfaces(window).find(|s| s.tree.is_some() && s.head.block_id == id) else {
            *self = Self::default();
            return;
        };
        let layer = surface.layer;
        let present = |key: &str| crate::workspace::block(layer, key).is_some();
        if self.host != host || self.session != session || self.tab != window.window_id || self.layer != layer.layer_id || !present(&self.selected) {
            *self = Self { host: host.into(), session: session.into(), tab: window.window_id.clone(), layer: layer.layer_id.clone(), selected: id.into(), ..Default::default() };
            return;
        }
        if self.transfer.is_some_and(|t| t.motion != motion || t.progress(now) >= 1. || !present(&self.previous)) {
            self.transfer = None;
            self.glide = None;
        }
        if self.selected == id {
            return;
        }
        // A reversal continues from the visible position or opacity.
        let (start, reversed) = match self.transfer {
            Some(t) if self.previous == id => {
                let remaining = motion.duration().saturating_sub(now.saturating_duration_since(t.start));
                (now.checked_sub(remaining).unwrap_or(now), !t.reversed)
            }
            _ => (now, false),
        };
        std::mem::swap(&mut self.previous, &mut self.selected);
        self.selected.clear();
        self.selected.push_str(id);
        self.glide = None;
        self.transfer = Some(Transfer { start, motion, reversed });
    }

    fn transfer_for(&self, id: &str) -> Option<Transfer> {
        self.transfer.filter(|t| id == self.selected || id == self.previous && matches!(t.motion, Motion::Fade(_)))
    }
}

/// Both panes need the same start time, regardless of which is laid out first.
pub(in crate::ui) fn follow_focus(host: &str, session: &str, window: &olo_rex_client::WindowView, selected: Option<&str>, model: &SettingsModel, cx: &mut olo_kit::Cx<PanesView>) {
    let motion = cx.is_window_active().then(|| Motion::read(model)).flatten();
    let focus = cx.window_state::<Focus>();
    match selected.zip(motion) {
        Some((id, motion)) => focus.select(host, session, window, id, motion, Instant::now()),
        None if !focus.selected.is_empty() => *focus = Focus::default(),
        None => {}
    }
}

/// Measure the two pane outlines after layout. The split may have
/// stacked them, moved a divider, or changed the height of a header.
#[derive(Default)]
struct Glide {
    from: std::cell::Cell<Option<Bounds<Pixels>>>,
    to: std::cell::Cell<Option<Bounds<Pixels>>>,
}

impl Glide {
    fn marker(self: &Rc<Self>, target: bool, start: Instant) -> Element {
        let glide = self.clone();
        div().id(style::key(("rex-outline", start, target))).absolute().inset_0().on_bounds_changed(move |bounds, _| {
            let place = if target { &glide.to } else { &glide.from };
            place.set(Some(*bounds));
        })
    }

    fn frame(&self, distance: f32) -> Option<Bounds<Pixels>> {
        let to = self.to.get()?;
        let Some(from) = self.from.get() else { return Some(to) };
        if distance == 1. {
            return Some(to);
        }
        // The inner edge can spring past the divider. Keep the outside
        // edge on the split, even when the destination is a narrow sliver.
        let t = distance.clamp(0., 1.);
        let end = if distance > 1. { to } else { from };
        let edge = |a: Pixels, b: Pixels, span: Pixels| {
            let limit = (span * 0.2).min(px(12.));
            a + (b - a) * t + ((b - a) * (distance - t)).clamp(-limit, limit)
        };
        let top = point(edge(from.left(), to.left(), end.size.width), edge(from.top(), to.top(), end.size.height));
        let bottom = point(edge(from.right(), to.right(), end.size.width), edge(from.bottom(), to.bottom(), end.size.height));
        Some(Bounds::from_corners(top, bottom).intersect(&from.union(&to)))
    }
}

/// A single outline belongs to the split. Each terminal clips its own drawing.
pub(in crate::ui) fn glide(layer: &str, fits: bool, theme: &TerminalTheme, cx: &mut olo_kit::Cx<PanesView>) -> Option<Element> {
    let focus = cx.window_state::<Focus>();
    let transfer = focus.transfer.filter(|t| matches!(t.motion, Motion::Move(_)))?;
    if focus.layer != layer {
        return None;
    }
    if !fits {
        focus.transfer = None;
        focus.glide = None;
        return None;
    }
    let color = border(&crate::settings::otalk::current(), theme)?;
    let glide = focus.glide.get_or_insert_with(Default::default).clone();
    Some(
        canvas(move |g, _| {
            let progress = transfer.progress(Instant::now());
            let Some(frame) = glide.frame(transfer.distance(progress)) else { return };
            style::frame_rect(g, frame, color);
            if progress < 1. && glide.from.get().is_some() {
                g.paint_again_within(0.);
            }
        })
        .absolute()
        .inset_0(),
    )
}

fn window_border(color: olo_kit::Hsla, active: bool) -> olo_kit::Hsla {
    if active { color } else { color.opacity(0.5) }
}

pub(in crate::ui) fn outline(model: &SettingsModel, key: &BlockKey, focused: bool, theme: &TerminalTheme, cx: &mut olo_kit::Cx<PanesView>) -> Option<Element> {
    let focus = cx.window_state::<Focus>();
    if let (Some(glide), Some(t)) = (&focus.glide, focus.transfer)
        && (focus.selected == key.block_id || focus.previous == key.block_id)
    {
        return Some(glide.marker(focused, t.start));
    }
    let transfer = focus.transfer_for(&key.block_id);
    if !focused && transfer.is_none() {
        return None;
    }
    let color = window_border(border(model, theme)?, cx.is_window_active());
    Some(
        canvas(move |g, b| {
            let progress = transfer.map_or(1., |t| t.progress(Instant::now()));
            if progress >= 1. {
                if focused {
                    style::frame_rect(g, b, color);
                }
                return;
            }
            style::frame_rect(g, b, color.opacity(if focused { progress } else { 1. - progress }));
            g.paint_again_within(0.0);
        })
        .absolute()
        .inset_0(),
    )
}

pub(in crate::ui) fn notice(model: &SettingsModel, text: &olo_kit::SharedString, serial: u64, available: f32, inline: bool, cx: &mut olo_kit::Cx<RexWindow>) -> Element {
    let dismiss = GlyphButton::new("Dismiss Notice", Glyph::Close).on_click(cx.listener(move |window: &mut RexWindow, _, cx| {
        if window.notice.serial == serial {
            window.dismiss_notice(cx);
        }
    }));
    let content = div()
        .id(("rex-notice", serial))
        .on_hover(cx.listener(move |window: &mut RexWindow, over: &bool, cx| {
            if window.notice.hover(serial, *over) {
                cx.invalidate();
            }
        }))
        .min_w_0()
        .occlude()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(m::TIGHT));
    if inline {
        // Reuse the existing row. Showing or dismissing a short notice
        // must not resize the programs above it.
        let label = StringView::new(text.clone()).size(style::SMALL_SIZE).height(STATUS_ROW_H).cut(true);
        return content.w_full().h(px(STATUS_ROW_H)).child(div().flex_1().min_w_0().child(label)).child(dismiss);
    }
    let position = model.text("client.setting.notifications.overview.position");
    let mut row = div().absolute().left(px(m::SPACING)).right(px(m::SPACING)).flex().flex_row();
    row = if position.starts_with("top_") { row.top(px(m::SPACING)) } else { row.bottom(px(m::SPACING)) };
    if position.ends_with("_right") {
        row = row.justify_end();
    } else if position.ends_with("_center") {
        row = row.justify_center();
    }
    let width = f32::from(style::text_width(text.to_string(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL))) + m::CONTROL_HEIGHT + 3.0 * m::TIGHT;
    let width = width.min(available - 2.0 * m::SPACING).max(m::CONTROL_HEIGHT);
    row.child(
        content
            .relative()
            .w(px(width))
            .p(px(m::TIGHT))
            .child(
                canvas(|g, b| {
                    let p = theme::palette();
                    style::fill_rect(g, b, style::c(p.panel_background));
                    style::frame_rect(g, b, style::c(p.keyboard_navigation));
                })
                .absolute()
                .inset_0(),
            )
            .child(div().min_w_0().flex_1().child(StringView::new(text.clone()).wrap(true).lines(2)))
            .child(dismiss),
    )
}

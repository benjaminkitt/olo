//! Network ▸ Shaping, as a Mac's Network Link Conditioner: a link made
//! slower, later and lossier than it is, what it receives and what it
//! sends each their own (bandwidth, delay, jitter, loss), from a network
//! to try a program on (Edge, 3G, LTE…) or one's own numbers; turned on
//! and off as root (`olo_system::shaping`). It lasts until turned off,
//! the link goes away or the computer restarts.

use olo_kit::{
    Child, Cx, IntoElement, ParentElement as _, SharedString, Styled as _, WindowCx, div, metrics as m, px,
    widgets::{Button, MenuField, StringView, TextControl, TextField},
};
use olo_system::{
    network::{Kind, Status},
    shaping::{PRESETS, Shape, ShapeError, Shaping},
};

use super::{Extra, Request, State, state_of};
use crate::{PanelView, form::Ui};

const DIVIDER: f32 = 80.0;

/// One way's fields: bandwidth (kbit/s), delay and jitter (ms), loss (%).
struct Way([Child<TextField>; 4]);

impl Way {
    fn new(cx: &mut Cx<PanelView>, names: [&'static str; 4]) -> Way {
        Way(std::array::from_fn(|i| {
            let name = names[i];
            let hint = if i == 0 { SharedString::new_static("As it goes") } else { SharedString::new("0") };
            let input = crate::form::text_field(cx, |f| f.name(name).hint(hint));
            cx.subscribe(&input, |_, _: &olo_kit::widgets::TextFieldEvent, cx| cx.notify());
            input
        }))
    }

    fn shape(&self, cx: &WindowCx) -> Result<Option<Shape>, String> {
        let text = |i: usize| self.0[i].read(cx).text().trim().to_owned();
        let whole = |i: usize, problem: &'static str| -> Result<u64, String> {
            let t = text(i);
            if t.is_empty() { Ok(0) } else { t.parse::<u64>().map_err(|_| olo_kit::words::tr(problem).to_owned()) }
        };
        let loss = match text(3) {
            t if t.is_empty() => 0.0,
            t => t.trim_end_matches('%').trim().parse::<f32>().map_err(|_| olo_kit::words::tr("The loss is a number, in percent.").to_owned())?,
        };
        let s = Shape {
            rate_kbit: whole(0, "Enter a whole number for bandwidth.")?,
            delay_ms: whole(1, "Enter a whole number for delay.")?.min(u32::MAX as u64) as u32,
            jitter_ms: whole(2, "Enter a whole number for jitter.")?.min(u32::MAX as u64) as u32,
            loss,
        };
        s.validate().map_err(|problem| match problem {
            ShapeError::Loss => olo_kit::words::tr("Loss must be between 0% and 100%."),
            ShapeError::Delay => olo_kit::words::tr("Delay and jitter can’t exceed one minute."),
            ShapeError::Jitter => olo_kit::words::tr("Jitter can’t exceed the delay."),
        })?;
        Ok((!s.is_nothing()).then_some(s))
    }

    fn fill(&self, s: Option<Shape>, cx: &mut WindowCx) {
        let s = s.unwrap_or_default();
        let nonzero = |v: u64| if v == 0 { String::new() } else { v.to_string() };
        let texts = [nonzero(s.rate_kbit), nonzero(s.delay_ms as u64), nonzero(s.jitter_ms as u64), if s.loss > 0.0 { format!("{}", s.loss) } else { String::new() }];
        for (f, t) in self.0.iter().zip(texts) {
            f.update(cx, |f, cx| f.set_text(t, cx));
        }
    }
}

const LABELS: [&str; 4] = ["Bandwidth:", "Delay:", "Jitter:", "Loss:"];

pub struct Edit {
    device: usize,
    down: Way,
    up: Way,
    /// What the fields were filled from (the link, its shaping).
    loaded: Option<(String, Shaping)>,
}

impl Edit {
    pub fn new(cx: &mut Cx<PanelView>) -> Edit {
        Edit {
            device: 0,
            down: Way::new(cx, ["Received Bandwidth", "Received Delay", "Received Jitter", "Received Loss"]),
            up: Way::new(cx, ["Sent Bandwidth", "Sent Delay", "Sent Jitter", "Sent Loss"]),
            loaded: None,
        }
    }

    fn edited(&self, cx: &WindowCx) -> Result<Shaping, String> {
        Ok(Shaping { down: self.down.shape(cx)?, up: self.up.shape(cx)? })
    }
}

fn way_text(s: &Shape) -> String {
    let mut parts = Vec::new();
    if s.rate_kbit > 0 {
        parts.push(if s.rate_kbit >= 1000 && s.rate_kbit.is_multiple_of(1000) { format!("{} Mbit/s", s.rate_kbit / 1000) } else { format!("{} kbit/s", s.rate_kbit) });
    }
    if s.delay_ms > 0 {
        parts.push(if s.jitter_ms > 0 { format!("{} ± {} ms", s.delay_ms, s.jitter_ms) } else { format!("{} ms", s.delay_ms) });
    }
    if s.loss > 0.0 {
        parts.push(olo_kit::tr!("{}% lost", s.loss));
    }
    parts.join(", ")
}

pub fn ui(ui: &mut Ui, st: &mut State, status: &Status, extra: &Extra, busy: bool) {
    let links: Vec<_> = status.devices.iter().filter(|d| d.kind != Kind::Other).cloned().collect();
    if links.is_empty() {
        return ui.note("There are no links to shape.");
    }
    let e = &mut st.shape;
    e.device = e.device.min(links.len() - 1);
    let names: Vec<SharedString> = links.iter().map(super::interface_name).collect();
    let pick = ui.on_view(|v, i: &usize, cx| {
        if let Some(st) = state_of(v) {
            st.shape.device = *i;
        }
        cx.notify();
    });
    ui.add(MenuField::new("shaping-link", names, e.device).label("Link:").divider(DIVIDER).on_change(pick));
    let iface = links[e.device].interface.clone();
    let now = extra.shaping.iter().find(|(i, _)| *i == iface).map(|(_, s)| *s).unwrap_or_default();
    if e.loaded.as_ref() != Some(&(iface.clone(), now)) {
        e.down.fill(now.down, ui.cx);
        e.up.fill(now.up, ui.cx);
        e.loaded = Some((iface.clone(), now));
    }
    let state = match (now.down, now.up) {
        (None, None) => olo_kit::words::tr("Not shaped: as fast as it goes.").to_owned(),
        (d, u) => {
            let way = |s: Option<Shape>| s.map(|s| way_text(&s)).unwrap_or_else(|| olo_kit::words::tr("as it goes").into());
            olo_kit::tr!("Shaped. Received: {}. Sent: {}.", way(d), way(u))
        }
    };
    ui.add(super::labelled(DIVIDER, "Now:", StringView::new(state)));
    // A network to start from, named while the fields are its.
    let edited = st.shape.edited(ui.cx);
    let like = edited.as_ref().ok().and_then(|s| PRESETS.iter().position(|p| s.down == Some(p.down) && s.up == Some(p.up))).map_or(0, |i| i + 1);
    let first = if like == 0 && edited.as_ref().is_ok_and(|s| s.is_on()) { "Custom" } else { "Choose…" };
    let mut presets: Vec<SharedString> = vec![first.into()];
    presets.extend(PRESETS.iter().map(|p| SharedString::from(p.name)));
    let fill = ui.on_view(|v, i: &usize, cx| {
        let Some(st) = state_of(v) else { return };
        if let Some(p) = i.checked_sub(1).and_then(|i| PRESETS.get(i)) {
            st.shape.down.fill(Some(p.down), cx);
            st.shape.up.fill(Some(p.up), cx);
        }
        cx.notify();
    });
    ui.add(MenuField::new("shaping-preset", presets, like).label("Like:").divider(DIVIDER).on_change(fill));
    let labels: Vec<_> = LABELS.iter().zip(["kbit/s", "ms", "ms", "%"]).map(|(label, unit)| format!("{} ({unit})", olo_kit::words::label_name(olo_kit::words::tr(label)))).collect();
    let divider = crate::form::divider_for(&labels.iter().map(String::as_str).collect::<Vec<_>>());
    let row = || div().flex().flex_row().items_center().gap(px(m::SPACING * 2.0));
    let column = || div().flex_1().min_w_0();
    ui.add(row().child(div().w(px(divider))).child(column().child(olo_kit::widgets::heading("Received"))).child(column().child(olo_kit::widgets::heading("Sent"))));
    for (i, label) in labels.into_iter().enumerate() {
        ui.add(
            row()
                .child(div().w(px(divider)).child(StringView::new(label)))
                .child(column().child(TextControl::new(ui.cx, &st.shape.down.0[i])))
                .child(column().child(TextControl::new(ui.cx, &st.shape.up.0[i]))),
        );
    }
    if let Err(why) = &edited {
        ui.problem_note(why.clone());
    }
    let changed = edited.as_ref().is_ok_and(|s| *s != now);
    let off_iface = iface.clone();
    let off = ui.on_click_view(move |v, cx| {
        if let Some(st) = state_of(v) {
            let _ = st.link.tx.send(Request::Shape { interface: off_iface.clone(), shaping: Shaping::default() });
        }
        cx.notify();
    });
    let apply = ui.on_click_view(move |v, cx| {
        let Some(st) = state_of(v) else { return };
        if let Ok(shaping) = st.shape.edited(cx) {
            let _ = st.link.tx.send(Request::Shape { interface: iface.clone(), shaping });
        }
        cx.notify();
    });
    let label = if now.is_on() { "Apply" } else { "Turn On" };
    ui.note("Limits end on disconnect or restart. An administrator must approve changes.");
    ui.add(div().flex_1());
    ui.add(
        div()
            .flex()
            .flex_row()
            .gap(px(m::SPACING))
            .child(div().flex_1())
            .child(Button::new("Turn Off").enabled(now.is_on() && !busy).on_click(off))
            .child(Button::new(label).default(changed).enabled(changed && edited.as_ref().is_ok_and(|s| s.is_on()) && !busy).on_click(apply))
            .into_element(),
    );
}

#[cfg(test)]
mod tests {
    use crate::{Panel, PanelView};
    use olo_kit::{WindowOptions, lint};
    use olo_protocol::Settings;

    #[test]
    fn shaping_labels_put_the_unit_next_to_the_translated_name() {
        crate::test_language::in_locale("fr", "UTC", &[("OLO_NM_BUS", "")], || {
            let _lint = lint::Lint::new();
            let panel = Panel::Network;
            let at = panel.sections().iter().position(|s| s.name == "Shaping").unwrap();
            let (w, h) = panel.design();
            crate::set_for_tests(crate::lint::fresh_prefs());
            let window = olo_kit::open_window(WindowOptions::new(panel.window_title(), w, h).fits_content(), move |cx| PanelView::at(panel, at, Settings::default(), cx));
            for (language, label) in [("fr", "Bande passante (kbit/s)"), ("zh-Hans", "带宽 (kbit/s)")] {
                window.with(move |cx| {
                    olo_kit::words::set(language);
                    cx.refresh();
                });
                lint::settle(&window);
                let nodes = lint::nodes(&window);
                let labels: Vec<_> = nodes.iter().filter(|n| n.role == "Label" && !n.offscreen).filter_map(|n| n.name.as_deref()).collect();
                assert!(labels.contains(&label), "{language}: {labels:?}");
                let lines = lint::drawn(&window, olo_kit::review::drawn_lines);
                let hint = olo_kit::words::tr("As it goes");
                assert_eq!(lines.iter().filter(|(text, ..)| text == hint).count(), 2, "{language}: {lines:?}");
            }
            window.close();
        });
    }
}

//! The layout review (`{"review":true}` on the app's socket:
//! `tsession review`, `olo-screen review`), with the checks of
//! `olo_kit_base::layout_review`. Asked for, each window draws
//! everything once more while the kit's drawing ([`crate::style`],
//! labels, text fields, icons) says what it drew; that goes to the
//! checks and the answer goes back. Otherwise nothing is recorded:
//! drawing costs one check of whether the window is being reviewed.
//!
//! What is in an area on a grid of its own ([`own_grid`]) or centred in
//! a band nothing fills ([`band`]) is marked so.

use crate::app::Frame;
use olo_interface::{Bounds, Painter, Pixels, WindowCx};
use olo_kit_base::{
    commands::WindowReview,
    layout_review::{self as checks, Control, CutText, FieldCut, Fill, Icon, Parts, Text},
};

/// A window the review leaves out (a menu showing: not a window's
/// layout), said as the window is made.
#[derive(Default)]
pub(crate) struct NotReviewed(pub(crate) bool);

/// A worker is still laying out this window at its new size. Set the
/// flag while the old content is visible and clear it on success or
/// failure. This lets a reviewer wait without delaying the next frame.
#[derive(Default)]
pub struct LayoutPending(pub bool);

/// Closer than this, two things count as lined up (a rounding).
const SAME: f32 = 0.5;

/// Whether what `g` draws is being recorded for a review: not what
/// can't be seen (wholly faded: DeskCalc's line kept, with the keyboard,
/// under why it couldn't be worked out, read as text over text), nor
/// what decorates what is (`unrecorded`).
pub(crate) fn recording(g: &Painter) -> bool {
    g.has_ext() && g.element_opacity() > 0.0 && !DECORATING.get()
}

thread_local! {
    /// Painting what decorates something the review judges
    /// (`unrecorded`).
    static DECORATING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// `paint`, left out of the review: what decorates something it judges
/// and isn't anything of its own (a desktop label's halo, its words drawn
/// again a pixel round them, read as text over text and moved the lines
/// the review judges; the words and their shadow are judged as ever).
pub fn unrecorded<R>(g: &mut Painter, paint: impl FnOnce(&mut Painter) -> R) -> R {
    let was = DECORATING.replace(true);
    let r = paint(g);
    DECORATING.set(was);
    r
}

thread_local! {
    /// How far what's being recorded shows from where it was drawn
    /// (`Painter::scrolled_by`): the review goes by where things show.
    static SHIFT: std::cell::Cell<(f32, f32)> = const { std::cell::Cell::new((0.0, 0.0)) };
}

fn with_parts(g: &mut Painter, f: impl FnOnce(&mut Parts, checks::Rect)) {
    let by = g.scrolled_by();
    SHIFT.set((f32::from(by.x), f32::from(by.y)));
    let clip = kb(g.clip());
    if let Some(parts) = g.ext::<Parts>() {
        f(parts, clip);
    }
    SHIFT.set((0.0, 0.0));
}

/// `b` as the checks take it, where it shows (within [`with_parts`]:
/// moved by what scrolls round it).
fn kb(b: Bounds<Pixels>) -> checks::Rect {
    let (dx, dy) = SHIFT.get();
    let (x, y) = (f32::from(b.origin.x) + dx, f32::from(b.origin.y) + dy);
    checks::Rect::from_min_max(checks::pos2(x, y), checks::pos2(x + f32::from(b.size.width), y + f32::from(b.size.height)))
}

/// A side pane's grip, `b`, from the pane's edge: an undrawn grip, and
/// what is across it is another column of the window.
pub(crate) fn side_divider(g: &mut Painter, b: Bounds<Pixels>) {
    undrawn_grip(g);
    with_parts(g, |parts, clip| {
        if let Some(r) = shown(b, clip) {
            parts.side_dividers.push(r);
        }
    });
}

/// The grip stays in the agent tree. Only the panes beside it draw edges.
pub(crate) fn undrawn_grip(g: &mut Painter) {
    if let Some(&id) = g.lineage().first()
        && let Some(parts) = g.ext::<Parts>()
    {
        parts.undrawn_grips.push(id);
    }
}

/// A rectangle filled with `color` (`style`'s lines, frames and fills).
pub(crate) fn fill(g: &mut Painter, b: Bounds<Pixels>, color: olo_interface::Hsla) {
    if !recording(g) {
        return;
    }
    with_parts(g, |parts, clip| {
        let r = kb(b);
        let seen = r.intersect(clip);
        if !seen.is_positive() {
            return;
        }
        let cut = [r.min.y < seen.min.y, r.max.y > seen.max.y, r.min.x < seen.min.x, r.max.x > seen.max.x];
        parts.fills.push(Fill { rect: seen, cut, color: [color.h, color.s, color.l, color.a] });
        parts.covers.push(seen);
        if seen == r {
            parts.whole_covers.push(seen);
        }
    });
}

/// An opaque gradient filling `b`.
pub(crate) fn gradient(g: &mut Painter, b: Bounds<Pixels>) {
    if !recording(g) {
        return;
    }
    with_parts(g, |parts, clip| {
        let r = kb(b);
        parts.covers.push(r.intersect(clip));
        if clip.contains_rect(r) {
            parts.whole_covers.push(r);
        }
    });
}

/// A line of text: where it was laid out (`rect`, its first glyph's
/// origin at `left`), its baseline, and its size in points.
pub(crate) fn text(g: &mut Painter, rect: Bounds<Pixels>, baseline: Pixels, text: &str, size: f32) {
    if !recording(g) {
        return;
    }
    // (Words an app paints itself, made at run time and never asked for,
    // written down if they're being found: `words::finding_unasked`.)
    crate::words::unasked(text);
    let lineage = g.lineage().to_vec();
    with_parts(g, |parts, clip| {
        let label: String = text.split('\n').next().unwrap_or("").trim().chars().take(28).collect();
        let r = kb(rect);
        if label.is_empty() {
            return;
        }
        if crate::words::auditing() && r.intersect(clip).is_positive() {
            parts.word_samples.push((r.intersect(clip), text.to_owned()));
        }
        // Text a clip cuts: scrolled out of sight, or cut off (the
        // checks tell which by the scroll views).
        if !clip.expand(SAME).contains_rect(r) {
            if r.intersects(clip) {
                parts.cut_texts.push(CutText { rect: r, clip, label, named: false });
            }
            return;
        }
        let baseline = f32::from(baseline) + SHIFT.get().1;
        if !lineage.is_empty() {
            parts.text_lineages.push((parts.texts.len(), lineage));
        }
        parts.texts.push(Text { rect: r, baseline, middle: baseline - size * checks::CAP_HEIGHT / 2.0, left: r.min.x, label, size });
    });
}

/// A name `label` cut short with "…" to fit `rect`, where it must show
/// whole (a tab view's tab: what the page is for): "text-cut". A
/// document's title cut so (a tab strip's) is no fault, so only the
/// widget that knows says so.
pub(crate) fn cut_name(g: &mut Painter, rect: Bounds<Pixels>, label: &str) {
    if !recording(g) {
        return;
    }
    with_parts(g, |parts, _| {
        let r = kb(rect);
        let label: String = label.chars().take(28).collect();
        parts.cut_texts.push(CutText { rect: r, clip: r, label, named: true });
    });
}

/// A field's idle value needs more room. Record the field name and its
/// widths so the review never needs the value.
pub(crate) fn field_cut(g: &mut Painter, bounds: Bounds<Pixels>, name: &str, value_width: Pixels) {
    if !recording(g) {
        return;
    }
    with_parts(g, |parts, clip| {
        let rect = kb(bounds);
        if clip.expand(SAME).contains_rect(rect) {
            parts.field_cuts.push(FieldCut { name: name.to_owned(), rect, value_width: f32::from(value_width) });
        }
    });
}

/// A picture drawn from a bitmap `texture` pixels in size, all of it.
pub(crate) fn icon(g: &mut Painter, b: Bounds<Pixels>, texture: [usize; 2]) {
    if !recording(g) {
        return;
    }
    with_parts(g, |parts, clip| {
        let r = kb(b);
        // Pictures (thumbnails, previews) are scaled anyway; icons are
        // drawn at their size.
        if r.width() <= 128.0 && r.height() <= 128.0 && r.intersects(clip) {
            // (Part of it cut by what holds it, a row half scrolled out
            // of sight: drawn whole, but not all of it shows.)
            parts.icons.push(Icon { rect: r, texture: Some(texture), whole: clip.expand(SAME).contains_rect(r) });
        }
    });
}

/// The text in `b` is laid out on a grid of its own (a terminal's
/// screen), not the window's: it isn't held level with what's beside
/// it. Call it as it's drawn. What shows of it, as of a container: a
/// screen drawn from its foot in a shorter pane, its first rows cut by
/// the pane, is no grid over what is above the pane.
pub fn own_grid(g: &mut Painter, b: Bounds<Pixels>) {
    with_parts(g, |parts, clip| {
        if let Some(r) = shown(b, clip) {
            parts.grids.push(r);
        }
    });
}

/// `b` is a box or a pane what's in it must fit in (a BBox's frame, a tab
/// view's pane): the review finds what runs out of it.
pub fn container(g: &mut Painter, b: Bounds<Pixels>) {
    with_parts(g, |parts, clip| {
        if let Some(r) = shown(b, clip) {
            parts.containers.push(r);
        }
    });
}

/// `b` is a box drawn by a frame laid over what it holds, the frame and
/// what it holds side by side in one element (a BBox's frame and its
/// rows, a tab view's face and its page): the review finds what runs out
/// of it, and each line of text that element holds is in it, wherever it
/// is laid out (a line under its page, across the panel's foot, starts in
/// no box). Not for a box an element draws round what it paints itself:
/// that is `container`.
pub fn holding_box(g: &mut Painter, b: Bounds<Pixels>) {
    let (frame, holder) = (g.lineage().first().copied(), g.lineage().get(1).copied());
    with_parts(g, |parts, clip| {
        // A short pane can lose all its height to the bottom inset.
        // Keep its top edge for the rows it holds, even when none fit.
        // A normal pane scrolled out of sight still drops out.
        let mut rect = kb(b);
        let collapsed = rect.height() <= 0.0;
        if collapsed {
            rect.max.y = rect.min.y;
        }
        let r = rect.intersect(clip);
        if r.is_positive() || (collapsed && r.width() > 0.0 && r.height() == 0.0) {
            if let (Some(frame), Some(holder)) = (frame, holder) {
                parts.holders.push((parts.containers.len(), holder, frame));
            }
            parts.containers.push(r);
        }
    });
}

/// What shows of `b` in `clip` (a box half scrolled out of sight is, to
/// the review, the half that shows: what's below isn't in it), if any
/// does.
fn shown(b: Bounds<Pixels>, clip: checks::Rect) -> Option<checks::Rect> {
    let r = kb(b).intersect(clip);
    r.is_positive().then_some(r)
}

/// `b` is a tab view's pane: what's in it must fit, and a window's pages
/// are measured in it (the lint's fit check).
pub fn pane(g: &mut Painter, b: Bounds<Pixels>) {
    holding_box(g, b);
    with_parts(g, |parts, clip| {
        if let Some(r) = shown(b, clip) {
            parts.panes.push(r);
        }
    });
}

/// `b` is a control's painted frame around its agent rect, such as a text
/// field's well or a default button's ring.
pub fn frame(g: &mut Painter, b: Bounds<Pixels>) {
    if !recording(g) {
        return;
    }
    with_parts(g, |parts, clip| {
        if let Some(r) = shown(b, clip) {
            parts.frames.push(r);
        }
    });
}

/// Record the separator itself so a field border cannot start a section.
pub(crate) fn separator(g: &mut Painter, b: Bounds<Pixels>) {
    if !recording(g) {
        return;
    }
    with_parts(g, |parts, clip| {
        if let Some(r) = shown(b, clip) {
            parts.separators.push(r);
        }
    });
}

/// `b` is a scroll view's viewport: what it cuts is scrolled out of
/// sight, not cut off. (ScrollView and ColumnListView say it.)
pub fn scroll_area(g: &mut Painter, b: Bounds<Pixels>) {
    with_parts(g, |parts, _| parts.scrolls.push(kb(b)));
}

/// What is in `b` is centred across it, though nothing is painted to
/// show it (a tab hanging in a strip). Call it as it's drawn.
pub fn band(g: &mut Painter, b: Bounds<Pixels>) {
    with_parts(g, |parts, _| parts.bands.push(kb(b)));
}

/// The lines of words the window draws itself (labels, a button's, a field's: what `style`
/// draws, not a paragraph the layout sets), each's first words (28 characters at most), its
/// baseline in points where it shows, and its size: for a test that holds words level with
/// others, which the agent tree can't say (its nodes are boxes). Asked on the window's looper
/// (`WindowHandle::with`), not in a view's update: the view an update holds isn't drawn.
pub fn drawn_lines(cx: &mut WindowCx) -> Vec<(String, f32, f32)> {
    drawn_text(cx).into_iter().map(|t| (t.label, t.baseline, t.size)).collect()
}

/// The painted text and its bounds in points. Use this to compare the
/// ends of figures in a column whose cells all have the same width.
pub fn drawn_text(cx: &mut WindowCx) -> Vec<olo_kit_base::layout_review::Text> {
    drawn_parts(cx).texts
}

/// Everything the window fills, in points, each with its colour: for a test that two bands
/// are filled alike, from the same edge to the same edge (a sidebar's chosen page and the
/// chosen row of the list an app sets under it). Asked on the window's looper, as
/// [`drawn_lines`].
pub fn drawn_fills(cx: &mut WindowCx) -> Vec<olo_kit_base::layout_review::Fill> {
    drawn_parts(cx).fills
}

/// All the review records of what the window draws, in points (its words with their
/// baselines, its fills, its boxes): for a test of where something is drawn against what is
/// round it. Asked on the window's looper, as [`drawn_lines`].
pub(crate) fn drawn_parts(cx: &mut WindowCx) -> Parts {
    let before = cx.set_paint_ext(Some(Box::new(Parts::default())));
    cx.refresh();
    let drawn = cx.flush_now();
    let parts = finish_recording(cx, before);
    debug_assert!(drawn, "a settled test or offscreen window can draw immediately");
    parts
}

fn finish_recording(cx: &mut WindowCx, before: Option<Box<dyn std::any::Any>>) -> Parts {
    // A release build returns an empty review if the recorder is missing.
    let recorded = cx.set_paint_ext(before).and_then(|p| p.downcast::<Parts>().ok());
    debug_assert!(recorded.is_some(), "missing review recorder");
    recorded.map(|parts| *parts).unwrap_or_default()
}

/// Keep recording until the window actually draws. A second review
/// must leave the first one's recorder in place until then.
pub(crate) fn when_drawn(cx: &mut WindowCx, read: impl FnOnce(&mut WindowCx, Parts) + 'static) {
    let before = cx.set_paint_ext(Some(Box::new(Parts::default())));
    if before.as_ref().is_some_and(|p| p.is::<Parts>()) {
        cx.set_paint_ext(before);
        cx.after_flush(move |cx| when_drawn(cx, read));
        return;
    }
    cx.refresh();
    cx.flush_then(move |cx| {
        let parts = finish_recording(cx, before);
        read(cx, parts);
    });
}

/// Review a settled test window or an offscreen drawing.
pub(crate) fn review_window(cx: &mut WindowCx, dark: bool) -> (WindowReview, (f32, f32)) {
    let mut parts = drawn_parts(cx);
    review_parts(cx, dark, &mut parts)
}

pub(crate) fn review_parts(cx: &mut WindowCx, dark: bool, parts: &mut Parts) -> (WindowReview, (f32, f32)) {
    // (What was drawn for the review is as good as any: nothing more
    // to draw.)
    let size = cx.viewport_size();
    let whole = kb(Bounds { origin: Default::default(), size });
    let (nodes, lineages) = cx.review_controls();
    // Keep each control with its own lineage when skipping a grip.
    // Other Splitters, such as a folder's column lines, do draw.
    parts.controls.reserve(nodes.len());
    for (n, lineage) in nodes.iter().zip(lineages) {
        if n.role == "Splitter" && lineage.first().is_some_and(|id| parts.undrawn_grips.contains(id)) {
            continue;
        }
        if !lineage.is_empty() {
            parts.control_lineages.push((parts.controls.len(), lineage));
        }
        parts.controls.push(Control {
            rect: kb(n.bounds),
            clip: n.clip.map_or(whole, kb),
            role: n.role.to_owned(),
            name: n.name.as_ref().map(|s| s.to_string()).unwrap_or_default(),
            clickable: n.clickable,
            element: None,
        });
    }
    // (Room what is hidden keeps, for the empty space at the foot.)
    parts.kept = cx.kept_room().into_iter().map(kb).collect();
    let (w, h) = (f32::from(size.width), f32::from(size.height));
    let scale = cx.scale_factor();
    let mut findings = checks::review(parts, w, h, scale);
    if crate::words::auditing() {
        let mut full = cx.cut_texts().into_iter().map(|(rect, text)| (kb(rect), text.to_string(), false)).collect::<Vec<_>>();
        // Paragraphs are painted by the Interface Kit. Read their visible
        // Label nodes, and the full value of a labelled pop-up.
        full.extend(nodes.iter().filter_map(|n| {
            let text = match n.role {
                "Label" | "Heading" => n.name.as_ref()?,
                "ComboBox" => n.value.as_ref()?,
                _ => return None,
            };
            let rect = kb(n.bounds).intersect(n.clip.map_or(whole, kb));
            rect.is_positive().then(|| (rect, text.to_string(), false))
        }));
        if !cx.window_state::<NotReviewed>().0 {
            full.push((whole, cx.window_title().to_string(), true));
        }
        let mut seen = std::collections::HashSet::new();
        let area = |n: &olo_interface::agent::Node| f32::from(n.bounds.size.width) * f32::from(n.bounds.size.height);
        let words = std::mem::take(&mut parts.word_samples).into_iter().map(|(rect, text)| (rect, text, false));
        for (rect, text, title) in full.into_iter().chain(words) {
            let at = rect.center();
            let node = (!title).then(|| nodes.iter().filter(|n| kb(n.bounds).contains(at)).min_by(|a, b| area(a).total_cmp(&area(b)))).flatten();
            // A field's contents belong to the person. Its empty hint can
            // still be reviewed because it has no entered value.
            if node.is_some_and(|n| matches!(n.role, "TextInput" | "PasswordInput" | "Terminal") && n.value.as_ref().is_some_and(|value| !value.is_empty())) {
                continue;
            }
            let text = text.trim();
            let Some(audit) = crate::words::audit(text) else { continue };
            let role = if title { "Window title" } else { node.map_or("Label", |n| n.role) };
            if !seen.insert((role, text.to_owned())) {
                continue;
            }
            findings.push(olo_kit_base::review::Finding {
                level: olo_kit_base::review::Level::Review,
                kind: match audit {
                    crate::words::Audit::English => "words-english",
                    crate::words::Audit::Unchecked => "words-unchecked",
                }
                .to_owned(),
                text: format!("{role} {text:?}"),
                x: rect.min.x,
                y: rect.min.y,
                width: rect.width(),
                height: rect.height(),
            });
        }
    }
    // Its menus kept current, so an item is on or off as things are
    // when it's chosen or its keys pressed, not as they were when the
    // window last said its body.
    if !crate::menu::bar_is_current(cx) {
        findings.push(olo_kit_base::review::Finding {
            level: olo_kit_base::review::Level::Error,
            kind: "menus".to_owned(),
            text: "its menu bar's menus are only as its body last said them (MenuBar::of asks again when they're used)".to_owned(),
            x: 0.0,
            y: 0.0,
            width: 0.0,
            height: 0.0,
        });
    }
    // Its menus, as every app's are (the Olo Book, "Menus").
    findings.extend(crate::app_menu::review(&crate::menu::bar_menus(cx)).into_iter().map(|(kind, text)| olo_kit_base::review::Finding {
        level: olo_kit_base::review::Level::Error,
        kind,
        text,
        x: 0.0,
        y: 0.0,
        width: 0.0,
        height: 0.0,
    }));
    let fit = (checks::overflow_depth(parts, scale), checks::bottom_slack(parts, w, h));
    let resizing = cx.window_state::<LayoutPending>().0 || cx.commit_is_held() || (cx.resize_pending() && !cx.held_state().held() && cx.root_view::<Frame>().is_some_and(Frame::awaiting_fit));
    (WindowReview { title: cx.window_title().to_string(), width: w as u32, height: h as u32, scale, dark, layer: None, surface: cx.surface_id(), resizing, menu: false, findings }, fit)
}

#[cfg(all(test, feature = "lint"))]
mod tests {
    use super::*;
    use crate::{
        Child, Cx, Element, IntoElement as _, ParentElement as _, Styled as _, View, WindowOptions, div, open_window,
        widgets::{Button, TextField},
    };

    #[test]
    fn review_measures_painted_dividers_and_agents_keep_the_grips() {
        use crate::{
            agent, canvas, px, style,
            widgets::{SidePane, Split, StringView, side_divider, split_divider},
        };

        struct Preview;
        impl View for Preview {
            type Message = ();

            fn body(&mut self, _: &mut Cx<Self>) -> Element {
                // Put a time equally close to a drag target and to a painted divider.
                let pane = |x| div().absolute().left(px(x)).top(px(20.)).w(px(100.)).h(px(60.)).child(StringView::new("12:34").height(18.));
                let grip = split_divider(&Split::new(80., 40.), 24., "Preview", |_, _| {});
                let line = canvas(|g, b| {
                    style::fill_rect(g, b, style::secondary_text(&crate::theme::palette()));
                    g.agent(agent::Node { role: "Splitter", name: Some("Columns".into()), bounds: b, enabled: true, clickable: true, ..Default::default() });
                })
                .absolute()
                .top(px(18.))
                .w(px(100.))
                .h(px(6.));
                div()
                    .relative()
                    .size_full()
                    .child(pane(20.).child(grip))
                    .child(side_divider(&SidePane::new(150., 80.), 150., 20., 32., "Details", |_, _| {}))
                    .child(pane(160.).child(line))
                    .child(div().absolute().left(px(256.)).top(px(32.)).child(Button::new("Open")))
            }
        }

        let mut lint = crate::lint::Lint::new();
        let options = WindowOptions::new("Preview", 360., 80.);
        let found = lint.window(&options, |_| Preview);
        let reported = |name: &str| found.iter().any(|f| f.scale == 1.5 && f.kind == "crowded" && f.text.contains(name));
        assert!(reported("Columns"), "{found:?}");
        assert!(found.iter().any(|f| f.kind == "overlap" && f.text.contains("Columns") && f.text.contains("Button")), "{found:?}");
        assert!(!reported("Preview") && !reported("Details"), "{found:?}");
        let tree = lint.trees(&options, |_| Preview);
        for (name, value) in [("Preview", "80"), ("Details", "150")] {
            assert!(tree[0].1.iter().any(|n| n.role == "Splitter" && n.name.as_deref() == Some(name) && n.value.as_deref() == Some(value)));
        }
    }

    #[test]
    fn review_checks_row_spacing_within_each_ruled_section() {
        use crate::{
            metrics as m, px,
            widgets::{StringView, heading, separator},
        };

        struct Form;
        impl View for Form {
            type Message = ();

            fn body(&mut self, _: &mut Cx<Self>) -> Element {
                let title = |label: &'static str, height, gap| div().flex().flex_row().items_center().h(px(height)).gap(px(gap)).child(heading(label)).child(div().flex_1().child(separator()));
                // Power leaves a larger gap before the next heading.
                // Default Apps uses a shorter heading above its fields.
                div()
                    .flex()
                    .flex_col()
                    .gap(px(m::STACK))
                    .child(title("Battery", m::CONTROL_HEIGHT, m::SPACING))
                    .child(div().mb(px(m::SPACING - m::STACK)).child(StringView::new("No battery")))
                    .child(title("When Idle", m::CONTROL_HEIGHT, m::SPACING))
                    .child(StringView::new("Turn off displays"))
                    .child(StringView::new("Sleep"))
                    .child(title("Add a Kind", m::SMALL_BUTTON_HEIGHT, m::STACK))
                    .child(StringView::new("Name:"))
                    .child(StringView::new("Extensions:"))
                    .child(StringView::new("Opens in:"))
                    .child(div().mt(px(2.)).child(StringView::new("Extra row")))
            }
        }

        let _lint = crate::lint::Lint::new();
        let window = open_window(WindowOptions::new("Form", 360., 380.), |_| Form);
        for scale in [1., 1.25, 1.5, 1.75, 2.] {
            crate::lint::drawn(&window, move |cx| cx.set_headless_scale(scale));
            crate::lint::until_drawn(&window, "the scaled form", move |_, cx| cx.scale_factor() == scale);
            let found = crate::lint::drawn(&window, |cx| review_window(cx, false).0.findings);
            let gaps = found.iter().filter(|f| f.kind == "uneven-rows").collect::<Vec<_>>();
            assert_eq!(gaps.len(), 1, "{scale}×: {gaps:?}");
            assert!(gaps[0].text.contains("Extra row"), "{scale}×: {gaps:?}");
        }
        window.close();
    }

    #[test]
    fn review_waits_for_a_queued_press_and_records_the_moved_rows() {
        use crate::{InteractiveElement as _, MouseButton, point, px, widgets::StringView};
        use std::{sync::mpsc, time::Duration};

        struct Projects([&'static str; 2]);
        impl View for Projects {
            type Message = ();
            fn body(&mut self, _: &mut Cx<Self>) -> Element {
                let mut list = div().size_full().flex().flex_col();
                for name in self.0 {
                    let row = div().h(px(32.)).child(StringView::new(name)).on_mouse_down(MouseButton::Left, move |_, cx| {
                        *cx.window_state::<Option<&'static str>>() = Some(name);
                    });
                    list = list.child(row);
                }
                list
            }
        }

        const GUARD: Duration = Duration::from_secs(10);
        let _lint = crate::lint::Lint::new();
        let window = open_window(WindowOptions::new("Projects", 200., 120.), |_| Projects(["Amber", "Blue"]));
        let names = |mut parts: Parts| {
            // A repaint can visit the bottom row first.
            parts.texts.sort_by(|a, b| a.baseline.total_cmp(&b.baseline));
            parts.texts.into_iter().map(|t| t.label).collect::<Vec<_>>()
        };
        let old = crate::lint::on(&window, move |cx| names(drawn_parts(cx))).expect("first drawing");
        assert_eq!(old, ["Amber", "Blue"]);
        let (tx, rx) = mpsc::channel();
        window.update(move |projects, cx| {
            cx.headless_button(point(px(12.), px(12.)), MouseButton::Left, true).recv_timeout(GUARD).expect("press queued");
            projects.0.swap(0, 1);
            cx.invalidate();
            let id = cx.window_id();
            cx.looper().defer(move |looper| {
                crate::with_window_on(looper, id, |cx| {
                    for reply in [tx.clone(), tx] {
                        when_drawn(cx, move |cx, parts| {
                            reply.send((names(parts), *cx.window_state::<Option<&'static str>>())).unwrap();
                        });
                    }
                });
            });
        });
        for _ in 0..2 {
            let (drawn, pressed) = rx.recv_timeout(GUARD).expect("the review answered");
            assert_eq!(drawn, ["Blue", "Amber"]);
            assert_eq!(pressed, Some("Amber"));
        }
        window.close();
    }

    #[test]
    fn ui_lint_words_checks_shown_copy_and_leaves_field_data_alone() {
        let _lint = crate::lint::Lint::new();
        if !crate::words::auditing() || crate::words::current().code != "de" {
            return;
        }
        struct Copy {
            field: Child<TextField>,
        }
        impl View for Copy {
            type Message = ();
            fn body(&mut self, _: &mut Cx<Self>) -> Element {
                div().flex().flex_col().child(Button::new("Display")).child(&self.field).into_element()
            }
        }

        let window = open_window(WindowOptions::new("Display".to_owned(), 280.0, 140.0), |cx| {
            let field = cx.new_view(|cx| {
                let mut field = TextField::new().name("Name");
                field.set_text("Display", cx);
                field
            });
            Copy { field }
        });
        let found = crate::lint::on(&window, |cx| review_window(cx, false).0.findings).expect("the window's review");
        assert_eq!(found.iter().filter(|f| f.kind == "words-english").map(|f| f.text.as_str()).collect::<Vec<_>>(), ["Window title \"Display\""], "{found:?}");
        window.close();
    }
}

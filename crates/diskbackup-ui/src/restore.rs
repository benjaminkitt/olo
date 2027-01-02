//! Shared Restore window view used by both Olo DiskBackup (`apps/diskbackup`)
//! and Rex host backup restores (`apps/preferences`).

use std::rc::Rc;

use olo_kit::{
    Child, ClickEvent, Cx, Element, FontWeight, IntoElement as _, ParentElement as _, Styled as _, WindowCx, clock, div, metrics as m, px, style, theme,
    widgets::{Button, Column, ColumnListView, ListModel, SCROLL_BAR, StringView, TextControl, TextField},
};

use crate::{
    model::RestoreEntry,
    words::{counted, restore_size, tilde, when},
};

/// One snapshot listed in the Restore window's left pane.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RestoreSnapshot {
    pub id: String,
    pub time: i64,
    pub files: u64,
    pub new_bytes: u64,
}

/// Actions emitted by [`render_restore`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RestoreUiAct {
    SelectSnapshot(usize),
    OpenDir(usize),
    Up,
    RestoreHere,
    RestoreTo,
    Stop,
}

// Reserve a whole timestamp in the current language and clock style.
// Sampling the calendar keeps the column stable as the list scrolls.
fn timestamp_width(scale: f32) -> f32 {
    thread_local! {
        static LAST: std::cell::Cell<Option<(u64, f32)>> = const { std::cell::Cell::new(None) };
    }
    let font = style::ui_font(FontWeight::NORMAL);
    let width = |text: &str| style::text_width_app(text, style::PLAIN_SIZE, &font);
    let h24 = clock::twenty_four_hour();
    let key = style::key((olo_kit::words::current().code, clock::date_order() as u8, h24, &font, scale.to_bits()));
    if let Some((_, value)) = LAST.get().filter(|(old, _)| *old == key) {
        return value;
    }
    let [am, pm] = [10, 22].map(|hour| clock::time(hour, 58, None, h24));
    let time = if width(&am) >= width(&pm) { am } else { pm };
    let mut widest = width(&olo_kit::tr!("Yesterday {}", time)).max(width(&olo_kit::tr!("Today {}", time)));
    for weekday in 0..7 {
        widest = widest.max(width(&format!("{} {time}", clock::weekday_name(weekday, true))));
    }
    for month in 1..=12 {
        let day = clock::written_date(2000, month, 28, true, true);
        widest = widest.max(width(&clock::with_time(&day, &time)));
    }
    let measured = widest.ceil() + 2. * m::CELL_INSET + 1.;
    LAST.set(Some((key, measured)));
    measured
}

/// What a snapshot holds: "12,480 files, 28.4 MB new".
fn summary(files: u64, new_bytes: u64) -> String {
    olo_kit::tr!("{}, {} new", counted(files, "1 file", "{n} files"), restore_size(new_bytes))
}

/// Shared Restore layout: Snapshots list on the left, directory browser on the
/// right (`Up`, path breadcrumb, `Name`/`Size`/`Modified` table), status line,
/// and bottom action bar (`Stop`, optional remote destination field, `Restore To…`, `Restore`).
#[allow(clippy::too_many_arguments)]
pub fn render_restore<V: olo_kit::View>(
    cx: &Cx<V>,
    snaps_model: &ListModel,
    files_model: &ListModel,
    snapshots: Rc<Vec<RestoreSnapshot>>,
    entries: Rc<Vec<RestoreEntry>>,
    dir: &str,
    home: &str,
    can_up: bool,
    status: &(String, bool),
    restoring: bool,
    restore_to_field: Option<&Child<TextField>>,
    on_select_files: impl Fn(&(), &mut WindowCx) + 'static,
    on_act: impl Fn(&RestoreUiAct, &mut WindowCx) + 'static,
) -> Element {
    let p = theme::palette();
    let vw = f32::from(cx.viewport_size().width);
    let vh = f32::from(cx.viewport_size().height);
    let stacked = vw > 0.0 && vw < 580.0;
    let timestamp = timestamp_width(cx.scale_factor());
    let available = (vw - 2. * m::WINDOW_INSET - m::SPACING).max(0.);
    // Keep room for the longest summary plus the frame and scroll bar
    // when the file browser has room beside it. Digits all have the same
    // width, so 88.8 MB stands for any size.
    let most = snapshots.iter().map(|s| s.files).max().unwrap_or(0);
    let longest = f32::from(style::text_width(summary(most, 88_800_000), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL)));
    let what = ((longest + 2. * m::CELL_INSET).ceil() + 1.).max(150.);
    let snap_w = (timestamp + what + SCROLL_BAR + 4.).min(available * 0.45).max(220.);
    type OnRestoreAct = Rc<dyn Fn(&RestoreUiAct, &mut WindowCx)>;
    let on_act: OnRestoreAct = Rc::new(on_act);

    let cell_snaps = snapshots.clone();
    let snaps_list_model = snaps_model.clone();
    let on_pick_snap = on_act.clone();
    // The final column fills the list up to the scroll bar.
    let snap_cols = vec![Column::new("Backed Up", timestamp).no_sort().fits_title(), Column::new("What", 96.).no_sort().fits_title()];
    let snaps = ColumnListView::new(cx, "snapshots", snaps_model, snap_cols, snapshots.len(), move |_: &V, cell, g| {
        let Some(s) = cell_snaps.get(cell.row) else { return };
        match cell.column {
            0 => cell.text(g, when(s.time)),
            _ => cell.text(g, summary(s.files, s.new_bytes)),
        }
    })
    .fit_columns()
    .on_select(move |_: &(), cx| {
        if let Some(i) = snaps_list_model.state().cursor {
            on_pick_snap(&RestoreUiAct::SelectSnapshot(i), cx);
        }
    });

    let cell_entries = entries.clone();
    let on_open = on_act.clone();
    // Give up space in Name before cutting the size or the time.
    let mut size = Column::new("Size", if stacked { 76. } else { 90. }).right().no_sort().fits_title();
    let mut modified = Column::new("Modified", timestamp).no_sort().fits_title();
    size.min_width = size.width;
    modified.min_width = modified.width;
    let mut name = Column::new("Name", 24.).no_sort().fits_title();
    name.min_width = name.width + m::LIST_ROW;
    name.width = if stacked { 170. } else { 260. };
    let file_cols = vec![name, size, modified];
    let files = ColumnListView::new(cx, "files", files_model, file_cols, entries.len(), move |_: &V, cell, g| {
        let Some(n) = cell_entries.get(cell.row) else { return };
        match cell.column {
            0 => cell.icon_text(g, if n.is_dir { "folder" } else { "document" }, "document", n.name.clone()),
            1 => cell.text(g, if !n.is_dir { restore_size(n.size) } else { String::new() }),
            _ => cell.text(g, when(n.mtime / 1_000_000_000)),
        }
    })
    .fit_columns()
    .on_select(on_select_files)
    .on_open(move |row: &usize, cx| on_open(&RestoreUiAct::OpenDir(*row), cx));

    let shown_path = tilde(dir, home);
    let on_up = on_act.clone();
    let bar = div()
        .w_full()
        .h(px(m::CONTROL_HEIGHT))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(m::SPACING))
        .child(Button::new("Up").enabled(can_up).on_click(move |_: &ClickEvent, cx| on_up(&RestoreUiAct::Up, cx)))
        .child(div().flex_1().min_w_0().child(StringView::new(shown_path).cut(true).height(m::CONTROL_HEIGHT)));

    let any = !files_model.state().selected.is_empty() && !restoring;
    let (text, error) = status.clone();
    let has_status = !text.is_empty();
    let status_el = StringView::new(if text.is_empty() { " ".to_owned() } else { text }).wrap(true).color(if error { style::c(p.failure) } else { style::disabled_text(&p) });

    let mut action_btns = div().flex().flex_row().items_center().justify_end().gap(px(m::SPACING));
    if restoring {
        let on_stop = on_act.clone();
        action_btns = action_btns.child(Button::new("Stop").on_click(move |_: &ClickEvent, cx| on_stop(&RestoreUiAct::Stop, cx)));
    }
    let footer: Element = if let Some(field) = restore_to_field {
        let to_typed = !field.read(cx).text().trim().is_empty();
        let on_to = on_act.clone();
        let on_here = on_act.clone();
        let to_btn = Button::new("Restore To").id("restore-to-path").enabled(any && to_typed).on_click(move |_: &ClickEvent, cx| on_to(&RestoreUiAct::RestoreTo, cx));
        let here_btn = Button::new("Restore").default(any).enabled(any).on_click(move |_: &ClickEvent, cx| on_here(&RestoreUiAct::RestoreHere, cx));
        let dest = TextControl::new(cx, field).label("Restore to:").divider(74.0);
        if stacked {
            div().w_full().flex().flex_col().gap(px(m::SPACING)).child(div().w_full().child(dest)).child(action_btns.w_full().child(to_btn).child(here_btn)).into_element()
        } else {
            div().w_full().flex().flex_row().items_center().gap(px(m::SPACING)).child(div().flex_1().min_w_0().child(dest)).child(action_btns.child(to_btn).child(here_btn)).into_element()
        }
    } else {
        let on_to = on_act.clone();
        let on_here = on_act.clone();
        action_btns
            .w_full()
            .child(Button::new("Restore To…").enabled(any).on_click(move |_: &ClickEvent, cx| on_to(&RestoreUiAct::RestoreTo, cx)))
            .child(Button::new("Restore").default(any).enabled(any).on_click(move |_: &ClickEvent, cx| on_here(&RestoreUiAct::RestoreHere, cx)))
            .into_element()
    };

    let mut root = div().size_full().flex().flex_col().gap(px(m::SPACING)).p(px(m::WINDOW_INSET));
    if stacked {
        let snap_h = if vh > 0.0 { (vh * 0.28).clamp(96.0, 180.0) } else { 140.0 };
        root = root
            .child(StringView::new("Snapshots").bold(true).height(m::LABEL_ROW))
            .child(div().w_full().h(px(snap_h)).flex_shrink_0().child(snaps))
            .child(bar)
            .child(div().w_full().flex_1().min_h_0().child(files));
    } else {
        let top = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(m::SPACING))
            .h(px(m::CONTROL_HEIGHT))
            .child(div().w(px(snap_w)).child(StringView::new("Snapshots").bold(true).height(m::CONTROL_HEIGHT)))
            .child(div().flex_1().min_w_0().child(bar));
        root = root
            .child(top)
            .child(div().flex_1().min_h_0().flex().flex_row().gap(px(m::SPACING)).child(div().w(px(snap_w)).h_full().child(snaps)).child(div().flex_1().min_h_0().h_full().child(files)));
    }
    let show_status = has_status || !(vh > 0.0 && vh < 270.0);
    if show_status {
        root = root.child(status_el);
    }
    root.child(footer).into_element()
}

/// Default window options for a Restore window (tiles cleanly down to a
/// vertical or horizontal third on 1280 × 800).
pub fn options(title: impl Into<olo_kit::SharedString>) -> olo_kit::WindowOptions {
    olo_kit::WindowOptions::new(title, 920.0, 560.0).min_size(380.0, 210.0).keep_size("restore")
}

/// Filename placed beside an existing file when the user chooses "Keep Both":
/// `notes.md` -> `notes (restored 2026-12-02 14-05).md`.
pub fn beside_name(name: &str, snapshot_time: i64) -> String {
    use chrono::{Local, TimeZone};
    let stamp = Local.timestamp_opt(snapshot_time, 0).single().map(|t| t.format("%Y-%m-%d %H-%M").to_string()).unwrap_or_else(|| "restored".into());
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() => format!("{stem} (restored {stamp}).{ext}"),
        _ => format!("{name} (restored {stamp})"),
    }
}

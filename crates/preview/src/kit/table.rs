//! A sheet: every column (scrolled sideways
//! when they don't all fit), the first row as the columns' names when it
//! looks like one; a bar with a search, in every column or one, and how
//! many rows show; sorting by a column's header. A big sheet is searched
//! and sorted on a worker, the rows shown until then staying put.

use std::sync::{
    Arc,
    atomic::{self, AtomicBool},
};

use olo_kit::{
    Child, Cx, Element, FocusHandle, FontWeight, InteractiveElement as _, IntoElement as _, KeyDownEvent, ParentElement as _, SharedString, Styled as _, View, canvas, div, px, review,
    style::{self, Align},
    theme,
    widgets::{Column, ColumnListView, ListModel, MenuField, TextControl, TextField, TextFieldEvent, text_field},
};
use olo_kit_base::metrics as m;

use crate::table::{Key, ON_A_WORKER, Rows, arrange, column_name, looks_like_header};

/// The bar over the table (its rule inside it; on the 2-point grid).
pub(super) const BAR: f32 = m::TOOLBAR_HEIGHT + 2.0;
/// The bar's left inset: the search's text under the menu bar's titles.
const BAR_LEFT: f32 = m::WINDOW_INSET - m::TEXT_INSET;

pub struct TableView {
    rows: Option<Rows>,
    sheet: (u64, usize),
    search: Child<TextField>,
    /// 0: every column; else the column before it.
    scope: usize,
    list: ListModel,
    /// The rows shown (indices into the sheet), in order, and what for.
    shown: Option<(Key, Arc<Vec<usize>>)>,
    /// A worker making them, for that: its stop, and which worker it is.
    making: Option<(Key, Arc<AtomicBool>, u64)>,
    /// Workers started, the last one's number.
    workers: u64,
    /// What has the keyboard when the search lets it go (the window's).
    home: Option<FocusHandle>,
}

/// The rows a worker arranged: which worker (`TableView::workers`), and
/// their order.
pub struct Arranged(u64, Vec<usize>);

impl TableView {
    pub fn new(cx: &mut Cx<Self>) -> TableView {
        let search = text_field(cx, |f| f.name("Search").hint("Search"));
        cx.subscribe(&search, |_: &mut TableView, e: &TextFieldEvent, cx| {
            if matches!(e, TextFieldEvent::Changed) {
                cx.invalidate();
            }
        });
        TableView { rows: None, sheet: (0, 0), search, scope: 0, list: ListModel::new(true), shown: None, making: None, workers: 0, home: None }
    }

    /// Its rows (where they're scrolled to).
    pub fn list(&self) -> &ListModel {
        &self.list
    }

    /// What has the keyboard when the search lets it go.
    pub fn keyboard_home(&mut self, home: FocusHandle) {
        self.home = Some(home);
    }

    /// Its search has the keyboard (not the choice of columns beside it,
    /// whose keys are Space and Tab).
    pub fn search_focused(&self, cx: &olo_kit::WindowCx) -> bool {
        self.search.is_focused(cx)
    }

    /// The keyboard back from the search to the window, where the search
    /// has it. (A press on the rows needs none of this: the window takes
    /// the keyboard back itself, as the rows never take it.)
    fn leave_search(&self, cx: &mut olo_kit::WindowCx) {
        if self.search_focused(cx) {
            match &self.home {
                Some(home) => home.focus(cx),
                None => cx.blur(),
            }
        }
    }

    /// Start again (another file, or another sheet of it).
    pub fn reset(&mut self) {
        self.stop_making();
        self.rows = None;
        self.shown = None;
        self.scope = 0;
    }

    /// A different file has arrived. Until then the previous table
    /// stays on screen with its search and sort order.
    pub(super) fn start_afresh(&mut self, cx: &mut Cx<Self>) {
        self.list.state_mut().sort = None;
        if !self.search.read(cx).text().is_empty() {
            self.search.update(cx, |s, cx| s.set_text("", cx));
        }
    }

    /// The worker arranging rows, if any, told to stop.
    fn stop_making(&mut self) {
        if let Some((_, cancel, _)) = self.making.take() {
            cancel.store(true, atomic::Ordering::Relaxed);
        }
    }

    /// Show `rows`, sheet `sheet` (the document's generation and which).
    /// Other rows are arranged again: an order is of the rows it was made
    /// for. (One made for the last file, of as many rows with its first
    /// line as names, left out the next one's first row.)
    pub fn show(&mut self, rows: Rows, sheet: (u64, usize), cx: &mut Cx<Self>) {
        if self.sheet != sheet || self.rows.as_ref().is_none_or(|r| !Arc::ptr_eq(r, &rows)) {
            self.stop_making();
            self.shown = None;
            self.sheet = sheet;
            self.rows = Some(rows);
            cx.invalidate();
        }
    }

    /// The rows to show for what's asked now: here, or (a big sheet) from
    /// a worker, the last ones showing meanwhile.
    fn arrange(&mut self, rows: &Rows, first: usize, ncols: usize, cx: &mut Cx<Self>) {
        let sort = self.list.state().sort;
        let key = Key { sheet: self.sheet, rows: rows.len(), search: self.search.read(cx).text().trim().to_lowercase(), scope: self.scope, sort };
        if self.making.as_ref().is_some_and(|(k, ..)| *k != key) {
            self.stop_making();
        }
        let stale = self.shown.as_ref().is_none_or(|(k, _)| *k != key);
        if !stale || self.making.is_some() {
            return;
        }
        if rows.len() * ncols <= ON_A_WORKER {
            self.shown = Some((key.clone(), Arc::new(arrange(rows, first, &key, &AtomicBool::new(false)))));
            self.list.state_mut().selected.clear();
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let (rows, k, stop) = (rows.clone(), key.clone(), cancel.clone());
        self.workers += 1;
        let worker = self.workers;
        cx.work(move || arrange(&rows, first, &k, &stop), move |order| Arranged(worker, order));
        self.making = Some((key, cancel, worker));
    }
}

impl View for TableView {
    type Message = Arranged;

    fn message(&mut self, Arranged(worker, order): Arranged, cx: &mut Cx<Self>) {
        // (Only the last worker's: one before it was told to stop, and
        // what it made is for another search or other rows, though they
        // ask alike.)
        if self.making.as_ref().is_some_and(|(_, stop, w)| *w == worker && !stop.load(atomic::Ordering::Relaxed)) {
            let (key, ..) = self.making.take().expect("checked");
            self.shown = Some((key, Arc::new(order)));
            self.list.state_mut().selected.clear();
            cx.invalidate();
        }
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let Some(rows) = self.rows.clone() else { return div().into_any_element() };
        let ncols = rows.iter().map(Vec::len).max().unwrap_or(0).clamp(1, 200);
        let header = looks_like_header(&rows);
        let first = usize::from(header);
        // (A name with a line break in it on one line, in the header and
        // in the menu of columns to search: a line is shaped whole.)
        let titles: Vec<String> = (0..ncols)
            .map(|k| match rows.first().and_then(|row| row.get(k)).filter(|_| header).map(|t| t.trim()) {
                Some(t) if !t.is_empty() => style::one_line(t).into_owned(),
                _ => column_name(k),
            })
            .collect();
        if self.scope > ncols {
            self.scope = 0;
        }
        self.arrange(&rows, first, ncols, cx);
        let total = rows.len().saturating_sub(first);
        let order: Arc<Vec<usize>> = self.shown.as_ref().map(|(_, o)| o.clone()).unwrap_or_else(|| Arc::new((first..rows.len()).collect()));
        let count = if self.making.is_some() {
            olo_kit::words::tr("Searching…").to_owned()
        } else {
            let rows = olo_kit::words::grouped_count(total as u64, "1 row", "{n} rows");
            if order.len() == total { rows } else { olo_kit::tr!("{} of {}", olo_kit_base::numbers::integer(order.len() as u64), rows) }
        };

        // Each column as wide as what it holds, within reason; one of
        // numbers lined up on the right.
        let cols: Vec<Column> = (0..ncols)
            .map(|k| {
                let sample = || rows.iter().skip(first).take(200).filter_map(|r| r.get(k)).filter(|s| !s.trim().is_empty());
                let longest = sample().map(|s| s.chars().count()).chain([titles[k].chars().count() + 2]).max().unwrap_or(4);
                let col = Column::new(titles[k].clone(), (longest as f32 * 7.0 + 14.0).clamp(48.0, 320.0));
                let (cells, numbers) = sample().fold((0, 0), |(n, k), s| (n + 1, k + usize::from(crate::table::is_number(s))));
                if cells > 0 && numbers * 10 >= cells * 9 { col.right() } else { col }
            })
            .collect();
        let width = f32::from(cx.viewport_size().width);
        let count_w = f32::from(style::text_width(count.clone(), style::SMALL_SIZE, style::ui_font(FontWeight::NORMAL))).ceil();
        let inner = width - BAR_LEFT - m::SPACING;
        let scope_w = 150.0f32.min((inner - count_w - 3.0 * m::SPACING) / 2.0).max(90.0);
        let search_w = (inner - scope_w - count_w - 3.0 * m::SPACING).clamp(80.0, 280.0);
        let mut options: Vec<SharedString> = vec!["All Columns".into()];
        options.extend(titles.iter().map(|t| SharedString::from(t.clone())));
        let scope = MenuField::new(format!("ql-table-scope-{}-{}", self.sheet.0, self.sheet.1), options, self.scope).name("Columns").width(scope_w).on_change(cx.listener(
            |v: &mut TableView, k: &usize, cx| {
                v.scope = *k;
                cx.invalidate();
            },
        ));
        let bar_ground = canvas(move |g, b| {
            let p = theme::palette();
            style::fill_rect(g, b, style::c(p.panel_background));
            style::hline_above(g, b.left(), b.right(), b.bottom(), style::shade(&p, p.panel_background, 1.2));
        })
        .absolute()
        .inset_0();
        let label = count;
        let count_el = canvas(move |g, b| {
            // The row's gap keeps the count clear of the column menu.
            if b.size.width < px(count_w) {
                return;
            }
            let p = theme::palette();
            let baseline = style::baseline_at(g, b.center().y, style::PLAIN_SIZE);
            let at = style::label_on_baseline(g, b.right(), baseline, Align::Right, label.clone(), style::SMALL_SIZE, style::ui_font(FontWeight::NORMAL), style::disabled_text(&p));
            olo_kit::agent::record(g, olo_kit::agent::Node::label(label.clone(), at));
        })
        .flex_1()
        .h(px(m::CONTROL_HEIGHT));
        let mut row = div().flex().items_center().gap(px(m::SPACING)).child(TextControl::new(cx, &self.search).width(search_w));
        if ncols > 1 {
            row = row.child(scope);
        }
        let bar = div()
            .relative()
            .h(px(BAR))
            .w_full()
            .pl(px(BAR_LEFT))
            .pr(px(m::SPACING))
            .pt(px(m::TIGHT))
            .child(bar_ground)
            .child(row.child(count_el))
            // Escape clears the search and lets it go (every row back, the
            // keyboard back to the window: the next Escape is its). As an
            // edit of the field's, which the table hears: set as a value,
            // the field was empty and the rows stayed as it had found them.
            .on_key_down(cx.listener(|v: &mut TableView, e: &KeyDownEvent, cx| {
                if e.keystroke.key == "escape" && v.search.is_focused(cx) {
                    v.search.update(cx, |f, cx| f.replace_all("", cx));
                    v.leave_search(cx);
                    cx.stop_propagation();
                }
            }));
        let (cells_rows, cells_order) = (rows.clone(), order.clone());
        let empty = if self.search.read(cx).text().trim().is_empty() { "No rows." } else { "No rows match." };
        let list = ColumnListView::new(cx, format!("ql-table-{}-{}", self.sheet.0, self.sheet.1), &self.list, cols, order.len(), move |_: &TableView, cell, g| {
            if let Some(s) = cells_order.get(cell.row).and_then(|&i| cells_rows.get(i)).and_then(|r| r.get(cell.column)) {
                // (A cell's line breaks drawn as spaces; the rows keep
                // them, for search and sort.)
                cell.text(g, style::one_line(s).into_owned());
            }
        })
        .empty_text(empty)
        // (Edge to edge under the bar, and the keyboard the window's:
        // its arrows go through the files.)
        .border(false)
        .keyboard(false)
        .on_sort(cx.listener(|_: &mut TableView, _: &(), cx| cx.invalidate()));
        // The cells line up with each other, not with the bar's search.
        let grid = canvas(|g, b| review::own_grid(g, b)).absolute().size_full();
        div().size_full().flex().flex_col().child(bar).child(div().relative().flex_1().min_h_0().child(grid).child(list)).into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_table_search_shows_its_scope_and_row_counts_in_german() {
        if olo_kit::lint::own_program_with(std::thread::current().name().unwrap(), |child| {
            child.env("OLO_LANGUAGE", "de");
        })
        .is_some()
        {
            return;
        }
        olo_kit::words::set("de");
        let _lint = olo_kit::lint::Lint::new();
        let rows: Rows = Arc::new([["Name", "Anzahl"], ["Tee", "1"], ["Kaffee", "2"], ["Wasser", "3"]].map(|row| row.map(str::to_owned).to_vec()).to_vec());
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Table", 480.0, 320.0), TableView::new);
        window.update(move |t, cx| t.show(rows, (1, 0), cx));
        let drawn = || olo_kit::lint::drawn(&window, |cx| olo_kit::agent::tree(cx).nodes);
        let all = drawn();
        window.update(|t, cx| t.search.update(cx, |s, cx| s.replace_all("Tee", cx)));
        let filtered = drawn();
        window.close();
        let scope = all.iter().find(|n| n.role == "ComboBox").unwrap();
        assert_eq!(scope.name.as_deref(), Some("Spalten"));
        assert_eq!(scope.value.as_deref(), Some("Alle Spalten"));
        assert!(all.iter().any(|n| n.name.as_deref() == Some("3 Zeilen")));
        assert!(filtered.iter().any(|n| n.name.as_deref() == Some("1 von 3 Zeilen")));
    }

    #[test]
    fn the_table_search_bar_reaches_both_window_edges() {
        let mut lint = olo_kit::lint::Lint::new();
        let mut findings = lint.window(&olo_kit::WindowOptions::new("Table", 480.0, 320.0), |cx| {
            let mut table = TableView::new(cx);
            table.show(Arc::new(vec![vec!["Name".into(), "Count".into()], vec!["Tea".into(), "3".into()]]), (1, 0), cx);
            table
        });
        // Quick Look puts the list against its footer. The preview
        // here has no footer or dialog inset below the list.
        findings.retain(|f| f.kind != "fit");
        olo_kit::lint::assert_clean("CSV table", &findings);
    }

    #[test]
    fn agents_read_columns_out_of_view_as_zero_width() {
        let _lint = olo_kit::lint::Lint::new();
        let rows: Rows = Arc::new(vec![(1..=32).map(|i| format!("Column {i}")).collect(), vec!["2".into(); 32]]);
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Table", 480.0, 320.0), TableView::new);
        window.update(move |t, cx| t.show(rows, (1, 0), cx));
        let nodes = olo_kit::lint::drawn(&window, |cx| olo_kit::agent::tree(cx).nodes);
        window.close();
        let columns: Vec<_> = nodes.iter().filter(|n| n.role == "ColumnHeader").collect();
        assert_eq!(columns.len(), 32);
        assert!(columns[0].width > 0.0 && columns[0].clickable);
        assert_eq!(columns[31].width, 0.0);
        assert!(!columns[31].clickable);
    }

    /// A late order from a worker the table no longer waits for is not
    /// taken, though the one it waits for now was asked alike (other rows,
    /// as many of them, the same search). The rows drawn are the second
    /// rows' own: all of them while their worker searches, and once it
    /// has answered, those that hold what was searched for. (An answer
    /// was matched by what was asked, so the first rows' worker answered
    /// for the second, and rows without it showed.)
    #[test]
    fn a_late_order_from_a_stopped_worker_is_not_taken() {
        let _lint = olo_kit::lint::Lint::new();
        // Numbers from `from`: a search for 7 finds other places in each.
        let numbers = |from: usize| -> Rows { Arc::new((from..=ON_A_WORKER + from).map(|i| vec![i.to_string()]).collect()) };
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Table", 480.0, 320.0), TableView::new);
        window.update(move |t, cx| {
            let (first, second) = (numbers(0), numbers(1));
            t.search.update(cx, |s, cx| s.set_text("7", cx));
            t.show(first.clone(), (2, 0), cx);
            t.arrange(&first, 0, 1, cx);
            // What the first rows' worker finds, said once the second
            // rows' worker is out.
            let key = Key { sheet: (2, 0), rows: first.len(), search: "7".into(), scope: 0, sort: t.list.state().sort };
            let late = Arranged(t.workers, arrange(&first, 0, &key, &AtomicBool::new(false)));
            t.show(second.clone(), (2, 0), cx);
            t.arrange(&second, 0, 1, cx);
            <TableView as View>::message(t, late, cx);
        });
        // Whether the bar says it is searching, and the rows drawn.
        let drawn = |cx: &mut olo_kit::WindowCx| {
            let nodes = olo_kit::agent::tree(cx).nodes;
            (nodes.iter().any(|n| n.name.as_deref() == Some("Searching…")), nodes.into_iter().filter(|n| n.role == "Row").filter_map(|n| n.name).collect::<Vec<_>>())
        };
        let (searching, before) = olo_kit::lint::drawn(&window, drawn);
        olo_kit::lint::until_drawn(&window, "the second rows' own order", |_, cx| !olo_kit::agent::tree(cx).nodes.iter().any(|n| n.name.as_deref() == Some("Searching…")));
        let (_, after) = olo_kit::lint::drawn(&window, drawn);
        window.close();
        // (Its worker may have answered by the first frame.)
        let found = |rows: &[String]| rows.first().is_some_and(|r| r == "7") && rows.iter().all(|r| r.contains('7'));
        assert!(if searching { before.first().is_some_and(|r| r == "1") } else { found(&before) }, "the second rows as first drawn: {before:?}");
        assert!(found(&after), "the second rows with 7 in them: {after:?}");
    }

    /// A cell or a column's name with a line break in it (a quoted CSV
    /// field across lines, a spreadsheet cell's) is drawn on one line, a
    /// space for each break, and agents read it so. A line is shaped
    /// whole, and the table panicked drawing one with a break in it.
    #[test]
    fn a_cell_with_a_line_break_is_drawn_on_one_line() {
        let _lint = olo_kit::lint::Lint::new();
        let rows: Rows = Arc::new(vec![vec!["Name\u{FFFD}\nx".to_owned(), "Count".to_owned()], vec!["\u{FFFD}\r\nc".to_owned(), "1".to_owned()]]);
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Table", 480.0, 320.0), TableView::new);
        window.update(move |t, cx| t.show(rows, (2, 0), cx));
        let drawn = |cx: &mut olo_kit::WindowCx| {
            let nodes = olo_kit::agent::tree(cx).nodes;
            let named = |role: &str| nodes.iter().filter(|n| n.role == role).filter_map(|n| n.name.clone()).collect::<Vec<String>>();
            (named("ColumnHeader"), named("Row"))
        };
        let (titles, rows) = olo_kit::lint::drawn(&window, drawn);
        window.close();
        assert_eq!(titles, ["Name\u{FFFD} x", "Count"]);
        assert_eq!(rows, ["\u{FFFD} c  1"]);
    }
}

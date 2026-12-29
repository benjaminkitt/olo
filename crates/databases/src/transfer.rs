//! User-selected files. The mapper shows one source column and example per
//! row, with a target picker for the selection.

use super::{
    controls::{action_footer, pane, row, well},
    *,
};
use anyhow::{Context, bail, ensure};
use db::Cell;
use olo_kit::{
    metrics as m, px, style, tr,
    widgets::{Column, ColumnListView, DEFAULT_RING, MenuField, StringView, button_row, heading},
};
use std::{
    io::{Read, Write},
    path::Path,
};

#[derive(Clone, Copy)]
pub(super) enum Pick {
    OpenSql,
    SaveSql,
    Import(bool),
    Export(bool),
    Backup,
    Compare,
    SaveMigration,
    SaveBlob,
}

impl Pick {
    fn spec(self) -> (&'static str, Option<&'static str>) {
        match self {
            Self::OpenSql => ("Open Query", None),
            Self::SaveSql => ("Save Query", Some("Query.sql")),
            Self::Import(false) => ("Import CSV", None),
            Self::Import(true) => ("Import JSON", None),
            Self::Export(false) => ("Export CSV", Some("Rows.csv")),
            Self::Export(true) => ("Export JSON", Some("Rows.json")),
            Self::Backup => ("Back Up Database", Some("Backup.sqlite")),
            Self::Compare => ("Compare Schemas", None),
            Self::SaveMigration => ("Save Migration", Some("Migration.sql")),
            Self::SaveBlob => ("Save Value", Some("Value.bin")),
        }
    }
}

pub(super) struct Input {
    pub names: Vec<String>,
    pub rows: Vec<Vec<Cell>>,
}

pub(super) struct Mapping {
    pub model: ListModel,
    pub input: Arc<Input>,
    pub destinations: Vec<Option<usize>>,
    pub export: Option<bool>,
}

fn limited(path: &Path, limit: usize) -> Result<Vec<u8>> {
    ensure!(path.is_absolute() && path.is_file(), "Choose a regular file.");
    let mut bytes = Vec::new();
    std::fs::File::open(path)?.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= limit, "This file is too large. Choose a smaller file.");
    Ok(bytes)
}

fn csv_cell(field: &str) -> Cell {
    match field {
        "\\N" => Cell { kind: Kind::Null, text: String::new() },
        _ if field.starts_with("\\x") => Cell { kind: Kind::Blob, text: field[2..].to_owned() },
        _ => Cell { kind: Kind::Text, text: if field.starts_with("\\\\") { field[1..].to_owned() } else { field.to_owned() } },
    }
}

fn json_cell(value: &Value) -> Result<Cell> {
    let (kind, text) = match value {
        Value::Null => (Kind::Null, String::new()),
        Value::Bool(v) => (Kind::Integer, u8::from(*v).to_string()),
        Value::String(s) => (Kind::Text, s.clone()),
        Value::Number(n) => (if n.is_i64() || n.is_u64() { Kind::Integer } else { Kind::Real }, n.to_string()),
        Value::Object(obj) if obj.len() == 1 && obj.contains_key("$blob") => (Kind::Blob, obj["$blob"].as_str().context("Use hexadecimal bytes in $blob.")?.to_owned()),
        _ => (Kind::Text, serde_json::to_string(value)?),
    };
    Ok(Cell { kind, text })
}

pub(super) fn import(path: &Path, json: bool, stop: &AtomicBool) -> Result<Input> {
    let bytes = limited(path, history::BATCH_BYTES)?;
    let mut names = Vec::new();
    let mut rows = Vec::new();
    if json {
        let input = serde_json::from_slice::<Vec<serde_json::Map<String, Value>>>(&bytes)?;
        for row in &input {
            for name in row.keys() {
                if !names.contains(name) {
                    names.push(name.clone());
                }
                ensure!(names.len() <= 256, "Choose at most 256 columns.");
            }
        }
        for row in &input {
            ensure!(!stop.load(Ordering::Relaxed), "Stopped.");
            ensure!(rows.len() < 4096 && (rows.len() + 1) * names.len() <= 49152, "Import a smaller batch of rows.");
            rows.push(names.iter().map(|name| row.get(name).map(json_cell).unwrap_or_else(|| Ok(Cell { kind: Kind::Default, text: String::new() }))).collect::<Result<Vec<_>>>()?);
        }
    } else {
        let mut input = csv::Reader::from_reader(bytes.as_slice());
        names = input.headers()?.iter().map(str::to_owned).collect();
        ensure!(names.len() <= 256, "Choose at most 256 columns.");
        for record in input.records() {
            ensure!(!stop.load(Ordering::Relaxed), "Stopped.");
            ensure!(rows.len() < 4096 && (rows.len() + 1) * names.len() <= 49152, "Import a smaller batch of rows.");
            rows.push(record?.iter().map(csv_cell).collect());
        }
    }
    ensure!(!rows.is_empty() && !names.is_empty(), "The file contains no rows.");
    ensure!(names.iter().all(|n| !n.is_empty() && n.len() <= 1024), "Give each column a short, nonempty name.");
    Ok(Input { names, rows })
}

pub(super) fn mapped(at: &Location, info: &db::Details, input: &Input, destinations: &[Option<usize>], stop: &AtomicBool) -> Result<db::Group> {
    ensure!(destinations.len() == input.names.len() && destinations.iter().any(Option::is_some), "Map at least one column.");
    for (n, target) in destinations.iter().enumerate() {
        if let Some(i) = target {
            ensure!(info.columns.get(*i).is_some_and(|c| !c.generated), "Choose an editable column.");
            ensure!(!destinations[..n].contains(target), "Map each destination column only once.");
        }
    }
    let mut edits = Vec::new();
    ensure!(input.rows.len() * info.columns.len() <= 49152, "Import a smaller batch of rows.");
    for row in &input.rows {
        ensure!(!stop.load(Ordering::Relaxed), "Stopped.");
        let mut cells = vec![Cell { kind: Kind::Default, text: String::new() }; info.columns.len()];
        for (source, target) in row.iter().zip(destinations) {
            if let Some(i) = target {
                ensure!(source.text.len() <= db::MAX_VALUE && !source.text.contains('\0'), "Check the size and encoding of the imported values.");
                if source.kind != Kind::Default {
                    source.value()?;
                }
                cells[*i] = source.clone();
            }
        }
        ensure!(db::size(&cells) <= db::MAX_ROW, "Use at most 4 KiB per value and 8 KiB per row.");
        edits.push(Change::Save { original: None, cells });
    }
    let group = db::Group::new(at, &tr!("Import rows"), edits);
    ensure!(group.bytes() <= history::BATCH_BYTES, "Import a smaller batch of rows.");
    Ok(group)
}

impl Workspace {
    pub(super) fn request_file(&mut self, pick: Pick, cx: &mut Cx<Self>) {
        if self.busy() || self.draft.is_some() || self.resume.is_some() {
            return;
        }
        let (title, name) = pick.spec();
        let dir = self.browser.as_ref().filter(|_| self.remote.is_none()).and_then(|b| b.at.file.path.parent().map(PathBuf::from));
        self.run(
            "Reading folder…",
            move |_| {
                let dir = dir.unwrap_or_else(olo_kit::save_folder::documents);
                let panel = if let Some(name) = name {
                    FilePanel::save(dir, name).check(|path, _| match db::unused(path) {
                        Ok(()) => Verdict::Go,
                        Err(err) => Verdict::Refuse(err.to_string().into()),
                    })
                } else {
                    FilePanel::open(dir)
                };
                Ok(Done::Choose(pick, title, Box::new(panel)))
            },
            cx,
        );
    }

    pub(super) fn show_file(&mut self, pick: Pick, title: &'static str, panel: FilePanel, cx: &mut Cx<Self>) {
        let view = cx.doer();
        self.panel = file_panel::show_here(cx, title, panel, move |answer| {
            view.run(move |v, cx| {
                v.panel = false;
                if let PanelResult::Chosen(path) = answer.result {
                    v.picked(pick, path, cx);
                }
                cx.invalidate();
            });
        })
        .is_some();
    }

    fn picked(&mut self, pick: Pick, path: PathBuf, cx: &mut Cx<Self>) {
        match pick {
            Pick::OpenSql => {
                self.run(
                    "Reading query…",
                    move |_| {
                        let title = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
                        // The editor limits characters. A saved query can use
                        // up to four UTF-8 bytes per character.
                        let text = String::from_utf8(limited(&path, notebook::SQL_LIMIT * 4)?)?;
                        ensure!(text.chars().count() <= notebook::SQL_LIMIT, "This file is too large. Choose a smaller file.");
                        ensure!(!text.contains('\0'), "Choose a UTF-8 SQL file.");
                        Ok(Done::ReadSql(notebook::Draft { title, text, dirty: false }))
                    },
                    cx,
                );
                return;
            }
            Pick::SaveSql => {
                let text = self.sql.read(cx).text().to_owned();
                self.run(
                    "Saving query…",
                    move |stop| {
                        db::publish(&path, stop, |out| {
                            out.write_all(text.as_bytes())?;
                            Ok(())
                        })?;
                        Ok(Done::SavedSql(path.file_name().unwrap_or_default().to_string_lossy().into_owned()))
                    },
                    cx,
                );
                return;
            }
            Pick::SaveMigration | Pick::SaveBlob => {
                let Some(bytes) = self.tools.bytes() else { return };
                self.run(
                    "Saving file…",
                    move |stop| {
                        db::publish(&path, stop, |out| {
                            out.write_all(&bytes)?;
                            Ok(())
                        })?;
                        Ok(Done::Published)
                    },
                    cx,
                );
                return;
            }
            _ => {}
        }
        let Some(b) = self.browser.as_ref().filter(|_| self.remote.is_none()) else { return };
        let at = b.at.clone();
        let filter = self.grid.filter.clone();
        let selected = self.tools.mapping.as_ref().map(|map| map.destinations.iter().flatten().copied().collect::<Vec<_>>()).unwrap_or_default();
        self.run(
            "Processing file…",
            move |stop| match pick {
                Pick::Backup => {
                    db::backup(&at.file, &path, stop)?;
                    Ok(Done::Report("Backup", tr!("The backup is ready.").into()))
                }
                Pick::Import(json) => import(&path, json, stop).map(Done::Input),
                Pick::Export(json) => {
                    let count = db::export(&at, &filter, &selected, &path, json, stop)?;
                    let summary = if count == 1 { tr!("Exported 1 row.").into() } else { tr!("Exported {} rows.", count) };
                    Ok(Done::Report("Export", summary))
                }
                Pick::Compare => db::compare(&at, &File::open(&path)?, stop).map(Done::Comparison),
                _ => bail!("Choose a file action."),
            },
            cx,
        );
    }

    pub(super) fn map_columns(&mut self, input: Option<Input>, export: Option<bool>, cx: &mut Cx<Self>) {
        let Some(b) = self.browser.as_ref().filter(|_| self.remote.is_none()) else { return };
        let Some(info) = &b.schema else { return };
        let input = input.unwrap_or_else(|| Input {
            names: info.columns.iter().map(|c| c.name.clone()).collect(),
            rows: b.page.as_ref().and_then(|p| p.rows.first()).map(|r| vec![r.cells.clone()]).unwrap_or_default(),
        });
        let destinations = input.names.iter().map(|n| info.columns.iter().position(|c| (export.is_some() || !c.generated) && c.name.eq_ignore_ascii_case(n))).collect();
        let model = ListModel::new(false);
        model.select_row(0);
        self.tools.mapping = Some(Mapping { model, input: Arc::new(input), destinations, export });
        self.focus.focus(cx);
        cx.invalidate();
    }

    pub(super) fn apply_mapping(&mut self, cx: &mut Cx<Self>) {
        let Some(map) = self.tools.mapping.as_ref() else { return };
        if let Some(json) = map.export {
            self.request_file(Pick::Export(json), cx);
            return;
        }
        let Some(b) = self.browser.as_ref().filter(|_| self.remote.is_none()) else { return };
        let Some(info) = b.schema.clone() else { return };
        let at = b.at.clone();
        let input = map.input.clone();
        let targets = map.destinations.clone();
        self.run("Preparing rows…", move |stop| mapped(&at, &info, &input, &targets, stop).map(Done::Staged), cx);
    }

    pub(super) fn mapping_panel(&self, map: &Mapping, width: f32, height: f32, cx: &Cx<Self>) -> Element {
        let Some(info) = self.browser.as_ref().and_then(|b| b.schema.as_ref()) else { return pane() };
        let columns = vec![Column::new("Source", (width * 0.30).max(110.)).no_sort(), Column::new("Destination", (width * 0.28).max(100.)).no_sort(), Column::new("Example", 132.).no_sort()];
        let list = ColumnListView::new(cx, "db-map", &map.model, columns, map.input.names.len(), |v, c, g| {
            let Some(map) = &v.tools.mapping else { return };
            let Some(info) = v.browser.as_ref().and_then(|b| b.schema.as_ref()) else { return };
            let text = match c.column {
                0 => style::one_line(&map.input.names[c.row]).into_owned(),
                1 => map.destinations[c.row].map(|i| style::one_line(&info.columns[i].name).into_owned()).unwrap_or_else(|| tr!("Skip").into()),
                _ => map.input.rows.first().and_then(|r| r.get(c.row)).map(Cell::display).unwrap_or_default(),
            };
            c.text(g, text);
        })
        .on_select(cx.listener(|_, _, cx| cx.invalidate()));
        let mut body = pane().w_full();
        if height > 160. {
            let title = match (map.export, map.input.rows.len()) {
                (Some(_), _) => tr!("Export filtered rows").into(),
                (None, 1) => tr!("Import 1 row").into(),
                (None, count) => tr!("Import {} rows", count),
            };
            body = body.child(heading(title).height(olo_kit::metrics::CONTROL_HEIGHT));
        }
        let mut options = vec![tr!("Skip").into()];
        let mut keys = Vec::new();
        let source = map.model.selected_row().unwrap_or(0);
        for (i, col) in info.columns.iter().enumerate() {
            if if map.export.is_some() { i == source } else { !col.generated } {
                options.push(style::one_line(&col.name).into_owned().into());
                keys.push(i);
            }
        }
        let selected = map.destinations[source].and_then(|i| keys.iter().position(|k| *k == i)).map_or(0, |i| i + 1);
        let menu = MenuField::new("db-target", options, selected).name("Destination").on_change(cx.listener(move |v, &i: &usize, cx| {
            if let Some(m) = &mut v.tools.mapping {
                m.destinations[source] = i.checked_sub(1).and_then(|n| keys.get(n).copied());
            }
            cx.invalidate();
        }));
        if height > 255. && map.export.is_none() {
            body = body.child(StringView::new("Skipped columns use their SQLite defaults.").dim(true));
        }
        let cancel = self.button("Cancel", "back-tools", true, cx);
        let apply = self.button(if map.export.is_some() { "Export…" } else { "Review…" }, "apply-map", map.destinations.iter().any(Option::is_some), cx).default(true);
        let buttons = cancel.natural_width() + apply.natural_width() + 2. * DEFAULT_RING + m::SPACING + 2.;
        let room = width - buttons - m::SECTION;
        let actions = button_row().child(cancel).child(apply);
        let controls = if room >= 96. {
            row().gap(px(m::SECTION)).child(menu.width(room.min(284.))).child(actions.flex_1())
        } else {
            div().w_full().flex().flex_col().flex_shrink_0().gap(px(m::TIGHT)).child(menu.width(width)).child(actions.mt(px(DEFAULT_RING)))
        };
        body.child(well().child(list)).child(action_footer(controls))
    }
}

#[cfg(test)]
mod tests;

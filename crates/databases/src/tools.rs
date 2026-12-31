//! Inspect a value, follow a key or review maintenance results.

use super::{
    controls::{action_footer, pane, row, well},
    transfer::{Mapping, Pick},
    *,
};
use anyhow::{bail, ensure};
use olo_kit::{
    tr,
    widgets::{ImageView, MenuField, StringView, button_row, heading, image_view, image_view::Rgba},
};

pub(super) struct Picture {
    size: [usize; 2],
    rgba: Vec<u8>,
}

impl Rgba for Picture {
    fn size(&self) -> [usize; 2] {
        self.size
    }
    fn rgba(&self) -> &[u8] {
        &self.rgba
    }
}

pub(super) struct Blob {
    bytes: Arc<Vec<u8>>,
    text: Option<String>,
    hex: String,
    picture: Option<Arc<Picture>>,
    mode: usize,
}

fn picture(bytes: &[u8]) -> Option<Arc<Picture>> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format().ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    limits.max_alloc = Some(64 * 1024 * 1024);
    reader.limits(limits);
    let image = reader.decode().ok()?.to_rgba8();
    let size = [image.width() as usize, image.height() as usize];
    let mut rgba = image.into_raw();
    for pixel in rgba.chunks_exact_mut(4) {
        let alpha = pixel[3] as u16;
        for v in &mut pixel[..3] {
            *v = ((*v as u16 * alpha + 127) / 255) as u8;
        }
    }
    Some(Arc::new(Picture { size, rgba }))
}

impl Blob {
    pub fn new(bytes: Vec<u8>) -> Self {
        use std::fmt::Write;
        let picture = picture(&bytes);
        let text = std::str::from_utf8(&bytes).ok().filter(|s| !s.contains('\0')).map(|s| {
            let boundary = s.floor_char_boundary(s.len().min(65536));
            if boundary == s.len() { s.to_owned() } else { format!("{}\n…", &s[..boundary]) }
        });
        let mut hex = String::new();
        for (line, chunk) in bytes.chunks(16).take(1024).enumerate() {
            let _ = write!(hex, "{:08X}  ", line * 16);
            for b in chunk {
                let _ = write!(hex, "{b:02X} ");
            }
            for _ in chunk.len()..16 {
                hex.push_str("   ");
            }
            hex.push(' ');
            for &b in chunk {
                hex.push(if b.is_ascii_graphic() { b as char } else { '.' });
            }
            hex.push('\n');
        }
        if bytes.len() > 16 * 1024 {
            hex.push('…');
        }
        let mode = if picture.is_some() { 2 } else { usize::from(text.is_some()) };
        Self { bytes: Arc::new(bytes), text, hex, picture, mode }
    }
}

pub(super) struct Tools {
    pub mapping: Option<Mapping>,
    pub report: Option<&'static str>,
    pub migration: Option<Arc<Vec<u8>>>,
    pub blob: Option<Blob>,
    pub picture: Child<ImageView>,
    pub diagram: Option<super::design::Diagram>,
    pub designer: Option<super::design::Designer>,
}

impl Tools {
    pub fn new(cx: &mut Cx<Workspace>) -> Self {
        Self { mapping: None, report: None, migration: None, blob: None, picture: image_view(cx, true), diagram: None, designer: None }
    }

    pub fn open(&self) -> bool {
        self.mapping.is_some() || self.report.is_some() || self.blob.is_some() || self.diagram.is_some() || self.designer.is_some()
    }

    pub fn bytes(&self) -> Option<Arc<Vec<u8>>> {
        self.migration.clone().or_else(|| self.blob.as_ref().map(|b| b.bytes.clone()))
    }
}

impl Workspace {
    pub(super) fn hide_tools(&mut self, cx: &mut Cx<Self>) {
        self.tools.mapping = None;
        self.tools.report = None;
        self.tools.diagram = None;
        self.tools.designer = None;
        self.tools.migration = None;
        self.tools.blob = None;
        self.tools.picture.update(cx, ImageView::clear);
        self.detail.update(cx, |v, cx| v.set_text("", None, cx));
        self.focus_view(cx);
        cx.invalidate();
    }

    pub(super) fn report(&mut self, title: &'static str, text: String, cx: &mut Cx<Self>) {
        self.hide_tools(cx);
        self.tools.report = Some(title);
        self.detail.update(cx, |v, cx| v.set_text(text, None, cx));
        self.focus.focus(cx);
    }

    pub(super) fn show_comparison(&mut self, comparison: db::Comparison, cx: &mut Cx<Self>) {
        if comparison.changes.is_empty() {
            self.report("Compare Schemas", tr!("The schemas match.").into(), cx);
            return;
        }
        let mut text = tr!("Review the schema changes and back up your database before running this migration.").to_string();
        text.push_str("\n\n");
        text.push_str(&comparison.changes.join("\n"));
        text.push_str("\n\n");
        let limit = comparison.script.floor_char_boundary(comparison.script.len().min(96 * 1024));
        text.push_str(&comparison.script[..limit]);
        if limit < comparison.script.len() {
            text.push_str("\n…");
        }
        self.report("Proposed migration", text, cx);
        self.tools.migration = Some(Arc::new(comparison.script.into_bytes()));
    }

    pub(super) fn inspect_value(&mut self, cx: &mut Cx<Self>) {
        if !self.free() || self.history.showing {
            return;
        }
        let model = if self.mode == "query" { &self.result_rows } else { &self.rows };
        let Some(record) = model.selected_row().and_then(|i| self.row_at(i)).cloned() else { return };
        let column = self.grid.column;
        let Some(cell) = record.cells.get(column).cloned() else { return };
        let at = self.browser.as_ref().filter(|_| self.remote.is_none() && self.mode == "browse").map(|b| b.at.clone());
        self.run(
            "Reading value…",
            move |stop| {
                let bytes = match cell.kind {
                    Kind::Blob => match cell.value()? {
                        rusqlite::types::Value::Blob(data) => data,
                        _ => bail!("Choose a BLOB."),
                    },
                    Kind::Preview if at.is_some() => db::full_value(at.as_ref().unwrap(), &record, column, stop)?,
                    Kind::Preview => bail!("Open the original SQLite table to inspect a large value."),
                    Kind::Null | Kind::Default => bail!("Choose a nonempty cell."),
                    _ => cell.text.into_bytes(),
                };
                ensure!(!stop.load(Ordering::Relaxed), "Stopped.");
                Ok(Done::Blob(Blob::new(bytes)))
            },
            cx,
        );
    }

    pub(super) fn set_blob(&mut self, blob: Blob, cx: &mut Cx<Self>) {
        let mode = blob.mode;
        if let Some(picture) = blob.picture.as_ref() {
            self.tools.picture.update(cx, |v, cx| v.set_picture(picture.clone(), [picture.size[0] as f32, picture.size[1] as f32], cx));
        }
        self.tools.blob = Some(blob);
        self.blob_mode(mode, cx);
    }

    fn blob_mode(&mut self, mode: usize, cx: &mut Cx<Self>) {
        let Some(blob) = &mut self.tools.blob else { return };
        blob.mode = mode;
        let text = if mode == 1 { blob.text.as_deref().unwrap_or_default() } else { &blob.hex };
        if mode != 2 {
            self.detail.update(cx, |v, cx| v.set_text(text.to_owned(), None, cx));
        }
        cx.invalidate();
    }

    pub(super) fn tool_panel(&self, width: f32, height: f32, cx: &Cx<Self>) -> Element {
        if let Some(map) = &self.tools.mapping {
            return self.mapping_panel(map, width, height, cx);
        }
        if let Some(diagram) = &self.tools.diagram {
            return self.diagram_panel(diagram, width, height, cx);
        }
        if let Some(design) = &self.tools.designer {
            return self.designer_panel(design, width, height, cx);
        }
        let mut body = pane().w_full();
        let mut actions = button_row();
        if let Some(blob) = &self.tools.blob {
            let mut choices = vec![tr!("Hexadecimal").into()];
            let mut modes = vec![0];
            if blob.text.is_some() {
                modes.push(1);
                choices.push(tr!("Text").into());
            }
            if blob.picture.is_some() {
                modes.push(2);
                choices.push(tr!("Image").into());
            }
            let selected = modes.iter().position(|&i| i == blob.mode).unwrap_or_default();
            let menu = MenuField::new("db-value-mode", choices, selected).name("Value format").width(136.).on_change(cx.listener(move |v, &i, cx| v.blob_mode(modes[i], cx)));
            body = body.child(row().child(menu).child(StringView::new(tr!("{} bytes", blob.bytes.len())).dim(true)));
            body = body.child(if blob.mode == 2 { well().child(&self.tools.picture) } else { well().child(&self.detail) });
            actions = actions.child(self.button("Save Value…", "save-value", true, cx));
        } else {
            if let Some(title) = self.tools.report {
                body = body.child(heading(title).height(olo_kit::metrics::CONTROL_HEIGHT).cut(true));
            }
            body = body.child(well().child(&self.detail));
            if self.tools.migration.is_some() {
                actions = actions.child(self.button("Save Migration…", "save-migration", true, cx));
            }
        }
        body.child(action_footer(actions.child(self.button("Done", "back-tools", true, cx).default(true))))
    }

    pub(super) fn maintenance(&mut self, action: db::Maintenance, cx: &mut Cx<Self>) {
        if !self.can_switch() || self.remote.is_some() || action != db::Maintenance::Integrity && !self.can_write() {
            return;
        }
        let Some(file) = self.browser.as_ref().map(|b| b.at.file.clone()) else { return };
        let title = match action {
            db::Maintenance::Integrity => "Integrity Check",
            db::Maintenance::Vacuum => "Compact Database",
            db::Maintenance::Optimize => "Optimize Database",
        };
        if action == db::Maintenance::Integrity {
            self.run("Checking database…", move |stop| db::maintain(&file, action, stop).map(|s| Done::Report(title, s)), cx);
            return;
        }
        let message = if action == db::Maintenance::Vacuum { "Compact this database? SQLite rebuilds the file and may change row IDs." } else { "Update query planner statistics for this database?" };
        let answer = cx.listener(move |v, choice: &Option<usize>, cx| {
            v.asking = false;
            if *choice == Some(0) {
                let file = file.clone();
                v.run("Updating database…", move |stop| db::maintain(&file, action, stop).map(|s| Done::Maintained(title, s)), cx);
            }
            cx.invalidate();
        });
        self.asking = open_alert(cx, "Databases", "warning", message, &[title, "Cancel"], answer).is_some();
    }

    pub(super) fn tools_menu(&self) -> Menu {
        let local = self.can_switch() && self.browser.is_some() && self.remote.is_none();
        let table = local && self.browser.as_ref().is_some_and(|b| b.schema.is_some());
        let import = table && self.browser.as_ref().and_then(|b| b.schema.as_ref()).is_some_and(|s| s.read_only.is_none());
        let pick = if self.mode == "query" { self.result_rows.selected_row() } else { self.rows.selected_row() };
        Menu::new("Database")
            .item("Edit Schema…", "design")
            .enabled(table && self.can_write())
            .item("Relationships…", "relationships")
            .enabled(table)
            .item("Follow Key…", "follow")
            .enabled(table && self.mode == "browse" && pick.is_some())
            .item("Inspect Value…", "inspect-value")
            .enabled(self.free() && self.visible_page().is_some() && pick.is_some())
            .separator()
            .item("Import CSV…", "import-csv")
            .enabled(import)
            .item("Import JSON…", "import-json")
            .enabled(import)
            .item("Export CSV…", "export-csv")
            .enabled(table)
            .item("Export JSON…", "export-json")
            .enabled(table)
            .separator()
            .item("Check Integrity", "integrity")
            .enabled(local)
            .item("Back Up Database…", "backup")
            .enabled(local)
            .item("Compact Database…", "vacuum")
            .enabled(local && self.can_write())
            .item("Optimize Database…", "optimize")
            .enabled(local && self.can_write())
            .item("Compare Schemas…", "compare-schema")
            .enabled(local)
    }

    pub(super) fn tools_command(&mut self, cmd: &str, cx: &mut Cx<Self>) -> bool {
        if self.busy() {
            return false;
        }
        let local = self.can_switch() && self.browser.is_some() && self.remote.is_none();
        match cmd {
            "back-tools" if self.tools.open() => self.hide_tools(cx),
            "save-value" if self.tools.blob.is_some() => self.request_file(Pick::SaveBlob, cx),
            "save-migration" if self.tools.migration.is_some() => self.request_file(Pick::SaveMigration, cx),
            "open-query" if self.free() => self.request_file(Pick::OpenSql, cx),
            "save-query" if self.free() && self.mode == "query" => self.request_file(Pick::SaveSql, cx),
            "apply-map" if self.tools.mapping.is_some() => self.apply_mapping(cx),
            "inspect-value" => self.inspect_value(cx),
            "design" if local && self.can_write() => self.design(cx),
            "stage-design" if self.tools.designer.is_some() => self.stage_design(cx),
            "relationships" | "follow" if local => self.relations(cmd == "follow", cx),
            "follow-key" => self.follow_key(cx),
            "import-csv" | "import-json" if local => self.request_file(Pick::Import(cmd == "import-json"), cx),
            "export-csv" | "export-json" if local => self.map_columns(None, Some(cmd == "export-json"), cx),
            "backup" if local => self.request_file(Pick::Backup, cx),
            "integrity" => self.maintenance(db::Maintenance::Integrity, cx),
            "optimize" => self.maintenance(db::Maintenance::Optimize, cx),
            "vacuum" => self.maintenance(db::Maintenance::Vacuum, cx),
            "compare-schema" if local => self.request_file(Pick::Compare, cx),
            _ => return false,
        }
        true
    }
}

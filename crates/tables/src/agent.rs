//! Workbook commands run only after the host grants access. They share
//! validation and undo with the formula bar and cannot address files.

use olo_kit::{Cx, WindowCx, style};
use serde_json::{Value as Json, json};

use crate::{
    Workspace,
    format::Style,
    formula::address,
    sheet::{Cell, Selection, Sheet, column},
    workbook::RuleKind,
};

const PAGE: usize = 16;

impl Workspace {
    /// An edit without a range targets the current selection. Moving to
    /// another sheet or cell invalidates a pending approval for that edit.
    pub fn agent_revision(&self, cx: &WindowCx) -> u64 {
        let target = (self.document.revision(), self.document.book.active, self.selection, self.editor.read(cx).written());
        style::key(target) & ((1_u64 << 53) - 1)
    }

    pub fn agent_document(&mut self, request: &Json, cx: &mut Cx<Self>) -> Result<Json, String> {
        if self.locked() {
            return Err("Finish the current document operation first.".into());
        }
        let book = &self.document.book;
        let sheet_index = match request.get("sheet") {
            Some(Json::String(s)) => book.index(s).ok_or("Unknown sheet.")?,
            Some(s) => s.as_u64().and_then(|i| usize::try_from(i).ok()).filter(|&i| i < book.sheets.len()).ok_or("Unknown sheet.")?,
            None => book.active,
        };
        let sheet = &book.sheets[sheet_index];
        let range = match request.get("range").or_else(|| request.get("cell")) {
            Some(Json::String(text)) => parse_range(text)?,
            None => self.selection,
            _ => return Err("Use an A1 range.".into()),
        };
        if range.count() > 512 && !matches!((request["action"].as_str(), request["op"].as_str()), (Some("edit"), Some("undo" | "redo" | "new-sheet"))) {
            return Err("A request can address at most 512 cells.".into());
        }
        match request["action"].as_str() {
            Some("inspect") => {
                let mut bytes = 0;
                let mut cells = Vec::new();
                for cell in range.cells() {
                    let raw = sheet.text(cell);
                    bytes += raw.len();
                    if bytes > 96 * 1024 {
                        return Err("Request a smaller range.".into());
                    }
                    let result = if sheet_index == book.active && raw.starts_with('=') {
                        Some(match self.value(cell) {
                            Ok(v) => v.display(),
                            Err(e) => e.to_owned(),
                        })
                    } else {
                        None
                    };
                    bytes += result.as_ref().map_or(0, String::len);
                    if bytes > 96 * 1024 {
                        return Err("Request a smaller range.".into());
                    }
                    let mut entry = json!({"cell":cell.to_string(),"input":raw,"result":result});
                    if request["formats"] == true {
                        entry["style"] = json!(sheet.style(cell));
                    }
                    cells.push(entry);
                }
                let mut result = json!({"sheets":book.sheets.iter().map(|s|&s.name).collect::<Vec<_>>(),"active":book.active,
                    "sheet":sheet.name,"last":sheet.last.to_string(),"cells":cells,"selection":self.selection,
                    "dirty":self.dirty(cx),"calculating":self.calculating.is_some(),"revision":self.agent_revision(cx),
                    "operations":["set","set-range","clear","format","reset-style","define-name","new-sheet","undo","redo"]});
                if request["details"] == true {
                    let offset = request.get("offset").map(|i| i.as_u64().and_then(|n| usize::try_from(n).ok()).ok_or("Use a nonnegative offset.")).transpose()?.unwrap_or_default();
                    let (a, b) = range.corners();
                    let rows = (a.row..=b.row)
                        .map(|r| {
                            json!({
                                "row":r+1,"height":sheet.layout.height(r),
                                "filtered":(book.active==sheet_index&&self.calculating.is_none()).then(||sheet.layout.height(r)>0&&self.geometry.rows.extent(r)==0.),
                            })
                        })
                        .collect::<Vec<_>>();
                    let columns = (a.col..=b.col).map(|c| json!({"column":column(c),"width":sheet.layout.width(c)})).collect::<Vec<_>>();
                    let names = book.names.iter().skip(offset).take(PAGE).map(|(id, r)| json!({"name":id,"sheet":r.sheet,"range":r.range})).collect::<Vec<_>>();
                    let charts = sheet.charts.iter().skip(offset).take(PAGE).collect::<Vec<_>>();
                    let rules =
                        sheet
                            .rules
                            .iter()
                            .skip(offset)
                            .take(PAGE)
                            .map(|rule| {
                                if let RuleKind::List(choices) = &rule.kind { json!({"range":rule.range,"kind":{"List":&choices[..choices.len().min(8)]},"count":choices.len()}) } else { json!(rule) }
                            })
                            .collect::<Vec<_>>();
                    result["details"] = json!({
                        "rows":rows,"columns":columns,"freeze":sheet.layout.freeze.to_string(),
                        "filter":sheet.layout.filter,"print":sheet.page,"pivot":sheet.pivot,
                        "offset":offset,"limit":PAGE,"names":names,"charts":charts,"rules":rules,
                        "counts":{"names":book.names.len(),"charts":sheet.charts.len(),"rules":sheet.rules.len()},
                    });
                }
                Ok(result)
            }
            Some("edit") => {
                if self.draft(cx) || self.editor.read(cx).is_composing() {
                    return Err("Finish the edit in the formula bar first.".into());
                }
                if let Some(revision) = request.get("revision")
                    && revision.as_u64() != Some(self.agent_revision(cx))
                {
                    return Err("The workbook changed. Read it again before editing.".into());
                }
                let mut next = book.clone();
                next.active = sheet_index;
                let selected = range.corners().0;
                let mut selection = range;
                let mut extra = 0;
                let label = match request["op"].as_str() {
                    Some("set") => {
                        let value = plain(request.get("value").ok_or("Supply a value or null to clear the cell.")?)?;
                        if range.count() != 1 || value.len() > 4096 {
                            return Err("Set accepts one cell and up to 4 KiB of text.".into());
                        }
                        next.sheet_mut().edit(selected, &value)?;
                        "Edit Cell"
                    }
                    Some("set-range") => {
                        let data = request["values"].as_array().ok_or("Supply rows of values.")?;
                        if data.is_empty() || data.len() > 256 {
                            return Err("Supply one to 256 rows.".into());
                        }
                        let mut count = 0;
                        let mut fields = Vec::new();
                        for row in data {
                            let row = row.as_array().ok_or("Supply a rectangular range.")?;
                            if row.is_empty() || fields.first().is_some_and(|r: &Vec<String>| r.len() != row.len()) {
                                return Err("Supply a rectangular range.".into());
                            }
                            count += row.len();
                            if count > 256 {
                                return Err("Set up to 256 cells together.".into());
                            }
                            fields.push(row.iter().map(plain).collect::<Result<Vec<_>, _>>()?);
                        }
                        if fields.iter().flatten().map(String::len).sum::<usize>() > 32 * 1024 {
                            return Err("Set up to 32 KiB together.".into());
                        }
                        let mut end = selected;
                        for (dy, row) in fields.iter().enumerate() {
                            let mut dest = sheet.row(selected.row + dy).to_vec();
                            dest.resize(dest.len().max(selected.col + row.len()), "".into());
                            for (dx, value) in row.iter().enumerate() {
                                dest[selected.col + dx] = value.as_str().into();
                            }
                            next.sheet_mut().set_row(selected.row + dy, dest)?;
                            end = Cell { row: selected.row + dy, col: selected.col + row.len() - 1 };
                        }
                        selection = Selection { anchor: selected, cursor: end };
                        "Edit Range"
                    }
                    Some("format") => {
                        extra = patch_format(next.sheet_mut(), range, &request["style"])?;
                        "Format Cells"
                    }
                    Some("reset-style") => {
                        next.sheet_mut().set_style(range, Style::default())?;
                        "Clear Formatting"
                    }
                    Some("clear") => {
                        next.sheet_mut().clear(range, &mut |_| Ok(()))?;
                        "Clear"
                    }
                    Some("define-name") => {
                        extra = 512;
                        next.name_range(request["name"].as_str().ok_or("Supply a range name.")?, range)?;
                        "Define Name"
                    }
                    Some("new-sheet") => {
                        extra = 1024;
                        next.add(Default::default(), request["name"].as_str().ok_or("Supply a sheet name.")?)?;
                        selection = Selection::default();
                        "Add Sheet"
                    }
                    Some(op @ ("undo" | "redo")) => {
                        self.undo(op == "redo", cx);
                        return Ok(json!({"revision":self.agent_revision(cx)}));
                    }
                    _ => return Err("Unknown workbook operation.".into()),
                };
                next.reserve_metadata(extra)?;
                let edited = matches!(request["op"].as_str(), Some("set" | "set-range" | "clear")).then_some(selection);
                self.document.record(next, self.selection, label, edited);
                self.set_selection(selection, cx);
                self.recalculate(cx);
                Ok(json!({"revision":self.agent_revision(cx),"selection":selection}))
            }
            _ => Err("Choose inspect or edit.".into()),
        }
    }
}

pub(super) fn parse_range(input: &str) -> Result<Selection, String> {
    let (a, b) = input.split_once(':').unwrap_or((input, input));
    Ok(Selection { anchor: address(a.trim())?, cursor: address(b.trim())? })
}

// Apply only the specified fields. A range can contain several currencies,
// background colors or text styles even when it shares one heading font.
fn patch_format(sheet: &mut Sheet, range: Selection, update: &Json) -> Result<usize, String> {
    let fields = update.as_object().filter(|m| !m.is_empty()).ok_or("Supply the formatting properties to change.")?;
    let mut budget = range.count() * 24;
    let mut cache = std::collections::HashMap::new();
    for at in range.cells() {
        let before = sheet.style(at);
        let after = match cache.entry(before) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                let mut merged = json!(entry.key());
                for (key, value) in fields {
                    *merged.get_mut(key).ok_or("Unknown formatting property.")? = value.clone();
                }
                let style = serde_json::from_value::<Style>(merged).map_err(|e| e.to_string())?;
                budget += serde_json::to_vec(&style).map_err(|e| e.to_string())?.len() + 1;
                entry.insert(style)
            }
        };
        sheet.set_style(Selection::single(at), after.clone())?;
        if fields.contains_key("size") {
            sheet.fit_text(at.row, after.size);
        }
    }
    Ok(budget)
}

fn plain(input: &Json) -> Result<String, String> {
    match input {
        Json::String(s) => Ok(s.clone()),
        Json::Null => Ok(String::new()),
        Json::Bool(v) => Ok(if *v { "TRUE" } else { "FALSE" }.to_owned()),
        Json::Number(n) => Ok(n.to_string()),
        _ => Err("Cell values can be text, numbers, booleans or null.".into()),
    }
}

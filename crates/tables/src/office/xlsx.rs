//! Read sheet relationships inside the package. Export inline strings so
//! a cell such as an account number keeps its leading zeroes.
use super::*;

const MAIN: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
const REL: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
const RELS: &str = "http://schemas.openxmlformats.org/package/2006/relationships";
const TYPE: &str = "application/vnd.openxmlformats-officedocument.spreadsheetml";

fn child<'a, 'b>(n: Node<'a, 'b>, name: &str) -> Option<Node<'a, 'b>> {
    n.children().find(|c| c.is_element() && tag(*c) == name)
}
fn runs(n: Node<'_, '_>) -> String {
    n.descendants().filter(|v| v.is_element() && tag(*v) == "t" && v.parent().is_none_or(|p| tag(p) != "rPh")).map(text).collect()
}
fn built_in(id: usize) -> Option<&'static str> {
    Some(match id {
        0 => "",
        1 => "0",
        2 => "0.00",
        3 => "#,##0",
        4 => "#,##0.00",
        9 => "0%",
        10 => "0.00%",
        11 => "0.00E+00",
        14 => "mm/dd/yyyy",
        15 => "dd-mmm-yy",
        16 => "dd-mmm",
        17 => "mmm-yy",
        18 => "h:mm AM/PM",
        19 => "h:mm:ss AM/PM",
        20 => "h:mm",
        21 => "h:mm:ss",
        22 => "mm/dd/yyyy h:mm",
        49 => "@",
        _ => return None,
    })
}

fn styles(src: &str, warn: &mut Warnings) -> Result<Vec<Style>> {
    if src.is_empty() {
        return Ok(vec![Style::default()]);
    }
    let doc = parse(src)?;
    let root = doc.root_element();
    let records = |name: &str| child(root, name).into_iter().flat_map(|v| v.children().filter(Node::is_element)).collect::<Vec<_>>();
    let fonts = records("fonts");
    let borders = records("borders");
    let fills = records("fills");
    let formats: HashMap<_, _> = records("numFmts").into_iter().filter_map(|n| Some((number(n, "numFmtId")?, attr(n, "formatCode")?))).collect();
    let mut result = vec![];
    for n in records("cellXfs") {
        if result.len() >= MAX_STYLES {
            return Err(LIMIT.into());
        }
        let mut s = Style::default();
        if let Some(&f) = fonts.get(number(n, "fontId").unwrap_or(0)) {
            let flag = |name| child(f, name).is_some_and(|c| !matches!(attr(c, "val"), Some("0" | "false" | "none")));
            s.bold = flag("b");
            s.italic = flag("i");
            s.underline = flag("u");
            s.family = child(f, "name").and_then(|v| attr(v, "val")).unwrap_or("").to_string();
            if let Some(sz) = child(f, "sz").and_then(|c| attr(c, "val")?.parse::<f32>().ok()) {
                s.size = sz.round().clamp(5., 96.) as u16
            }
            s.ink = child(f, "color").and_then(|v| color(attr(v, "rgb")?));
        }
        if let Some(f) = fills.get(number(n, "fillId").unwrap_or(0)) {
            s.fill = f.descendants().find(|c| tag(*c) == "fgColor").and_then(|c| color(attr(c, "rgb")?));
        }
        s.border = borders.get(number(n, "borderId").unwrap_or(0)).is_some_and(|b| b.children().any(|n| n.attribute("style").is_some()));
        s.align = match child(n, "alignment").and_then(|a| attr(a, "horizontal")) {
            Some("left") => Align::Left,
            Some("right") => Align::Right,
            Some("center") => Align::Center,
            _ => Align::Auto,
        };
        let id = number(n, "numFmtId").unwrap_or(0);
        if let Some(format) = formats.get(&id).copied().or_else(|| built_in(id)) {
            s.number = format.to_owned()
        } else {
            warn.insert(FORMAT);
        }
        if !s.valid() {
            s = Style::default();
            warn.insert(FORMAT);
        }
        result.push(s);
    }
    Ok(result)
}
fn read_sheet(input: &mut Input<'_>, data: &str, table: &[String], fmt: &[Style], tick: &mut Tick<'_>, warn: &mut Warnings) -> Result<Sheet> {
    let mut sheet = Sheet::default();
    let doc = parse(data)?;
    let mut shared = HashMap::<usize, (Cell, String)>::new();
    let mut row = 0;
    for n in doc.root_element().descendants().filter(Node::is_element) {
        match tag(n) {
            "pane" if matches!(attr(n, "state"), Some("frozen" | "frozenSplit")) => {
                sheet.layout.freeze = Cell { col: number(n, "xSplit").unwrap_or(0), row: number(n, "ySplit").unwrap_or(0) };
            }
            "col" => {
                let start = number(n, "min").unwrap_or(1).saturating_sub(1);
                let end = number(n, "max").unwrap_or(start.saturating_add(1)).min(COLS);
                let width = attr(n, "width").and_then(|w| w.parse::<f32>().ok());
                for c in start..end {
                    if yes(n, "hidden") {
                        sheet.layout.hidden_cols.insert(c);
                    }
                    if let Some(w) = width {
                        sheet.layout.widths.insert(c, (w * 7.).round().clamp(16., 2048.) as u16);
                    }
                }
            }
            "mergeCells" | "autoFilter" | "dataValidations" | "conditionalFormatting" | "drawing" | "sheetProtection" => {
                warn.insert(OBJECTS);
            }
            "row" => {
                if let Some(r) = number(n, "r") {
                    row = r.checked_sub(1).ok_or(INVALID)?;
                }
                if row >= ROWS {
                    return Err(LIMIT.into());
                }
                if row % 64 == 0 {
                    tick(row)?;
                }
                if let Some(h) = attr(n, "ht").and_then(|h| h.parse::<f32>().ok()) {
                    sheet.layout.heights.insert(row, (h * 4. / 3.).round().clamp(12., 1024.) as u16);
                }
                if yes(n, "hidden") {
                    sheet.layout.hidden_rows.insert(row);
                }
                let mut fields = Vec::<Arc<str>>::new();
                for c in n.children().filter(|n| tag(*n) == "c") {
                    let at = if let Some(r) = attr(c, "r") { reference(r)? } else { Cell { row, col: fields.len() } };
                    if !at.valid() || at.row != row || at.col < fields.len() {
                        return Err(INVALID.into());
                    }
                    let value = child(c, "v").map(text).unwrap_or_default();
                    let raw = if let Some(f) = child(c, "f") {
                        let formula = format!("={}", text(f));
                        if formula.contains("_xlfn.") || formula.contains('[') {
                            warn.insert(FORMULAS);
                        }
                        if attr(f, "t") == Some("shared") {
                            let id = number(f, "si").ok_or(INVALID)?;
                            if formula.len() > 1 {
                                shared.insert(id, (at, formula.clone()));
                                formula
                            } else {
                                let (from, body) = shared.get(&id).ok_or(INVALID)?;
                                formula::copied(body, *from, at).to_string()
                            }
                        } else {
                            formula
                        }
                    } else {
                        match attr(c, "t") {
                            Some("s") => literal(table.get(value.parse::<usize>().map_err(|_| INVALID)?).ok_or(INVALID)?),
                            Some("inlineStr") => literal(&runs(c)),
                            Some("str") => literal(value),
                            Some("b") => if value == "1" { "TRUE" } else { "FALSE" }.to_string(),
                            Some("e") => {
                                warn.insert(FORMULAS);
                                literal(value)
                            }
                            _ => value.to_owned(),
                        }
                    };
                    input.account(at.col + 1 - fields.len(), raw.len())?;
                    fields.resize_with(at.col, || Arc::from(""));
                    fields.push(raw.into());
                    if let Some(style) = fmt.get(number(c, "s").unwrap_or(0))
                        && *style != Style::default()
                    {
                        sheet.set_style(Selection::single(at), style.clone())?;
                    }
                }
                sheet.set_row(row, fields)?;
                row += 1;
            }
            _ => {}
        }
    }
    Ok(sheet)
}

pub(super) fn read(input: &mut Input<'_>, tick: &mut Tick<'_>, warn: &mut Warnings) -> Result<Workbook> {
    let meta = input.part("xl/workbook.xml")?;
    let doc = parse(&meta)?;
    let rels = input.part("xl/_rels/workbook.xml.rels")?;
    let rel = parse(&rels)?;
    let shared = input.optional("xl/sharedStrings.xml")?;
    let strings = if shared.is_empty() { Vec::new() } else { parse(&shared)?.root_element().children().filter(|n| tag(*n) == "si").map(runs).collect() };
    let fmt = styles(&input.optional("xl/styles.xml")?, warn)?;
    let relationships: HashMap<_, _> = rel.root_element().children().filter(|n| attr(*n, "TargetMode") != Some("External")).filter_map(|n| Some((attr(n, "Id")?, attr(n, "Target")?))).collect();
    let mut book = Workbook::default();
    book.sheets.clear();
    for n in doc.descendants().filter(|v| tag(*v) == "sheet") {
        if book.sheets.len() >= MAX_SHEETS {
            return Err(LIMIT.into());
        }
        let name = attr(n, "name").ok_or(INVALID)?;
        let target = *relationships.get(attr(n, "id").ok_or(INVALID)?).ok_or(INVALID)?;
        let path = if target.starts_with('/') { target.trim_start_matches('/').to_string() } else { format!("xl/{target}") };
        if !path.starts_with("xl/") || path.contains("..") {
            return Err(INVALID.into());
        }
        let data = input.part(&path)?;
        let sheet = read_sheet(input, &data, &strings, &fmt, tick, warn)?;
        book.add(sheet, name)?;
    }
    book.active = doc.descendants().find(|v| tag(*v) == "workbookView").and_then(|n| number(n, "activeTab")).unwrap_or(0).min(book.sheets.len().saturating_sub(1));
    for n in doc.descendants().filter(|v| tag(*v) == "definedName") {
        if let Some((title, coords)) = text(n).rsplit_once('!') {
            add_name(&mut book, attr(n, "name").unwrap_or_default(), title, coords, warn);
        } else {
            warn.insert(NAMES);
        }
    }
    Ok(book)
}

fn formats(styles: &Styles) -> String {
    let mut fonts = String::new();
    let mut fills = String::from(r#"<fill><patternFill patternType="none"/></fill><fill><patternFill patternType="gray125"/></fill>"#);
    let mut formats = String::new();
    let mut xfs = String::new();
    let mut numbers = 0;
    let mut fill_count = 2;
    for (id, s) in styles.list.iter().enumerate() {
        let mut font = String::from("<font>");
        if s.bold {
            font.push_str("<b/>")
        }
        if s.italic {
            font.push_str("<i/>")
        }
        if s.underline {
            font.push_str("<u/>")
        }
        if let Some(ink) = s.ink {
            write!(font, r#"<color rgb="FF{}"/>"#, hex(ink)).unwrap();
        }
        if !s.family.is_empty() {
            write!(font, r#"<name val="{}"/>"#, xml(&s.family)).unwrap();
        }
        write!(fonts, r#"{font}<sz val="{}"/></font>"#, s.size).unwrap();
        let fill = if let Some(rgb) = s.fill {
            write!(fills, r#"<fill><patternFill patternType="solid"><fgColor rgb="FF{}"/><bgColor indexed="64"/></patternFill></fill>"#, hex(rgb)).unwrap();
            fill_count += 1;
            fill_count - 1
        } else {
            0
        };
        let number = if s.number.is_empty() {
            0
        } else {
            let i = 164 + numbers;
            write!(formats, r#"<numFmt numFmtId="{i}" formatCode="{}"/>"#, xml(&s.number)).unwrap();
            numbers += 1;
            i
        };
        let align = match s.align {
            Align::Auto => "general",
            Align::Left => "left",
            Align::Center => "center",
            Align::Right => "right",
        };
        write!(xfs,r#"<xf xfId="0" fontId="{id}" fillId="{fill}" borderId="{}" numFmtId="{number}" applyNumberFormat="1" applyAlignment="1" applyBorder="1" applyFont="1" applyFill="1"><alignment horizontal="{align}"/></xf>"#,usize::from(s.border)).unwrap();
    }
    let count = styles.list.len();
    format!(
        r#"{DECL}<styleSheet xmlns="{MAIN}"><numFmts count="{numbers}">{formats}</numFmts><fonts count="{count}">{fonts}</fonts><fills count="{fill_count}">{fills}</fills><borders count="2"><border/><border><left style="thin"/><right style="thin"/><top style="thin"/><bottom style="thin"/></border></borders><cellStyleXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0"/></cellStyleXfs><cellXfs count="{count}">{xfs}</cellXfs><cellStyles count="1"><cellStyle name="Normal" xfId="0" builtinId="0"/></cellStyles></styleSheet>"#
    )
}

// XLSX separates arguments with commas. Quoted text, sheet names,
// array constants and bracketed references can contain real semicolons.
fn arguments(source: &str) -> std::borrow::Cow<'_, str> {
    if !source.contains(';') {
        return source.into();
    }
    let mut quote = None;
    let mut nested = 0usize;
    let mut result = String::with_capacity(source.len());
    for mut c in source.chars() {
        if let Some(end) = quote {
            if c == end {
                quote = None;
            }
        } else {
            match c {
                '\'' | '"' => quote = Some(c),
                '‘' => quote = Some('’'),
                '[' | '{' => nested += 1,
                ']' | '}' => nested = nested.saturating_sub(1),
                ';' if nested == 0 => c = ',',
                _ => {}
            }
        }
        result.push(c);
    }
    result.into()
}

fn write_sheet(s: &Sheet, styles: &Styles, tick: &mut Tick<'_>) -> Result<String> {
    let mut data = format!(r#"{DECL}<worksheet xmlns="{MAIN}"><sheetViews><sheetView workbookViewId="0">"#);
    let f = s.layout.freeze;
    if f != Cell::default() {
        let pane = if f.row == 0 {
            "topRight"
        } else if f.col == 0 {
            "bottomLeft"
        } else {
            "bottomRight"
        };
        write!(data, r#"<pane xSplit="{}" ySplit="{}" topLeftCell="{f}" activePane="{pane}" state="frozen"/>"#, f.col, f.row).unwrap();
    }
    data.push_str("</sheetView></sheetViews>");
    if !s.layout.widths.is_empty() || !s.layout.hidden_cols.is_empty() {
        data.push_str("<cols>");
        for c in 0..COLS {
            let hidden = s.layout.hidden_cols.contains(&c);
            if s.layout.widths.contains_key(&c) || hidden {
                let n = c + 1;
                let width = *s.layout.widths.get(&c).unwrap_or(&112) as f64 / 7.;
                write!(data, r#"<col min="{n}" max="{n}" width="{width}" customWidth="1" hidden="{}"/>"#, u8::from(hidden)).unwrap();
            }
        }
        data.push_str("</cols>");
    }
    data.push_str("<sheetData>");
    for (r, end) in row_ends(s) {
        if r % 64 == 0 {
            tick(r)?;
        }
        write!(data, r#"<row r="{}""#, r + 1).unwrap();
        if let Some(&h) = s.layout.heights.get(&r) {
            write!(data, r#" ht="{}" customHeight="1""#, h as f32 * 0.75).unwrap();
        }
        if s.layout.hidden_rows.contains(&r) {
            data.push_str(r#" hidden="1""#);
        }
        data.push('>');
        for col in 0..end {
            let at = Cell { row: r, col };
            let id = styles.id(s, at);
            let body = s.text(at);
            if body.is_empty() && id == 0 {
                continue;
            }
            write!(data, r#"<c r="{at}" s="{id}""#).unwrap();
            if let Some(f) = body.strip_prefix('=') {
                write!(data, "><f>{}</f></c>", xml(&arguments(f))).unwrap();
            } else {
                match Value::plain(body) {
                    Value::Empty => data.push_str("/>"),
                    Value::Number(n) => write!(data, "><v>{n}</v></c>").unwrap(),
                    Value::Text(t) => write!(data, r#" t="inlineStr"><is><t xml:space="preserve">{}</t></is></c>"#, xml(&t)).unwrap(),
                }
            }
        }
        data.push_str("</row>");
        if data.len() > MAX_XML {
            return Err(LIMIT.into());
        }
    }
    data.push_str("</sheetData></worksheet>");
    Ok(data)
}

pub(super) fn write(book: &Workbook, styles: &Styles, out: &mut Output, tick: &mut Tick<'_>, _warn: &mut Warnings) -> Result<()> {
    out.put("_rels/.rels", &format!(r#"{DECL}<Relationships xmlns="{RELS}"><Relationship Id="rId1" Type="{REL}/officeDocument" Target="xl/workbook.xml"/></Relationships>"#))?;
    let mut types = format!(
        r#"{DECL}<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/xl/workbook.xml" ContentType="{TYPE}.sheet.main+xml"/><Override PartName="/xl/styles.xml" ContentType="{TYPE}.styles+xml"/>"#
    );
    let mut rels = format!(r#"{DECL}<Relationships xmlns="{RELS}"><Relationship Id="style" Type="{REL}/styles" Target="styles.xml"/>"#);
    let mut workbook = format!(r#"{DECL}<workbook xmlns="{MAIN}" xmlns:r="{REL}"><bookViews><workbookView activeTab="{}"/></bookViews><sheets>"#, book.active);
    for (i, s) in book.sheets.iter().enumerate() {
        if s.name.chars().count() > 31 || s.name.contains(['[', ']', ':', '*', '?', '/', '\\']) || s.name.starts_with('\'') || s.name.ends_with('\'') {
            return Err("For Excel, use sheet names up to 31 characters without brackets, slashes, colons, question marks or asterisks.".into());
        }
        let id = i + 1;
        write!(types, r#"<Override PartName="/xl/worksheets/sheet{id}.xml" ContentType="{TYPE}.worksheet+xml"/>"#).unwrap();
        write!(rels, r#"<Relationship Id="rId{id}" Type="{REL}/worksheet" Target="worksheets/sheet{id}.xml"/>"#).unwrap();
        write!(workbook, r#"<sheet name="{}" sheetId="{id}" r:id="rId{id}"/>"#, xml(&s.name)).unwrap();
        out.put(&format!("xl/worksheets/sheet{id}.xml"), &write_sheet(s, styles, tick)?)?;
    }
    workbook.push_str("</sheets>");
    if !book.names.is_empty() {
        workbook.push_str("<definedNames>");
        for (name, target) in &book.names {
            let (a, b) = target.range.corners();
            write!(workbook, r#"<definedName name="{}">{}!{}:{}</definedName>"#, xml(name), xml(&range_name(&book.sheets[target.sheet].name)), absolute(a), absolute(b)).unwrap();
        }
        workbook.push_str("</definedNames>");
    }
    workbook.push_str(r#"<calcPr calcId="0" fullCalcOnLoad="1"/></workbook>"#);
    rels.push_str("</Relationships>");
    types.push_str("</Types>");
    out.put("xl/workbook.xml", &workbook)?;
    out.put("xl/styles.xml", &formats(styles))?;
    out.put("xl/_rels/workbook.xml.rels", &rels)?;
    out.put("[Content_Types].xml", &types)
}

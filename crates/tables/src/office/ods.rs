//! OpenDocument sheets use repeated rows, typed cells and bracketed
//! references. Expand only the nonempty part of a repeated row.
use super::*;
use regex::Regex;

const MIME: &str = "application/vnd.oasis.opendocument.spreadsheet";
const NS: &str = r#"xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:style="urn:oasis:names:tc:opendocument:xmlns:style:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0" xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0" xmlns:fo="urn:oasis:names:tc:opendocument:xmlns:xsl-fo-compatible:1.0" xmlns:of="urn:oasis:names:tc:opendocument:xmlns:of:1.2" xmlns:number="urn:oasis:names:tc:opendocument:xmlns:datastyle:1.0" office:version="1.3""#;

fn expression(source: &str, to_ods: bool) -> String {
    static TOKENS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#""(?:[^"]|"")*"|\[[^\]]+\]|(?:(?:'(?:[^']|'')+'|[\w.]+)!)?\$?[A-Za-z]{1,3}\$?\d+(?::\$?[A-Za-z]{1,3}\$?\d+)?|[,;]"#).unwrap());
    let mut out = String::new();
    let mut last = 0;
    for token in TOKENS.find_iter(source) {
        let t = token.as_str();
        out.push_str(&source[last..token.start()]);
        last = token.end();
        if t.starts_with('"') {
            out.push_str(t)
        } else if t.starts_with('[') && !to_ods {
            let reference = &t[1..t.len() - 1];
            for (i, part) in reference.split(':').enumerate() {
                if i > 0 {
                    out.push(':')
                }
                if let Some((title, at)) = part.rsplit_once('.') {
                    if !title.is_empty() {
                        out.push_str(title.trim_start_matches('$'));
                        out.push('!')
                    }
                    out.push_str(at)
                } else {
                    out.push_str(part)
                }
            }
        } else if t == ";" || t == "," {
            out.push(if to_ods { ';' } else { ',' })
        } else if to_ods
            && !t.starts_with('[')
            && !source[..token.start()].ends_with(|c: char| c.is_alphanumeric() || c == '_')
            && !source[token.end()..].starts_with(|c: char| c.is_alphanumeric() || matches!(c, '_' | '('))
        {
            let (title, body) = t.rsplit_once('!').unwrap_or(("", t));
            out.push('[');
            out.push_str(title);
            out.push('.');
            out.push_str(&body.replace(':', ":."));
            out.push(']');
        } else {
            out.push_str(t)
        }
    }
    out.push_str(&source[last..]);
    out
}

fn points(s: &str) -> Option<f32> {
    for (unit, factor) in [("pt", 1.), ("in", 72.), ("cm", 72. / 2.54), ("mm", 72. / 25.4), ("px", 0.75)] {
        if let Some(n) = s.strip_suffix(unit) {
            return Some(n.parse::<f32>().ok()? * factor);
        }
    }
    None
}

#[derive(Default)]
struct Palette {
    styles: HashMap<String, Style>,
    widths: HashMap<String, u16>,
    heights: HashMap<String, u16>,
}
impl Palette {
    fn add(&mut self, doc: &Document<'_>, warn: &mut Warnings) -> Result<()> {
        for style in doc.descendants().filter(|v| tag(*v) == "style") {
            let Some(key) = attr(style, "name") else { continue };
            if self.styles.len() > MAX_STYLES {
                return Err(LIMIT.into());
            }
            let mut face = Style::default();
            if attr(style, "data-style-name").is_some() {
                warn.insert(FORMAT);
            }
            for p in style.children().filter(Node::is_element) {
                match tag(p) {
                    "table-column-properties" => {
                        if let Some(w) = attr(p, "column-width").and_then(points) {
                            self.widths.insert(key.to_owned(), (w * 4. / 3.).round().clamp(16., 2048.) as u16);
                        }
                    }
                    "table-row-properties" => {
                        if let Some(h) = attr(p, "row-height").and_then(points) {
                            self.heights.insert(key.to_owned(), (h * 4. / 3.).round().clamp(12., 1024.) as u16);
                        }
                    }
                    "text-properties" => {
                        face.ink = attr(p, "color").and_then(color);
                        face.size = attr(p, "font-size").and_then(points).unwrap_or(12.).round().clamp(5., 96.) as u16;
                        face.family = attr(p, "font-family").or_else(|| attr(p, "font-name")).unwrap_or("").trim_matches('\'').to_string();
                        face.bold = attr(p, "font-weight") == Some("bold");
                        face.italic = attr(p, "font-style") == Some("italic");
                        face.underline = attr(p, "text-underline-style").is_some_and(|s| s != "none");
                    }
                    "table-cell-properties" => {
                        face.fill = attr(p, "background-color").and_then(color);
                        face.border = attr(p, "border").is_some_and(|s| s != "none")
                    }
                    "paragraph-properties" => {
                        face.align = match attr(p, "text-align") {
                            Some("start" | "left") => Align::Left,
                            Some("right" | "end") => Align::Right,
                            Some("center") => Align::Center,
                            _ => Align::Auto,
                        }
                    }
                    _ => {}
                }
            }
            if attr(style, "family") == Some("table-cell") && face.valid() {
                self.styles.insert(key.to_owned(), face);
            }
        }
        Ok(())
    }
}
fn read_value(c: Node<'_, '_>, warn: &mut Warnings) -> Result<String> {
    if let Some(f) = attr(c, "formula") {
        let formula = f.strip_prefix("of:=").or_else(|| f.strip_prefix("oooc:=")).or_else(|| f.strip_prefix('=')).unwrap_or(f);
        if formula.contains('#') || formula.contains("ORG.OPENOFFICE.") {
            warn.insert(FORMULAS);
        }
        return Ok(format!("={}", expression(formula, false)));
    }
    let s = match attr(c, "value-type") {
        Some("boolean") => if yes(c, "boolean-value") { "TRUE" } else { "FALSE" }.to_string(),
        Some("float" | "currency" | "percentage") => attr(c, "value").unwrap_or_default().to_owned(),
        Some("date") => attr(c, "date-value").unwrap_or_default().to_owned(),
        Some("time") => attr(c, "time-value").unwrap_or_default().to_owned(),
        _ => {
            if let Some(v) = attr(c, "string-value") {
                return Ok(literal(v));
            }
            let mut s = String::new();
            for (i, p) in c.children().filter(|v| tag(*v) == "p").enumerate() {
                if i > 0 {
                    s.push('\n')
                }
                for v in p.descendants() {
                    if v.is_text() {
                        s.push_str(text(v))
                    } else {
                        match tag(v) {
                            "s" => s.extend(std::iter::repeat_n(' ', number(v, "c").unwrap_or(1).min(MAX_FIELD + 1))),
                            "line-break" => s.push('\n'),
                            "tab" => s.push('\t'),
                            _ => {}
                        }
                    }
                    if s.len() > MAX_FIELD {
                        return Err(LIMIT.into());
                    }
                }
            }
            literal(&s)
        }
    };
    Ok(s)
}

pub(super) fn read(input: &mut Input<'_>, tick: &mut Tick<'_>, warn: &mut Warnings) -> Result<Workbook> {
    let data = input.part("content.xml")?;
    let doc = parse(&data)?;
    let mut palette = Palette::default();
    let external = input.optional("styles.xml")?;
    if !external.is_empty() {
        palette.add(&parse(&external)?, warn)?;
    }
    palette.add(&doc, warn)?;
    let mut book = Workbook::default();
    book.sheets.clear();
    let parent = doc.descendants().find(|n| tag(*n) == "spreadsheet").ok_or(INVALID)?;
    for table in parent.children().filter(|t| tag(*t) == "table") {
        let mut sheet = Sheet::default();
        let mut row = 0usize;
        let mut col = 0usize;
        for e in table.descendants().filter(Node::is_element) {
            if tag(e) == "table-column" {
                let next = col.saturating_add(number(e, "number-columns-repeated").unwrap_or(1)).min(COLS);
                let width = palette.widths.get(attr(e, "style-name").unwrap_or(""));
                for i in col..next {
                    if let Some(&w) = width {
                        sheet.layout.widths.insert(i, w);
                    }
                    if attr(e, "visibility") == Some("collapse") {
                        sheet.layout.hidden_cols.insert(i);
                    }
                }
                col = next;
                continue;
            }
            if tag(e) != "table-row" {
                continue;
            }
            let repeat = number(e, "number-rows-repeated").unwrap_or(1);
            let mut cells: Vec<Arc<str>> = Vec::new();
            let mut formats = Vec::new();
            let mut pos = 0usize;
            for c in e.children().filter(|n| matches!(tag(*n), "table-cell" | "covered-table-cell")) {
                if attr(c, "number-columns-spanned").is_some() {
                    warn.insert(OBJECTS);
                }
                let count = number(c, "number-columns-repeated").unwrap_or(1);
                let value = read_value(c, warn)?;
                let end = pos.checked_add(count).ok_or(LIMIT)?;
                if !value.is_empty() {
                    if end > COLS || value.len() > MAX_FIELD {
                        return Err(LIMIT.into());
                    }
                    let budget = value.len().checked_mul(count).and_then(|n| n.checked_mul(repeat)).ok_or(LIMIT)?;
                    input.account(0, budget)?;
                    cells.resize_with(pos, || Arc::from(""));
                    cells.resize(end, Arc::from(value));
                }
                if let Some(style) = attr(c, "style-name").and_then(|s| palette.styles.get(s))
                    && style != &Style::default()
                {
                    if end <= COLS && repeat <= ROWS && count > 0 && repeat > 0 {
                        formats.push((pos, end - 1, style));
                    } else {
                        warn.insert(FORMAT);
                    }
                }
                pos = end;
            }
            let next = row.checked_add(repeat).ok_or(LIMIT)?;
            if !cells.is_empty() && next > ROWS {
                return Err(LIMIT.into());
            }
            if row < ROWS && next <= ROWS && repeat > 0 {
                let height = palette.heights.get(attr(e, "style-name").unwrap_or(""));
                input.account(cells.len().checked_mul(repeat).ok_or(LIMIT)?, 0)?;
                for i in row..next {
                    if i % 64 == 0 {
                        tick(i)?;
                    }
                    if attr(e, "visibility") == Some("collapse") {
                        sheet.layout.hidden_rows.insert(i);
                    }
                    if let Some(&h) = height {
                        sheet.layout.heights.insert(i, h);
                    }
                    if !cells.is_empty() {
                        sheet.set_row(i, cells.clone())?;
                    }
                }
                for (first, last, style) in formats {
                    let range = Selection { anchor: Cell { row, col: first }, cursor: Cell { row: next - 1, col: last } };
                    sheet.set_style(range, style.clone())?;
                }
            }
            row = next;
        }
        book.add(sheet, attr(table, "name").ok_or(INVALID)?)?;
    }
    book.active = 0;
    for n in parent.descendants().filter(|n| tag(*n) == "named-range") {
        if let Some((title, coords)) =
            attr(n, "cell-range-address").and_then(|s| s.split_once(':').map_or_else(|| s.rsplit_once('.'), |(a, _)| a.rsplit_once('.').map(|(t, _)| (t, &s[t.len() + 1..]))))
        {
            add_name(&mut book, attr(n, "name").unwrap_or(""), title, coords, warn);
        }
    }
    Ok(book)
}

fn automatic(styles: &Styles, book: &Workbook, warn: &mut Warnings) -> String {
    let mut data = String::new();
    let widths: BTreeSet<_> = book.sheets.iter().flat_map(|s| s.layout.widths.values()).collect();
    let heights: BTreeSet<_> = book.sheets.iter().flat_map(|s| s.layout.heights.values()).collect();
    for &w in widths {
        write!(data, r#"<style:style style:name="w{w}" style:family="table-column"><style:table-column-properties style:column-width="{}pt"/></style:style>"#, w as f32 * 0.75).unwrap();
    }
    for &h in heights {
        write!(data, r#"<style:style style:name="h{h}" style:family="table-row"><style:table-row-properties style:row-height="{}pt"/></style:style>"#, h as f32 * 0.75).unwrap();
    }
    for (id, s) in styles.list.iter().enumerate().skip(1) {
        if !s.number.is_empty() {
            warn.insert(FORMAT);
        }
        write!(data, r#"<style:style style:name="c{id}" style:family="table-cell"><style:table-cell-properties"#).unwrap();
        if let Some(fill) = s.fill {
            write!(data, r##" fo:background-color="#{}""##, hex(fill)).unwrap();
        }
        if s.border {
            data.push_str(r##" fo:border="0.75pt solid #000000""##);
        }
        data.push_str("/>");
        if s.align != Align::Auto {
            let a = match s.align {
                Align::Center => "center",
                Align::Right => "end",
                _ => "start",
            };
            write!(data, r#"<style:paragraph-properties fo:text-align="{a}"/>"#).unwrap();
        }
        write!(data, r#"<style:text-properties fo:font-size="{}pt""#, s.size).unwrap();
        if let Some(ink) = s.ink {
            write!(data, r##" fo:color="#{}""##, hex(ink)).unwrap();
        }
        if !s.family.is_empty() {
            write!(data, r#" fo:font-family="{}""#, xml(&s.family)).unwrap();
        }
        if s.bold {
            data.push_str(r#" fo:font-weight="bold""#);
        }
        if s.italic {
            data.push_str(r#" fo:font-style="italic""#);
        }
        if s.underline {
            data.push_str(r#" style:text-underline-style="solid""#);
        }
        data.push_str("/></style:style>");
    }
    data
}

fn write_text(data: &mut String, t: &str) {
    data.push_str("<text:p>");
    let mut spaces = 0;
    for c in t.chars().map(Some).chain(std::iter::once(None)) {
        if c == Some(' ') {
            spaces += 1;
            continue;
        }
        if spaces > 0 {
            write!(data, r#"<text:s text:c="{spaces}"/>"#).unwrap();
            spaces = 0;
        }
        match c {
            Some('\n') => data.push_str("</text:p><text:p>"),
            Some('\r') => data.push_str("&#13;"),
            Some('\t') => data.push_str("<text:tab/>"),
            Some('&') => data.push_str("&amp;"),
            Some('<') => data.push_str("&lt;"),
            Some('>') => data.push_str("&gt;"),
            Some(c) if c < ' ' => data.push('�'),
            Some(c) => data.push(c),
            None => {}
        }
    }
    data.push_str("</text:p>");
}

pub(super) fn write(book: &Workbook, styles: &Styles, out: &mut Output, tick: &mut Tick<'_>, warn: &mut Warnings) -> Result<()> {
    out.put("mimetype", MIME)?;
    out.put("META-INF/manifest.xml",&format!(r#"{DECL}<manifest:manifest xmlns:manifest="urn:oasis:names:tc:opendocument:xmlns:manifest:1.0" manifest:version="1.3"><manifest:file-entry manifest:full-path="/" manifest:media-type="{MIME}"/><manifest:file-entry manifest:full-path="content.xml" manifest:media-type="text/xml"/></manifest:manifest>"#))?;
    let mut data = format!(r#"{DECL}<office:document-content {NS}><office:automatic-styles>{}</office:automatic-styles><office:body><office:spreadsheet>"#, automatic(styles, book, warn));
    for sheet in &book.sheets {
        write!(data, r#"<table:table table:name="{}">"#, xml(&sheet.name)).unwrap();
        if sheet.layout.freeze != Cell::default() {
            warn.insert(FORMAT);
        }
        if let Some(&last) = sheet.layout.widths.keys().chain(&sheet.layout.hidden_cols).max() {
            for n in 0..=last {
                data.push_str("<table:table-column");
                if let Some(w) = sheet.layout.widths.get(&n) {
                    write!(data, r#" table:style-name="w{w}""#).unwrap();
                }
                if sheet.layout.hidden_cols.contains(&n) {
                    data.push_str(r#" table:visibility="collapse""#);
                }
                data.push_str("/>");
            }
        }
        let mut row = 0;
        for (r, end) in row_ends(sheet) {
            if r % 64 == 0 {
                tick(r)?
            }
            if row < r {
                write!(data, r#"<table:table-row table:number-rows-repeated="{}"><table:table-cell/></table:table-row>"#, r - row).unwrap();
            }
            row = r + 1;
            data.push_str("<table:table-row");
            if let Some(h) = sheet.layout.heights.get(&r) {
                write!(data, r#" table:style-name="h{h}""#).unwrap();
            }
            if sheet.layout.hidden_rows.contains(&r) {
                data.push_str(r#" table:visibility="collapse""#);
            }
            data.push('>');
            let mut blank = 0;
            for col in 0..end {
                let at = Cell { row: r, col };
                let id = styles.id(sheet, at);
                let value = sheet.text(at);
                if value.is_empty() && id == 0 {
                    blank += 1;
                    continue;
                }
                if blank > 0 {
                    write!(data, r#"<table:table-cell table:number-columns-repeated="{blank}"/>"#).unwrap();
                    blank = 0;
                }
                data.push_str("<table:table-cell");
                if id != 0 {
                    write!(data, r#" table:style-name="c{id}""#).unwrap();
                }
                if let Some(expr) = value.strip_prefix('=') {
                    write!(data, r#" table:formula="of:={}"/>"#, xml(&expression(expr, true))).unwrap();
                } else {
                    match Value::plain(value) {
                        Value::Empty => data.push_str("/>"),
                        Value::Number(n) => write!(data, r#" office:value-type="float" office:value="{n}"><text:p>{n}</text:p></table:table-cell>"#).unwrap(),
                        Value::Text(t) => {
                            data.push_str(r#" office:value-type="string">"#);
                            write_text(&mut data, &t);
                            data.push_str("</table:table-cell>");
                        }
                    }
                }
            }
            if end == 0 || blank == end {
                data.push_str("<table:table-cell/>");
            }
            data.push_str("</table:table-row>");
            if data.len() > MAX_XML {
                return Err(LIMIT.into());
            }
        }
        data.push_str("</table:table>");
    }
    if !book.names.is_empty() {
        data.push_str("<table:named-expressions>");
        for (key, v) in &book.names {
            let name = xml(&range_name(&book.sheets[v.sheet].name));
            let (from, to) = v.range.corners();
            write!(
                data,
                r#"<table:named-range table:name="{}" table:base-cell-address="${name}.{}" table:cell-range-address="${name}.{}:.{}"/>"#,
                xml(key),
                absolute(from),
                absolute(from),
                absolute(to)
            )
            .unwrap();
        }
        data.push_str("</table:named-expressions>");
    }
    data.push_str("</office:spreadsheet></office:body></office:document-content>");
    out.put("content.xml", &data)
}

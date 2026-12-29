//! Quick Look reads only the rows drawn in the terminal viewport.
use super::*;

const LIMIT: usize = 128;
const BUSY: &str = "Show fewer links in the pane and try again.";
const GONE: &str = "That link is no longer visible. Choose another link.";

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct VisibleLink {
    owner: u64,
    pub(crate) target: String,
    pub(crate) file: bool,
}

// A named link supplies its own address. Never offer a second address
// printed in its label, or join two fragments around concealed text.
enum Span {
    Text(String),
    Named(String),
}

fn viewport(block: &BlockRuntime) -> Result<Vec<Span>, String> {
    use olo_rex_vt::CellWide;
    // OSC 8 addresses are available only from the live grid. Its label
    // can match a held frame even after the address has changed.
    let current = block.frame.terminal_revision == Some(block.terminal.revision());
    let (cols, rows) = block.terminal.size();
    if usize::from(cols) * block.frame.order.len() > 128 * 1024 {
        return Err("Reduce the pane size to preview its links.".into());
    }
    let mut spans = Vec::new();
    let mut text = String::new();
    let mut bytes = 0;
    let mut named = false;
    let mut addresses = 0;
    for id in &block.frame.order {
        let row = &block.frame.rows[id].row;
        if !(0..i32::from(rows)).contains(&row.viewport_y) {
            continue;
        }
        if row.viewport_y == 0 && row.wrap_continuation {
            text.push('\u{2063}');
        }
        if row.cells.len() > usize::from(cols) {
            return Err(GONE.into());
        }
        for (col, cell) in row.cells.iter().enumerate() {
            if matches!(cell.wide, CellWide::SpacerHead | CellWide::SpacerTail) {
                continue;
            }
            let ch = char::from_u32(cell.codepoint).filter(|&c| c != '\0').unwrap_or(' ');
            if cell.style.invisible {
                text.push('\u{2063}');
            } else if cell.hyperlink {
                if !named {
                    text.push('\u{2063}');
                    spans.push(Span::Text(std::mem::take(&mut text)));
                    text.push('\u{2063}');
                }
                addresses += 1;
                if addresses > 4096 {
                    return Err(BUSY.into());
                }
                if current
                    && !ch.is_whitespace()
                    && let Some(url) = block.terminal.hyperlink_at_viewport(col as u16, row.viewport_y as u32)
                {
                    bytes += url.len();
                    if bytes > 512 * 1024 {
                        return Err(BUSY.into());
                    }
                    if !matches!(spans.last(), Some(Span::Named(previous)) if *previous == url) {
                        spans.push(Span::Named(url));
                    }
                }
            } else if cell.grapheme.is_empty() {
                text.push(ch);
            } else {
                bytes += cell.grapheme.len();
                if bytes > 512 * 1024 {
                    return Err(BUSY.into());
                }
                text.push_str(&cell.grapheme);
            }
            named = cell.hyperlink && !cell.style.invisible;
        }
        if spans.len() > LIMIT * 4 {
            return Err(BUSY.into());
        }
        if !row.wrap {
            text.push('\n');
            named = false;
        }
    }
    if block.frame.order.last().and_then(|id| block.frame.rows.get(id)).is_some_and(|r| r.row.wrap) {
        text.push('\u{2063}');
    }
    spans.push(Span::Text(text));
    Ok(spans)
}

fn target(raw: &str, named: bool, local: bool, pwd: &str, home: Option<&str>) -> Option<(String, bool)> {
    if !clean(raw) || raw.len() > 8192 || raw.contains('\\') {
        return None;
    }
    let path_word = raw.starts_with('/') || raw.starts_with("~/") || raw.starts_with("./");
    let word =
        if named || path_word || crate::links::is_file_url(raw) { raw } else { olo_kit::links::trim_address_end(raw.trim_start_matches(['(', '[', '"', '\'', '<']).trim_end_matches(['"', '>'])) };
    if urls::preview_web(word, local) {
        return Some((word.into(), false));
    }
    if !local {
        return None;
    }
    let path = if let Some((host, path)) = crate::links::parse_file_url(word) {
        if !crate::links::is_local_hostname(host) || !clean(&path) {
            return None;
        }
        path
    } else if !named && path_word && !word.starts_with("//") {
        word.into()
    } else {
        return None;
    };
    if path.ends_with('/') || path.split('/').any(|p| p == "..") {
        return None;
    }
    preview::resolve(&path, pwd, home).ok().map(|path| (path, true))
}

fn links(spans: Vec<Span>, owner: u64, local: bool, pwd: &str, home: Option<&str>) -> Result<Vec<VisibleLink>, String> {
    let mut seen = HashSet::new();
    let mut found = Vec::new();
    let mut add = |text: &str, named: bool| -> Result<(), String> {
        if let Some((target, file)) = target(text, named, local, pwd, home)
            && seen.insert(target.clone())
        {
            found.push(VisibleLink { owner, target, file });
            if found.len() > LIMIT {
                return Err(BUSY.to_owned());
            }
        }
        Ok(())
    };
    for span in spans {
        match span {
            Span::Named(uri) => add(&uri, true)?,
            Span::Text(text) => {
                for word in text.split_whitespace() {
                    add(word, false)?;
                }
            }
        }
    }
    Ok(found)
}

impl Pane {
    pub(crate) fn offers_links(&self) -> bool {
        self.caller.is_none() && self.is_terminal() && crate::alternate::profile().is_some()
    }

    pub(crate) fn previews_local_files(&self) -> bool {
        self.local
    }

    pub(crate) fn visible_links(&self) -> Result<Vec<VisibleLink>, String> {
        self.check()?;
        if self.caller.is_some() || !self.is_terminal() {
            return Err(CHANGED.into());
        }
        let (spans, owner) = {
            let block = self.block.lock().unwrap_or_else(|e| e.into_inner());
            if block.password_prompt {
                return Err("Finish entering the password before previewing links.".into());
            }
            (viewport(&block)?, block.frame.owner)
        };
        let result = if self.local { links(spans, owner, true, &self.pwd(), local_home().as_deref())? } else { links(spans, owner, false, "", None)? };
        self.check()?;
        Ok(result)
    }

    async fn still_visible(&self, link: &VisibleLink) -> Result<(), String> {
        let pane = self.clone();
        let current = tokio::task::spawn_blocking(move || pane.visible_links()).await.map_err(message)??;
        if current.contains(link) { Ok(()) } else { Err(GONE.into()) }
    }

    pub(crate) async fn preview_link(&self, link: VisibleLink) -> Result<(), String> {
        self.still_visible(&link).await?;
        if link.file { self.use_path(PathAction::Preview, link.target, true).await } else { self.url(&link.target)?.open().await }
    }
}

#[cfg(test)]
mod tests;

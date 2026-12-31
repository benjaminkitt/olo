//! Reading a package never installs it, opens a provider or evaluates its code.

use anyhow::{Context, Result, ensure};
use olo_kit::{
    Child, Cx, Element, Menu, MenuBar, ParentElement as _, SharedString, Styled as _, View, WindowOptions, div,
    file_panel::{self, FilePanel, PanelResult},
    files::{
        Identity,
        entry::{Entry, System},
    },
    metrics as m, px,
    widgets::{Button, MenuField, StringView, TextView, Tone, alert_card_plain, text_view},
    words::{count, tr},
};
use otalk_package::{Inspection, Preview};
use std::{
    fmt::Write,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use crate::{
    exchange,
    profile::{self, Profile},
};

pub fn open(profile: Profile, file: Option<PathBuf>) -> Result<()> {
    olo_kit::run("olo.otalk.packages", move |_| {
        let saved = olo_kit::restored_state().and_then(|s| serde_json::from_str::<Reading>(&s).ok());
        let path = saved.as_ref().map(|r| r.path.clone()).or(file);
        let options = WindowOptions::new("otalk Packages", 620., 480.).min_size(380., 210.);
        olo_kit::open_window(options, move |cx| Viewer::new(profile, path, saved, cx));
    });
    Ok(())
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Reading {
    path: PathBuf,
    digest: Option<String>,
    choice: usize,
    results: Option<String>,
    position: (std::ops::Range<usize>, [f32; 2]),
}

struct Document {
    path: PathBuf,
    info: Inspection,
    sections: Vec<(String, String)>,
    /// Only the section after the package files is the viewer’s report.
    results_at: usize,
}

impl Document {
    fn read(path: PathBuf) -> Result<Self> {
        let preview = exchange::inspect(path.to_str().context("Choose a package with a UTF-8 path.")?)?;
        let declarations = exchange::declarations(&preview);
        let Preview { inspection: info, source, review } = preview;
        let mut summary = format!("{}  ·  {}\n", info.name, olo_kit::tr!("Version {}", info.version));
        writeln!(summary, "{}    {}", tr("Listed publisher"), info.publisher)?;
        writeln!(summary, "{}    {}", tr("ID"), info.id)?;
        writeln!(summary, "{}    {}", tr("Host versions"), olo_kit::tr!("{} to {}", info.host[0], info.host[1]))?;
        if let Some([min, max]) = info.base {
            writeln!(summary, "{}    {}", tr("App versions"), olo_kit::tr!("{} through {}", min, max))?;
        }
        for (id, version) in &info.dependencies {
            writeln!(summary, "{}", olo_kit::tr!("Requires {} version {} or later", id, version))?;
        }
        for item in &info.requires {
            writeln!(summary, "{}", olo_kit::tr!("Requires layer {}", item))?;
        }
        match declarations {
            Ok(needs) if !needs.is_empty() => {
                writeln!(summary, "\n{}", tr("Access declared in source"))?;
                for item in needs {
                    writeln!(summary, "{item}")?;
                }
            }
            Err(_) => writeln!(summary, "\n{}", tr("Olo couldn’t read the access declarations. Review the source before trying this app."))?,
            _ => (),
        }
        if !info.access.is_empty() {
            writeln!(summary, "\n{}", tr("Access listed by the publisher"))?;
            for item in &info.access {
                writeln!(summary, "{item}")?;
            }
        }
        for warning in review {
            writeln!(summary, "\n{}\n{}", olo_kit::tr!("Review {} at line {}", warning.file, warning.line), warning.reason)?;
        }
        writeln!(summary, "\n{}", tr("Package contents"))?;
        for (file, size) in &info.files {
            writeln!(summary, "{file}    {}", count(*size as u64, "1 byte", "{n} bytes"))?;
        }
        for (key, value) in &info.settings {
            writeln!(summary, "{key} = {value}")?;
        }
        writeln!(summary, "\nSHA-256\n{}", info.sha256)?;
        let mut sections = vec![];
        for (title, content) in std::iter::once((tr("Overview").to_owned(), summary)).chain(source) {
            // Bound the text the kit shapes when a section is picked. Split
            // at a line boundary where possible, including for UTF-8 files.
            let mut rest = content.as_str();
            let mut part = 0;
            loop {
                let limit = rest.floor_char_boundary(8192);
                let more = rest.len() > limit;
                let cut = if more { rest[..limit].rfind('\n').map_or(limit, |at| at + 1) } else { limit };
                part += 1;
                let name = if more || part > 1 { format!("{title} · {part}") } else { title.clone() };
                sections.push((name, rest[..cut].to_owned()));
                rest = &rest[cut..];
                if rest.is_empty() {
                    break;
                }
            }
        }
        Ok(Self { path, info, results_at: sections.len(), sections })
    }
}

fn local_kinds(details: &mut String, plan: &serde_json::Value, feature: bool) {
    details.push_str("\nThis check granted no access.");
    if plan["permissions"].as_array().is_some_and(|p| !p.is_empty()) {
        details.push_str(if feature {
            " After applying the feature, choose Review Access… from the app’s Source menu."
        } else {
            " To check permissions, choose Review Access… from the copy’s Source menu."
        });
    }
    details.push('\n');
    if let Some(kinds) = plan["kinds"].as_object().filter(|k| !k.is_empty()) {
        details.push_str("\nLocal collections\n");
        for (name, kind) in kinds {
            let Some(collection) = kind["collection"].as_str() else { continue };
            match kind["resolution"].as_str() {
                Some("direct") => writeln!(details, "{name} matches the local collection."),
                Some("new") => writeln!(details, "{name} is new here."),
                Some("separate") => writeln!(details, "{name} stays separate as {collection}."),
                Some("lens") => writeln!(details, "{name} maps to {collection} through a lens."),
                _ => continue,
            }
            .unwrap();
        }
    }
    if let Some(requests) = plan["permissions"].as_array().filter(|rows| !rows.is_empty()) {
        details.push_str("\nRequested access\n");
        for row in requests {
            let number = row["number"].as_u64().unwrap_or_default();
            let Some(source) = row["source"].as_str() else { continue };
            let layer = row["layer"].as_str().unwrap_or_default();
            let fields = row["fields"].as_array().into_iter().flatten().filter_map(|name| name.as_str()).collect::<Vec<_>>();
            let scope = if layer.is_empty() { "App" } else { layer };
            if let Some(offer) = source.strip_prefix("app ") {
                write!(details, "{number}. {scope}    call {offer}").unwrap();
            } else {
                write!(details, "{number}. {scope}    {source}").unwrap();
            }
            if !fields.is_empty() {
                write!(details, " ({})", fields.join(", ")).unwrap();
            }
            details.push('\n');
        }
    }
}

fn save(source: &Path, digest: &str, target: &Path, previous: Option<Identity>, cancel: &AtomicBool) -> Result<()> {
    let bytes = profile::read(source, otalk_package::MAX_ARCHIVE as u64)?;
    ensure!(otalk_package::inspect_bytes(&bytes)?.sha256 == digest, "The package changed. Open it again before saving.");
    let entry = Entry::open(target)?.context("Choose an existing folder.")?;
    let mut file = entry.draft(0o600)?;
    for chunk in bytes.chunks(256 * 1024) {
        ensure!(!cancel.load(Ordering::Relaxed), "Save canceled.");
        file.write(chunk)?;
    }
    file.seal(None)?;
    ensure!(!cancel.load(Ordering::Relaxed), "Save canceled.");
    match previous {
        Some(id) => entry.replace(file, &id, &System),
        None => entry.put_new(file, &System),
    }
    .map_err(|_| anyhow::anyhow!("The destination changed. Choose a new filename."))?;
    Ok(())
}

enum Msg {
    Choose(bool),
    Chosen(u64, PathBuf, Option<CopySource>, Option<Identity>),
    Inspect(PathBuf),
    Loaded(u64, Result<Box<Document>, String>),
    Pick(usize),
    Try,
    Finished(u64, Result<String, String>),
    Cancel,
    Dismiss,
}

struct CopySource {
    path: PathBuf,
    digest: String,
}

impl CopySource {
    fn new(doc: &Document) -> Self {
        Self { path: doc.path.clone(), digest: doc.info.sha256.clone() }
    }

    fn matches(&self, doc: Option<&Document>) -> bool {
        doc.is_some_and(|doc| doc.path == self.path && doc.info.sha256 == self.digest)
    }
}

struct Viewer {
    profile: Profile,
    path: Option<PathBuf>,
    restored: Option<Reading>,
    doc: Option<Box<Document>>,
    text: Child<TextView>,
    choice: usize,
    status: String,
    issue: Option<String>,
    serial: u64,
    pending: Option<Arc<AtomicBool>>,
}

impl Drop for Viewer {
    fn drop(&mut self) {
        self.cancel()
    }
}

impl Viewer {
    fn new(profile: Profile, path: Option<PathBuf>, restored: Option<Reading>, cx: &mut Cx<Self>) -> Self {
        let text = text_view(cx, |v| v.links(false).wrap(true).empty_text("Open a package to inspect its source and requested access."));
        let this = Self { profile, path: path.clone(), restored, doc: None, text, choice: 0, status: String::new(), issue: None, serial: 0, pending: None };
        if let Some(path) = path {
            cx.send(Msg::Inspect(path));
        }
        this
    }

    fn cancel(&mut self) {
        if let Some(flag) = self.pending.take() {
            flag.store(true, Ordering::Relaxed);
        }
        self.serial = self.serial.wrapping_add(1);
    }

    fn start(&mut self, status: &str) -> (u64, Arc<AtomicBool>) {
        self.cancel();
        let flag = Arc::new(AtomicBool::new(false));
        self.pending = Some(flag.clone());
        self.issue = None;
        self.status = status.to_owned();
        (self.serial, flag)
    }

    fn pick(&mut self, n: usize, cx: &mut Cx<Self>) {
        let Some((_, text)) = self.doc.as_ref().and_then(|d| d.sections.get(n)) else { return };
        self.choice = n;
        self.text.update(cx, |v, cx| v.set_text(text.clone(), None, cx));
    }

    fn choose(&mut self, copy: bool, cx: &mut Cx<Self>) {
        let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"));
        let (title, panel, source) = if copy {
            let Some(doc) = &self.doc else { return };
            ("Save Package Copy", FilePanel::save(home, format!("{}.otpack", doc.info.id)).message("Save the original package, including its source and assets."), Some(CopySource::new(doc)))
        } else {
            ("Open Package", FilePanel::open(home).message("Inspect an otalk app or layer without installing it."), None)
        };
        self.serial = self.serial.wrapping_add(1);
        let serial = self.serial;
        let to = cx.messenger();
        file_panel::show(title, panel, move |answer| {
            if let PanelResult::Chosen(path) = answer.result {
                to.send(Msg::Chosen(serial, path, source, answer.replacing));
            }
        });
    }
}

impl View for Viewer {
    type Message = Msg;

    fn message(&mut self, msg: Msg, cx: &mut Cx<Self>) {
        match msg {
            Msg::Choose(copy) if self.pending.is_none() => self.choose(copy, cx),
            Msg::Inspect(path) => {
                let (id, stop) = self.start("Reading package…");
                if self.doc.is_none() {
                    self.path = Some(path.clone());
                }
                cx.work(
                    move || if stop.load(Ordering::Relaxed) { Err("Opening canceled.".into()) } else { Document::read(path).map(Box::new).map_err(|e| e.to_string()) },
                    move |reply| Msg::Loaded(id, reply),
                );
            }
            Msg::Loaded(id, reply) if id == self.serial => {
                self.pending = None;
                self.status.clear();
                let restore = self.restored.take();
                match reply {
                    Ok(mut doc) => {
                        let saved = restore.filter(|r| r.digest.as_deref() == Some(&doc.info.sha256));
                        if let Some(results) = saved.as_ref().and_then(|r| r.results.clone()) {
                            doc.sections.push(("Results".into(), results));
                        }
                        let n = saved.as_ref().map_or(0, |r| r.choice.min(doc.sections.len() - 1));
                        self.path = Some(doc.path.clone());
                        self.doc = Some(doc);
                        self.status = "No changes applied.".into();
                        self.pick(n, cx);
                        if let Some(saved) = saved {
                            self.text.update(cx, |v, cx| v.restore_reading_position(saved.position, cx));
                        }
                    }
                    Err(s) => self.issue = Some(s),
                }
            }
            Msg::Pick(n) => {
                self.issue = None;
                self.pick(n, cx);
            }
            Msg::Chosen(serial, path, None, _) if serial == self.serial => self.message(Msg::Inspect(path), cx),
            Msg::Chosen(serial, path, Some(source), replace) if serial == self.serial && source.matches(self.doc.as_deref()) => {
                let (id, stop) = self.start("Saving copy…");
                cx.work(move || save(&source.path, &source.digest, &path, replace, &stop).map(|_| "Copy saved.".to_owned()).map_err(|e| e.to_string()), move |r| Msg::Finished(id, r));
            }
            Msg::Try if self.pending.is_none() => {
                let Some(doc) = &self.doc else { return };
                let source = doc.path.clone();
                let profile = self.profile.clone();
                let hash = doc.info.sha256.clone();
                let app = if doc.info.kind == "layer" { doc.info.dependencies.keys().next().cloned() } else { None };
                let (id, stop) = self.start("Checking the package…");
                cx.work(
                    move || {
                        let path = source.to_str().ok_or_else(|| "Choose a UTF-8 path.".to_owned())?;
                        if stop.load(Ordering::Relaxed) {
                            return Err("Check canceled.".to_owned());
                        }
                        let response = match app {
                            Some(app) => exchange::adopt_with_cancel(&profile, &app, path, &hash, stop),
                            None => exchange::trial_with_cancel(&profile, path, &hash, stop),
                        }
                        .map_err(|e| e.to_string())?;
                        let mut details = if let Some(draft) = response["draft"].as_str() {
                            format!("Feature checked. No changes applied.\n\nDraft    {draft}\nBase    {}\n", response["base"].as_str().unwrap_or_default())
                        } else {
                            format!("The checked copy is ready in a separate profile.\n\n{}\n", response["profile"].as_str().unwrap_or_default())
                        };
                        local_kinds(&mut details, &response["preflight"], response["draft"].is_string());
                        let checks = &response["checks"];
                        if let Some(rows) = checks["evidence"].as_array() {
                            details.push_str("\nChecks\n");
                            for row in rows {
                                let status = if row["status"] == "passed" { "Passed" } else { "Review" };
                                writeln!(details, "{status}    {}", row["name"].as_str().unwrap_or("Check")).unwrap();
                            }
                        }
                        if details.len() > 8192 {
                            details.truncate(details.floor_char_boundary(8188));
                            details.push('…');
                        }
                        Ok(details)
                    },
                    move |r| Msg::Finished(id, r),
                );
            }
            Msg::Finished(id, reply) if id == self.serial => {
                self.pending = None;
                self.status.clear();
                match reply {
                    Ok(s) if s.contains('\n') => {
                        if let Some(doc) = self.doc.as_mut() {
                            let n = doc.results_at;
                            doc.sections.truncate(n);
                            doc.sections.push(("Results".into(), s));
                            self.pick(n, cx);
                        }
                    }
                    Ok(s) => self.status = s,
                    Err(e) => self.issue = Some(e),
                }
            }
            Msg::Dismiss => self.issue = None,
            Msg::Cancel => {
                self.cancel();
                self.status = "Stopped waiting.".into();
            }
            _ => return,
        }
        cx.invalidate();
    }

    fn command(&mut self, name: &str, cx: &mut Cx<Self>) -> bool {
        match name {
            "open" => cx.send(Msg::Choose(false)),
            "save-as" if self.doc.is_some() => cx.send(Msg::Choose(true)),
            "try-package" if self.doc.is_some() => cx.send(Msg::Try),
            "dismiss" if self.issue.is_some() => cx.send(Msg::Dismiss),
            "cancel" if self.pending.is_some() => cx.send(Msg::Cancel),
            "close" => cx.request_close(),
            "quit" => olo_kit::close_all_and_quit(),
            _ => return false,
        }
        true
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let free = self.pending.is_none();
        let loaded = free && self.doc.is_some();
        let action = if self.doc.as_ref().is_some_and(|d| d.info.kind == "layer") { "Check Feature" } else { "Try Copy" };
        let bar = MenuBar::of(self, cx, move |_, _| {
            vec![
                Menu::new("File")
                    .app_items(None)
                    .item("Open Package…", "open")
                    .key("o")
                    .enabled(free)
                    .item("Save As…", "save-as")
                    .enabled(loaded)
                    .item(action, "try-package")
                    .enabled(loaded)
                    .close_quit(),
            ]
        });
        let items = self
            .doc
            .iter()
            .flat_map(|d| d.sections.iter().enumerate().map(move |(i, (name, _))| if i == d.results_at { SharedString::from(tr("Results")) } else { SharedString::from(name.clone()) }))
            .collect();
        let pick = MenuField::new("section", items, self.choice).name("Section").empty("No package").enabled(loaded).on_change(cx.msg_with(|n: &usize| Msg::Pick(*n)));
        let top = div().flex().items_center().gap(px(m::SPACING)).child(div().flex_1().min_w_0().child(pick)).child(Button::new("Open…").enabled(free).on_click(cx.msg_with(|_| Msg::Choose(false))));
        let mut footer = div().flex().items_center().gap(px(m::SPACING)).child(div().flex_1().min_w_0().child(StringView::new(olo_kit::words::of_text(&self.status)).dim(true).cut_words(true)));
        footer = if self.issue.is_some() {
            footer.child(Button::new("Dismiss").on_click(cx.msg_with(|_| Msg::Dismiss)))
        } else if free {
            footer.child(Button::new("Save As…").enabled(loaded).on_click(cx.msg_with(|_| Msg::Choose(true)))).child(Button::new(action).enabled(loaded).on_click(cx.msg_with(|_| Msg::Try)))
        } else {
            footer.child(Button::new("Cancel").on_click(cx.msg_with(|_| Msg::Cancel)))
        };
        let mut body = div().flex().flex_col().flex_1().min_h_0().gap(px(m::SPACING)).p(px(m::WINDOW_INSET)).child(top);
        if let Some(issue) = &self.issue {
            let end = issue.floor_char_boundary(if f32::from(cx.viewport_size().height) < 255. { 65 } else { 137 });
            body = body.child(alert_card_plain(Tone::Failure, olo_kit::words::of("Check the package"), issue[..end].to_owned())).child(div().flex_1());
        } else {
            body = body.child(div().flex_1().min_h_0().child(&self.text));
        }
        div().size_full().flex().flex_col().child(bar).child(body.child(footer))
    }

    fn save_state(&mut self, cx: &mut Cx<Self>) -> Option<String> {
        let doc = self.doc.as_deref();
        let saved = Reading {
            path: self.path.clone()?,
            choice: self.choice,
            results: doc.and_then(|d| d.sections.get(d.results_at)).map(|(_, text)| text.clone()),
            digest: doc.map(|d| d.info.sha256.clone()),
            position: self.text.read(cx).reading_position(),
        };
        serde_json::to_string(&saved).ok()
    }
}

#[cfg(test)]
#[path = "../../../tools/dev/test_language.rs"]
mod test_language;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_package_opens_with_its_actions_and_status_in_german() {
        test_language::in_language("de", || {
            use olo_kit::lint;
            let _lint = lint::Lint::new();
            let dir = tempfile::tempdir().unwrap();
            let profile = Profile::new(Some(&dir.path().join("profile"))).unwrap();
            let file = dir.path().join("notes.otpack");
            otalk_package::Package::create("notes", "Notes", "sample").unwrap().pack(&file).unwrap();
            let window = olo_kit::open_window(WindowOptions::new("otalk Packages", 620., 480.), move |cx| Viewer::new(profile, Some(file), None, cx));
            lint::until_drawn(&window, "the package inspection", |app, _| app.doc.is_some() || app.issue.is_some());
            let nodes = lint::nodes(&window);
            let report = lint::drawn(&window, |cx| cx.update_main_view(|app: &mut Viewer, cx| app.text.read(cx).text().to_owned()).unwrap());
            window.update(|app, cx| app.message(Msg::Finished(app.serial, Ok("Open\nSave".into())), cx));
            lint::settle(&window);
            let after = lint::nodes(&window);
            let saved = lint::drawn(&window, |cx| cx.update_main_view(|app: &mut Viewer, cx| app.save_state(cx)).unwrap().unwrap());
            window.close();
            let saved: Reading = serde_json::from_str(&saved).unwrap();
            assert_eq!(saved.results.as_deref(), Some("Open\nSave"));
            assert!(after.iter().any(|n| n.role == "ComboBox" && n.value.as_deref() == Some("Ergebnisse")), "{after:?}");
            assert!(report.contains("Angegebener Herausgeber    sample"));
            assert!(report.contains("Paketinhalt"));
            assert!(report.lines().any(|line| line.starts_with("app.otalk ") && line.ends_with(" Byte")));
            assert!(nodes.iter().any(|n| n.name.as_deref() == Some("Keine Änderungen angewendet.")));
            assert!(nodes.iter().any(|n| n.role == "Button" && n.enabled && n.name.as_deref() == Some("Kopie ausprobieren")));
        });
    }

    #[test]
    fn show_source_requests_and_save_only_the_reviewed_copy() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let mut app = otalk_package::Package::create("notes", "Notes", "sample")?;
        let text = std::str::from_utf8(&app.files["app.otalk"])?.replace("state count = 0", "needs notices because \"Tell me the count.\"\n    state count = 0");
        app.files.insert("app.otalk".into(), text.into_bytes());
        let source = folder.path().join("one.otpack");
        let second = folder.path().join("two.otpack");
        let target = folder.path().join("copy.otpack");
        app.pack(&source)?;
        let doc = Document::read(source.clone())?;
        assert!(doc.info.access.is_empty());
        assert!(doc.sections[0].1.contains("needs notices"));
        let digest = &doc.info.sha256;
        assert!(save(&source, digest, &target, None, &AtomicBool::new(true)).is_err());
        assert!(!target.try_exists()?);
        let stop = AtomicBool::new(false);
        save(&source, digest, &target, None, &stop)?;
        let copy = std::fs::read(&target)?;
        assert_eq!(copy, std::fs::read(&source)?);
        app.manifest.version += 1;
        app.pack(&second)?;
        let panel = CopySource::new(&doc);
        assert!(panel.matches(Some(&doc)));
        let mut other = Document::read(second.clone())?;
        assert!(!panel.matches(Some(&other)));
        other.path.clone_from(&source);
        assert!(!panel.matches(Some(&other)));
        assert!(!panel.matches(None));
        assert!(save(&second, digest, &target, None, &stop).is_err());
        assert_eq!(copy, std::fs::read(target)?);
        Ok(())
    }
}

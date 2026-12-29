//! Print the exact preview, including uninstalled faces, variations and
//! alternates. A page holds whole lines of type. Only the captions use
//! the printer's document font lookup.

use std::{
    io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use olo_kit::{
    ClipboardItem, Cx, clipboard,
    file_panel::{self, FilePanel, PanelResult, Verdict},
    files::{
        Identity,
        entry::{Entry, Refused, System},
    },
    tr,
};
use olo_print::{
    Item, Page, Paper, ipp,
    panel::{self, Choice},
};

use crate::{
    Event, Message, Workspace, begin,
    preview::{Mode, Request},
    studio::Draft,
    text::Raster,
};

pub const MIME: &str = "application/x-olo-font-specimen+json";
const RESOLUTION: f32 = 3.;
const MARGIN: f32 = 36.;
const BLACK: [u8; 4] = [0, 0, 0, 255];

fn interrupted(stop: &AtomicBool) -> io::Result<()> {
    if stop.load(Ordering::Relaxed) { Err(io::ErrorKind::Interrupted.into()) } else { Ok(()) }
}

fn png(image: Raster) -> io::Result<Vec<u8>> {
    let mut data = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut data, image.width, image.height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        let mut writer = encoder.write_header().map_err(io::Error::other)?;
        writer.write_image_data(&image.rgba).map_err(io::Error::other)?;
        writer.finish().map_err(io::Error::other)?;
    }
    Ok(data)
}

fn caption(label: String, y: f32, size: f32) -> Item {
    Item::Text { x: MARGIN, y, text: label, size, font: Default::default(), color: [50, 50, 50], width: 0., underline: false, strike: false }
}

pub fn pages(mut request: Request, paper: Paper, stop: &AtomicBool, mut progress: impl FnMut(usize, usize)) -> io::Result<Vec<Page>> {
    request.scale = RESOLUTION;
    request.ink = BLACK;
    request.inks = [BLACK; 4];
    if matches!(request.mode, Mode::Glyphs | Mode::Info) {
        request.mode = Mode::Specimen;
    }
    let sheet = request.render(None, stop)?;
    let available = paper.width - 2. * MARGIN;
    let title = format!("{} {} · {}", request.font.family, request.font.style, request.draft.weight);
    let page = || Page {
        width: paper.width,
        height: paper.height,
        items: vec![caption(title.clone(), MARGIN, 11.), Item::Line { from: (MARGIN, MARGIN + 10.), to: (paper.width - MARGIN, MARGIN + 10.), width: 0.5, color: [130, 130, 130] }],
    };
    let mut current = page();
    let mut result = Vec::new();
    let mut y = MARGIN + 26.;
    let mut total = 0;
    for (i, line) in sheet.lines.iter().enumerate() {
        interrupted(stop)?;
        let layout = line.layout(available - 4.);
        if layout.pitch > paper.height - 2. * MARGIN - 50. || layout.width > available + 64. {
            return Err(io::Error::other(tr!("Choose a larger sheet or a smaller type size.")));
        }
        let mut top = 0.;
        while top < layout.height {
            interrupted(stop)?;
            let label = sheet.labels.get(i);
            let space = if label.is_some() { 20. } else { 0. };
            if y + space + layout.pitch > paper.height - MARGIN {
                result.push(current);
                current = page();
                y = MARGIN + 26.;
            }
            if let Some(label) = label {
                current.items.push(caption(label.clone(), y + 10., 10.));
                y += space;
            }
            let rows = ((paper.height - MARGIN - y) / layout.pitch).floor().max(1.);
            let height = (rows * layout.pitch).min(layout.height - top);
            let image = layout.strip(line, top, height, RESOLUTION)?;
            total += u64::from(image.width) * u64::from(image.height);
            if total > 120_000_000 {
                return Err(io::Error::other(tr!("Shorten the specimen or reduce the type size.")));
            }
            let width = (image.width as f32 / RESOLUTION).min(available);
            let data = Arc::new(png(image)?);
            current.items.push(Item::Image { x: MARGIN, y, w: width, h: height, data });
            top += height;
            y += height + 10.;
        }
        progress(i + 1, sheet.lines.len());
    }
    result.push(current);
    Ok(result)
}

pub fn save(path: &Path, expected: Option<Identity>, bytes: &[u8], stop: &AtomicBool) -> io::Result<()> {
    if !path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("pdf")) || path.is_symlink() {
        return Err(io::Error::other(tr!("Choose a PDF file.")));
    }
    let entry = if expected.is_some() {
        let entry = Entry::open(path)?.ok_or(io::ErrorKind::NotFound)?;
        if !entry.writable() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        entry
    } else {
        Entry::leaf(path.parent().ok_or(io::ErrorKind::InvalidInput)?, path.file_name().ok_or(io::ErrorKind::InvalidInput)?)?
    };
    interrupted(stop)?;
    let mut draft = entry.draft(0o600)?;
    for block in bytes.chunks(1 << 20) {
        interrupted(stop)?;
        draft.write(block)?;
    }
    draft.seal(None)?;
    interrupted(stop)?;
    match expected {
        Some(asked) => entry.replace(draft, &asked, &System),
        None => entry.put_new(draft, &System),
    }
    .map_err(|e| match e {
        Refused::Failed { error, .. } => error,
        Refused::Unfinished { displaced, .. } => io::Error::other(tr!("The file changed. Check “{}” before exporting again.", entry.folder().join(displaced).display())),
        _ => io::Error::other(tr!("The file changed on disk. Choose another name to keep both versions.")),
    })?;
    Ok(())
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

// Draw can keep the label editable. Older Font Book versions still see
// the single-sample draft at the top level, including its numeric weight.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct Specimen<'a> {
    version: u8,
    text: &'a str,
    family: &'a str,
    style: &'a str,
    point_size: u16,
    italic: bool,
    mono: bool,
    color: [u8; 4],
    #[serde(flatten)]
    draft: Draft,
}

pub fn copy(mut request: Request, stop: &AtomicBool) -> io::Result<ClipboardItem> {
    request.draft.size = request.draft.size_for(request.mode);
    if request.mode == Mode::Pair
        && request.draft.role == 1
        && let Some((font, pin)) = request.others.first()
    {
        request.font = font.clone();
        request.draft.weight = pin.weight;
        request.draft.options = pin.options.clone();
    }
    if request.mode == Mode::Interface && request.draft.role == 0 && request.draft.samples[0].is_empty() {
        request.draft.samples[0] = request.font.family.clone();
    }
    request.mode = Mode::Specimen;
    request.scale = 1.;
    request.ink = BLACK;
    let sheet = request.render(None, stop)?;
    let line = sheet.lines.first().ok_or(io::ErrorKind::InvalidData)?;
    let layout = line.layout(1200.);
    let bytes = png(layout.strip(line, 0., layout.height, 1.)?)?;
    let family: String = request.font.family.chars().filter(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_')).collect();
    let axis = |tag: &str| request.font.axes.iter().find(|a| a.tag == tag).map(|a| request.draft.options.axes.get(tag).copied().unwrap_or(a.default));
    let italic = axis("ital").map_or(request.font.sloped, |v| v >= 0.5) || axis("slnt").is_some_and(|v| v != 0.);
    let slope = if italic { "italic" } else { "normal" };
    let ligatures = if request.draft.options.ligatures { "common-ligatures" } else { "no-common-ligatures" };
    let html = format!(
        "<span style=\"font-family:'{}';font-size:{}pt;font-weight:{};font-style:{slope};font-variant-ligatures:{ligatures}\">{}</span>",
        family,
        line.size,
        request.draft.weight,
        escape(&line.text)
    );
    // A copy includes only this specimen. Other samples and pinned faces
    // can contain private text the user hasn't chosen to share.
    let mut selected = Draft { size: request.draft.size, weight: request.draft.weight, options: request.draft.options, ..Default::default() };
    selected.samples[0] = line.text.clone();
    let draft = serde_json::to_vec(&Specimen {
        version: 1,
        text: &line.text,
        family: &request.font.family,
        style: &request.font.style,
        point_size: line.size.round() as u16,
        italic,
        mono: request.font.mono,
        color: request.ink,
        draft: selected,
    })?;
    Ok(ClipboardItem::new_string(line.text.clone()).and_data("text/html", html.into_bytes()).and_data("image/png", bytes).and_data(MIME, draft))
}

pub enum Output {
    Chosen(Request, Option<Choice>),
    Name(Request, Choice, Box<FilePanel>),
    File(Request, Choice, PanelResult, Option<Identity>),
    Copied(u64, io::Result<ClipboardItem>),
    Pasted(u64, Mode, usize, Option<Draft>),
    Done(io::Result<&'static str>),
}

fn done(event: Output) -> Message {
    Message(Event::Proof(Box::new(event)))
}

impl Workspace {
    pub(super) fn proof(&mut self, command: &str, cx: &mut Cx<Self>) {
        if self.busy() || (self.outdated_preview() && command != "paste-specimen") {
            return;
        }
        let me = cx.messenger();
        if command == "paste-specimen" {
            let revision = self.studio.revision;
            let (mode, role) = (self.mode, self.studio.draft.role);
            self.picking = true;
            clipboard::paste_bounded_first(
                |available| if available.iter().any(|t| t == MIME) { vec![(MIME, 64 << 10)] } else { Vec::new() },
                |_, transfer| Draft::decode(&serde_json::from_slice(&transfer.ok()?).ok()?),
                move |draft| {
                    me.send(done(Output::Pasted(revision, mode, role, draft)));
                },
            );
            return;
        }
        self.preview(cx);
        let Some(request) = self.request.clone() else {
            return;
        };
        match command {
            "print" => {
                self.picking = true;
                panel::kit::show(panel::kit::window_options(tr!("Print Specimen")), None, move |choice| {
                    me.send(done(Output::Chosen(request, choice)));
                });
            }
            "export-pdf" => {
                self.picking = true;
                let choice = Choice { printer: None, paper: olo_print::local_paper(), copies: 1, pages: None };
                self.output(Output::Chosen(request, Some(choice)), cx);
            }
            "copy-specimen" => {
                let stop = begin(&mut self.proofing);
                let copies = clipboard::copies();
                cx.work(move || copy(request, &stop), move |result| done(Output::Copied(copies, result)));
            }
            _ => return,
        }
        cx.invalidate();
    }

    pub(super) fn output(&mut self, event: Output, cx: &mut Cx<Self>) {
        let me = cx.messenger();
        match event {
            Output::Chosen(request, Some(choice)) if choice.printer.is_none() => {
                cx.work(
                    move || {
                        let dir = olo_xdg::user_dir("DOCUMENTS").or_else(olo_xdg::home_dir).unwrap_or_else(|| PathBuf::from("/"));
                        let panel = FilePanel::save(dir, "Specimen.pdf").types(&["pdf"]).check(|path, _| {
                            if path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("pdf")) && !path.is_symlink() { Verdict::Go } else { Verdict::Refuse(tr!("Choose a PDF file.").into()) }
                        });
                        Box::new(panel)
                    },
                    move |panel| done(Output::Name(request, choice, panel)),
                );
            }
            Output::Name(request, choice, panel) => {
                if file_panel::show_here(cx, "Export PDF", *panel, move |answer| {
                    me.send(done(Output::File(request, choice, answer.result, answer.replacing)));
                })
                .is_none()
                {
                    self.picking = false;
                    self.problem(cx, tr!("Font Book couldn’t open a file panel."));
                }
            }
            Output::Chosen(request, Some(choice)) => self.print_proof(request, choice, None, cx),
            Output::File(request, choice, PanelResult::Chosen(path), expected) => self.print_proof(request, choice, Some((path, expected)), cx),
            Output::Chosen(_, None) | Output::File(..) => self.picking = false,
            Output::Pasted(revision, mode, role, draft) => {
                self.picking = false;
                if let Some(mut draft) = draft
                    && revision == self.studio.revision
                    && self.mode == mode
                    && self.studio.draft.role == role
                {
                    let font = self.selected.as_ref();
                    draft.options.axes.retain(|tag, value| font.is_some_and(|f| f.axes.iter().any(|a| a.tag == *tag && (a.min..=a.max).contains(value))));
                    self.studio.edit("Paste Specimen", None, |d| {
                        d.samples[role] = std::mem::take(&mut draft.samples[draft.role]);
                        d.set_size(mode, draft.size);
                        d.options = draft.options;
                        if font.is_some_and(|f| f.supports_weight(draft.weight)) {
                            d.weight = draft.weight;
                        }
                    });
                    self.sync_sample(cx);
                }
            }
            Output::Copied(copies, Ok(item)) => {
                if copies != clipboard::copies() || self.proofing.as_ref().is_some_and(|s| s.load(Ordering::Relaxed)) {
                    self.proofing = None;
                    return;
                }
                clipboard::write_then(item, move |accepted| {
                    let result = if accepted { Ok("Copied specimen") } else { Err(io::Error::other(tr!("Font Book couldn’t copy the specimen."))) };
                    me.send(done(Output::Done(result)));
                });
            }
            Output::Copied(_, Err(e)) => self.output(Output::Done(Err(e)), cx),
            Output::Done(result) => {
                self.proofing = None;
                self.progress = None;
                match result {
                    Ok(what) => self.notice = Some(olo_kit::words::tr(what).into()),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => self.notice = Some(tr!("Stopped").into()),
                    Err(e) => self.problem(cx, e.to_string()),
                }
            }
        }
        cx.invalidate();
    }

    fn print_proof(&mut self, request: Request, choice: Choice, file: Option<(PathBuf, Option<Identity>)>, cx: &mut Cx<Self>) {
        self.picking = false;
        let stop = begin(&mut self.proofing);
        let me = cx.messenger();
        cx.work(
            move || {
                let title = format!("{} {}", request.font.family, request.font.style);
                let pages = pages(request, choice.paper, &stop, |done, total| {
                    me.send(Message(Event::Progress(stop.clone(), done, total)));
                })?;
                let range = choice.pages.unwrap_or((1, pages.len() as u32));
                if range.0 == 0 || range.1 < range.0 || range.0 > pages.len() as u32 {
                    return Err(io::Error::other(tr!("The page range is outside the specimen.")));
                }
                let selected = &pages[range.0 as usize - 1..(range.1 as usize).min(pages.len())];
                interrupted(&stop)?;
                let pdf = olo_print::pdf(selected, &title).map_err(io::Error::other)?;
                interrupted(&stop)?;
                if let Some((path, expected)) = file {
                    save(&path, expected, &pdf, &stop)?;
                    Ok("Saved PDF")
                } else {
                    let printer = choice.printer.ok_or(io::ErrorKind::InvalidInput)?;
                    let job = ipp::Job { name: title, copies: choice.copies, media: Some(choice.paper.pwg.into()), pages: None, two_sided: false };
                    ipp::print(&printer, &pdf, &job).map_err(io::Error::other)?;
                    Ok("Sent to printer")
                }
            },
            |result| done(Output::Done(result)),
        );
        cx.invalidate();
    }
}

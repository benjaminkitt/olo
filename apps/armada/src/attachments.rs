//! Files a person sends with what they write: one control with two users, the message bar
//! (`message_row.rs`: Ben, 2026-12-08, "make sure i can attach files with an attach
//! button on it and by drag and drop") and a pin's `attach` block (ARMADA-HOST-3 C: "if
//! an agent wants something from me, like a screenshot, it can add a button for me to
//! attach that"; `pin_attach.rs`).
//!
//! Each user keeps an [`Attachments`] of its own (the bar one for each agent's draft, put
//! by and back with its text; a pin's block one for that pin and its owner), draws its
//! Attach… ([`attach_button_of`]) and what is attached ([`attached_row`]) where it has room
//! for them, and takes what is attached when the person sends or presses. Each file is
//! kept with its name and its size when attached (read once, not as the row is drawn), or
//! a pasted picture's bytes, held here and never written on this computer: nothing leaves
//! it before the person sends. Messages from either user are [`AttachMsg`], each saying
//! whose ([`AttachFor`]).
//!
//! The bar's: Attach… chooses files (the kit's file panel, many at once), each shown as
//! Mail's composer shows one (its name and size, a way to take it off). Sent, each is put
//! in the agent's own folder first, by the road a paste takes, its progress on the bar;
//! then the message names them, by name alone, and the daemon adds its line saying where
//! each is. One that can't be put sends nothing, and says which and why; one the daemon
//! then refuses is taken away again. A host whose daemon doesn't take a message's files
//! (`DaemonStatus::message_files`) has Attach… off, saying so: files never go another way.
//! A drop ([`AttachMsg::Dropped`]) or a paste of files or a picture ([`AttachMsg::Paste`])
//! attaches to the draft in the bar as to a pin's block. Files dropped anywhere on the bar
//! are attached (Ben, 2026-12-10: "i tried to drag and drop an image to attach in the
//! message bar and it didn't attach (but worked when i used the button)": nothing on the
//! bar took a drop until then), a picture dragged out of a web page as a file
//! (`olo_kit::dropped`); while they are dragged over it, it outlines itself, and what it
//! won't take (text, a folder, files for nobody or a program) it says why in its line. The
//! bar's Paste of a picture, while its field has the keyboard, is ARMADA-HOST-2 B's.

use std::path::PathBuf;
use std::sync::Arc;

use olo_kit::widgets::{Glyph, GlyphButton};
use olo_kit::{ClickEvent, WindowCx};

use super::*;
use crate::message_row::MessageFrom;
use crate::pins::PinOf;
use crate::transfers::{Clipboard, Source};

/// Whose files: the bar of a tab, or a pin's `attach` block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AttachFor {
    Bar(MessageFrom),
    Pin(PinSlot),
}

/// A pin's `attach` block: its pin (one made again by its name is another), and the block's
/// id.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PinSlot {
    pub of: PinOf,
    pub block: String,
    /// Another agent can take this handle while the file panel is open.
    pub agent_id: String,
}

/// A file attached: its name, its size when it was attached (or why it has none), and
/// where its bytes are. Sent, it is read as it is then.
#[derive(Clone, Debug)]
pub struct Attached {
    pub name: String,
    pub size: Result<u64, Unsized>,
    bytes: Bytes,
}

/// Why an attached file has no size: a folder; neither a file nor a folder (a pipe, a
/// device, a socket: its size 0, and nothing to send); or nothing readable at its path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unsized {
    Folder,
    NotAFile,
    Unreadable,
}

/// Where an attached file's bytes are: a file of this computer's, or a pasted picture's,
/// held.
#[derive(Clone)]
enum Bytes {
    Path(PathBuf),
    Picture(Arc<[u8]>),
}

impl std::fmt::Debug for Bytes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Bytes::Path(path) => write!(f, "{}", path.display()),
            Bytes::Picture(bytes) => write!(f, "a picture of {} bytes", bytes.len()),
        }
    }
}

impl Attached {
    /// File `path` of this computer's, its size read now.
    pub fn file(path: PathBuf) -> Attached {
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let size = match std::fs::metadata(&path) {
            Ok(meta) if meta.is_dir() => Err(Unsized::Folder),
            Ok(meta) if !meta.is_file() => Err(Unsized::NotAFile),
            Ok(meta) => Ok(meta.len()),
            Err(_) => Err(Unsized::Unreadable),
        };
        Attached { name, size, bytes: Bytes::Path(path) }
    }

    /// A picture pasted, of kind `mime`: its bytes held, named as a paste's are
    /// ("pasted-2026-12-09-061503.png").
    pub fn picture(mime: &str, bytes: Vec<u8>) -> Attached {
        let bytes: Arc<[u8]> = bytes.into();
        Attached { name: crate::transfers::picture_name(mime), size: Ok(bytes.len() as u64), bytes: Bytes::Picture(bytes) }
    }

    /// Its size as the row says it.
    pub fn size_said(&self) -> String {
        match self.size {
            Ok(size) => olo_kit_base::files::format_size(size),
            Err(Unsized::Folder) => olo_kit::words::tr("a folder").to_owned(),
            Err(Unsized::NotAFile) => olo_kit::words::tr("not a file").to_owned(),
            Err(Unsized::Unreadable) => olo_kit::words::tr("can’t be read").to_owned(),
        }
    }

    /// What is put on the host for it.
    pub(crate) fn into_source(self) -> Source {
        match self.bytes {
            Bytes::Path(path) => Source::Path(path),
            Bytes::Picture(bytes) => Source::Bytes { name: self.name, bytes },
        }
    }

    /// The same file of this computer's as `other` (a picture is itself alone).
    fn same(&self, other: &Attached) -> bool {
        matches!((&self.bytes, &other.bytes), (Bytes::Path(a), Bytes::Path(b)) if a == b)
    }
}

/// What is attached and not yet sent.
#[derive(Clone, Debug, Default)]
pub struct Attachments {
    files: Vec<Attached>,
}

/// What the person did with what is attached.
#[derive(Clone, Debug)]
pub enum AttachMsg {
    /// Attach… pressed: the file panel.
    Choose(AttachFor),
    /// Files chosen, for what the control was for when Attach… was pressed: the draft the
    /// bar held (its key), the owner a pin had (its handle).
    Chosen(AttachFor, String, Vec<PathBuf>),
    /// Files dropped on the control.
    Dropped(AttachFor, Vec<PathBuf>),
    /// Paste, while the keyboard is in the control: the clipboard read.
    Paste(AttachFor),
    /// What the clipboard held, for what the control was for when Paste was chosen (as
    /// [`AttachMsg::Chosen`]).
    Pasted(AttachFor, String, Clipboard),
    /// The keyboard came into the control (true), or left it.
    Keyboard(AttachFor, bool),
    /// One taken off.
    Remove(AttachFor, usize),
    /// How far putting a message's files on the host is.
    Progress(AttachFor, crate::transfers::Progress),
}

impl Attachments {
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    pub fn files(&self) -> &[Attached] {
        &self.files
    }

    /// `files` added after what is attached, each once, while fewer than `most` are: how
    /// many of them weren't, for want of room.
    pub fn add(&mut self, files: Vec<Attached>, most: usize) -> usize {
        let mut left = 0;
        for file in files {
            if self.files.iter().any(|there| there.same(&file)) {
                continue;
            }
            if self.files.len() >= most {
                left += 1;
                continue;
            }
            self.files.push(file);
        }
        left
    }

    /// The `i`th taken off.
    pub fn remove(&mut self, i: usize) {
        if i < self.files.len() {
            self.files.remove(i);
        }
    }

    /// All of it, taken: as it is sent, or put by with a draft.
    pub fn take(&mut self) -> Attachments {
        std::mem::take(self)
    }

    /// What was taken to be sent and wasn't, back, before what was attached since: what
    /// a person attached is lost no more than what they wrote (each user's rule: the bar's
    /// `give_back`, and a pin's block when it sends).
    pub fn give_back(&mut self, earlier: Attachments) {
        let since = std::mem::replace(&mut self.files, earlier.files);
        self.files.extend(since);
    }
}

/// Either user's Attach… (`id`, where its window has more than one): `enabled`, its tip,
/// pressed by `on_click`; and its width.
pub(crate) fn attach_button_of(id: Option<String>, enabled: bool, tip: String, on_click: impl Fn(&ClickEvent, &mut WindowCx) + 'static) -> (Element, f32) {
    let label = "Attach…";
    let width = olo_kit::widgets::button_width(label, false);
    let mut button = Button::new(label).enabled(enabled).tip(tip).on_click(on_click);
    if let Some(id) = id {
        button = button.id(id);
    }
    (button.into_element(), width)
}

/// What is attached, `width` across: each file its name (cut in its stem, its kind whole,
/// and whole in its tip), its size and a way to take it off (`remove` of its place, its
/// button's id `ids` and the place), side by side while they fit.
pub(crate) fn attached_row<F: Fn(&ClickEvent, &mut WindowCx) + 'static>(files: &[Attached], width: f32, ids: &str, remove: impl Fn(usize) -> F) -> Element {
    row_of_files(files, width, ids, &[], remove)
}

#[derive(Default)]
struct RemoveButtons(Vec<olo_kit::FocusHandle>);

fn row_of_files<F: Fn(&ClickEvent, &mut WindowCx) + 'static>(files: &[Attached], width: f32, ids: &str, focus: &[olo_kit::FocusHandle], remove: impl Fn(usize) -> F) -> Element {
    // (A name and its size as one phrase; its ✕ a control's room from them; one file and the
    // next further apart than that, so each ✕ is plainly its own file's.)
    const BESIDE: f32 = 4.0;
    let measure = |text: &str| f32::from(style::text_width(SharedString::from(text.to_owned()), style::SMALL_SIZE, style::ui_font(FontWeight::NORMAL))).ceil();
    let mut row = div().w_full().flex().flex_row().flex_wrap().gap_x(px(m::SPACING)).gap_y(px(m::TIGHT)).items_center();
    for (i, file) in files.iter().enumerate() {
        let size = format!("({})", file.size_said());
        // (The name in the room its size and button leave, its box as wide as it is drawn:
        // its size right after it, cut or whole.)
        let room = (width - measure(&size) - olo_kit::widgets::GLYPH_BUTTON.0 - BESIDE - m::TIGHT).max(m::LABEL_ROW);
        let (_, name_w) = style::fit_name_width(&file.name, style::SMALL_SIZE, style::ui_font(FontWeight::NORMAL), room);
        let named = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(BESIDE))
            .child(div().w(px(name_w)).flex_shrink_0().child(StringView::new(file.name.clone()).small(true).name(true).height(m::LABEL_ROW)))
            .child(StringView::new(size).small(true).dim(true).height(m::LABEL_ROW));
        let mut button = GlyphButton::new(olo_kit::tr!("Remove {}", file.name), Glyph::Close).id(format!("{ids}-{i}")).on_click(remove(i));
        if let Some(handle) = focus.get(i) {
            button = button.track_focus(handle);
        }
        row = row.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(m::TIGHT))
                .child(named)
                .child(button),
        );
    }
    row.into_element()
}

/// How far putting files in an agent's folder is, in a line (the bar's, and a pin's block's
/// as its press goes).
pub(crate) fn progress_line(p: &crate::transfers::Progress) -> Element {
    let said = if p.count > 1 { olo_kit::tr!("Putting {} of {} in the agent’s folder: {}…", p.index, p.count, p.name) } else { olo_kit::tr!("Putting {} in the agent’s folder…", p.name) };
    StringView::new(said).small(true).dim(true).cut(true).height(m::LABEL_ROW).into_element()
}

impl ArmadaApp {
    /// The bar's Attach button, and its width (taken from what is beside it): off where
    /// the bar takes no files, its tip saying why ([`ArmadaApp::bar_refuses_files`]).
    pub(crate) fn attach_button(&mut self, of: AttachFor, cx: &mut Cx<Self>) -> Option<(Element, f32)> {
        let AttachFor::Bar(from) = of else { return None };
        let refused = self.bar_refuses_files(from);
        let enabled = refused.is_none();
        let tip = refused.unwrap_or_else(|| olo_kit::tr!("Files to send with your message: each is put in the agent’s own folder, and the message tells it where.").to_owned());
        Some(attach_button_of(None, enabled, tip, cx.msg(Msg::Attach(AttachMsg::Choose(AttachFor::Bar(from))))))
    }

    /// What is attached to the bar's draft, as a row `width` wide above what it goes with
    /// (or how far their putting on the host is, as the message goes): None while nothing
    /// is.
    pub(crate) fn attachments_row(&mut self, of: AttachFor, width: f32, cx: &mut Cx<Self>) -> Option<Element> {
        let AttachFor::Bar(from) = of else { return None };
        if let Some(p) = self.message_upload_progress(from) {
            return Some(progress_line(&p));
        }
        let attached = self.message_attached(from);
        if attached.is_empty() {
            return None;
        }
        let remove = cx.view_ref();
        let handles = &mut cx.window_state::<RemoveButtons>().0;
        handles.resize_with(attached.files().len(), olo_kit::FocusHandle::new);
        let row = row_of_files(attached.files(), width, "attached", handles, |i| {
            let view = remove;
            move |_, cx| view.send(cx, Msg::Attach(AttachMsg::Remove(AttachFor::Bar(from), i)))
        });
        let field = self.message_row(from).field.downgrade();
        Some(row.on_key_down(move |e, cx| {
            if e.keystroke.key == "escape" && !e.keystroke.modifiers.modified() {
                field.focus(cx);
                cx.stop_propagation();
            }
        }))
    }

    pub(super) fn removable_files(&self) -> bool {
        self.visible_bar().is_some_and(|from| !self.message_uploading(from) && !self.message_attached(from).is_empty())
    }

    pub(super) fn focus_remove(&self, cx: &mut Cx<Self>) {
        if self.removable_files()
            && let Some(first) = cx.window_state::<RemoveButtons>().0.first().cloned()
        {
            first.focus(cx);
        }
    }

    pub(crate) fn attach_message(&mut self, msg: AttachMsg, cx: &mut Cx<Self>) {
        let from = match &msg {
            AttachMsg::Choose(AttachFor::Bar(from))
            | AttachMsg::Chosen(AttachFor::Bar(from), ..)
            | AttachMsg::Dropped(AttachFor::Bar(from), _)
            | AttachMsg::Paste(AttachFor::Bar(from))
            | AttachMsg::Pasted(AttachFor::Bar(from), ..)
            | AttachMsg::Keyboard(AttachFor::Bar(from), _)
            | AttachMsg::Remove(AttachFor::Bar(from), _)
            | AttachMsg::Progress(AttachFor::Bar(from), _) => *from,
            // (A pin's block's: `pin_attach.rs`.)
            _ => return self.pin_attach_message(msg, cx),
        };
        match msg {
            AttachMsg::Choose(of) => {
                let Some((key, _)) = self.draft_owner_of(from) else { return };
                self.coming(from, &key);
                cx.invalidate();
                let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
                let to = cx.messenger();
                olo_kit::file_panel::show("Attach Files", olo_kit::file_panel::FilePanel::open(home).multiple(), move |answer| {
                    let chosen = match answer.result {
                        olo_kit::file_panel::PanelResult::Chosen(path) => vec![path],
                        olo_kit::file_panel::PanelResult::Several(paths) => paths,
                        olo_kit::file_panel::PanelResult::Cancelled => Vec::new(),
                    };
                    to.send(Msg::Attach(AttachMsg::Chosen(of, key, chosen)));
                });
            }
            // (To the draft it was chosen for: kept with it where another is in the bar.)
            AttachMsg::Chosen(_, key, paths) => self.files_came(from, &key, paths.into_iter().map(Attached::file).collect(), cx),
            // (Anywhere on the bar. What it takes none of now, or can't be sent, isn't
            // attached, and its line says why: a folder, as a pin's block says it.)
            AttachMsg::Dropped(_, paths) => {
                cx.invalidate();
                if let Some(why) = self.bar_refuses_files(from) {
                    self.bar_dropped(from, Some(why));
                    return;
                }
                let Some((key, _)) = self.draft_owner_of(from) else { return };
                let (files, unsent): (Vec<Attached>, Vec<Attached>) = paths.into_iter().map(Attached::file).partition(|file| file.size.is_ok());
                self.message_attach(from, &key, files);
                let why = unsent.first().map(|file| match file.size {
                    Err(Unsized::Folder) => olo_kit::tr!("“{}” is a folder: attach the files in it.", file.name),
                    Err(Unsized::NotAFile) => olo_kit::tr!("“{}” isn’t a file: it wasn’t attached.", file.name),
                    _ => olo_kit::tr!("“{}” can’t be read: it wasn’t attached.", file.name),
                });
                self.bar_dropped(from, why);
            }
            AttachMsg::Paste(of) => {
                let Some((key, _)) = self.draft_owner_of(from) else { return };
                self.coming(from, &key);
                cx.invalidate();
                let to = cx.messenger();
                crate::transfers::read_files_or_picture(move |held| {
                    to.send(Msg::Attach(AttachMsg::Pasted(of, key, held)));
                });
            }
            AttachMsg::Pasted(_, key, held) => {
                let files = match held {
                    Clipboard::Files(paths) => paths.into_iter().map(Attached::file).collect(),
                    Clipboard::Picture { mime, bytes } => vec![Attached::picture(&mime, bytes)],
                    Clipboard::Text(_) | Clipboard::TextTooLarge | Clipboard::Nothing => Vec::new(),
                };
                self.files_came(from, &key, files, cx);
            }
            // (The bar's field has the keyboard's paste of its own.)
            AttachMsg::Keyboard(..) => {}
            AttachMsg::Remove(_, i) => {
                let button = cx.window_state::<RemoveButtons>().0.get(i).cloned();
                self.message_detach(from, i);
                if button.is_some_and(|b| b.is_focused(cx)) {
                    let left = self.message_attached(from).files().len();
                    if left == 0 {
                        self.message_row(from).field.focus(cx);
                    } else {
                        cx.window_state::<RemoveButtons>().0[i.min(left - 1)].clone().focus(cx);
                    }
                }
                cx.invalidate();
            }
            AttachMsg::Progress(_, progress) => {
                self.message_upload_told(from, progress);
                cx.invalidate();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn three_short_attachment_names_fit_at_fractional_scales() {
        let language = crate::projects::test_host::alone_in_each(&["de"], "attachments::tests::three_short_attachment_names_fit_at_fractional_scales");
        struct Files([Attached; 3]);
        impl View for Files {
            type Message = ();

            fn body(&mut self, _: &mut Cx<Self>) -> Element {
                let mut column = div().size_full().flex().flex_col().gap(px(m::TIGHT));
                for left in 0..4 {
                    let row = attached_row(&self.0, 636., &format!("files-{left}"), |_| |_, _| {});
                    column = column.child(div().pl(px(left as f32)).child(row));
                }
                column.into_element()
            }
        }
        let _lint = olo_kit::lint::Lint::new();
        let names = ["readme.txt", "cover.png", "release.pdf"];
        let sizes = [1, 1536, 4];
        let dir = crate::test_dir::TestDir::new("attached-files");
        let files = std::array::from_fn(|i| {
            let name = names[i];
            let path = dir.join(name);
            std::fs::File::create(&path).unwrap().set_len(sizes[i]).unwrap();
            Attached::file(path)
        });
        let window = open_window(WindowOptions::new("Attachments", 640., 196.), move |_| Files(files));
        let amounts = sizes.map(|size| format!("({})", olo_kit_base::files::format_size(size)));
        if language.as_deref() == Some("de") {
            assert_eq!(amounts, ["(1 Byte)", "(1,5 KB)", "(4 Byte)"]);
        }
        let mut missing = Vec::new();
        for scale in [1., 1.25, 1.5, 1.75, 2.] {
            window.with(move |cx| cx.set_headless_scale(scale));
            olo_kit::lint::until_drawn(&window, "attachment scale", move |_, cx| cx.scale_factor() == scale);
            let lines = olo_kit::lint::drawn(&window, olo_kit::review::drawn_lines);
            if names.into_iter().chain(amounts.iter().map(String::as_str)).any(|text| lines.iter().filter(|(line, ..)| line == text).count() != 4) {
                missing.push((scale, lines));
            }
        }
        window.close();
        assert!(missing.is_empty(), "{missing:?}");
    }
}

//! A styled document saved in the format the Save panel chose, by the
//! road its answer gives (part 8 of the file-attributes design), on the
//! window's worker: the save is the authority on what is lost, so it
//! works that out again for exactly the text it writes, and writes
//! nothing that loses more than the panel's note said.

use std::{
    borrow::Cow,
    collections::BTreeSet,
    ffi::{OsStr, OsString},
    io,
    path::{Path, PathBuf},
    sync::Arc,
};

use olo_kit::files::Identity;

use crate::{
    convert,
    doc::{self, Align, Para, Run},
    entry::{self, Calls, Entry, Refused, Step},
    keeps::{self, Keeps, Loss, Saved},
};

/// The document as it was when Save was pressed.
#[derive(Clone)]
pub struct Document {
    pub generation: u64,
    pub text: String,
    pub utf8_bom: bool,
    pub runs: Vec<Run>,
    pub paras: Vec<Para>,
    pub align: Align,
    pub wrap: bool,
    pub page: Option<doc::Page>,
}

/// Which road puts it under its name.
#[derive(Debug, Clone, PartialEq)]
pub enum Road {
    /// A name that held nothing when the panel answered (road a).
    New,
    /// A name given without the panel: the file there, looked at here,
    /// is replaced (road b), or the name is new (road a).
    Given,
    /// The Rich Text file this window read or wrote, at its original entry.
    Current(Option<(Identity, PathBuf)>),
    /// The file the panel asked about replacing (road b).
    Replace(Option<Identity>),
    /// The window's own name, for a document its file can't hold (road c):
    /// the file the window read (None: not known), the entry the panel's
    /// question was about (the name's, its links followed), and the
    /// second name it showed for it.
    Keep { read: Option<Identity>, entry: PathBuf, second: OsString },
}

/// The window's own file, when it can't hold the document: a save to it
/// keeps it beside the new file (road c).
#[derive(Debug, Clone, PartialEq)]
pub struct Own {
    pub path: PathBuf,
    /// `path` is the file's entry as the window read or last wrote it,
    /// its links followed. Else it is the name shown, followed when it
    /// is looked at (a window restored from a build that kept none).
    pub real: bool,
}

impl Own {
    /// Its entry, its links followed.
    pub fn entry(&self) -> Option<PathBuf> {
        match self.real {
            true => Some(self.path.clone()),
            false => match olo_kit::files::entry(&self.path) {
                Ok(olo_kit::files::Entry::At(real)) => Some(real),
                _ => None,
            },
        }
    }
}

/// The window's own file, in any format, and the file it read or last
/// wrote there: a Replace of that file asked about as another than the
/// one read is refused as changed (the panel asked about the file there
/// when Save was pressed, which may not be the one the window has),
/// unless the person confirmed it on the question asked again after
/// that refusal (`confirmed`).
#[derive(Debug, Clone, PartialEq)]
pub struct Mine {
    pub file: Own,
    pub read: Option<Identity>,
    pub confirmed: bool,
}

/// One save.
#[derive(Debug, Clone)]
pub struct Job {
    pub path: PathBuf,
    /// The folder the panel showed (for the save through a link, not the
    /// folder its file is in).
    pub dir: PathBuf,
    pub format: Saved,
    pub road: Road,
    /// The window's own file, kept beside the new one when it is
    /// replaced (`Road::Keep`): any other road to it is refused.
    pub own: Option<Own>,
    /// The window's own file and what it read there (`Mine`).
    pub mine: Option<Mine>,
    /// A styled window's save, checked against what the panel's note
    /// said it loses. A window showing its source (Markdown, code) writes
    /// its text as it is, and has no note.
    pub styled: bool,
    /// What the panel's note said this format loses.
    pub shown: Option<Loss>,
    /// The note named the header and footer among it, or the format holds
    /// them: a write of them beside the file that fails stops nothing.
    pub page_may_go: bool,
    /// The look at the window's own file (`mine`) had failed when the
    /// save began: nothing says what that file holds, and no road
    /// writes over it (`Outcome::Unread`).
    pub unread: bool,
}

/// How it went.
#[derive(Debug)]
pub enum Outcome {
    /// Written. `text` is what a Markdown or Plain Text file now holds,
    /// for the window to show. `elsewhere`: the real folder the original
    /// was kept in, when it isn't the folder the panel showed.
    Saved {
        written: doc::Written,
        stamp: crate::Stamp,
        kept: entry::Saved,
        text: Option<String>,
        elsewhere: Option<PathBuf>,
    },
    /// It would lose what the note didn't say: nothing was written, and
    /// this is the answer for the text it had.
    Loses(Keeps),
    /// The header and footer couldn't be kept beside the file in folder
    /// `here` (its links followed), and the note didn't say so: nothing
    /// was put under the name. `shown`: the folder the panel showed, as
    /// it showed it, whose note names them from now on.
    PageNotKept {
        here: PathBuf,
        shown: PathBuf,
    },
    /// The name is the window's own file, which a save keeps beside the
    /// new one: nothing was written, and the panel asks again, with its
    /// question as it is then.
    Own,
    /// The name no longer leads to the entry the question about keeping
    /// the original was about (a link moved): nothing was written, and
    /// the panel asks about what is there now.
    Moved,
    /// The name leads to the window's own file, whose look failed:
    /// nothing was written.
    Unread,
    /// The name is a link to a file that isn't there.
    Dangling,
    /// Pictures a Rich Text file can't hold, as they can't be read: their
    /// files' names.
    Unreadable(Vec<String>),
    /// Nothing at the name was replaced, and the name to propose next:
    /// the first free second name when the one asked about was taken, a
    /// free name beside it when the window's own file was kept (road c);
    /// with what the worker found then.
    Refused(Refused, Option<OsString>, Found),
    Failed(String),
}

/// What a refused save's worker found, for the window, which acts on it
/// without looking at the disk itself.
#[derive(Debug, Default)]
pub struct Found {
    /// A save failure can name a disk or a leftover draft. Look those
    /// up on the worker before handing the explanation to the window.
    pub reason: Option<String>,
    /// The file at the name right after a refusal as changed (road b):
    /// the one the panel asks about next.
    pub there: Option<Identity>,
    /// The new file is under the window's own file's entry, its folder
    /// not synced (`Refused::Failed { put }`): the name's stamp then, for
    /// the window that takes that file as its own.
    pub own_put: Option<crate::Stamp>,
    /// The real folder of the name's entry, when it isn't the folder the
    /// panel showed: where the original was to be kept (road c), or where
    /// an exchange that couldn't be undone left another program's file.
    pub elsewhere: Option<PathBuf>,
}

/// The real folder of `entry`, when it isn't the folder `shown` (the
/// one a panel showed) leads to.
pub fn elsewhere(entry: &Entry, shown: &Path) -> Option<PathBuf> {
    (std::fs::canonicalize(shown).ok().as_deref() != Some(entry.folder())).then(|| entry.folder().to_path_buf())
}

/// Only text files get the original UTF-8 signature. The window keeps
/// the converted text without it, including after Save As.
pub fn file_text<'a>(text: impl Into<Cow<'a, str>>, utf8_bom: bool) -> String {
    let text = text.into();
    if utf8_bom { format!("{}{text}", doc::UTF8_BOM) } else { text.into_owned() }
}

/// The plain text of the document: its words without its pictures'
/// characters. (A U+FFFC that is a character of the text, as in a
/// Markdown or code window's, which have no runs, stays.)
fn plain(text: &str, runs: &[Run]) -> String {
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    for r in runs {
        let end = (at + r.len).min(text.len());
        let part = text.get(at..end).unwrap_or_default();
        match r.style.picture {
            Some(_) => out.extend(part.chars().filter(|&c| c != olo_kit::editor::PICTURE)),
            None => out.push_str(part),
        }
        at = end;
    }
    out.push_str(text.get(at..).unwrap_or_default());
    out
}

/// A changed draft stays on disk. Only give its path if the same file
/// is still there. Permission changes can also cause EAGAIN.
pub fn failure(path: &Path, error: &io::Error, sealed: Option<(PathBuf, Identity)>) -> String {
    if error.raw_os_error() == Some(libc::EAGAIN) {
        if let Some((draft, before)) = sealed
            && let Ok(Some(now)) = Identity::at(&draft)
            && before != now
            && (before.dev, before.ino) == (now.dev, now.ino)
        {
            return olo_kit::tr!("The temporary file changed during the save. Check “{}” before saving again.", olo_kit::go_to::shown(&draft));
        }
        return olo_kit::words::tr("The selected file changed.").to_owned();
    }
    if error.raw_os_error() == Some(libc::EIO) {
        return olo_kit::words::tr("The computer couldn’t read or write the file.").to_owned();
    }
    olo_kit::widgets::FailureWords::file_error(path, path, error)
}

/// Save the window's text at its own name. If another file appeared,
/// the Save panel can ask about that file and check it again on Replace.
pub fn save_text(path: &Path, known: Option<&(Identity, PathBuf)>, text: &str, wrap: bool, page: Option<&doc::Page>, calls: &dyn Calls) -> Outcome {
    let entry = match Entry::open(path) {
        Ok(Some(entry)) => entry,
        Ok(None) => return Outcome::Dangling,
        Err(e) => return Outcome::Failed(failure(path, &e, None)),
    };
    let mut sealed = None;
    match doc::save_text(&entry, known, text, wrap, page, calls, &mut sealed) {
        Ok(written) => Outcome::Saved { stamp: crate::installed_stamp(path, written.identity), written, kept: entry::Saved::Done, text: None, elsewhere: None },
        Err(Refused::Changed { .. } | Refused::Taken) => {
            let there = olo_kit::file_panel::replacing(path);
            Outcome::Refused(Refused::Changed { kept: None }, None, Found { there, ..Found::default() })
        }
        Err(r) => {
            let mut found = Found::default();
            match &r {
                Refused::Failed { error, put, .. } => {
                    found.reason = Some(failure(path, error, sealed));
                    if let Some((written, id)) = put {
                        found.own_put = Some(crate::installed_stamp(written, *id));
                    }
                }
                Refused::Unfinished { .. } => found.elsewhere = elsewhere(&entry, path.parent().unwrap_or(path)),
                _ => {}
            }
            Outcome::Refused(r, None, found)
        }
    }
}

/// Save `d` as `job` says. On a worker.
pub fn run(d: &Document, job: &Job, calls: &dyn Calls) -> Outcome {
    let failed = |e| Outcome::Failed(failure(&job.path, &e, None));
    let entry = match Entry::open(&job.path) {
        Ok(Some(entry)) => entry,
        Ok(None) => return Outcome::Dangling,
        Err(e) => return failed(e),
    };
    // The question about keeping the original was about one entry: the
    // name leading to another now (a link moved) writes nothing.
    if let Road::Keep { entry: asked, .. } = &job.road
        && *asked != entry.path()
    {
        return Outcome::Moved;
    }
    let given;
    let job = match job.road {
        Road::Given => {
            let road = match olo_kit::file_panel::replacing(&job.path) {
                Some(there) => Road::Replace(Some(there)),
                None => Road::New,
            };
            given = Job { road, ..job.clone() };
            &given
        }
        _ => job,
    };
    // The window's own file, when nothing says what it holds: never
    // written over, by any road (a new file there replaces nothing).
    if job.unread && !matches!(job.road, Road::New) && job.mine.as_ref().and_then(|m| m.file.entry()).is_some_and(|own| own == entry.path()) {
        return Outcome::Unread;
    }
    if let Road::Current(known) = &job.road {
        match doc::replacing(&entry, known.as_ref()) {
            Ok(Some(_)) => {}
            Ok(None) => return refused(&entry, job, Refused::Changed { kept: None }, None),
            Err(r) => return refused(&entry, job, r, None),
        }
    }
    // A file not known is never the one the window read or the panel
    // asked about: nothing is written.
    if matches!(job.road, Road::Replace(None) | Road::Keep { read: None, .. }) {
        return refused(&entry, job, Refused::Changed { kept: None }, None);
    }
    // The window's own file, replaced only with the original kept beside
    // it, however the name came to lead there.
    if matches!(job.road, Road::Replace(_)) && job.own.as_ref().and_then(Own::entry).is_some_and(|own| own == entry.path()) {
        return Outcome::Own;
    }
    // The window's own file asked about as another than it read: the
    // panel asks again (road b checks the file asked about at the
    // exchange too).
    if let (Road::Replace(Some(asked)), Some(mine)) = (&job.road, &job.mine)
        && !mine.confirmed
        && mine.read.as_ref() != Some(asked)
        && mine.file.entry().is_some_and(|own| own == entry.path())
    {
        // (Asked again about the file it asked about: one put there since
        // is asked about after its own Replace. Nothing else is looked at
        // here.)
        return Outcome::Refused(Refused::Changed { kept: None }, None, Found { there: Some(*asked), ..Found::default() });
    }
    // What this text loses (the header and footer apart: the write beside
    // the file says).
    let keeps = keeps::keeps(d.generation, &d.text, &d.runs, &d.paras, d.align, d.page.as_ref());
    if job.styled
        && let Some(loss) = keeps.lost(job.format, false)
        && !loss.within(job.shown.as_ref())
    {
        return Outcome::Loses(keeps);
    }
    let (bytes, page, text) = match job.format {
        Saved::Rich => match convert::to_rich_whole(&d.text, &d.runs, &d.paras, d.align) {
            Ok(rich) => match olo_richtext::write_rtf(&convert::with_page(rich, d.page.as_ref())) {
                Ok(bytes) => (bytes, None, None),
                Err(e) => return Outcome::Failed(e),
            },
            Err(unread) => return Outcome::Unreadable(unread),
        },
        Saved::Markdown => {
            let links = match crate::pictures::into_folder(&entry.path(), &d.text, &d.runs) {
                Ok(links) => links,
                Err(e) => return failed(e),
            };
            // (A picture that couldn't be read when it was to go in the
            // folder, though it could be when the note was worked out: the
            // panel again, its note naming it.)
            let unreadable = Loss::Markdown(vec![keeps::Lost::Unreadable]);
            if links.values().any(Option::is_none) && !unreadable.within(job.shown.as_ref()) {
                let mut keeps = keeps;
                if !keeps.markdown.contains(&keeps::Lost::Unreadable) {
                    keeps.markdown.push(keeps::Lost::Unreadable);
                    keeps.markdown.sort();
                }
                return Outcome::Loses(keeps);
            }
            let mut runs = d.runs.clone();
            for pic in runs.iter_mut().filter_map(|r| r.style.picture.as_mut()) {
                pic.path = links.get(&pic.path).cloned().flatten().unwrap_or_default();
            }
            let text = convert::to_markdown(&d.text, &runs, &d.paras);
            (file_text(text.as_str(), d.utf8_bom).into_bytes(), d.page.as_ref(), Some(text))
        }
        Saved::Plain => {
            let text = plain(&d.text, &d.runs);
            (file_text(text.as_str(), d.utf8_bom).into_bytes(), d.page.as_ref(), Some(text))
        }
    };
    let mode = match entry.mode() {
        Ok(mode) => mode,
        Err(e) => return failed(e),
    };
    let mut draft = match entry.draft(if mode.is_some() { 0o600 } else { 0o666 }) {
        Ok(draft) => draft,
        Err(e) => return failed(e),
    };
    let (page_kept, identity) = match doc::write_draft(&mut draft, &bytes, d.wrap, page, mode) {
        Ok(written) => written,
        Err(e) => return failed(e),
    };
    // (One too long for any folder the note named already: `keeps`.)
    if page_kept == doc::PageKept::NotHere && !job.page_may_go {
        return Outcome::PageNotKept { here: entry.folder().to_path_buf(), shown: job.dir.clone() };
    }
    let sealed = (draft.path(), identity);
    let done = match &job.road {
        Road::New | Road::Given => entry.put_new(draft, calls),
        Road::Current(Some((asked, _))) | Road::Replace(Some(asked)) => entry.replace(draft, asked, calls),
        Road::Current(None) | Road::Replace(None) | Road::Keep { read: None, .. } => return refused(&entry, job, Refused::Changed { kept: None }, None),
        Road::Keep { read: Some(read), second, .. } => {
            let mut next = entry::second_names_after(entry.name(), second);
            entry.replace_keeping(draft, read, second, &mut next, calls)
        }
    };
    match done {
        Ok(kept) => {
            let elsewhere = matches!(job.road, Road::Keep { .. }).then(|| elsewhere(&entry, &job.dir)).flatten();
            let stamp = crate::installed_stamp(&job.path, identity);
            Outcome::Saved { written: doc::Written { page: page_kept, identity, entry: entry.path() }, stamp, kept, text, elsewhere }
        }
        Err(r) => refused(&entry, job, r, Some(sealed)),
    }
}

/// `r`, with the name the panel proposes next and what the worker found.
fn refused(entry: &Entry, job: &Job, r: Refused, sealed: Option<(PathBuf, Identity)>) -> Outcome {
    let road = &job.road;
    let next = match (&r, road) {
        (Refused::SecondTaken, _) => entry.first_free(entry::second_names(entry.name())),
        (Refused::Changed { .. } | Refused::CantKeep, Road::Keep { .. }) => entry.first_free(entry::next_names(entry.name())),
        _ => None,
    };
    let there = match (&r, road) {
        (Refused::Changed { .. }, Road::Current(_) | Road::Replace(_)) => match entry.look() {
            Ok(entry::Held::File(id)) => Some(id),
            _ => None,
        },
        _ => None,
    };
    let own_put = match &r {
        Refused::Failed { put: Some((written, id)), .. } if job.mine.as_ref().and_then(|m| m.file.entry()).is_some_and(|own| own == *written) => Some(crate::installed_stamp(written, *id)),
        _ => None,
    };
    let elsewhere = (matches!(road, Road::Keep { .. }) || matches!(r, Refused::Unfinished { .. })).then(|| elsewhere(entry, &job.dir)).flatten();
    let reason = if let Refused::Failed { error, .. } = &r { Some(failure(&job.path, error, sealed)) } else { None };
    Outcome::Refused(r, next, Found { there, own_put, elsewhere, reason })
}

/// Where one row of Save All writes its document.
#[derive(Debug, Clone)]
pub enum RowTo {
    /// The window's own file (the in-place rule): a file there is
    /// replaced only while it is the one this window read or last wrote,
    /// at the same entry (`known`). A name that holds nothing gets a new
    /// file; one that holds something not known writes nothing.
    InPlace { path: PathBuf, known: Option<(Identity, PathBuf)> },
    /// A new file at `to`, the name the question showed, or the next
    /// free one (`next`) when another program takes it first.
    New { to: PathBuf, next: NextName },
}

/// How a new file's row finds the next free name.
#[derive(Debug, Clone)]
pub enum NextName {
    /// Tracker's numbers on `base`'s stem: “Report 2.rtf”, “Report
    /// 3.rtf”, the original stem each time, never “Report 2 2.rtf”.
    Numbered { base: OsString },
    /// An untitled document's, given `number` in the question:
    /// “Untitled 4.md”, the lowest number no other open window has
    /// (`open`) and nothing in the folder has under any ending, named in
    /// `words`, the language its window opened in.
    Untitled { number: usize, ending: String, open: BTreeSet<usize>, words: olo_kit::save_folder::UntitledWords },
}

/// One row's save.
#[derive(Debug, Clone)]
pub struct RowJob {
    pub to: RowTo,
    /// Rich Text, or the text as it is (a styled window holding only
    /// words writes its words).
    pub rich: bool,
    /// The names the question gave its other rows and the originals it
    /// keeps, by real folder and name in lower case: never taken here.
    pub promised: Arc<Vec<(PathBuf, String)>>,
}

/// Why a row wasn't saved, for the kit to word where it can.
#[derive(Debug)]
pub enum RowWhy {
    /// What the system said, and what it said it of.
    Io(PathBuf, io::Error),
    Reason(olo_kit::widgets::Reason),
    /// Worded here (StyledEdit's own reasons).
    Said(String),
}

/// How a row's save went.
#[derive(Debug)]
pub enum RowOutcome {
    /// Written at `at` (`written.entry`, its links followed), whose stamp
    /// is `stamp`.
    Saved { at: PathBuf, written: doc::Written, stamp: crate::Stamp },
    /// Not saved. `put`: the new file is under the window's own name, its
    /// folder not synced, with its identity and stamp.
    Failed { why: RowWhy, put: Option<(PathBuf, Identity, crate::Stamp)> },
    /// Stop was pressed before anything went under a name.
    Stopped,
}

fn failed(why: RowWhy) -> RowOutcome {
    RowOutcome::Failed { why, put: None }
}

/// Saves one row of Save All, on its worker. `stopped` says whether the
/// person pressed Stop: asked before the costly work, between the pieces
/// written, before the sync, before each new name tried and before the
/// file goes under its name, never after that has begun.
pub fn row(d: &Document, job: &RowJob, calls: &dyn Calls, stopped: &dyn Fn() -> bool) -> RowOutcome {
    if stopped() {
        return RowOutcome::Stopped;
    }
    let (bytes, page) = match job.rich {
        true => match convert::to_rich_whole(&d.text, &d.runs, &d.paras, d.align) {
            Ok(rich) => match olo_richtext::write_rtf(&convert::with_page(rich, d.page.as_ref())) {
                Ok(bytes) => (bytes, None),
                Err(e) => return failed(RowWhy::Io(row_path(job), io::Error::other(e))),
            },
            Err(unread) => return failed(RowWhy::Said(pictures_unread(&unread))),
        },
        false => (file_text(plain(&d.text, &d.runs), d.utf8_bom).into_bytes(), d.page.as_ref()),
    };
    let body = Body { bytes: &bytes, wrap: d.wrap, page };
    match &job.to {
        RowTo::InPlace { path, known } => in_place(&body, path, known.as_ref(), calls, stopped),
        RowTo::New { to, next } => new_file(&body, to, next, &job.promised, calls, stopped),
    }
}

/// What a row writes.
struct Body<'a> {
    bytes: &'a [u8],
    wrap: bool,
    page: Option<&'a doc::Page>,
}

fn row_path(job: &RowJob) -> PathBuf {
    match &job.to {
        RowTo::InPlace { path, .. } => path.clone(),
        RowTo::New { to, .. } => to.clone(),
    }
}

/// Why StyledEdit couldn't export the document or save its row in Save All.
pub fn pictures_unread(unread: &[String]) -> String {
    match unread {
        [one] if !one.is_empty() => olo_kit::tr!("The picture “{}” can’t be read.", one),
        many => olo_kit::words::count(many.len() as u64, "1 picture in this document can’t be read.", "{n} pictures in this document can’t be read."),
    }
}

/// The draft written and sealed, unless Stop was pressed meanwhile; or
/// the row's outcome without it.
fn drafted<'e>(entry: &'e Entry, body: &Body<'_>, at: &Path, stopped: &dyn Fn() -> bool) -> Result<(entry::Draft<'e>, doc::PageKept, Identity), Box<RowOutcome>> {
    let mode = entry.mode().map_err(|e| Box::new(failed(RowWhy::Io(at.to_path_buf(), e))))?;
    let mut draft = entry.draft(if mode.is_some() { 0o600 } else { 0o666 }).map_err(|e| Box::new(failed(RowWhy::Io(entry.folder().to_path_buf(), e))))?;
    match doc::write_draft_unless(&mut draft, body.bytes, body.wrap, body.page, mode, stopped) {
        Ok(Some((kept, identity))) if !stopped() => Ok((draft, kept, identity)),
        Ok(_) => Err(Box::new(RowOutcome::Stopped)),
        Err(e) => Err(Box::new(failed(RowWhy::Io(at.to_path_buf(), e)))),
    }
}

/// A refusal at publication, as a row's reason.
fn row_refused(r: Refused, entry: &Entry, at: &Path) -> RowOutcome {
    match r {
        Refused::Taken | Refused::Changed { .. } => failed(RowWhy::Reason(olo_kit::widgets::Reason::ChangedOutside)),
        Refused::NoSafeNew => failed(RowWhy::Reason(olo_kit::widgets::Reason::NoSafeNewFile)),
        Refused::Unfinished { displaced, back, .. } => {
            let shown = at.parent().unwrap_or(at);
            failed(RowWhy::Said(crate::unfinished_said(&crate::file_name(at), &displaced.to_string_lossy(), back, elsewhere(entry, shown).as_deref())))
        }
        Refused::Failed { error, put, .. } => {
            RowOutcome::Failed { why: RowWhy::Io(at.to_path_buf(), error), put: put.map(|(written, id)| (written.clone(), id, crate::installed_stamp(&written, id))) }
        }
        Refused::CantKeep | Refused::SecondTaken => failed(RowWhy::Io(at.to_path_buf(), io::Error::other("refused"))),
    }
}

/// The in-place rule. Nothing at the name: a new file there, refused if
/// one comes meanwhile. The file this window read or last wrote, at the
/// entry it had: replaced (road b, which checks it again as it goes).
/// Anything else is not written over: “changed outside”, or, where the
/// window knows no file, that it can't tell.
fn in_place(body: &Body<'_>, path: &Path, known: Option<&(Identity, PathBuf)>, calls: &dyn Calls, stopped: &dyn Fn() -> bool) -> RowOutcome {
    let name = crate::file_name(path);
    let entry = match Entry::open(path) {
        Ok(Some(entry)) => entry,
        Ok(None) => return failed(RowWhy::Said(olo_kit::tr!("“{}” is a link to a file that isn’t there.", name))),
        Err(e) => return failed(RowWhy::Io(path.to_path_buf(), e)),
    };
    let replacing = match doc::replacing(&entry, known) {
        Ok(replacing) => replacing,
        Err(Refused::Changed { .. }) if known.is_none() => return failed(RowWhy::Said(olo_kit::tr!("StyledEdit can’t tell whether “{}” changed outside this window.", name))),
        Err(r) => return row_refused(r, &entry, path),
    };
    let (draft, page, identity) = match drafted(&entry, body, path, stopped) {
        Ok(drafted) => drafted,
        Err(outcome) => return *outcome,
    };
    let done = match &replacing {
        None => entry.put_new(draft, calls),
        Some(there) => entry.replace(draft, there, calls),
    };
    match done {
        Ok(_) => RowOutcome::Saved { at: path.to_path_buf(), written: doc::Written { page, identity, entry: entry.path() }, stamp: crate::installed_stamp(path, identity) },
        Err(r) => row_refused(r, &entry, path),
    }
}

/// `to`, or the next free name when it is taken: nothing on the disk at
/// it (a link that leads nowhere counts), none of the names promised to
/// other rows, and for an untitled document no file in the folder with
/// its number under any ending.
fn new_file(body: &Body<'_>, to: &Path, next: &NextName, promised: &[(PathBuf, String)], calls: &dyn Calls, stopped: &dyn Fn() -> bool) -> RowOutcome {
    let (Some(folder), Some(first)) = (to.parent(), to.file_name()) else { return failed(RowWhy::Io(to.to_path_buf(), io::ErrorKind::InvalidInput.into())) };
    // Each name to try, with its untitled number.
    let names: Box<dyn Iterator<Item = (OsString, Option<usize>)>> = match next {
        NextName::Numbered { base } => Box::new(std::iter::once(base.clone()).chain(numbered(base)).map(|name| (name, None))),
        NextName::Untitled { ending, open, words, .. } => {
            let (open, ending, words) = (open.clone(), ending.clone(), words.clone());
            Box::new((1..).filter(move |n| !open.contains(n)).map(move |n| (untitled_name(&words, n, &ending), Some(n))))
        }
    };
    let first = (first.to_os_string(), if let NextName::Untitled { number, .. } = next { Some(*number) } else { None });
    let mut tried = 0;
    for (name, number) in std::iter::once(first.clone()).chain(names.filter(|(n, _)| *n != first.0)) {
        tried += 1;
        if tried > entry::NAMES_TRIED {
            break;
        }
        if stopped() {
            return RowOutcome::Stopped;
        }
        let entry = match Entry::leaf(folder, &name) {
            Ok(entry) => entry,
            Err(e) => return failed(RowWhy::Io(folder.to_path_buf(), e)),
        };
        let lower = name.to_string_lossy().to_lowercase();
        if promised.iter().any(|(f, n)| f == entry.folder() && *n == lower) {
            continue;
        }
        match entry.look() {
            Ok(entry::Held::Nothing) => {}
            Ok(_) => continue,
            Err(e) => return failed(RowWhy::Io(folder.join(&name), e)),
        }
        // (An untitled number taken under another ending meanwhile, or
        // promised to another row of another type: the next.)
        let number_taken = || -> io::Result<bool> {
            let (Some(n), NextName::Untitled { words, .. }) = (number, next) else { return Ok(false) };
            let stem = words.name(n).to_lowercase();
            Ok(words.taken(folder)?.contains(&n) || promised.iter().any(|(f, p)| f == entry.folder() && Path::new(p).file_stem().is_some_and(|s| s.to_string_lossy() == stem)))
        };
        match number_taken() {
            Ok(true) => continue,
            Ok(false) => {}
            Err(e) => return failed(RowWhy::Said(olo_kit::save_folder::name_error(folder, &e))),
        }
        let at = folder.join(&name);
        let (draft, page, identity) = match drafted(&entry, body, &at, stopped) {
            Ok(drafted) => drafted,
            Err(outcome) => return *outcome,
        };
        // Looked at once more just before it goes in: a file with its
        // number that came under another ending while it was written.
        if number.is_some() {
            calls.before(Step::Look);
        }
        match number_taken() {
            Ok(true) => continue,
            Ok(false) => {}
            Err(e) => return failed(RowWhy::Said(olo_kit::save_folder::name_error(folder, &e))),
        }
        // (Stop pressed while the folder was looked at: the draft goes.)
        if stopped() {
            return RowOutcome::Stopped;
        }
        match entry.put_new(draft, calls) {
            Ok(_) => return RowOutcome::Saved { at: at.clone(), written: doc::Written { page, identity, entry: entry.path() }, stamp: crate::installed_stamp(&at, identity) },
            Err(Refused::Taken) => continue,
            Err(Refused::Failed { error, .. }) => return failed(RowWhy::Io(at, error)),
            Err(r) => return row_refused(r, &entry, &at),
        }
    }
    failed(RowWhy::Io(to.to_path_buf(), io::ErrorKind::AlreadyExists.into()))
}

/// `base`'s next names by Tracker's rule (`save_folder::free_name`):
/// “NAME 2.rtf”, “NAME 3.rtf”…
pub(crate) fn numbered(base: &OsStr) -> impl Iterator<Item = OsString> + use<> {
    use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
    let name = base.as_bytes().to_vec();
    let dot = name.iter().rposition(|&b| b == b'.').filter(|&dot| dot > 0).unwrap_or(name.len());
    (2..).map(move |n| OsString::from_vec([&name[..dot], format!(" {n}").as_bytes(), &name[dot..]].concat()))
}

/// An untitled document's file name in `words` with `ending`.
fn untitled_name(words: &olo_kit::save_folder::UntitledWords, number: usize, ending: &str) -> OsString {
    OsString::from(format!("{}.{ending}", words.name(number)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doc::{Picture, Style};

    const PRINTER: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../crates/richtext/testdata/printer.png");

    fn picture(path: &Path, alt: &str) -> Run {
        let picture = Picture { path: path.to_path_buf(), width: 48.0, height: 48.0, alt: alt.into() };
        Run { len: '\u{FFFC}'.len_utf8(), style: Style { picture: Some(picture), ..Style::default() } }
    }

    fn other_picture() -> Vec<u8> {
        let mut png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(image::RgbImage::new(2, 2)).write_to(&mut png, image::ImageFormat::Png).unwrap();
        png.into_inner()
    }

    fn document(runs: Vec<Run>, page: Option<doc::Page>) -> Document {
        let text = runs.iter().map(|r| if r.style.picture.is_some() { "\u{FFFC}".to_owned() } else { "x".repeat(r.len) }).collect();
        Document { generation: 1, text, utf8_bom: false, runs, paras: Vec::new(), align: Align::Left, wrap: true, page }
    }

    /// The job as the panel answers it, with the note it showed.
    fn job(path: &Path, format: Saved, d: &Document, page_lost: bool) -> Job {
        let shown = keeps::keeps(d.generation, &d.text, &d.runs, &d.paras, d.align, d.page.as_ref()).lost(format, page_lost);
        let page_may_go = matches!(&shown, Some(Loss::Markdown(lost)) if lost.contains(&keeps::Lost::HeaderFooter));
        Job { path: path.to_owned(), dir: path.parent().unwrap().to_owned(), format, road: Road::New, own: None, mine: None, styled: true, shown, page_may_go, unread: false }
    }

    /// A styled document saved as Rich Text reads back as the document it
    /// was, compared field by field (part 9 of the file-attributes
    /// design), and its mark stands. Its newlines are in the style of the
    /// text before them, as typing leaves them (one styled apart comes
    /// back in that style). It holds every kind of paragraph and setting,
    /// every style, a picture in the line of a heading, plain and bold
    /// text, a link, a list, a quote, code and a table's cell, each with
    /// its description, pictures not in their paragraph's or link's look
    /// (a heading's not bold, a link's not underlined, a quote's not
    /// italic, code's in Georgia), a picture of its own, the bold tab
    /// between two bold cells, and the header and footer. Exported as
    /// Word, OpenDocument or Rich Text, each picture stays in its line.
    /// Before, each picture in a line became a paragraph of its own,
    /// which Quick Look showed as three, the tab between bold cells came
    /// back plain, and a picture came back in its paragraph's look.
    #[test]
    fn a_rich_text_save_reads_back_as_the_document_it_was() {
        use crate::doc::{Kind, List, Para, Row, Tab, TabAlign};
        if let Some(dir) = crate::pictures::tests::own_cache("saving::tests::a_rich_text_save_reads_back_as_the_document_it_was") {
            assert_eq!(crate::pictures::tests::held_in(&dir), 1, "the picture read back, held once");
            return;
        }
        const PIC: &str = "\u{FFFC}";
        let kind = |kind: Kind| {
            let mut s = Style::default();
            kind.apply(&mut s);
            s
        };
        let pic = |s: &Style| Style { picture: Some(Picture { path: PRINTER.into(), width: 48.0, height: 36.0, alt: "A printer".into() }), ..s.clone() };
        let with = |f: fn(&mut Style)| {
            let mut s = Style::default();
            f(&mut s);
            s
        };
        let body = Style::default();
        let bold = with(|s| s.bold = true);
        let link = Style { underline: true, color: Some(convert::LINK), link: Some("https://example.com/a".into()), ..Style::default() };
        let (mut text, mut runs, mut paras) = (String::new(), Vec::<Run>::new(), Vec::<Para>::new());
        let mut line = |para: Para, parts: &[(&str, &Style)]| {
            if !paras.is_empty() {
                // (The newline ending the one before: text in its last
                // style, as it is typed.)
                let style = runs.last().map(|r| Style { picture: None, ..r.style.clone() }).unwrap_or_default();
                text.push('\n');
                runs.push(Run { len: 1, style });
            }
            for (t, s) in parts {
                text.push_str(t);
                runs.push(Run { len: t.len(), style: (*s).clone() });
            }
            paras.push(para);
        };
        let of = |k: Kind| Para { kind: k, ..Para::default() };
        let between = |first: &'static str, s: &Style| [(first, s.clone()), (PIC, pic(s)), ("20", s.clone())];
        let own = |first: &'static str, s: &Style, its: Style| vec![(first, s.clone()), (PIC, pic(&its)), ("20", s.clone())];
        let parts = |v: &[(&'static str, Style)]| v.to_vec();
        let lines: Vec<(Para, Vec<(&str, Style)>)> = vec![
            (of(Kind::Title), parts(&[("A Title", kind(Kind::Title))])),
            (of(Kind::Heading1), between("Heading 10", &kind(Kind::Heading1)).to_vec()),
            (of(Kind::Heading2), parts(&[("Two", kind(Kind::Heading2))])),
            (of(Kind::Heading3), parts(&[("Three", kind(Kind::Heading3))])),
            (
                Para::default(),
                parts(&[
                    ("Plain, ", body.clone()),
                    ("bold", bold.clone()),
                    (", ", body.clone()),
                    ("italic", with(|s| s.italic = true)),
                    (", ", body.clone()),
                    ("under", with(|s| s.underline = true)),
                    (", ", body.clone()),
                    ("struck", with(|s| s.strikeout = true)),
                    (", ", body.clone()),
                    ("big", with(|s| s.size = 18.0)),
                    (", ", body.clone()),
                    ("red", with(|s| s.color = Some([200, 40, 40]))),
                    (", ", body.clone()),
                    ("Georgia", with(|s| s.family = "Georgia".into())),
                    (", ", body.clone()),
                    ("code", with(|s| s.family = doc::MONOSPACE.into())),
                    (", ", body.clone()),
                    ("a link", link.clone()),
                    (".", body.clone()),
                ]),
            ),
            (Para::default(), between("10", &body).to_vec()),
            (Para::default(), between("Bold 10", &bold).to_vec()),
            (Para::default(), between("Link 10", &link).to_vec()),
            (Para { list: List::Bullet, ..Para::default() }, between("Bullet 10", &body).to_vec()),
            (Para { list: List::Bullet, level: 1, ..Para::default() }, parts(&[("Sub", body.clone())])),
            (Para { list: List::Number, ..Para::default() }, between("Numbered 10", &body).to_vec()),
            (of(Kind::Quote), between("Quote 10", &kind(Kind::Quote)).to_vec()),
            (of(Kind::Code), between("Code 10", &kind(Kind::Code)).to_vec()),
            // Pictures whose formatting isn't their paragraph's or link's.
            (of(Kind::Heading1), own("Heading, picture not bold ", &kind(Kind::Heading1), Style { bold: false, ..kind(Kind::Heading1) })),
            (Para::default(), own("Link, picture not underlined ", &link, Style { underline: false, ..link.clone() })),
            (of(Kind::Quote), own("Quote, picture not italic ", &kind(Kind::Quote), Style { italic: false, ..kind(Kind::Quote) })),
            (of(Kind::Code), own("Code, picture in Georgia ", &kind(Kind::Code), Style { family: "Georgia".into(), ..kind(Kind::Code) })),
            (
                Para { left: 18.0, first: 36.0, right: 9.0, tabs: vec![Tab { x: 144.0, align: TabAlign::Right }, Tab { x: 216.0, align: TabAlign::Decimal }], ..Para::default() },
                parts(&[("Ruled\t1\t2.5", body.clone())]),
            ),
            (Para { align: Some(Align::Center), ..Para::default() }, parts(&[("Centred", body.clone())])),
            (Para { align: Some(Align::Right), ..Para::default() }, parts(&[("Right", body.clone())])),
            (Para { align: Some(Align::Justify), ..Para::default() }, parts(&[("Justified", body.clone())])),
            (Para { level: 2, ..Para::default() }, parts(&[("Indented twice", body.clone())])),
            (Para { align: Some(Align::Center), ..Para::default() }, parts(&[(PIC, pic(&body))])),
            (Para { row: Some(Row { columns: vec![0.75, 0.25], header: true }), ..Para::default() }, parts(&[("Name", bold.clone()), ("\t", bold.clone()), ("Size", bold.clone())])),
            (Para { row: Some(Row { columns: vec![0.75, 0.25], header: false }), ..Para::default() }, [between("Cell 10", &body).to_vec(), parts(&[("\t1", body.clone())])].concat()),
            (Para::default(), parts(&[("After", body.clone())])),
            (Para::default(), Vec::new()),
            (Para::default(), parts(&[("End", body.clone())])),
        ];
        for (para, parts) in &lines {
            let parts: Vec<(&str, &Style)> = parts.iter().map(|(t, s)| (*t, s)).collect();
            line(para.clone(), &parts);
        }
        let page = doc::Page { header: [String::new(), "Minutes".into(), String::new()], footer: [String::new(), String::new(), "{page} of {pages}".into()] };
        let d = Document { generation: 1, text, utf8_bom: false, runs, paras, align: Align::Left, wrap: true, page: Some(page) };
        // (Each picture's file read: the path it is held under is the
        // reader's own.)
        let compared = |runs: &[Run]| {
            let mut runs = runs.to_vec();
            for r in &mut runs {
                if let Some(p) = &mut r.style.picture {
                    p.path = format!("{:?}", std::fs::read(&p.path).unwrap()).into();
                }
            }
            runs
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Sample.rtf");
        let Outcome::Saved { .. } = run(&d, &job(&path, Saved::Rich, &d, false), &entry::System) else { panic!("not saved") };
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(olo_richtext::check_mark(&bytes, &|| false), Ok(()), "the mark of a file StyledEdit wrote");
        let read = doc::load(&path).unwrap();
        assert_eq!(read.marked, Some(true));
        assert_eq!(read.text, d.text);
        assert_eq!(read.paras.as_deref(), Some(&d.paras[..]));
        assert_eq!(read.page, d.page);
        let as_doc = |text: &str, runs: Vec<Run>| doc::Doc::with_paras(text.to_owned(), Some(runs), None).runs().to_vec();
        assert_eq!(compared(&as_doc(&read.text, read.runs.clone().unwrap())), compared(&as_doc(&d.text, d.runs.clone())));
        // Exported (as File ▸ Export makes it): each picture where it was
        // in its line, its description kept.
        for (format, write, read) in [
            ("Word", olo_richtext::write_docx as fn(&olo_richtext::Document) -> Result<Vec<u8>, String>, olo_richtext::read_docx as fn(&[u8]) -> Result<olo_richtext::Document, String>),
            ("OpenDocument", olo_richtext::write_odt, olo_richtext::read_odt),
            ("Rich Text", olo_richtext::write_rtf, olo_richtext::read_rtf),
        ] {
            let exported = write(&convert::with_page(convert::to_rich(&d.text, &d.runs, &d.paras, d.align), d.page.as_ref())).unwrap();
            let (text, runs, _) = convert::from_rich(read(&exported).unwrap()).unwrap();
            assert_eq!(text, d.text, "{format}");
            let alts: Vec<_> = runs.iter().filter_map(|r| r.style.picture.as_ref()).map(|p| p.alt.as_str()).collect();
            assert_eq!(alts, ["A printer"; 14], "{format}");
        }
    }

    /// Saved as Markdown, a document's pictures are put in “NAME
    /// pictures” beside it as files a person can see, and linked there
    /// (design ruling 5): one with a file of its own keeps that file's
    /// name, one held for the document becomes “Picture N” with its
    /// kind's extension, a name with other bytes is passed by and one with
    /// the same bytes used, the same picture twice is one file, one
    /// already there is linked where it is, and one that can't be read is
    /// left out with its description. The file reads back with every
    /// picture found.
    #[test]
    fn a_markdown_save_puts_its_pictures_in_a_folder_beside_it() {
        let dir = tempfile::tempdir().unwrap();
        let (printer, other) = (std::fs::read(PRINTER).unwrap(), other_picture());
        let from = dir.path().join("from");
        let folder = dir.path().join("Notes pictures");
        std::fs::create_dir_all(&from).unwrap();
        std::fs::create_dir_all(&folder).unwrap();
        let beach = from.join("beach.png");
        let held = from.join(format!("held-{}.png", "a".repeat(64)));
        let older = from.join("0123456789abcdef.png");
        // (A name with what a link must write as %XX: read back, it is
        // the same file.)
        let sea = from.join("sea (2) 100%.png");
        for (path, bytes) in
            [(&beach, &printer), (&held, &other), (&older, &printer), (&sea, &other), (&folder.join("beach.png"), &other), (&folder.join("kept.png"), &printer), (&folder.join("alias.png"), &other)]
        {
            std::fs::write(path, bytes).unwrap();
        }
        // (A link elsewhere to a picture in the folder, named as another
        // picture there is.)
        let alias = from.join("alias.png");
        std::os::unix::fs::symlink(folder.join("kept.png"), &alias).unwrap();
        let bold = Run { len: 1, style: Style { bold: true, ..Style::default() } };
        let runs = vec![
            picture(&beach, "beach"),
            picture(&held, "a chart"),
            picture(&older, "a printer"),
            picture(&beach, "beach"),
            picture(&from.join("gone.png"), "lost"),
            bold,
            picture(&folder.join("kept.png"), "kept"),
            picture(&alias, "alias"),
            picture(&sea, "sea"),
        ];
        let d = document(runs, None);
        let path = dir.path().join("Notes.md");
        let Outcome::Saved { text: Some(md), .. } = run(&d, &job(&path, Saved::Markdown, &d, false), &entry::System) else { panic!("not saved") };
        let mut names: Vec<_> = std::fs::read_dir(&folder).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        assert_eq!(names, ["Picture 1.png", "Picture 2.png", "alias.png", "beach 2.png", "beach.png", "kept.png", "sea (2) 100%.png"]);
        assert_eq!(std::fs::read(folder.join("beach 2.png")).unwrap(), printer);
        assert_eq!(std::fs::read(folder.join("Picture 1.png")).unwrap(), other);
        assert_eq!(std::fs::read(folder.join("Picture 2.png")).unwrap(), printer);
        assert_eq!(
            md,
            "![beach](Notes%20pictures/beach%202.png)![a chart](Notes%20pictures/Picture%201.png)![a printer](Notes%20pictures/Picture%202.png)![beach](Notes%20pictures/beach%202.png)**x**![kept](Notes%20pictures/kept.png)![alias](Notes%20pictures/kept.png)![sea](Notes%20pictures/sea%20%282%29%20100%25.png)\n"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), md);
        let (_, runs, _) = convert::from_markdown_in(&md, Some(dir.path()));
        let found: Vec<_> = runs.iter().filter_map(|r| r.style.picture.as_ref()).map(|p| std::fs::read(&p.path).unwrap()).collect();
        assert_eq!(found, [&printer, &other, &printer, &printer, &printer, &printer, &other].map(Clone::clone));
        // Saved again, nothing more is added.
        let Outcome::Saved { .. } = run(&d, &Job { road: Road::Replace(Identity::at(&path).unwrap()), ..job(&path, Saved::Markdown, &d, false) }, &entry::System) else { panic!("not saved again") };
        assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 7);
    }

    #[test]
    fn a_saved_markdown_link_finds_its_picture_after_a_language_change() {
        if crate::pictures::tests::own_cache("saving::tests::a_saved_markdown_link_finds_its_picture_after_a_language_change").is_some() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Reiseplan.md");
        let png = std::fs::read(PRINTER).unwrap();
        let held = crate::pictures::hold(&png).unwrap();
        let d = document(vec![picture(&held, "Zug")], None);
        olo_kit::words::set("de");
        let Outcome::Saved { text: Some(md), .. } = run(&d, &job(&path, Saved::Markdown, &d, false), &entry::System) else { panic!("not saved") };
        let expected = dir.path().join("Bilder zu Reiseplan/Bild 1.png");
        assert_eq!(std::fs::read(&expected).unwrap(), png);
        olo_kit::words::set("en");
        let (_, runs, _) = convert::from_markdown_in(&md, Some(dir.path()));
        assert_eq!(runs[0].style.picture.as_ref().unwrap().path, expected);
    }

    /// A Markdown save puts in its folder only the pictures its note
    /// could read: a file that starts as a PNG does but has no size is
    /// left out, in the folder or not, as the note said, and so is a held
    /// picture whose name now leads to another picture in the folder. A
    /// picture already in the folder under a name that isn't UTF-8 is
    /// copied in under its own name, never linked by a name that is
    /// another file's.
    #[test]
    fn a_markdown_saves_pictures_are_the_ones_its_note_read() {
        use std::os::unix::ffi::OsStrExt as _;
        if crate::pictures::tests::own_cache("saving::tests::a_markdown_saves_pictures_are_the_ones_its_note_read").is_some() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let (printer, other) = (std::fs::read(PRINTER).unwrap(), other_picture());
        let from = dir.path().join("from");
        let folder = dir.path().join("Notes pictures");
        std::fs::create_dir_all(&from).unwrap();
        std::fs::create_dir_all(&folder).unwrap();
        let stub = b"\x89PNG";
        std::fs::write(from.join("stub.png"), stub).unwrap();
        std::fs::write(folder.join("stub.png"), stub).unwrap();
        let cafe = folder.join(std::ffi::OsStr::from_bytes(b"Caf\xe9.png"));
        std::fs::write(&cafe, &printer).unwrap();
        std::fs::write(folder.join("Caf\u{FFFD}.png"), &other).unwrap();
        let link = from.join("cafe.png");
        std::os::unix::fs::symlink(&cafe, &link).unwrap();
        // (A held name, its hash this test's own, made a link to another
        // picture in the folder.)
        std::fs::write(folder.join("Other.png"), &other).unwrap();
        let sum: String = <sha2::Sha256 as sha2::Digest>::digest(format!("never held {}", std::process::id())).iter().map(|b| format!("{b:02x}")).collect();
        std::fs::create_dir_all(crate::pictures::holding()).unwrap();
        let swapped = crate::pictures::holding().join(format!("held-{sum}.png"));
        let _ = std::fs::remove_file(&swapped);
        std::os::unix::fs::symlink(folder.join("Other.png"), &swapped).unwrap();
        let bold = Run { len: 1, style: Style { bold: true, ..Style::default() } };
        let runs = vec![picture(&from.join("stub.png"), "out"), picture(&folder.join("stub.png"), "in"), bold, picture(&link, "cafe"), picture(&swapped, "swapped")];
        let d = document(runs, None);
        let path = dir.path().join("Notes.md");
        let job = job(&path, Saved::Markdown, &d, false);
        assert!(matches!(&job.shown, Some(Loss::Markdown(lost)) if lost.contains(&keeps::Lost::Unreadable)), "{:?}", job.shown);
        let Outcome::Saved { text: Some(md), .. } = run(&d, &job, &entry::System) else { panic!("not saved") };
        std::fs::remove_file(&swapped).unwrap();
        assert_eq!(md, "**x**![cafe](Notes%20pictures/cafe.png)\n");
        assert_eq!(std::fs::read(folder.join("cafe.png")).unwrap(), printer);
        assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 5, "only the copy was added");
    }

    /// The system's calls, with another save to the same name made as
    /// this one's file is about to go in.
    struct Meanwhile(std::cell::RefCell<Option<Box<dyn FnOnce()>>>);

    impl Calls for Meanwhile {
        fn rename(&self, dir: std::os::fd::BorrowedFd, from: &std::ffi::OsStr, to: &std::ffi::OsStr, how: entry::How) -> io::Result<()> {
            entry::System.rename(dir, from, to, how)
        }

        fn link(&self, dir: std::os::fd::BorrowedFd, from: &std::ffi::OsStr, to: &std::ffi::OsStr) -> io::Result<()> {
            entry::System.link(dir, from, to)
        }

        fn unlink(&self, dir: std::os::fd::BorrowedFd, name: &std::ffi::OsStr) -> io::Result<()> {
            entry::System.unlink(dir, name)
        }

        fn before(&self, step: entry::Step) {
            if step == entry::Step::Put
                && let Some(save) = self.0.borrow_mut().take()
            {
                save();
            }
        }
    }

    /// Two windows save to one Markdown name at once. The first puts its
    /// picture in the folder; the second, saving meanwhile, links that
    /// file and writes the name. The first is then refused (the file
    /// changed), and the picture it added stays, the second's link to it
    /// whole. A refused save removes nothing from the folder.
    #[test]
    fn a_refused_markdown_save_leaves_the_picture_another_save_links() {
        let dir = tempfile::tempdir().unwrap();
        let beach = dir.path().join("beach.png");
        std::fs::copy(PRINTER, &beach).unwrap();
        let path = dir.path().join("Notes.md");
        std::fs::write(&path, "old").unwrap();
        let first = document(vec![picture(&beach, "beach"), Run { len: 1, style: Style::default() }], None);
        let second = document(vec![Run { len: 2, style: Style::default() }, picture(&beach, "beach")], None);
        let (at, other) = (path.clone(), second.clone());
        let meanwhile = Meanwhile(std::cell::RefCell::new(Some(Box::new(move || {
            let job = Job { road: Road::Replace(Identity::at(&at).unwrap()), ..job(&at, Saved::Markdown, &other, false) };
            assert!(matches!(run(&other, &job, &entry::System), Outcome::Saved { .. }), "the second save wasn't made");
        }))));
        let job = Job { road: Road::Replace(Identity::at(&path).unwrap()), ..job(&path, Saved::Markdown, &first, false) };
        let Outcome::Refused(Refused::Changed { .. }, _, _) = run(&first, &job, &meanwhile) else { panic!("the first save wasn't refused") };
        assert!(meanwhile.0.borrow().is_none());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "xx![beach](Notes%20pictures/beach.png)\n");
        let folder = dir.path().join("Notes pictures");
        assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 1);
        assert_eq!(std::fs::read(folder.join("beach.png")).unwrap(), std::fs::read(PRINTER).unwrap());
    }

    /// A held picture another program changed in the cache since the
    /// note was worked out (other bytes, the same size) can't be put in
    /// the folder, and the save says so as the note does: a Markdown save
    /// that wasn't told writes nothing, where it dropped the picture.
    #[test]
    fn a_held_picture_changed_since_the_note_stops_a_markdown_save() {
        if crate::pictures::tests::own_cache("saving::tests::a_held_picture_changed_since_the_note_stops_a_markdown_save").is_some() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let held = crate::pictures::hold(&other_picture()).unwrap();
        let d = document(vec![picture(&held, "a chart")], None);
        let path = dir.path().join("Notes.md");
        let before = job(&path, Saved::Markdown, &d, false);
        assert_eq!(before.shown, Some(Loss::Markdown(vec![keeps::Lost::PictureSizes])));
        let mut white = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(2, 2, image::Rgb([255, 255, 255]))).write_to(&mut white, image::ImageFormat::Png).unwrap();
        std::fs::write(&held, white.into_inner()).unwrap();
        let Outcome::Loses(k) = run(&d, &before, &entry::System) else { panic!("saved without the picture") };
        assert_eq!(k.markdown, [keeps::Lost::Unreadable]);
        assert!(!path.exists());
    }

    /// A code block keeps only text: a Code paragraph's bold word and
    /// link are named in the note (“styles and links in code”), and their
    /// words stay in the fence. One holding a picture is written as an
    /// ordinary paragraph, its text in code spans and its picture linked
    /// from the folder, and the note names nothing (design ruling on
    /// finding 15). Before, the fence dropped them without a word, and
    /// wrote the picture as U+FFFC.
    #[test]
    fn a_code_paragraph_keeps_its_words_and_its_pictures() {
        let dir = tempfile::tempdir().unwrap();
        let code = |runs: Vec<Run>, text: &str| Document { text: text.into(), paras: vec![Para { kind: crate::doc::Kind::Code, ..Para::default() }], ..document(runs, None) };
        let mono = Style { family: doc::MONOSPACE.into(), ..Style::default() };
        let marked = |s: Style| Run { len: 0, style: Style { family: doc::MONOSPACE.into(), ..s } };
        let runs = vec![
            Run { len: 4, style: mono.clone() },
            Run { len: 1, ..marked(Style { bold: true, ..Style::default() }) },
            Run { len: 3, style: mono.clone() },
            Run { len: 3, ..marked(Style { link: Some("https://example.org/map".into()), color: Some(convert::LINK), underline: true, ..Style::default() }) },
            Run { len: 1, style: mono.clone() },
        ];
        let d = code(runs, "let x = map;");
        let path = dir.path().join("Code.md");
        let said = job(&path, Saved::Markdown, &d, false);
        assert_eq!(said.shown, Some(Loss::Markdown(vec![keeps::Lost::CodeStyles])));
        assert!(matches!(run(&d, &Job { shown: None, ..said.clone() }, &entry::System), Outcome::Loses(_)));
        let Outcome::Saved { text: Some(md), .. } = run(&d, &said, &entry::System) else { panic!("not saved") };
        assert_eq!(md, "```\nlet x = map;\n```\n");

        let beach = dir.path().join("beach.png");
        std::fs::copy(PRINTER, &beach).unwrap();
        let mut seen = picture(&beach, "beach");
        if let Some(p) = seen.style.picture.as_mut() {
            (p.width, p.height) = (12.0, 12.0);
        }
        let d = code(vec![Run { len: 5, style: mono }, seen], "code \u{FFFC}");
        let path = dir.path().join("Shown.md");
        let said = job(&path, Saved::Markdown, &d, false);
        assert_eq!(said.shown, None);
        let Outcome::Saved { text: Some(md), .. } = run(&d, &said, &entry::System) else { panic!("not saved") };
        assert_eq!(md, "`code` ![beach](Shown%20pictures/beach.png)\n");
        assert_eq!(std::fs::read(dir.path().join("Shown pictures/beach.png")).unwrap(), std::fs::read(PRINTER).unwrap());
    }

    /// A Markdown or code window's text is written as it is, a U+FFFC in
    /// it too (it has no pictures), and so is a styled window's U+FFFC
    /// that holds no picture (pasted text). Before, Save As dropped it,
    /// and the window said it was saved.
    #[test]
    fn a_source_windows_text_is_written_whole() {
        let dir = tempfile::tempdir().unwrap();
        let source = Document { generation: 1, text: "Object \u{FFFC} here".into(), utf8_bom: false, runs: Vec::new(), paras: Vec::new(), align: Align::Left, wrap: true, page: None };
        let bold = Run { len: source.text.len(), style: Style { bold: true, ..Style::default() } };
        let styled = Document { utf8_bom: true, runs: vec![bold], ..source.clone() };
        for (name, d) in [("Source.md", source), ("Styled.txt", styled)] {
            let path = dir.path().join(name);
            // (The bold goes, as Plain Text's note said.)
            let Outcome::Saved { text: Some(text), .. } = run(&d, &job(&path, Saved::Plain, &d, false), &entry::System) else { panic!("{name}") };
            assert_eq!(text, d.text);
            let expected = if d.utf8_bom { "\u{feff}Object \u{FFFC} here" } else { "Object \u{FFFC} here" };
            assert_eq!(std::fs::read_to_string(&path).unwrap(), expected, "{name}");
            let path = dir.path().join(format!("All-{name}"));
            let job = RowJob { to: RowTo::InPlace { path: path.clone(), known: None }, rich: false, promised: Arc::default() };
            assert!(matches!(row(&d, &job, &entry::System, &|| false), RowOutcome::Saved { .. }));
            assert_eq!(std::fs::read_to_string(&path).unwrap(), expected, "Save All {name}");
        }
    }

    /// The save is the authority on what is lost: a format that would
    /// lose more than the Save panel's note said writes nothing, and nor
    /// does one whose header and footer this folder can't keep beside the
    /// file when the note didn't say so (design ruling 4). Said, they go.
    #[test]
    fn a_save_writes_nothing_its_note_did_not_warn_of() {
        let dir = tempfile::tempdir().unwrap();
        crate::doc::testing::refuse_attributes_in(dir.path());
        let path = dir.path().join("Minutes.md");
        let coloured = Run { len: 6, style: Style { color: Some([200, 0, 0]), ..Style::default() } };
        let d = document(vec![coloured.clone()], None);
        let quiet = Job { shown: None, ..job(&path, Saved::Markdown, &d, false) };
        assert!(matches!(run(&d, &quiet, &entry::System), Outcome::Loses(_)));
        assert!(matches!(run(&d, &job(&path, Saved::Markdown, &d, false), &entry::System), Outcome::Saved { .. }));
        let page = doc::Page { header: [String::new(), "Minutes".into(), String::new()], ..doc::Page::default() };
        let headed = document(vec![coloured], Some(page));
        let other = dir.path().join("Minutes 2.md");
        let unsaid = job(&other, Saved::Markdown, &headed, false);
        assert!(matches!(run(&headed, &unsaid, &entry::System), Outcome::PageNotKept { here, .. } if here == dir.path().canonicalize().unwrap()));
        assert!(!other.exists());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1, "a draft left behind");
        let said = job(&other, Saved::Markdown, &headed, true);
        assert!(matches!(run(&headed, &said, &entry::System), Outcome::Saved { written: doc::Written { page: doc::PageKept::NotHere, .. }, .. }));
        assert_eq!(std::fs::read_to_string(&other).unwrap(), "xxxxxx\n");
        // A header and footer cleared to print no page number is one too,
        // in the note as at the save: said, the save goes ahead.
        let blank = document(vec![Run { len: 5, style: Style::default() }], Some(doc::Page::default()));
        let third = dir.path().join("Minutes 3.md");
        for format in [Saved::Markdown, Saved::Plain] {
            assert!(matches!(run(&blank, &job(&third, format, &blank, false), &entry::System), Outcome::PageNotKept { .. }), "{format:?}");
            let said = Job { page_may_go: true, ..job(&third, format, &blank, true) };
            assert!(said.shown.is_some(), "{format:?}: the note didn’t name them");
            assert!(matches!(run(&blank, &said, &entry::System), Outcome::Saved { .. }), "{format:?}");
            std::fs::remove_file(&third).unwrap();
        }
    }
}

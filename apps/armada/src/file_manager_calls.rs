//! What a File Manager asks of a host's folders stream besides its listings: the changes a
//! person makes (#169), Get Info's details and Quick Look's download (#183), and Find.
//! Each is a person's: the stream is a person's (`open_folders`), and the daemon refuses
//! every one of these from an agent.

use olo_armada_proto::files::home_upload::Choice;
use olo_folder_view::find::{FindSource, Search};

use super::*;

/// What a change says as it goes.
pub(crate) enum Going {
    /// How far it has gone: items and bytes done, of how many (once counted).
    Working { files: u64, bytes: u64, total_files: Option<u64>, total_bytes: Option<u64> },
    /// Names taken where it goes: its answer is asked of the person.
    Conflicts(Vec<fo::Conflict>),
}

/// How a change ended.
pub(crate) enum Ended {
    /// What it placed (moved, copied, put back; nothing for a removal), what it passed
    /// over, an item moved whose original partly stayed, why it stopped partway where it did,
    /// how many items it removed, which of the receipts asked are of nothing in the Trash any
    /// more, and what an Empty Trash did to items there still.
    Done { placed: Vec<fo::Placed>, skipped: Vec<String>, left: Option<String>, stopped: Option<fo::Stopped>, removed: u64, gone: Vec<u32>, relinked: Vec<fo::Relinked> },
    /// Items put in the Trash, a receipt each.
    Trashed { receipts: Vec<fo::TrashReceipt>, stopped: Option<fo::Stopped> },
    /// An item renamed: its path from home now, and its identity.
    Renamed { path: String, ident: Option<fo::Ident> },
    /// Refused before anything was done: the host's code for why (none: it wasn't asked),
    /// and in words.
    Refused(String, String),
    /// The stream ended or went silent: what it did isn't known.
    Lost(String),
}

impl Ended {
    /// Stopped before anything was done.
    fn stopped(why: fo::Stopped) -> Ended {
        Ended::Done { placed: Vec::new(), skipped: Vec::new(), left: None, stopped: Some(why), removed: 0, gone: Vec::new(), relinked: Vec::new() }
    }
}

/// Change `ask` of `scope`'s home, run to its end on this thread: what it says as it goes
/// told to `going` (which answers a conflict with the person's choice), stopped where
/// `stop` is set (`wake` rung with it). Stopped partway, the host says what it did, and
/// that is waited for: Undo takes back even a change stopped.
pub(crate) fn change(scope: &Scope, ask: impl FnOnce(u64) -> Ask, stop: &AtomicBool, wake: &CancelWake, mut going: impl FnMut(Going) -> Choice) -> Ended {
    let session = scope.session();
    // (Stopped while the stream was opened: nothing is asked.)
    if stop.load(Ordering::Acquire) {
        return Ended::stopped(fo::Stopped { code: "stopped".into(), words: String::new(), removal: None });
    }
    let session = match session {
        Ok(session) => session,
        Err(why) => return Ended::Refused(String::new(), why),
    };
    let asked = match session.ask(ask) {
        Ok(asked) => asked,
        Err(why) => return Ended::Refused(String::new(), why),
    };
    let mut stopping = false;
    // (What came in parts, till the line they are of.)
    let (mut some_names, mut some_placed, mut some_skipped, mut some_receipts, mut some_relinked) = (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
    loop {
        let said = match asked.next((!stopping).then_some(stop), (!stopping).then_some(wake)) {
            Ok(said) => said,
            // (Stop sent: what it did comes next.)
            Err(_) if !stopping && stop.load(Ordering::Acquire) => {
                stopping = true;
                continue;
            }
            Err(why) => return Ended::Lost(why),
        };
        match said {
            Said::Working { files, bytes, total_files, total_bytes, .. } => {
                going(Going::Working { files, bytes, total_files, total_bytes });
            }
            Said::Part { names, placed, skipped, receipts, relinked, .. } => {
                some_names.extend(names);
                some_placed.extend(placed);
                some_skipped.extend(skipped);
                some_receipts.extend(receipts);
                some_relinked.extend(relinked);
            }
            Said::Conflicts { names, .. } => {
                some_names.extend(names);
                let names = std::mem::take(&mut some_names);
                let choice = if stopping { Choice::Stop } else { going(Going::Conflicts(names)) };
                let _ = session.say(&Ask::Choose { id: asked.id, choice });
            }
            Said::Done { placed, skipped, left, stopped, removed, gone, relinked, .. } => {
                some_placed.extend(placed);
                some_skipped.extend(skipped);
                some_relinked.extend(relinked);
                return Ended::Done { placed: some_placed, skipped: some_skipped, left, stopped, removed, gone, relinked: some_relinked };
            }
            Said::Trashed { receipts, stopped, .. } => {
                some_receipts.extend(receipts);
                return Ended::Trashed { receipts: some_receipts, stopped };
            }
            Said::Renamed { path, ident, .. } => return Ended::Renamed { path, ident },
            Said::Refused { code, words, .. } if code == "stopped" => return Ended::stopped(fo::Stopped { code, words, removal: None }),
            Said::Refused { code, words, .. } => return Ended::Refused(code, olo_kit_base::words::of_said(&words)),
            _ => {}
        }
    }
}

/// `path` (a view's, `armada://HOST/~/…`) of `host`'s.
fn rex_of(host: &str, path: &Path) -> Result<RexPath, String> {
    RexPath::from_remote_path(path).filter(|r| r.scheme == RemoteScheme::Armada && r.host == host).ok_or_else(|| olo_kit::tr!("Only your home on this host can be shown here.").to_owned())
}

/// `path` (a view's, of `host`'s home) as the host's stream names it: from home. (Nothing
/// is asked of the host: this is the window's to call.)
pub(crate) fn relative(host: &str, path: &Path) -> Result<String, String> {
    link(host)?.relative(&rex_of(host, path)?)
}

/// `paths` (a view's items) as a change of `host`'s names them, each with its identity as
/// the view shows it: or why one can't be, `outside` where it isn't in the home.
pub(crate) fn sources(host: &str, paths: &[PathBuf], outside: &'static str) -> Result<Vec<fo::Source>, String> {
    let link = link(host)?;
    let of = |path: &PathBuf| {
        let rex = rex_of(host, path).ok().filter(|rex| link.relative(rex).is_ok()).ok_or_else(|| olo_kit::words::tr(outside).to_owned())?;
        link.item(&rex)
    };
    paths.iter().map(of).collect()
}

/// `paths` cut in a view of `host`'s home, as a change names them, each by its identity as
/// its row showed it (`shown`): what the host has said since may be of another that took its
/// name. One the row had none of is refused: it couldn't be told from another.
pub(crate) fn cut_sources(host: &str, paths: &[PathBuf], shown: &[Entry]) -> Result<Vec<fo::Source>, String> {
    let mut items = sources(host, paths, crate::home_ops::NOT_COPIED_HERE)?;
    let shown: HashMap<&Path, _> = shown.iter().filter_map(|entry| Some((entry.path.as_path(), entry.ident?))).collect();
    for (item, path) in items.iter_mut().zip(paths) {
        let (dev, ino) = *shown.get(path.as_path()).ok_or_else(|| crate::home_download::not_the_one(&olo_folder_view::fs::leaf_name(path)))?;
        item.ident = Some(fo::Ident { dev, ino });
    }
    Ok(items)
}

/// The folder made at `path` (a view's) of `host`'s, taken once: what Undo of it takes back,
/// and nothing else that has its name by then.
pub(crate) fn made(host: &str, path: &Path) -> Option<fo::Source> {
    let link = link(host).ok()?;
    let ident = link.made.lock().unwrap_or_else(|e| e.into_inner()).remove(path)?;
    Some(fo::Source { path: relative(host, path).ok()?, ident: Some(ident) })
}

/// `paths` (views' items, whose folders changed) looked at again, each of their folders
/// listed once, and how each is told to every window. (On a worker. Nothing is followed for
/// it: what a view shows is already.)
pub(crate) fn reread(paths: Vec<PathBuf>) {
    let mut folders: HashMap<PathBuf, Vec<PathBuf>> = HashMap::new();
    for path in paths {
        if let Some(dir) = path.parent() {
            folders.entry(dir.to_owned()).or_default().push(path);
        }
    }
    for (dir, paths) in folders {
        let Some(rex) = RexPath::from_remote_path(&dir).filter(|r| r.scheme == RemoteScheme::Armada) else { continue };
        let Ok(link) = link(&rex.host) else { continue };
        let listed = match session_of(&link).and_then(|session| Armada::items(&link.scope, &session, &rex, true, None, None)) {
            Ok(listed) => listed.entries,
            // (The folder gone, what was in it is. One that can't be read now says nothing.)
            Err(_) if Armada::looked_at(&rex, None, None).is_ok_and(|at| !at.exists) => Vec::new(),
            Err(_) => continue,
        };
        let mut now: HashMap<PathBuf, Entry> = listed.into_iter().map(|entry| (entry.path.clone(), entry)).collect();
        let changes = paths.into_iter().map(|path| Change::Item { dir: dir.clone(), entry: now.remove(&path), path }).collect();
        tell(Told::Changed(link.scope.clone(), Arc::new(changes)));
    }
}

/// A path the host said (from home) as a view's path has it.
pub(crate) fn view_of(host: &str, from: &str) -> PathBuf {
    at(host, &from_home(from)).to_path_buf()
}

/// Whether the stream of `scope`'s host can be reached now.
pub(crate) fn reached(scope: &Scope) -> bool {
    scope.link().is_ok_and(|l| !l.reconnecting.load(Ordering::Acquire))
}

/// What is in the Trash of `scope`'s host now, hidden items too: each as Empty Trash names
/// it, also one the host can't tell the visit of.
pub(crate) fn in_trash(scope: &Scope) -> Result<Vec<fo::Trashed>, String> {
    let session = scope.session()?;
    let asked = session.ask(|id| Ask::List { id, dir: fo::TRASH_FILES.into(), hidden: true })?;
    let mut there = Vec::new();
    loop {
        match asked.next(None, None)? {
            Said::Items { items, .. } => there.extend(items.iter().map(FolderItem::trashed)),
            // (Every host whose Trash can be emptied says each item's identity.)
            Said::Listed { .. } => return there.into_iter().collect::<Option<_>>().ok_or_else(|| olo_kit::tr!("The host gave an unexpected reply.").to_owned()),
            // (Nothing was ever put in it: it isn't there.)
            Said::Refused { words, .. } => {
                return match info(&session, fo::TRASH_FILES.into(), None, None) {
                    Ok((_, None)) => Ok(Vec::new()),
                    _ => Err(olo_kit_base::words::of_said(&words)),
                };
            }
            _ => {}
        }
    }
}

/// What Get Info shows of `path`, an item of `scope`'s host, besides its listing.
pub(crate) fn details(scope: &Scope, path: &Path) -> Result<olo_folder_view::info::Details, String> {
    let link = scope.link()?;
    let from = link.item(&rex_of(&scope.host, path)?)?.path;
    let session = session_of(&link)?;
    let asked = session.ask(|id| Ask::Stat { id, path: from, details: true })?;
    let when = |ms: Option<i64>| ms.and_then(|ms| u64::try_from(ms).ok()).map(|ms| SystemTime::UNIX_EPOCH + Duration::from_millis(ms));
    loop {
        match asked.next(None, None)? {
            Said::Info { item, details, .. } => {
                let d = details.unwrap_or_default();
                let owner = match (d.owner, d.group) {
                    (Some(user), Some(group)) => Some(format!("{user} · {group}")),
                    (user, group) => user.or(group),
                };
                return Ok(olo_folder_view::info::Details {
                    created: when(d.created_ms),
                    owner,
                    items: d.items.map(|n| (n, d.more)),
                    trashed: d.trashed_from.map(|from| (from, when(d.deleted_ms))),
                    link: item.and_then(|i| i.link),
                });
            }
            Said::Refused { words, .. } => return Err(olo_kit_base::words::of_said(&words)),
            _ => {}
        }
    }
}

/// A FILES stream to `scope`'s host that asked a download (`HomeTake`).
pub(crate) fn take_stream(scope: &Scope) -> Result<UnixStream, String> {
    let link = scope.link()?;
    let stream = link.conn.open_files(FileAsk::HomeTake {})?;
    let _ = stream.set_read_timeout(Some(HOST_SILENT));
    Ok(stream)
}

/// Whether the item `name` of `kind` is a program, which is never downloaded to be looked
/// at: an application, or an executable but for a script, which is text whether or not it
/// may be run.
pub(crate) fn is_program(name: &str, kind: olo_kit_base::files::Kind) -> bool {
    use olo_kit_base::files::Kind;
    let script = || Path::new(name).extension().is_some_and(|ext| ["sh", "py", "pl", "rb", "lua"].iter().any(|s| ext.eq_ignore_ascii_case(s)));
    kind == Kind::Application || (kind == Kind::Executable && !script())
}

/// What a Quick Look download is told and heeds: how far it has come, and Stop.
pub(crate) struct Fetching {
    pub stop: AtomicBool,
    /// Its stream while it reads: shut by Stop, so a read waiting ends at once.
    stream: Mutex<Option<UnixStream>>,
}

impl Fetching {
    pub(crate) fn new() -> Arc<Fetching> {
        Arc::new(Fetching { stop: AtomicBool::new(false), stream: Mutex::new(None) })
    }

    pub(crate) fn stop(&self) {
        self.stop.store(true, Ordering::Release);
        if let Some(stream) = self.stream.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }
}

/// The file at `path` on `scope`'s host (a file, never a program, at most `most` bytes) copied
/// whole into a folder of its own in `into` (Quick Look's: folders `0700`, files `0600`),
/// under its own name, checked against the host's SHA-256 of it; `tick` told the bytes
/// come of how many as they come. Stopped, or not whole, nothing of it is kept.
pub(crate) fn fetch_for_look(scope: &Scope, path: &Path, into: &Path, most: u64, fetching: &Fetching, tick: &mut dyn FnMut(u64, u64)) -> Result<PathBuf, String> {
    let link = scope.link()?;
    let session = session_of(&link)?;
    let (from, item) = info(&session, link.item(&rex_of(&scope.host, path)?)?.path, Some(&fetching.stop), None)?;
    let item = item.ok_or_else(|| olo_kit::tr!("It isn’t there any more.").to_owned())?;
    if item.kind != ItemKind::File {
        return Err(olo_kit::tr!("Only a file can be shown in Quick Look.").to_owned());
    }
    if is_program(&item.name, olo_kit_base::files::kind_for_name(&item.name, false, item.mode)) {
        return Err(a_program());
    }
    if item.size > most {
        return Err(LARGER.to_owned());
    }
    room_for(into, &item.name, item.size).map_err(|_| NO_ROOM.to_owned())?;
    let stream = link.conn.open_files(FileAsk::HomeGet { path: from })?;
    let _ = stream.set_read_timeout(Some(HOST_SILENT));
    *fetching.stream.lock().unwrap_or_else(|e| e.into_inner()) = stream.try_clone().ok();
    if fetching.stop.load(Ordering::Acquire) {
        fetching.stop();
    }
    let mut from = BufReader::new(stream);
    let answer = read_answer(&mut from)?;
    if !answer.ok {
        return Err(olo_kit_base::words::of_said(&answer.why()));
    }
    if answer.size > most {
        return Err(LARGER.to_owned());
    }
    room_for(into, &item.name, answer.size).map_err(|_| NO_ROOM.to_owned())?;
    // (A folder of its own, so the Viewer shows the name the host calls it by.)
    let folder = into.join(olo_armada_proto::new_id());
    let dest = folder.join(sanitized(&item.name));
    let got = (|| -> Result<(), String> {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&folder).map_err(|e| e.to_string())?;
        let mut file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(&dest).map_err(|e| e.to_string())?;
        let mut hash = sha2::Sha256::new();
        let (mut got, mut buf) = (0u64, vec![0u8; 64 * 1024]);
        tick(0, answer.size);
        while got < answer.size {
            if fetching.stop.load(Ordering::Acquire) {
                return Err("stopped".into());
            }
            let want = usize::try_from((answer.size - got).min(buf.len() as u64)).unwrap_or(buf.len());
            let n = from.read(&mut buf[..want]).map_err(|e| e.to_string())?;
            if n == 0 {
                return Err(olo_kit::tr!("The connection to this host ended.").to_owned());
            }
            hash.update(&buf[..n]);
            file.write_all(&buf[..n]).map_err(|e| e.to_string())?;
            got += n as u64;
            tick(got, answer.size);
        }
        let last = read_answer(&mut from)?;
        let ours: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
        if !last.ok {
            return Err(olo_kit_base::words::of_said(&last.why()));
        }
        if last.size != answer.size || last.sha256.as_deref() != Some(ours.as_str()) {
            return Err(olo_kit::tr!("the host’s copy isn’t what was sent (its size or its SHA-256 differs)").to_owned());
        }
        Ok(())
    })();
    fetching.stream.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Err(why) = got {
        let _ = std::fs::remove_dir_all(&folder);
        return Err(why);
    }
    // (Whether opening it would run it, as `open` asks of its copy, isn't asked: the copy
    // can't be run, and a look that only shows opens it with nothing. A script is read.)
    Ok(dest)
}

/// Said by [`fetch_for_look`] where this computer hasn't room for the file: Quick Look
/// shows it as it is, in words of its own.
pub(crate) const NO_ROOM: &str = "no room";

/// Said by [`fetch_for_look`] where the file is larger than `most`: one that grew past
/// what Quick Look downloads by itself waits to be asked for.
pub(crate) const LARGER: &str = "larger";

/// That host `name` (none: this computer) isn't connected.
pub(crate) fn not_connected(name: Option<&str>) -> String {
    match name {
        Some(name) => olo_kit::tr!("Not connected to {}.", name),
        None => olo_kit::tr!("Not connected to this computer.").to_owned(),
    }
}

/// Find on a host's home, through its stream: in home, or in the folder the File Manager
/// it was opened from shows. Of one connection: never of another computer that has the
/// host's name since.
pub(crate) struct HostFind {
    pub scope: Scope,
    /// The host's name for a sentence about it (none: this computer).
    pub name: Option<String>,
    /// The folder the File Manager showed and its name, where it is inside home but not
    /// home itself.
    pub here: Option<(String, PathBuf)>,
}

impl FindSource for HostFind {
    fn places(&self) -> Vec<(String, PathBuf)> {
        let home = match &self.name {
            Some(host) => olo_kit::tr!("Home on {}", host),
            None => olo_kit::words::tr("Home").to_owned(),
        };
        let mut places = vec![(home, home_of(&self.scope.host))];
        if let Some((folder, path)) = &self.here {
            let named = match &self.name {
                Some(host) => olo_kit::tr!("{} on {}", folder, host),
                None => folder.clone(),
            };
            places.push((named, path.clone()));
        }
        places
    }

    fn unable(&self) -> Option<String> {
        (!reached(&self.scope)).then(|| not_connected(self.name.as_deref()))
    }

    fn host(&self) -> Option<String> {
        Some(self.name.clone().unwrap_or_default())
    }

    fn start(&self, s: Search, found: Box<dyn Fn(Vec<olo_find::Hit<Entry>>, bool) + Send>) -> bool {
        let scope = self.scope.clone();
        let mode = match s.mode {
            olo_find::Mode::Names => fo::FindMode::Names,
            olo_find::Mode::Contents => fo::FindMode::Contents,
            olo_find::Mode::Either => fo::FindMode::Either,
        };
        let spawned = std::thread::Builder::new().name("armada-find".into()).spawn(move || {
            let run = || -> Result<(), String> {
                let host = &scope.host;
                let link = scope.link()?;
                let session = session_of(&link)?;
                let under = link.relative(&rex_of(host, &s.root)?)?;
                let asked = session.ask(|id| Ask::Find { id, text: s.text.clone(), mode, under, everything: s.everything })?;
                loop {
                    match asked.next(Some(&s.cancel), Some(&s.wake))? {
                        Said::Found { hits, .. } => {
                            let hits = hits
                                .into_iter()
                                .map(|h| {
                                    let place = from_home(&h.path);
                                    let parent = place.rsplit_once('/').map_or("~", |(p, _)| p).to_owned();
                                    olo_find::Hit { entry: entry(host, &parent, h.item), line: h.line }
                                })
                                .collect();
                            found(hits, false);
                        }
                        Said::FindProgress { scanned, folder, indexing, .. } => {
                            s.progress.scanned.store(scanned, Ordering::Relaxed);
                            *s.progress.folder.lock().unwrap_or_else(|e| e.into_inner()) = view_of(host, &folder);
                            s.indexing.store(indexing, Ordering::Relaxed);
                        }
                        Said::FindDone { scanned, more, .. } => {
                            s.more.store(more, Ordering::Relaxed);
                            s.progress.scanned.store(scanned, Ordering::Relaxed);
                            return Ok(());
                        }
                        Said::Refused { words, .. } => return Err(olo_kit_base::words::of_said(&words)),
                        _ => {}
                    }
                }
            };
            let ended = run();
            s.indexing.store(false, Ordering::Relaxed);
            if let Err(why) = ended
                && !s.cancel.load(Ordering::Acquire)
            {
                olo_folder_view::ask(FolderAsk::Said(olo_kit::tr!("Find stopped: {}", why)));
            }
            found(Vec::new(), true);
        });
        if spawned.is_err() {
            olo_folder_view::ask(FolderAsk::Said(olo_kit::tr!("Find couldn’t start.").to_owned()));
        }
        spawned.is_ok()
    }
}

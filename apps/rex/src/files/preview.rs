use std::{fs::Metadata, os::unix::fs::MetadataExt};

use super::*;
use tokio::io::AsyncWriteExt;

const KEEP: Duration = Duration::from_secs(24 * 60 * 60);
const RECORDS: usize = 256;
const INVALID: &str = "The saved preview changed. Try opening it again.";

#[derive(Clone, Eq, Hash, PartialEq)]
pub(crate) struct CacheKey {
    endpoint: String,
    instance: u64,
    server: String,
    host: String,
    account: Option<String>,
    path: String,
}

#[derive(Clone)]
pub(crate) struct CacheEntry {
    version: String,
    local: PathBuf,
    stamp: Stamp,
    used: Instant,
}

// A local editor can replace a file or write to the same inode without changing its length.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Stamp {
    dev: u64,
    ino: u64,
    pub(super) size: u64,
    change: (i64, i64),
}

impl Stamp {
    pub(super) fn of(m: &Metadata) -> Option<Self> {
        m.is_file().then(|| Self { dev: m.dev(), ino: m.ino(), size: m.len(), change: (m.ctime(), m.ctime_nsec()) })
    }
}

impl CacheEntry {
    fn remember(self, cache: &mut HashMap<CacheKey, Self>, key: CacheKey) {
        if cache.len() >= RECORDS
            && !cache.contains_key(&key)
            && let Some(old) = cache.iter().min_by_key(|(_, e)| e.used).map(|(k, _)| k.clone())
        {
            cache.remove(&old);
        }
        cache.insert(key, self);
    }

    async fn valid(&self) -> bool {
        self.validate(false).await
    }

    async fn validate(&self, reuse: bool) -> bool {
        if self.used.elapsed() >= KEEP {
            return false;
        }
        let (path, stamp) = (self.local.clone(), self.stamp);
        tokio::task::spawn_blocking(move || {
            if !std::fs::symlink_metadata(&path).is_ok_and(|m| Stamp::of(&m) == Some(stamp)) {
                return false;
            }
            // The cache sweep uses the folder's date even after Rex restarts.
            // Refresh it on a confirmed hit without changing the document.
            if reuse && let Some(dir) = path.parent().filter(|dir| view_folder(dir)) {
                use std::os::unix::fs::OpenOptionsExt as _;
                if let Ok(f) = std::fs::File::options().read(true).custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW).open(dir) {
                    let _ = f.set_modified(SystemTime::now());
                }
            }
            true
        })
        .await
        .unwrap_or(false)
    }
}

pub(super) struct Stage(pub(super) PathBuf);

impl Drop for Stage {
    fn drop(&mut self) {
        if self.0.as_os_str().is_empty() {
            return;
        }
        let path = std::mem::take(&mut self.0);
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn_blocking(move || std::fs::remove_dir_all(path));
        } else {
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

fn view_folder(path: &Path) -> bool {
    path.file_name().and_then(|name| name.to_str()).and_then(|s| s.strip_prefix("view-")).is_some_and(|id| Uuid::parse_str(id).is_ok())
}

fn expired(metadata: &Metadata) -> bool {
    metadata.modified().ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age > KEEP)
}

impl Stage {
    pub(super) fn preview() -> std::io::Result<Self> {
        let dir = olo_xdg::cache_dir().join("rex-quicklook");
        crate::files_sock::ensure_private_dir_sync(&dir)?;
        for entry in std::fs::read_dir(&dir)?.flatten() {
            let path = entry.path();
            if view_folder(&path)
                && entry.metadata().is_ok_and(|m| m.is_dir() && expired(&m))
                // An in-place save changes only the document's date.
                && path.read_dir().is_ok_and(|mut files| files.all(|f| f.and_then(|e| e.metadata()).is_ok_and(|m| m.is_file() && expired(&m))))
            {
                let _ = std::fs::remove_dir_all(path);
            }
        }
        crate::files_sock::create_private_stage_dir(&dir, "view-").map(Self)
    }
}

pub(super) fn resolve(path: &str, pwd: &str, home: Option<&str>) -> Result<String, String> {
    if !clean(path) {
        return Err("Choose a file name without control characters.".into());
    }
    let raw = match path {
        p if p.starts_with('/') => p.to_owned(),
        p if p == "~" || p.starts_with("~/") => format!("{}{}", home.ok_or("The pane’s home folder isn’t known.")?, &p[1..]),
        _ => {
            if !pwd.starts_with('/') {
                return Err("Choose a file with an absolute path.".into());
            }
            format!("{pwd}/{path}")
        }
    };
    if !clean(&raw) {
        return Err("The file path contains control characters.".into());
    }
    crate::links::canonical_remote_abs_for_rex(&raw).ok_or_else(|| "That file path can’t be opened here.".into())
}

// A batch keeps its new files private until every download finishes.
// A cache hit borrows an existing preview and owns no staging folder.
struct Prepared {
    file: CacheEntry,
    stage: Option<Stage>,
    key: Option<CacheKey>,
}

impl Prepared {
    fn keep(self, pane: &Pane) -> PathBuf {
        let Some(mut stage) = self.stage else { return self.file.local };
        stage.0.clear();
        let path = self.file.local.clone();
        if let Some(key) = self.key {
            let mut state = pane.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            if self.file.version.is_empty() {
                state.quick_look_cache.remove(&key);
            } else {
                self.file.remember(&mut state.quick_look_cache, key);
            }
        }
        path
    }
}

// Viewer brings its last document forward. Keep one ordered launch across
// formats only if every type resolves to the same desktop command.
fn preview_handler(mut kinds: impl Iterator<Item = String>, lookup: impl Fn(&str) -> Option<olo_xdg::open::Handler>) -> Option<olo_xdg::open::Handler> {
    let first = kinds.next()?;
    let handler = lookup(&first)?;
    kinds.all(|kind| kind == first || lookup(&kind).as_ref() == Some(&handler)).then_some(handler)
}

impl Pane {
    fn cache_key(&self, path: &str) -> CacheKey {
        let auth = self.ctrl.capabilities();
        CacheKey {
            endpoint: self.key.host_key.clone(),
            instance: self.instance,
            server: self.server.clone(),
            host: if self.info.host_id.is_empty() { auth.host_id().unwrap_or_default() } else { self.info.host_id.clone() },
            account: auth.account(),
            path: path.into(),
        }
    }

    async fn download(&self, path: &str) -> Result<PathBuf, String> {
        Ok(self.prepare(path).await?.keep(self))
    }

    async fn prepare(&self, path: &str) -> Result<Prepared, String> {
        self.shell_method("download_begin")?;
        let key = self.cache_key(path);
        // A forwarded host name can point to a different machine later.
        // Only its host ID identifies the machine and account behind the relay.
        let cacheable = self.on_server || !self.info.host_id.is_empty();
        let mut cached = if cacheable { self.inner.state.lock().unwrap_or_else(|e| e.into_inner()).quick_look_cache.get(&key).cloned() } else { None };
        if let Some(e) = &cached
            && !e.valid().await
        {
            cached = None;
        }
        let version = cached.as_ref().map(|e| e.version.as_str());
        self.check()?;
        let resp = self.ctrl.terminal_download_begin(&self.key.session_id, &self.key.block_id, &transfer_reference("download"), path, version).await.map_err(message)?.payload;
        self.check()?;
        if crate::links::canonical_remote_abs_for_rex(&resp.path).as_deref() != Some(path) {
            return Err("The host answered for another file.".into());
        }
        if resp.not_modified {
            let e = cached.ok_or(INVALID)?;
            if resp.ticket.is_some() || resp.version.as_ref().is_some_and(|v| v != &e.version) || !e.validate(true).await {
                return Err(INVALID.into());
            }
            self.check()?;
            let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = st.quick_look_cache.get_mut(&key).filter(|entry| entry.stamp == e.stamp) {
                entry.used = Instant::now();
            }
            return Ok(Prepared { file: e, stage: None, key: None });
        }
        let ticket = resp.ticket.as_deref().filter(|s| !s.is_empty()).ok_or("The server didn’t provide a download ticket.")?;
        // Keep the name the user chose, including its extension. The peer's metadata never sets a local destination.
        let name = path.rsplit('/').next().filter(|n| leaf(n)).ok_or("Choose a regular file.")?;
        let stage = tokio::task::spawn_blocking(Stage::preview).await.map_err(message)?.map_err(message)?;
        let local = stage.0.join(name);
        let mut file = tokio::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&local).await.map_err(message)?;
        let mut stream = olo_rex_client::open_bytes_stream(&self.endpoint, ticket).await.map_err(message)?;
        let said = olo_kit::tr!("Downloading {} from {}…", name, self.label);
        let mut got = 0u64;
        self.progress(said.clone(), got, resp.size);
        let mut last = Instant::now();
        let pause = std::env::var("OLO_REX_TRANSFER_PAUSE_MS").ok().and_then(|v| v.parse().ok()).map(Duration::from_millis);
        while let Some(chunk) = stream.read_chunk_until_eof().await.map_err(message)? {
            if let Some(delay) = pause {
                tokio::time::sleep(delay).await;
            }
            got = got.checked_add(chunk.len() as u64).ok_or("The file is too large.")?;
            file.write_all(&chunk).await.map_err(message)?;
            if last.elapsed() >= Duration::from_millis(100) {
                self.check()?;
                self.progress(said.clone(), got, resp.size);
                last = Instant::now();
            }
        }
        // The reported length is a progress estimate. The byte stream decides when a changing file is complete.
        stream.finish_transfer().await.map_err(message)?;
        file.flush().await.map_err(message)?;
        let stamp = Stamp::of(&file.metadata().await.map_err(message)?).filter(|s| s.size == got).ok_or(INVALID)?;
        self.check()?;
        let version = resp.version.filter(|v| v.len() <= 4096).unwrap_or_default();
        let file = CacheEntry { version, stamp, local, used: Instant::now() };
        Ok(Prepared { file, stage: Some(stage), key: cacheable.then_some(key) })
    }

    pub(crate) async fn preview_files(&self, paths: Vec<String>, index: usize) -> Result<(), String> {
        if paths.len() > PREVIEW_LIMIT || index >= paths.len() || paths.iter().collect::<HashSet<_>>().len() != paths.len() {
            return Err(olo_kit::en!("Choose up to {} different files.", PREVIEW_LIMIT));
        }
        let copies = self.transfer(self.prepare_files(&paths)).await?;
        if self.local {
            return self.launch_previews(paths.into_iter().map(PathBuf::from).collect(), index).await;
        }
        // A handler can open the first document even if a later launch fails.
        // Keep all completed copies before handing any path to an editor.
        let targets = copies.into_iter().map(|copy| copy.keep(self)).collect();
        self.launch_previews(targets, index).await
    }

    async fn prepare_files(&self, paths: &[String]) -> Result<Vec<Prepared>, String> {
        self.progress(olo_kit::words::tr("Checking selected files…").to_owned(), 0, 0);
        for path in paths {
            self.check_path(PathAction::Preview, path, true).await?;
        }
        let mut ready = Vec::new();
        if !self.local {
            for path in paths {
                ready.push(self.prepare(path).await?);
            }
            for copy in &ready {
                if !copy.file.valid().await {
                    return Err(INVALID.into());
                }
            }
        }
        Ok(ready)
    }

    pub(crate) async fn preview(&self, path: String) -> Result<(), String> {
        self.check()?;
        let home = if self.local { local_home() } else { self.block.lock().unwrap_or_else(|e| e.into_inner()).process.as_ref().and_then(|p| p.home.clone()) };
        let path = resolve(&path, &self.pwd(), home.as_deref())?;
        let target = if self.local {
            PathBuf::from(path)
        } else {
            match self.transfer(self.download(&path)).await {
                Ok(file) => file,
                Err(e) if e.to_ascii_lowercase().contains("is a directory") || e.to_ascii_lowercase().contains("not a regular file") => return self.tracker(&path).await,
                Err(e) => return Err(e),
            }
        };
        self.launch_previews(vec![target], 0).await
    }

    pub(super) async fn launch_previews(&self, mut paths: Vec<PathBuf>, index: usize) -> Result<(), String> {
        if index >= paths.len() {
            return Err("Choose the first preview in the selection.".into());
        }
        // Viewer opens one document per argument and brings the last to the front.
        paths.rotate_left(index + 1);
        let pane = self.clone();
        tokio::task::spawn_blocking(move || {
            use olo_xdg::open::{self, Target};
            pane.check()?;
            if paths.len() > 1
                && let Some(handler) = preview_handler(paths.iter().map(|path| olo_xdg::mime::for_path(path)), open::handler_cached)
            {
                pane.permit.begin()?;
                return open::open_with(&handler, &paths).map_err(message);
            }
            pane.permit.begin()?;
            let single_local = pane.local && paths.len() == 1;
            for path in paths {
                pane.check()?;
                if let Err(why) = open::open(&Target::Path(path)) {
                    // A batch may have opened other documents. A remote
                    // preview may already have saved a copy.
                    if single_local && why.kind() == std::io::ErrorKind::NotFound {
                        pane.permit.failed();
                        return Err("No available viewer can open this selection.".into());
                    }
                    return Err(message(why));
                }
            }
            Ok(())
        })
        .await
        .map_err(message)?
    }

    pub(super) async fn tracker(&self, path: &str) -> Result<(), String> {
        self.check()?;
        let uri = {
            let st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            if !self.on_server || !crate::files_sock::tracker_reaches(&st, &self.key.host_key) {
                return Err(tracker_unreachable_reason(&st, &self.key.host_key).into());
            }
            // (Tracker asks the desktop's own client. This can be a personal
            // app's, and the other one may not know the host.)
            let host = st.hosts.get(&self.key.host_key).and_then(crate::files_sock::reveal_host).ok_or(CHANGED)?;
            olo_kit_base::tracker::RexPath::new(host, path).to_uri()
        };
        let pane = self.clone();
        tokio::task::spawn_blocking(move || {
            pane.check()?;
            pane.permit.begin()?;
            olo_kit_base::tracker::open_uri(&uri).map_err(message)
        })
        .await
        .map_err(message)?
    }
}

impl RexHub {
    pub(crate) fn quick_look_path(&self, key: &BlockKey, path: String, feedback: Feedback) -> Option<tokio::task::AbortHandle> {
        let pane = self.file_pane(key);
        Some(
            self.rt
                .spawn(async move {
                    let result = match pane {
                        Ok(pane) => pane.preview(path).await,
                        Err(e) => Err(e),
                    };
                    if let Err(e) = result
                        && e != TRANSFER_CANCELLED
                    {
                        feedback.command_problem("Couldn’t open the file.", e);
                    }
                })
                .abort_handle(),
        )
    }
}

#[cfg(test)]
#[path = "peer.rs"]
mod peer;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixed_previews_share_one_launch_only_for_the_same_handler() {
        use olo_xdg::{desktop_entry::DesktopEntry, open::Handler};
        let kinds = || ["image/png", "image/bmp", "image/png"].into_iter().map(str::to_owned);
        let viewer = Handler::Ours("olo-viewer");
        assert_eq!(preview_handler(kinds(), |_| Some(viewer.clone())), Some(viewer));
        assert_eq!(preview_handler(kinds(), |kind| (kind == "image/png").then_some(Handler::Ours("olo-viewer"))), None);

        let entry = |exec: &str| Handler::Entry(Box::new(DesktopEntry { id: "pictures".into(), exec: Some(exec.into()), ..Default::default() }));
        let chosen = entry("viewer --look %F");
        assert_eq!(preview_handler(kinds(), |_| Some(chosen.clone())), Some(chosen.clone()));
        assert_eq!(preview_handler(kinds(), |kind| Some(if kind == "image/bmp" { entry("editor %f") } else { chosen.clone() })), None);
    }

    #[test]
    fn refreshing_one_of_256_previews_keeps_the_others_until_a_new_file_arrives() {
        let start = Instant::now();
        let key = |i| CacheKey { endpoint: "work".into(), instance: 1, server: "server".into(), host: "machine".into(), account: Some("ann".into()), path: format!("/work/{i}") };
        let preview = |n: usize| CacheEntry {
            version: format!("v{n}"),
            local: PathBuf::from(format!("copy-{n}")),
            stamp: Stamp { dev: 1, ino: n as u64, size: 10, change: (0, 0) },
            used: start + Duration::from_millis(n as u64),
        };
        let mut cache = HashMap::new();
        for n in 0..256 {
            preview(n).remember(&mut cache, key(n));
        }
        preview(256).remember(&mut cache, key(1));
        assert_eq!(cache.len(), 256);
        assert_eq!(cache[&key(1)].version, "v256");
        assert!(cache.contains_key(&key(0)));
        preview(257).remember(&mut cache, key(256));
        assert_eq!(cache.len(), 256);
        assert!(!cache.contains_key(&key(0)));
        assert_eq!(cache[&key(256)].version, "v257");
        preview(258).remember(&mut cache, key(257));
        assert!(!cache.contains_key(&key(2)));
        assert_eq!(cache[&key(1)].version, "v256");
    }

    #[test]
    fn a_not_modified_reply_requires_the_exact_cached_file_on_this_host() {
        let dir = tempfile::tempdir().unwrap();
        let view = crate::files_sock::create_private_stage_dir(dir.path(), "view-").unwrap();
        let original = view.join("meeting notes.txt");
        std::fs::write(&original, b"today").unwrap();
        let age = SystemTime::now() - KEEP - Duration::from_secs(60);
        std::fs::File::open(&view).unwrap().set_modified(age).unwrap();
        let stamp = Stamp::of(&std::fs::metadata(&original).unwrap()).unwrap();
        let hub = RexHub::test_offline(|_| {});
        hub.rt.block_on(async {
            let (ctrl, mut peer) = hub.test_requests().await;
            let key = super::super::tests::install(&hub, ctrl);
            let pane = hub.file_pane(&key).unwrap();
            let path = "/home/sam/meeting notes.txt";
            let entry = CacheEntry { version: "opaque".into(), local: original.clone(), stamp, used: Instant::now() };
            hub.state.lock().unwrap().quick_look_cache.insert(pane.cache_key(path), entry);
            for replace in [false, true] {
                let answer = async {
                    let (req, reply) = peer.recv().await.unwrap();
                    assert_eq!(req["method"], "com.superlogical.terminal.download_begin");
                    assert_eq!(req["payload"]["args"]["path"], path);
                    assert_eq!(req["payload"]["args"]["if_none_match"], "opaque");
                    if replace {
                        std::fs::rename(&original, dir.path().join("yesterday")).unwrap();
                        std::fs::write(&original, b"other").unwrap();
                    }
                    reply.send(json!({"path":path,"name":"meeting notes.txt","size":5,"not_modified":true,"version":"opaque"})).unwrap();
                };
                let (outcome, _) = tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(pane.download(path), answer) }).await.unwrap();
                if replace {
                    assert_eq!(outcome.unwrap_err(), INVALID);
                } else {
                    assert_eq!(outcome.unwrap(), original);
                    assert!(view.metadata().unwrap().modified().unwrap().elapsed().unwrap() < KEEP);
                }
            }
        });
    }

    #[test]
    fn a_forwarded_pane_without_a_machine_id_never_borrows_the_relays_version() {
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("notes");
        std::fs::write(&local, b"local").unwrap();
        let stamp = Stamp::of(&std::fs::metadata(&local).unwrap()).unwrap();
        let hub = RexHub::test_offline(|_| {});
        hub.rt.block_on(async {
            let (ctrl, mut peer) = hub.test_requests().await;
            let key = super::super::tests::install(&hub, ctrl);
            let direct = hub.file_pane(&key).unwrap();
            let path = "/work/notes";
            let entry = CacheEntry { version: "relay".into(), local, stamp, used: Instant::now() };
            {
                let mut st = hub.state.lock().unwrap();
                st.quick_look_cache.insert(direct.cache_key(path), entry);
                let host = st.hosts.get_mut("work").unwrap();
                host.sessions.get_mut("S").unwrap().windows[0].layers[0].blocks[0].host = Some("Studio".into());
            }
            let forwarded = hub.file_pane(&key).unwrap();
            assert!(!forwarded.on_server && forwarded.info.host_id.is_empty());
            let answer = async {
                let (req, reply) = peer.recv().await.unwrap();
                assert_eq!(req["method"], "com.superlogical.terminal.download_begin");
                assert_eq!(req["payload"]["args"]["path"], path);
                assert!(req["payload"]["args"].get("if_none_match").is_none());
                reply.send(json!({"path":path,"name":"notes","size":5,"not_modified":true,"version":"relay"})).unwrap();
            };
            let (result, _) = tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(forwarded.download(path), answer) }).await.unwrap();
            assert_eq!(result.unwrap_err(), INVALID);
        });
    }

    #[test]
    fn a_fresh_preview_process_keeps_recent_hits_and_in_place_edits() {
        use std::fs;
        let name = "hub::files::preview::tests::a_fresh_preview_process_keeps_recent_hits_and_in_place_edits";
        let mut private = None;
        for phase in ["prepare", "restart"] {
            if olo_kit::lint::own_program_with(name, |cmd| {
                let root = private.get_or_insert_with(|| crate::test_dir::new("rex-previews-"));
                cmd.env_clear().env("OLO_REX_PREVIEW_TEST", phase);
                if let Some(value) = std::env::var_os("LD_LIBRARY_PATH") {
                    cmd.env("LD_LIBRARY_PATH", value);
                }
                for key in ["HOME", "TMPDIR", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME", "XDG_RUNTIME_DIR", "XDG_STATE_HOME"] {
                    cmd.env(key, root.path());
                }
            })
            .is_some()
            {
                continue;
            }
            let root = PathBuf::from(std::env::var_os("HOME").unwrap());
            assert_eq!(root, root.canonicalize().unwrap());
            assert!(root.file_name().unwrap().to_string_lossy().starts_with("rex-previews-"));
            assert_eq!(olo_xdg::cache_dir(), root.join("olo"));
            let cache = root.join("olo/rex-quicklook");
            if std::env::var("OLO_REX_PREVIEW_TEST").unwrap() == "prepare" {
                let old = SystemTime::now() - KEEP - Duration::from_secs(60);
                let mut files = Vec::new();
                for name in ["Unused", "Notes", "Read again"] {
                    let mut stage = Stage::preview().unwrap();
                    let path = stage.0.join(name);
                    fs::write(&path, b"Original").unwrap();
                    files.push(path);
                    stage.0.clear();
                }
                for path in &files {
                    fs::File::open(path).unwrap().set_modified(old).unwrap();
                    fs::File::open(path.parent().unwrap()).unwrap().set_modified(old).unwrap();
                }
                fs::write(&files[1], b"Edited here").unwrap();
                let stamp = Stamp::of(&files[2].metadata().unwrap()).unwrap();
                let hit = CacheEntry { version: "v1".into(), local: files[2].clone(), stamp, used: Instant::now() };
                assert!(RexHub::test_offline(|_| {}).rt.block_on(hit.validate(true)));
            } else {
                assert_eq!(cache.read_dir().unwrap().count(), 3);
                drop(Stage::preview().unwrap());
                let mut remaining = Vec::new();
                for folder in cache.read_dir().unwrap() {
                    let mut entries = folder.unwrap().path().read_dir().unwrap();
                    let entry = entries.next().unwrap().unwrap();
                    remaining.push((entry.file_name().into_string().unwrap(), fs::read(entry.path()).unwrap()));
                    assert!(entries.next().is_none());
                }
                remaining.sort();
                assert_eq!(remaining, [("Notes".to_owned(), b"Edited here".to_vec()), ("Read again".to_owned(), b"Original".to_vec())]);
            }
            return;
        }
    }

    #[tokio::test]
    async fn a_cached_version_only_describes_the_original_regular_file() {
        let folder = tempfile::tempdir().unwrap();
        let local = folder.path().join("two words");
        std::fs::write(&local, b"first").unwrap();
        let stamp = Stamp::of(&std::fs::metadata(&local).unwrap()).unwrap();
        let record = CacheEntry { version: "opaque".into(), local: local.clone(), stamp, used: Instant::now() };
        assert!(record.valid().await);
        std::fs::rename(&local, folder.path().join("moved")).unwrap();
        assert!(!record.valid().await);
        std::os::unix::fs::symlink(folder.path().join("moved"), &local).unwrap();
        assert!(!record.valid().await);
        std::fs::remove_file(&local).unwrap();
        std::fs::write(&local, b"other").unwrap();
        assert!(!record.valid().await);
    }
}

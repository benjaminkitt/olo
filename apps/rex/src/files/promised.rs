//! A host file arrives by its drag stream or inline bytes. Its remote path
//! never names a file to read on the desktop.
use super::*;
use std::fs::File;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use tokio::io::AsyncWriteExt;

const GONE: &str = "This drag has expired. Drag the files again.";
const MOVED: &str = "The destination folder changed during the copy.";
const CONFLICT: &str = "An item with that name already exists in the destination folder.";
const NO_CONTENT: &str = "This pane didn’t offer the contents of the dragged file.";

enum Contents {
    Bytes(Vec<u8>),
    Stream { reference: String, directory: bool, size: Option<u64> },
}

fn parts(drag: DragItems) -> Result<Vec<(String, Contents)>, String> {
    let mut names = HashSet::new();
    let mut streams = HashSet::new();
    let mut remaining = 65536;
    let mut parts = Vec::new();
    for item in drag.0 {
        if !leaf(&item.name) {
            return Err("The dragged file needs a name.".into());
        }
        if !names.insert(item.name.clone()) {
            return Err("Two dragged items have the same name.".into());
        }
        let directory = item.kind == "directory";
        let contents = if let Some(reference) = item.reference {
            if !reference.starts_with("drag:") || reference.len() <= 5 || !clean(&reference) || !streams.insert(reference.clone()) {
                return Err(NO_CONTENT.into());
            }
            Contents::Stream { reference, directory, size: item.size.filter(|_| !directory) }
        } else {
            let data = item.data.filter(|_| !directory).ok_or(NO_CONTENT)?;
            let bytes = inline(&data, remaining)?;
            remaining -= bytes.len();
            if item.size.is_some_and(|size| size != bytes.len() as u64) {
                return Err("The source sent the wrong amount of data.".into());
            }
            Contents::Bytes(bytes)
        };
        parts.push((item.name, contents));
    }
    Ok(parts)
}

pub(crate) struct DragFolder {
    pub(crate) path: PathBuf,
    parent: Arc<File>,
}

impl DragFolder {
    fn open(path: PathBuf) -> Result<Self, String> {
        Ok(Self { parent: pin(&path)?, path })
    }
}

impl Pane {
    pub(crate) fn offers_files(&self) -> bool {
        self.ctrl.api_revision() >= 51 && self.can_drag()
    }

    // Wayland needs an offer before the host can answer the drag request.
    // Tracker claims the destination using only this token. Names stay private.
    pub(crate) fn promise_drag(&self, deliver: impl Fn(DragFolder) + Send + Sync + 'static) -> Option<olo_kit_base::promise::Promise> {
        use olo_kit_base::promise::{Of, promise};
        if !self.offers_files() {
            return None;
        }
        let pane = self.clone();
        let deliver = Arc::new(deliver);
        promise(Of::Drag, "Rex", Vec::new(), move |claim| {
            if pane.check().is_err() || !pane.offers_files() {
                claim.refuse(Some(CHANGED.into()));
                return;
            }
            // The browser can still be preparing its list. Hold the folder
            // named by Tracker now, before acknowledging the claim.
            let Ok(to) = DragFolder::open(claim.dest.clone()) else {
                claim.refuse(Some(MOVED.into()));
                return;
            };
            let deliver = deliver.clone();
            claim.take_on(move |held| {
                if held.use_up() {
                    deliver(to);
                }
            });
        })
    }

    pub(crate) async fn keep_drag(&self, receive: oneshot::Receiver<Result<DragItems, String>>, folder: DragFolder, until: Instant) -> Result<(), String> {
        self.require("drag")?;
        if !self.offers_files() {
            return Err(NO_CONTENT.into());
        }
        let staged = self
            .transfer(async {
                self.progress(olo_kit::tr!("Downloading from {}…", self.label), 0, 0);
                let drag = tokio::time::timeout_at(until.into(), receive).await.map_err(|_| GONE)?.map_err(|_| CHANGED)??;
                if Instant::now() >= until {
                    return Err(GONE.into());
                }
                let parts = parts(drag)?;
                let names = parts.iter().map(|(name, _)| name.clone()).collect();
                let stage = tokio::task::spawn_blocking(move || Stage::new(folder, names)).await.map_err(message)??;
                let dir = stage.contents();
                for (name, contents) in parts {
                    self.require("drag")?;
                    match contents {
                        Contents::Bytes(bytes) => {
                            let mut file = tokio::fs::OpenOptions::new().create_new(true).write(true).mode(0o600).open(dir.join(name)).await.map_err(message)?;
                            file.write_all(&bytes).await.map_err(message)?;
                            file.flush().await.map_err(message)?;
                        }
                        Contents::Stream { reference, directory, size } => {
                            let mut stream = self.connect_ref(&reference).await?;
                            let want = archive::Expected { name: &name, directory, entries: None, size };
                            archive::receive(self, self, &mut stream, want, Some(&dir), None).await?;
                        }
                    }
                }
                Ok(stage)
            })
            .await?;
        // Stop applies through receipt of the last complete item. Once
        // publication starts, finish the renames and report their outcome.
        let pane = self.clone();
        tokio::task::spawn_blocking(move || {
            pane.check()?;
            staged.publish()
        })
        .await
        .map_err(message)?
    }
}

// Keep both folders open. A replacement at either name must never direct
// an unfinished copy or cleanup into a different folder.
fn pin(path: &Path) -> Result<Arc<File>, String> {
    File::options().read(true).custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW).open(path).map(Arc::new).map_err(message)
}

fn pinned(folder: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", folder.as_raw_fd()))
}

fn same(path: &Path, folder: &File) -> bool {
    let (Ok(now), Ok(was)) = (path.symlink_metadata(), folder.metadata()) else { return false };
    now.is_dir() && now.dev() == was.dev() && now.ino() == was.ino()
}

fn available(to: &Path, names: &[String]) -> Result<(), String> {
    for name in names {
        match to.join(name).symlink_metadata() {
            Ok(_) => return Err(CONFLICT.into()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(message(e)),
        }
    }
    Ok(())
}

struct Stage {
    destination: PathBuf,
    parent: Arc<File>,
    temporary: PathBuf,
    files: Arc<File>,
    data: String,
    names: Vec<String>,
}

impl Stage {
    fn new(folder: DragFolder, names: Vec<String>) -> Result<Self, String> {
        let DragFolder { path: destination, parent } = folder;
        if !same(&destination, &parent) {
            return Err(MOVED.into());
        }
        let dir = pinned(&parent);
        available(&dir, &names)?;
        let temporary = crate::files_sock::create_private_stage_dir(&dir, ".rex-part-").map_err(message)?;
        let files = pin(&temporary)?;
        let stage = Self { destination, parent, temporary, files, data: Uuid::new_v4().simple().to_string(), names };
        std::fs::create_dir(stage.contents()).map_err(message)?;
        Ok(stage)
    }

    // A cancelled filesystem operation may still be queued. Give its
    // relative path a fresh name even if the kernel reuses the descriptor.
    fn contents(&self) -> PathBuf {
        pinned(&self.files).join(&self.data)
    }

    fn publish(self) -> Result<(), String> {
        let (from, to) = (self.contents(), pinned(&self.parent));
        available(&to, &self.names)?;
        for (index, name) in self.names.iter().enumerate() {
            let result = if same(&self.destination, &self.parent) && same(&self.temporary, &self.files) {
                crate::files_sock::rename_noreplace(&from.join(name), &to.join(name)).map_err(message)
            } else {
                Err(MOVED.to_owned())
            };
            if let Err(reason) = result {
                if index == 0 {
                    return Err(reason);
                }
                let reason = if reason == MOVED { olo_kit::words::tr(MOVED) } else { reason.as_str() };
                return Err(olo_kit::tr!("Copied {} of {} items. {}", index, self.names.len(), reason));
            }
        }
        Ok(())
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        let (parent, path, files) = (self.parent.clone(), self.temporary.clone(), self.files.clone());
        let cleanup = move || {
            if same(&path, &files) {
                let _ = std::fs::remove_dir_all(path);
            }
            drop(parent);
        };
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn_blocking(cleanup);
        } else {
            cleanup();
        }
    }
}

#[cfg(test)]
#[path = "promised_tests.rs"]
mod tests;

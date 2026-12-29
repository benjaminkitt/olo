//! A detached file block belongs to one transfer. Tracker's ongoing folder
//! synchronization uses its own protocol.
use super::preview::Stage;
use super::*;
use olo_rex_client::CreateBlock;
use serde::Deserialize;

const FS: &str = "com.superlogical.fs.fs";
const UPLOAD: &str = "com.superlogical.fs.upload_begin";
const DOWNLOAD: &str = "com.superlogical.fs.download_begin";

struct Detached {
    ctrl: ControlClient,
    session: String,
    id: String,
}

impl Drop for Detached {
    fn drop(&mut self) {
        let (control, session, id) = (self.ctrl.clone(), self.session.clone(), self.id.clone());
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move {
                let _ = control.block_close(&session, &id).await;
            });
        }
    }
}

#[derive(Deserialize)]
struct Upload {
    path: String,
    ticket: String,
}

#[derive(Deserialize)]
struct Download {
    roots: usize,
    entries: usize,
    size: u64,
    ticket: String,
}

// The detached fs creator accepts path patterns. A selection is a literal name.
fn literal(path: &str) -> bool {
    path.starts_with('/') && clean(path) && !path.contains(['*', '?', '[', ']', '\\']) && path[1..].split('/').all(leaf)
}

impl Pane {
    pub(crate) fn can_copy_tree(&self, upload: bool) -> bool {
        !self.local && (self.on_server || self.info.host.is_some()) && self.ctrl.api_revision() >= 23 && self.ctrl.supports(if upload { UPLOAD } else { DOWNLOAD })
    }

    pub(crate) fn upload_folder(&self) -> Option<String> {
        let path = self.pwd();
        (self.can_copy_tree(true) && (path == "/" || literal(&path))).then_some(path)
    }

    async fn detached(&self, working_dir: Option<String>) -> Result<Detached, String> {
        let (tx, rx) = oneshot::channel();
        let pane = self.clone();
        // Cancellation can arrive after new_block was sent. Receive its ID even
        // then, so the guard closes it if the requesting transfer has gone.
        tokio::spawn(async move {
            let result = async {
                pane.check()?;
                let session = &pane.key.session_id;
                let block = CreateBlock { flavor: FS, host: pane.info.host.as_deref(), options: working_dir.map(|path| json!({"working_dir":path})), ..Default::default() };
                let result = pane.ctrl.session_create_block(session, block).await.map_err(message)?;
                let id = result.payload["block_id"].as_str().filter(|s| clean(s) && *s != pane.key.block_id).ok_or("No file block was created.")?;
                let guard = Detached { ctrl: pane.ctrl.clone(), session: session.clone(), id: id.into() };
                pane.check()?;
                if tx.is_closed() {
                    return Err(CHANGED.into());
                }
                pane.ctrl.session_own_block(session, id).await.map_err(message)?;
                Ok::<_, String>(guard)
            }
            .await;
            let _ = tx.send(result);
        });
        rx.await.map_err(|_| CHANGED)?
    }

    pub(crate) async fn upload_tree(&self, path: PathBuf, folder: String) -> Result<(), String> {
        if self.upload_folder().as_ref() != Some(&folder) {
            return Err("The destination folder changed.".into());
        }
        let name = path.file_name().and_then(|s| s.to_str()).filter(|s| leaf(s)).ok_or("Choose a folder.")?.to_owned();
        let dest = format!("{}/{}", folder.trim_end_matches('/'), name);
        if !literal(&dest) {
            return Err("The folder name contains a path pattern.".into());
        }
        self.transfer(async {
            self.progress(olo_kit::tr!("Uploading {}…", name), 0, 0);
            let tree = archive::Tree::collect(path).await?;
            let destination = format!("{}/", folder.trim_end_matches('/'));
            let detached = self.detached(Some(folder.clone())).await?;
            self.check()?;
            let args = json!({"ref":transfer_reference("upload"), "path":destination, "roots":1, "entries":tree.count.entries, "size":tree.count.size});
            let begin = self.ctrl.call_block::<Upload>(UPLOAD, &detached.session, &detached.id, Some(args)).await.map_err(message)?.payload;
            if !begin.path.starts_with('/') || begin.path.trim_end_matches('/') != folder.trim_end_matches('/') {
                return Err("The host chose another destination folder.".into());
            }
            let mut stream = olo_rex_client::open_bytes_stream(&self.endpoint, &begin.ticket).await.map_err(message)?;
            tree.send(self, &mut stream).await?;
            stream.finish_write().await.map_err(message)?;
            stream.finish_transfer().await.map_err(message)
        })
        .await
    }

    pub(crate) async fn download_tree(&self, path: String, directory: bool, to: PathBuf) -> Result<(), String> {
        if !self.can_copy_tree(false) || !literal(&path) {
            return Err("Select one file or folder without path patterns.".into());
        }
        let name = path.rsplit('/').next().ok_or("Choose a file or folder.")?;
        let dest = to.join(name);
        self.transfer(async {
            self.progress(olo_kit::tr!("Downloading {} from {}…", name, self.label), 0, 0);
            if tokio::fs::try_exists(&dest).await.map_err(message)? {
                return Err("That name is already in the destination folder.".into());
            }
            let stage = tokio::task::spawn_blocking(move || {
                if !std::fs::symlink_metadata(&to).map_err(message)?.is_dir() {
                    return Err("Choose an existing destination folder.".into());
                }
                crate::files_sock::create_private_stage_dir(&to, ".rex-part-").map(Stage).map_err(message)
            })
            .await
            .map_err(message)??;
            let detached = self.detached(None).await?;
            self.check()?;
            let args = json!({"ref":transfer_reference("download"), "paths":[path], "recursive":directory});
            let begin = self.ctrl.call_block::<Download>(DOWNLOAD, &detached.session, &detached.id, Some(args)).await.map_err(message)?.payload;
            if begin.roots != 1 || begin.entries == 0 || (!directory && begin.entries != 1) {
                return Err("The host returned a different selection.".into());
            }
            let mut stream = olo_rex_client::open_bytes_stream(&self.endpoint, &begin.ticket).await.map_err(message)?;
            let expect = archive::Expected { name, directory, entries: Some(begin.entries), size: Some(begin.size) };
            archive::receive(self, self, &mut stream, expect, Some(&stage.0), None).await?;
            let pane = self.clone();
            let job = self.job_id().ok_or(TRANSFER_CANCELLED)?;
            let file = stage.0.join(name);
            tokio::task::spawn_blocking(move || {
                let _stage = stage;
                pane.check()?;
                if pane.job_id() != Some(job) {
                    return Err(TRANSFER_CANCELLED.into());
                }
                crate::files_sock::rename_noreplace(&file, &dest).map_err(message)
            })
            .await
            .map_err(message)?
        })
        .await
    }
}

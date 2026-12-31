use super::preview::Stamp;
use super::*;
use tokio::io::AsyncReadExt;

const MODIFIED: &str = "The file changed during upload.";
const REGULAR: &str = "Choose a regular file to upload.";

pub(super) async fn inspect(path: &Path) -> Result<Stamp, String> {
    let meta = tokio::fs::symlink_metadata(path).await.map_err(message)?;
    Stamp::of(&meta).ok_or_else(|| REGULAR.into())
}

pub(super) async fn open(path: &Path, stamp: Stamp) -> Result<tokio::fs::File, String> {
    // If a FIFO or a link replaced the selected file, don't wait for a writer or follow it.
    let file = tokio::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW).open(path).await.map_err(message)?;
    if Stamp::of(&file.metadata().await.map_err(message)?) != Some(stamp) {
        return Err(MODIFIED.into());
    }
    Ok(file)
}

fn local_paths(paths: &[PathBuf], quote: impl Fn(&str) -> String) -> Result<String, String> {
    let mut text = String::new();
    for path in paths {
        let path = path.to_str().filter(|s| s.starts_with('/') && clean(s)).ok_or("Choose a local path without control characters.")?;
        text.push_str(&quote(path));
        text.push(' ');
    }
    Ok(text)
}

async fn check_local(paths: &[PathBuf]) -> Result<(), String> {
    for path in paths {
        let meta = tokio::fs::metadata(path).await.map_err(message)?;
        if !meta.is_file() && !meta.is_dir() {
            return Err("Choose a file or folder.".into());
        }
    }
    Ok(())
}

impl Pane {
    pub(crate) async fn insert_files(&self, paths: Vec<PathBuf>) -> Result<(), String> {
        if !(1..=MAX_ITEMS).contains(&paths.len()) {
            return Err("Choose between 1 and 4,096 files.".into());
        }
        if !self.is_terminal() {
            return self.drop_files(paths, None).await;
        }
        if self.local {
            let text = local_paths(&paths, |path| self.quote(path))?;
            check_local(&paths).await?;
            return self.insert(text, false).await;
        }
        self.shell_method("upload_begin")?;
        self.transfer(self.upload(paths)).await
    }

    async fn upload(&self, paths: Vec<PathBuf>) -> Result<(), String> {
        let total = paths.len();
        if total > 1 && self.ctrl.api_revision() < 11 {
            return Err("This server can insert only one file at a time.".into());
        }
        // Check the whole batch before reserving its first slot. The server inserts the paths once, in index order.
        let mut checked = Vec::with_capacity(total);
        for path in &paths {
            let name = path.file_name().and_then(|n| n.to_str()).filter(|s| leaf(s)).ok_or(REGULAR)?;
            checked.push((path, name, inspect(path).await?));
        }
        let batch_id = Uuid::new_v4().to_string();
        let mut buf = vec![0; 65536];
        for (idx, (path, name, stamp)) in checked.into_iter().enumerate() {
            let mut file = open(path, stamp).await?;
            self.shell_method("upload_begin")?;
            let batch = (total > 1).then_some((batch_id.as_str(), idx, total));
            let said = olo_kit::tr!("Uploading {}…", name);
            // One ordered batch is one commit. The server pastes only
            // when every slot is complete.
            if idx == 0 {
                self.input_program().await?;
                self.check()?;
                self.permit.begin()?;
                self.before_input();
            }
            self.progress(said.clone(), 0, stamp.size);
            let res = self.ctrl.terminal_upload_begin(&self.key.session_id, &self.key.block_id, &transfer_reference("upload"), name, stamp.size, batch).await.map_err(message)?;
            self.check()?;
            let mut stream = olo_rex_client::open_bytes_stream(&self.endpoint, &res.payload.ticket).await.map_err(message)?;
            let mut sent = 0u64;
            let mut last = Instant::now();
            loop {
                let count = file.read(&mut buf).await.map_err(message)?;
                if count == 0 {
                    break;
                }
                sent = sent.checked_add(count as u64).filter(|n| *n <= stamp.size).ok_or(MODIFIED)?;
                stream.write_all(&buf[..count]).await.map_err(message)?;
                if last.elapsed() >= Duration::from_millis(100) {
                    self.check()?;
                    self.progress(said.clone(), sent, stamp.size);
                    last = Instant::now();
                }
            }
            if sent != stamp.size || Stamp::of(&file.metadata().await.map_err(message)?) != Some(stamp) || inspect(path).await? != stamp {
                return Err(MODIFIED.into());
            }
            if idx + 1 == total {
                self.input_program().await?;
            }
            self.check()?;
            if idx + 1 == total {
                self.before_input();
            }
            stream.finish_write().await.map_err(message)?;
            stream.finish_transfer().await.map_err(message)?;
        }
        self.check_upload_receipt()
    }

    pub(crate) fn upload_files(self, paths: Vec<PathBuf>, feedback: Feedback) {
        crate::ui::the_hub().rt.spawn(async move {
            if let Err(e) = self.insert_files(paths).await
                && e != TRANSFER_CANCELLED
            {
                feedback.command_problem("Couldn’t insert the files.", e);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropping_a_file_stops_the_current_approval_before_the_upload() {
        let hub = RexHub::test_offline(|_| {});
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("picture.png");
        std::fs::write(&path, b"image").unwrap();
        hub.rt.block_on(async {
            let (control, mut requests) = hub.test_requests_at(Some(31)).await;
            let key = install_test_pane(&hub, control);
            let process = demo_process("claude");
            {
                let mut st = hub.state.lock().unwrap();
                st.settings.host_policies.entry(key.host_key.clone()).or_default().allow_ui_remote_control = true;
                st.blocks[&key].lock().unwrap().process = Some(process.clone());
            }
            let pane = hub.file_pane(&key).unwrap();
            {
                let mut g = pane.block.lock().unwrap();
                g.input_ready = true;
                g.data_connected = true;
                g.terminal.vt_write("Claude Code\r\n● Bash(ls)\r\n Do you want to proceed?\r\n ❯ 1. Yes\r\n   2. No\r\n Esc to cancel\r\n".as_bytes());
            }
            hub.set_help(&key, |h| h.auto_approve = true);
            assert!(pane.block.lock().unwrap().watch.counting(Instant::now()).is_some());
            let client = |id: &str, pid: u32| {
                json!({"client_id":id,"connection_state":"connected","session_ids":[key.session_id],
                    "principal":{"kind":"peer","transport":"unix","display":"Same user","uid":12,"pid":pid}})
            };
            let peer = client("second", 801);
            let mut upload = Box::pin(pane.insert_files(vec![path]));
            tokio::time::timeout(Duration::from_secs(3), async {
                let (mut began, mut notified) = (false, false);
                while !began || !notified {
                    let (request, answer) = tokio::select! {
                        result = &mut upload => panic!("upload ended early: {result:?}"),
                        request = requests.recv() => request.unwrap(),
                    };
                    match request["method"].as_str() {
                        Some("com.superlogical.terminal.process") => answer.send(json!(process)).unwrap(),
                        Some("com.superlogical.terminal.upload_begin") => {
                            assert!(hub.help(&key).theirs.is_some(), "the upload left Auto Approve counting down");
                            began = true;
                        }
                        Some("client.list") => answer.send(json!({"clients":[client("fixture", 800), peer]})).unwrap(),
                        Some("client.inspect") => answer.send(json!({"client":peer,"actions":[{"name":"olo.approval.input"}]})).unwrap(),
                        Some("client.perform") => {
                            let question = hub.help(&key).theirs.unwrap();
                            let payload = &request["payload"];
                            assert_eq!(payload["action"], "olo.approval.input");
                            assert_eq!(payload["client_id"], "second");
                            assert_eq!(payload["session_id"], key.session_id);
                            assert_eq!(payload["block_id"], key.block_id);
                            assert_eq!(payload["args"], json!({"pid":process.foreground.as_ref().unwrap().pid,"question":format!("{question:016x}")}));
                            answer.send(json!({})).unwrap();
                            notified = true;
                        }
                        _ => panic!("unexpected request during a file drop: {request}"),
                    }
                }
            })
            .await
            .unwrap();
            hub.set_help(&key, |h| h.auto_approve = false);
        });
    }

    #[test]
    fn an_acknowledged_picture_can_be_in_the_background_but_needs_the_same_pane_and_connection() {
        struct Target(bool, bool);
        impl SelectionTarget for Target {
            fn shown(&self, _: &BlockKey) -> bool {
                self.0
            }

            fn selected(&self, _: &HostRuntime, _: &BlockRuntime) -> bool {
                self.1
            }
        }

        let hub = RexHub::test_offline(|_| {});
        let (control, _requests) = hub.rt.block_on(hub.test_requests());
        let key = install_test_pane(&hub, control);
        let pane = hub.file_pane(&key).unwrap();
        for (shown, selected) in [(true, true), (false, true), (true, false)] {
            let picture = pane.clone().for_selection(Target(shown, selected));
            assert_eq!(picture.check().is_ok(), shown && selected);
            picture.check_upload_receipt().unwrap();
        }
        let picture = pane.for_selection(Target(false, false));
        let replacement = Arc::new(Mutex::new(BlockRuntime::new(16, 4, &TerminalTheme::default())));
        let original = hub.state.lock().unwrap().blocks.insert(key.clone(), replacement).unwrap();
        assert_eq!(picture.check_upload_receipt().unwrap_err(), CHANGED);
        hub.state.lock().unwrap().blocks.insert(key.clone(), original);
        picture.check_upload_receipt().unwrap();
        let (next, _requests) = hub.rt.block_on(hub.test_requests());
        hub.state.lock().unwrap().hosts.get_mut(&key.host_key).unwrap().control = Some(next);
        assert_eq!(picture.check_upload_receipt().unwrap_err(), CHANGED);
    }

    #[test]
    fn a_local_selection_preserves_each_argument() {
        assert_eq!(local_paths(&["/a folder/x".into(), "/it's".into()], shell_quote).unwrap(), "'/a folder/x' '/it'\\''s' ");
        for path in ["relative", "/a\nb", "/a\u{202e}b"] {
            assert!(local_paths(&[path.into()], shell_quote).is_err());
        }
    }

    #[tokio::test]
    async fn local_insertion_checks_the_whole_selection_including_links() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file");
        let link = dir.path().join("link");
        std::fs::write(&file, b"one").unwrap();
        std::os::unix::fs::symlink(&file, &link).unwrap();
        let paths = [dir.path().to_owned(), link];
        check_local(&paths).await.unwrap();
        std::fs::remove_file(file).unwrap();
        assert!(check_local(&paths).await.is_err());
        let socket = dir.path().join("socket");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        assert!(check_local(&[socket]).await.is_err());
    }

    #[tokio::test]
    async fn replacing_a_selected_file_does_not_upload_its_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file");
        std::fs::write(&file, b"one").unwrap();
        let first = inspect(&file).await.unwrap();
        std::fs::rename(&file, dir.path().join("old")).unwrap();
        std::fs::write(&file, b"two").unwrap();
        assert!(open(&file, first).await.is_err());
        assert!(inspect(dir.path()).await.is_err());
        std::os::unix::fs::symlink(&file, dir.path().join("link")).unwrap();
        assert!(inspect(&dir.path().join("link")).await.is_err());
    }
}

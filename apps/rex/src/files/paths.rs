use super::*;
use olo_rex_client::DirEntry;
#[path = "history.rs"]
mod history;
use history::Edit;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum PathAction {
    Change,
    Insert,
    Preview,
}

pub(crate) struct Directory {
    pub(crate) path: String,
    pub(crate) home: String,
    pub(crate) entries: Vec<DirEntry>,
    pub(crate) truncated: bool,
    pub(crate) recent: Vec<(String, bool)>,
}

impl Pane {
    async fn listing(&self, path: &str, prefix: &str, files: bool) -> Result<olo_rex_client::DirListing, String> {
        self.shell_method("list_dir")?;
        if (!path.is_empty() && !clean(path)) || (!prefix.is_empty() && !leaf(prefix) && prefix != ".") {
            return Err("Enter a folder and a name prefix.".into());
        }
        let mut listing = self.ctrl.terminal_list_dir(&self.key.session_id, &self.key.block_id, path, Some(prefix), files).await.map_err(message)?.payload;
        self.check()?;
        match listing.status.as_str() {
            "ok" if listing.path.starts_with('/') && clean(&listing.path) => {}
            "missing" => return Err("The folder no longer exists.".into()),
            "not_dir" => return Err("Choose a folder.".into()),
            "denied" => return Err("You don’t have permission to read that folder.".into()),
            _ => return Err("The host returned an invalid folder listing.".into()),
        }
        if listing.entries.len() > 2000 {
            return Err("The host returned too many entries. Narrow the name prefix.".into());
        }
        let prefix = prefix.to_lowercase();
        listing.entries.retain(|e| leaf(&e.name) && (!e.file || files) && (prefix.is_empty() || e.name.to_lowercase().starts_with(&prefix)));
        Ok(listing)
    }

    pub(crate) async fn directory(&self, path: String, prefix: String, action: PathAction) -> Result<Directory, String> {
        let mut listing = self.listing(&path, &prefix, action != PathAction::Change).await?;
        listing.entries.sort_by(|a, b| (a.file, &a.name).cmp(&(b.file, &b.name)));
        if !listing.home.starts_with('/') || !clean(&listing.home) {
            listing.home.clear();
        }
        let recent = self.recent(Edit::List).await.unwrap_or_default();
        self.check()?;
        Ok(Directory { path: listing.path, home: listing.home, entries: listing.entries, truncated: listing.truncated, recent })
    }

    pub(super) async fn check_path(&self, action: PathAction, path: &str, file: bool) -> Result<(), String> {
        self.check()?;
        if !path.starts_with('/') || !clean(path) || path.split('/').any(|part| matches!(part, "." | "..")) {
            return Err("Choose an absolute path on this host.".into());
        }
        // A listed file can disappear or become a folder before the
        // picker closes. Recheck it before insertion or Quick Look.
        if file || action != PathAction::Preview {
            if file {
                let (parent, name) = path.rsplit_once('/').ok_or(CHANGED)?;
                if action == PathAction::Change || !leaf(name) {
                    return Err("Choose a folder.".into());
                }
                let parent = if parent.is_empty() { "/" } else { parent };
                let entries = self.listing(parent, name, true).await?;
                if entries.path.trim_end_matches('/') != parent.trim_end_matches('/') || !entries.entries.iter().any(|e| e.file && e.name == name) {
                    return Err("The file is no longer in that folder.".into());
                }
            } else {
                self.listing(path, "", false).await?;
            }
        }
        Ok(())
    }

    pub(crate) async fn use_path(&self, action: PathAction, path: String, file: bool) -> Result<(), String> {
        self.check_path(action, &path, file).await?;
        match action {
            PathAction::Change => self.insert(path.clone(), true).await?,
            PathAction::Insert => self.insert(format!("{} ", self.quote(&path)), false).await?,
            PathAction::Preview => self.preview(path.clone()).await?,
        }
        if action != PathAction::Preview && self.check().is_ok() {
            let _ = self.recent(Edit::Remember(path, file)).await;
        }
        Ok(())
    }

    pub(super) fn quote(&self, path: &str) -> String {
        match self.foreground.as_ref().map(|p| shell_name(&p.name)) {
            Some("fish") => fish_quote(path),
            Some("pwsh" | "powershell") => format!("'{}'", path.replace('\'', "''")),
            _ => shell_quote(path),
        }
    }

    pub(super) async fn input_program(&self) -> Result<TerminalProcessSnapshot, String> {
        self.check()?;
        let current = if self.supports("process") { self.ctrl.terminal_process(&self.key.session_id, &self.key.block_id).await.map_err(message)?.payload } else { TerminalProcessSnapshot::default() };
        let b = self.block.lock().unwrap_or_else(|e| e.into_inner());
        if b.password_prompt || b.copy_mode.is_some() || !b.input_ready || b.has_ended() {
            return Err("The terminal isn’t ready for input.".into());
        }
        if !same_program(self.foreground.as_ref(), current.foreground.as_ref()) {
            return Err("The foreground program changed. Choose the files again.".into());
        }
        Ok(current)
    }

    pub(super) async fn insert(&self, text: String, change: bool) -> Result<(), String> {
        self.shell_method("write")?;
        let hub = crate::ui::the_hub();
        let pane = self.clone();
        let (tx, rx) = oneshot::channel();
        // Share the host's input FIFO. A folder change must never overtake an unanswered keystroke.
        let queued = hub.queue_otalk(&self.key, &self.ctrl, async move {
            let result = async {
                if tx.is_closed() {
                    return Err(CHANGED.into());
                }
                pane.shell_method("write")?;
                let k = &pane.key;
                let process = pane.input_program().await?;
                let input = if change {
                    let mode = pane.ctrl.terminal_input_mode(&k.session_id, &k.block_id).await.map_err(message)?;
                    if !shell_reads(&mode.payload, &process) {
                        return Err("Return to the shell prompt before changing folders.".into());
                    }
                    let shell = &process.foreground.as_ref().ok_or(CHANGED)?.name;
                    folder_command(shell, &text)?
                } else {
                    text
                };
                pane.check()?;
                if tx.is_closed() {
                    return Err(CHANGED.into());
                }
                pane.permit.begin()?;
                pane.before_input();
                if pane.supports("input") {
                    let part = olo_rex_client::InputPart::Paste(input);
                    pane.ctrl.terminal_input(&k.session_id, &k.block_id, &[part]).await.map_err(message)?;
                } else {
                    pane.ctrl.terminal_write(&k.session_id, &k.block_id, &input).await.map_err(message)?;
                }
                Ok::<(), String>(())
            }
            .await;
            let _ = tx.send(result);
        });
        if !queued {
            return Err("The terminal isn’t ready for input.".into());
        }
        rx.await.map_err(|_| CHANGED)?
    }
}

fn same_program(was: Option<&olo_rex_client::ProcessInfo>, now: Option<&olo_rex_client::ProcessInfo>) -> bool {
    match (was, now) {
        (Some(a), Some(b)) => a.pid != 0 && a.pid == b.pid && a.user_id == b.user_id && a.name == b.name && a.path == b.path && a.script == b.script,
        (None, None) => true,
        _ => false,
    }
}

fn shell_name(shell: &str) -> &str {
    shell.rsplit('/').next().unwrap_or_default().trim_start_matches('-')
}

fn fish_quote(path: &str) -> String {
    format!("'{}'", path.replace('\\', "\\\\").replace('\'', "\\'"))
}

fn folder_command(shell: &str, path: &str) -> Result<String, String> {
    if !clean(path) || !path.starts_with('/') {
        return Err("Choose an absolute folder path.".into());
    }
    let name = shell_name(shell);
    let arg = match name {
        "bash" | "zsh" | "sh" | "ksh" | "dash" | "ash" => shell_quote(path),
        "fish" => fish_quote(path),
        _ => return Err("Rex can’t change folders in this program. Use Insert Path instead.".into()),
    };
    Ok(format!("cd {arg}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_replaced_or_denied_selection_never_reaches_the_terminal() {
        let hub = RexHub::test_offline(|_| {});
        hub.rt.block_on(async {
            let (control, mut peer) = hub.test_requests().await;
            let key = super::super::install_test_pane(&hub, control);
            let pane = hub.file_pane(&key).unwrap();
            let missing = "The file is no longer in that folder.";
            for (action, file, response, expected) in [
                (PathAction::Insert, false, json!({"status":"denied","path":"/old"}), "You don’t have permission to read that folder."),
                (PathAction::Insert, false, json!({"status":"missing","path":"/old"}), "The folder no longer exists."),
                (PathAction::Insert, true, json!({"status":"ok","path":"/","entries":[{"name":"old"},{"name":"Old","file":true}]}), missing),
                (PathAction::Preview, true, json!({"status":"ok","path":"/","entries":[]}), missing),
                (PathAction::Preview, true, json!({"status":"ok","path":"/","entries":[{"name":"old","file":false}]}), missing),
            ] {
                let choice = pane.use_path(action, "/old".into(), file);
                let server = async {
                    let (request, reply) = peer.recv().await.unwrap();
                    assert_eq!(request["method"], "com.superlogical.terminal.list_dir");
                    assert_eq!(request["payload"]["block_id"], "B");
                    assert_eq!(request["payload"]["args"]["files"], file);
                    if file {
                        assert_eq!(request["payload"]["args"]["path"], "/");
                        assert_eq!(request["payload"]["args"]["prefix"], "old");
                    }
                    reply.send(response).unwrap();
                };
                let (result, _) = tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(choice, server) }).await.unwrap();
                assert_eq!(result.unwrap_err(), expected);
                assert!(peer.try_recv().is_err());
            }
        });
    }

    #[test]
    fn switching_programs_without_replacing_the_pane_invalidates_insertion() {
        let a = olo_rex_client::ProcessInfo { pid: 23, name: "bash".into(), ..Default::default() };
        let mut b = a.clone();
        assert!(same_program(Some(&a), Some(&b)));
        b.pid += 1;
        assert!(!same_program(Some(&a), Some(&b)));
        b.pid = a.pid;
        b.name = "vim".into();
        assert!(!same_program(Some(&a), Some(&b)));
        assert!(!same_program(Some(&a), None));
    }

    #[test]
    fn folder_change_is_a_distinct_shell_operation() {
        assert_eq!(folder_command("-bash", "/new folder/it's").unwrap(), "cd '/new folder/it'\\''s'");
        assert_eq!(folder_command("fish", "/a\\b's").unwrap(), "cd '/a\\\\b\\'s'");
        for path in ["relative", "/a\rb", "/a\u{202e}b"] {
            assert!(folder_command("bash", path).is_err());
        }
        assert!(folder_command("vim", "/path").is_err());
    }
}

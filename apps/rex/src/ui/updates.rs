//! Olo publishes the available desktop update beside its selected source.
//! Only Software Update in Preferences can approve an installation here.
//! Olo offers a repository or build folder for the entire desktop.
//! It has no separate Rex release channels or automatic install policy.
use super::*;
use olo_protocol::updates::{self, Source, SourceState};
use std::{io, path::Path};

#[cfg(test)]
mod desktop_tests;
mod visibility;

struct Status {
    generation: String,
    installation: String,
    selected: Option<Source>,
    // The release helper expects the reviewed tag and checksum in addition
    // to the version. Neither value belongs in the client action response.
    release: Option<(String, String)>,
    phase: &'static str,
    progress: Option<f64>,
    name: &'static str,
    installed: Option<String>,
    offered: Option<String>,
    available: bool,
    build: Option<String>,
    checked: Option<u64>,
    release_report_matches: bool,
}

fn read_json(path: &Path) -> Result<Value, String> {
    match olo_xdg::reference::try_read_text(path, 1024 * 1024) {
        Ok(data) => serde_json::from_str(&data).map_err(|e| e.to_string()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Value::Null),
        Err(e) => Err(e.to_string()),
    }
}

impl Status {
    fn read(dir: &Path, display: &str) -> Result<Self, String> {
        let path = dir.join(format!("upgrade-{display}.json"));
        let source: SourceState = serde_json::from_value(read_json(&path.with_extension("source.json"))?).map_err(|_| "This session has no Software Update information.")?;
        if source.generation.is_empty() {
            return Err("The session has not selected an update source.".into());
        }
        let mut offer = read_json(&path)?;
        if offer["generation"] != source.generation || offer["selected"] != json!(source.selected) {
            offer = Value::Null;
        }
        let repo = source.selected.as_ref().and_then(|s| s.repository());
        let mut heard = Value::Null;
        if let Some(repo) = repo {
            let data = read_json(&dir.join(format!("upgrade-releases-{display}.json")))?;
            if data["repo"].as_str().unwrap_or(updates::OFFICIAL_REPO).eq_ignore_ascii_case(repo) {
                heard = data;
            }
        }
        let checked = if repo.is_some() { heard["at"].as_u64() } else { source.checked }.filter(|t| *t != 0);
        let release = &offer["release"];
        let offered =
            release["version"].as_str().filter(|s| !s.is_empty() && repo.is_some_and(|name| name.eq_ignore_ascii_case(release["repo"].as_str().unwrap_or(updates::OFFICIAL_REPO)))).map(str::to_owned);
        let release_report_matches = repo.is_some()
            && match offered.as_deref() {
                Some(version) => heard["version"] == version,
                None => heard["newer"] != true,
            };
        let identity = release["tag"]
            .as_str()
            .zip(release["checksum"].as_str())
            .filter(|(tag, checksum)| !tag.is_empty() && !checksum.is_empty() && offered.is_some())
            .map(|(tag, checksum)| (tag.to_owned(), checksum.to_owned()));
        let build = source.build.is_some() && source.selected.as_ref().is_some_and(|s| s.folder().is_some()) && offer["programs"].as_array().is_some_and(|v| !v.is_empty());
        let name = if source.selected.is_none() {
            "unavailable"
        } else if offer["installing"].is_object() {
            "installing"
        } else if offer["waiting"] == true {
            "waiting"
        } else if source.checking || heard["asking"] == true {
            "checking"
        } else if source.problem.is_some() || heard["error"].is_string() || offer["failed"].is_string() {
            "failed"
        } else if offered.is_some() || build {
            "available"
        } else if checked.is_some() && heard["newer"] != true && source.build.is_none() {
            "current"
        } else {
            "unknown"
        };
        let phase = match (name, offer["installing"]["doing"].as_str()) {
            ("installing", Some("downloading")) => "downloading",
            ("installing", Some("unpacking")) => "unpacking",
            _ => name,
        };
        let progress = offer["installing"]["fraction"].as_f64().filter(|fraction| (0.0..=1.0).contains(fraction));
        Ok(Self {
            generation: source.generation,
            installation: source.installation,
            selected: source.selected,
            release: identity,
            name,
            phase,
            progress,
            installed: source.version,
            offered,
            available: name == "available",
            build: source.build,
            checked,
            release_report_matches,
        })
    }

    fn same_offer(&self, current: &Self) -> bool {
        self.available
            && current.available
            && self.same_source(current)
            && self.offered == current.offered
            && self.build == current.build
            && self.release == current.release
            && (self.offered.is_none() || self.release.is_some())
    }

    fn same_source(&self, current: &Self) -> bool {
        self.generation == current.generation && self.installation == current.installation && self.selected == current.selected && self.installed == current.installed
    }

    fn report(&self) -> Value {
        let replaced = std::env::current_exe().ok().map(|p| p.as_os_str().as_encoded_bytes().ends_with(b" (deleted)"));
        // A repository and a build folder are desktop sources. A fork can
        // publish any release it chooses, so only identify the official stream.
        let source = match &self.selected {
            Some(Source::Repository(name)) if updates::is_official_repo(name) => "official",
            Some(Source::Repository(_)) => "repository",
            Some(Source::Folder(_)) => "build",
            None => "unavailable",
        };
        let repository = matches!(self.selected, Some(Source::Repository(_)));
        json!({
            "status": self.name, "phase": self.phase, "progress": self.progress,
            "scope": "desktop", "source": source, "channel": (source == "official").then_some("stable"),
            "automation": repository.then_some("notify"), "approval_required": true,
            "channel_editable": false, "automation_editable": false,
            "version":self.installed, "available":self.available,
            "available_version":self.offered, "checked":self.checked, "pending_restart":replaced
        })
    }
}

#[derive(Clone, Default)]
enum Desktop {
    #[default]
    Olo,
    #[cfg(test)]
    Private(Arc<desktop_tests::Supervisor>),
}

impl Desktop {
    fn session(&self) -> Result<(PathBuf, String, Status), String> {
        match self {
            Self::Olo => session(),
            #[cfg(test)]
            Self::Private(supervisor) => supervisor.read(),
        }
    }

    fn check(&self, dir: &Path, display: &str, before: Status) -> Result<Status, String> {
        if matches!(before.name, "installing" | "waiting" | "checking") {
            return Ok(before);
        }
        if before.name == "unavailable" {
            return Err("Choose an update source in About Olo.".into());
        }
        match self {
            Self::Olo => check(dir, display, before),
            #[cfg(test)]
            Self::Private(supervisor) => request_check(dir, display, before, Duration::from_secs(3), || supervisor.consume(dir, display)),
        }
    }

    fn preferences(&self, panel: &str) -> Result<(), String> {
        match self {
            Self::Olo => windows::preferences(panel, None),
            #[cfg(test)]
            Self::Private(supervisor) => supervisor.open(panel),
        }
    }
}

// Use the same check request as About Olo. Never replace a pending
// choice, and signal only the process held for this app's own display.
fn check(dir: &Path, display: &str, before: Status) -> Result<Status, String> {
    let pid: i32 = std::env::var("OLO_SESSION_PID").ok().and_then(|s| s.parse().ok()).filter(|pid| *pid > 1).ok_or("Olo is not supervising this app.")?;
    let session = olo_system::process::Id::now(pid).hold().map_err(|e| e.to_string())?.ok_or("The Olo session ended.")?;
    if olo_xdg::session::display_session_pid() != Some(pid) {
        return Err("The app’s session changed.".into());
    }
    request_check(dir, display, before, Duration::from_secs(15), || {
        if !session.signal(libc::SIGUSR2).map_err(|e| e.to_string())? {
            return Err("The Olo session ended.".into());
        }
        Ok(())
    })
}

fn request_check(dir: &Path, display: &str, before: Status, wait: Duration, signal: impl FnOnce() -> Result<(), String>) -> Result<Status, String> {
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let paths = [format!("upgrade-{display}.json"), format!("upgrade-{display}.source.json"), format!("upgrade-releases-{display}.json")].map(|name| dir.join(name));
    // The source and the offer can be republished before the check runs.
    // Only the release report tells us a same-second reply arrived.
    use std::sync::atomic::{AtomicBool, Ordering};
    let report = paths[2].clone();
    let published = Arc::new(AtomicBool::new(false));
    let observed = published.clone();
    let _watch = olo_kit::watch::watch(paths, move |changed| {
        if changed.contains(&report) {
            observed.store(true, Ordering::Release);
        }
        let _ = tx.try_send(());
    })
    .ok_or("Couldn’t watch Software Update.")?;
    let choice = dir.join(format!("upgrade-choice-{display}"));
    // Publish a complete, non-overwriting request. The supervisor consumes it once.
    let pending = dir.join(format!("rex-check-{}", uuid::Uuid::new_v4()));
    updates::write_atomic(&pending, b"check").map_err(|e| e.to_string())?;
    let posted = std::fs::hard_link(&pending, &choice);
    let _ = std::fs::remove_file(pending);
    posted.map_err(|e| format!("Couldn’t request an update check. {e}"))?;
    signal()?;
    let deadline = Instant::now() + wait;
    let mut checking = false;
    loop {
        rx.recv_timeout(deadline.saturating_duration_since(Instant::now())).map_err(|_| "Software Update hasn’t reported a result yet.")?;
        let reported = published.load(Ordering::Acquire);
        let status = Status::read(dir, display)?;
        if !before.same_source(&status) {
            return Err("The update source changed. Check again.".into());
        }
        if status.name == "checking" {
            checking = true;
            continue;
        }
        // One wakeup may cover both "asking" and the completed reply.
        let repeated = status.checked.is_some() && (checking || reported && status.release_report_matches && matches!(choice.try_exists(), Ok(false)));
        if status.name == "failed" || status.name != "unknown" && (status.checked != before.checked || repeated) {
            return Ok(status);
        }
    }
}

fn session() -> Result<(PathBuf, String, Status), String> {
    let display = olo_xdg::session::own_display().filter(|d| !d.is_empty() && *d == olo_xdg::display_name()).ok_or("There is no Olo display for Software Update.")?;
    let dir = olo_xdg::state_runtime_dir();
    let status = Status::read(&dir, &display)?;
    Ok((dir, display, status))
}

fn review(desktop: &Desktop, status: &Status) -> Result<Value, String> {
    if !status.available {
        return Err("Software Update has no update ready to review.".into());
    }
    desktop.preferences("about")?;
    let mut result = status.report();
    result["review_requested"] = true.into();
    result["install_requested"] = false.into();
    Ok(result)
}

fn busy() -> bool {
    // Quick Terminal can be a layer surface, absent from ListWindows.
    if wins().map.values().any(|slot| slot.selection.pinned.as_ref().is_some_and(PinnedWorkspace::quick)) {
        return true;
    }
    let st = the_hub().state.lock().unwrap_or_else(|e| e.into_inner());
    st.blocks.values().any(|block| block.lock().unwrap_or_else(|e| e.into_inner()).upload_progress.is_some())
}

type Wake = tokio::sync::mpsc::Receiver<()>;

async fn idle(wake: &mut Wake, hidden: &mut tokio::sync::watch::Receiver<bool>, running: impl Fn() -> bool) -> Result<bool, String> {
    while !wake.is_closed() && (!*hidden.borrow_and_update() || running()) {
        tokio::select! {
            changed = hidden.changed() => changed.map_err(|_| "Couldn’t identify the Rex windows.")?,
            next = wake.recv() => if next.is_none() { return Ok(false) },
        }
    }
    Ok(!wake.is_closed())
}

fn cancelled() -> Value {
    json!({"cancelled": true, "install_requested": false})
}

struct Deferred {
    wake: Wake,
    window: olo_kit::Invalidator,
}

impl Drop for Deferred {
    fn drop(&mut self) {
        self.wake.close();
        self.window.invalidate();
    }
}

async fn later(desktop: Desktop, mut task: Deferred, permit: automation::Permit) -> Result<Value, String> {
    let reader = desktop.clone();
    let (dir, display, status) = tokio::task::spawn_blocking(move || reader.session()).await.map_err(|e| e.to_string())??;
    if !status.available {
        return Err("Software Update has no update ready to review.".into());
    }
    let reader = desktop.clone();
    let mut visibility = tokio::task::spawn_blocking(move || reader.observe()).await.map_err(|e| e.to_string())??;
    if !idle(&mut task.wake, &mut visibility.hidden, busy).await? {
        return Ok(cancelled());
    }
    drop(visibility);
    tokio::task::spawn_blocking(move || {
        let current = Status::read(&dir, &display)?;
        let hidden = desktop.hidden()?;
        if task.wake.is_closed() {
            return Ok(cancelled());
        }
        if !status.same_offer(&current) || !hidden || busy() {
            return Err("Rex or the update changed. Review the update again.".into());
        }
        permit.begin()?;
        review(&desktop, &current)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// The workspace owns the sole sender. Closing it or pressing Cancel
/// drops that sender. While waiting, only state changes wake the task.
#[derive(Default)]
pub(super) struct Review {
    wake: Option<tokio::sync::mpsc::Sender<()>>,
    desktop: Desktop,
}

impl Review {
    /// About Olo follows the session's update source and shows the offer
    /// even if a download starts while the panel is open.
    pub(super) fn show_status(&self) -> ProviderRun {
        let desktop = self.desktop.clone();
        windows::blocking(move || {
            desktop.preferences("about")?;
            Ok(Value::Null)
        })
    }

    pub(super) fn cancel(&mut self) {
        self.wake = None;
    }

    pub(super) fn pending(&self) -> bool {
        self.wake.as_ref().is_some_and(|tx| !tx.is_closed())
    }

    pub(super) fn changed(&mut self) {
        if let Some(tx) = &self.wake {
            let _ = tx.try_send(());
            if tx.is_closed() {
                self.cancel();
            }
        }
    }

    pub(super) fn action(&mut self, id: &str, cx: &mut olo_kit::Cx<RexWindow>) -> Option<ProviderRun> {
        let check_now = match id {
            "client.notice.dismiss" if self.pending() => {
                self.cancel();
                cx.invalidate();
                return Some(ProviderRun::done(Value::Null));
            }
            "client.update.accept_when_idle" => {
                if self.pending() {
                    return Some(ProviderRun::refused("A review is already waiting."));
                }
                return Some(ProviderRun::waiting(|permit| {
                    let (tx, wake) = tokio::sync::mpsc::channel(1);
                    self.wake = Some(tx);
                    cx.invalidate();
                    later(self.desktop.clone(), Deferred { wake, window: cx.invalidator() }, permit)
                }));
            }
            "client.update.check" => true,
            "client.update.status" => false,
            "client.update.install" | "client.update.accept" => {
                let desktop = self.desktop.clone();
                return Some(windows::blocking(move || review(&desktop, &desktop.session()?.2)));
            }
            _ => return None,
        };
        let desktop = self.desktop.clone();
        Some(windows::blocking(move || {
            let (dir, display, before) = desktop.session()?;
            if check_now { Ok(desktop.check(&dir, &display, before)?.report()) } else { Ok(before.report()) }
        }))
    }
}

#[cfg(test)]
mod tests;

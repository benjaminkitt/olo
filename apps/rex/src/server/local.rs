//! An explicit request in OTalk can update this computer's installed Rex
//! package. PackageKit checks its signature and asks for authorization.
//! A change of repository or installation method belongs to the administrator.

mod candidate;

use olo_rex_client::{
    ControlClient, RexEndpoint, ServerVersion,
    manage::upgrade::{self, Activation, Channel, Installation, Runtime},
};
use olo_system::{
    packages::{self, Package, Progress},
    systemd::{self, UnitState},
};
use std::{
    fs, io,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

const EXE: &str = "/usr/bin/rex";
const APT: &str = "/etc/apt/sources.list.d/rex.sources";
const DNF: &str = "/etc/yum.repos.d/rex.repo";
const UNITS: [&str; 4] = ["rex.service", "rex.socket", "rex-login-server.service", "rex-login-server.socket"];
const ADMIN: &str = "Ask the administrator to check the installed Rex package and its signed repository.";
const CHANGED: &str = "The installation or running server changed. Check again before updating.";
const SAVING: &str = "Couldn’t save the server settings. Ask the administrator to make a backup before updating.";

#[derive(Clone, PartialEq)]
struct Installed {
    method: Installation,
    channel: Channel,
    source: String,
    id: String,
    arch: String,
    version: String,
    commit: String,
    units: Vec<UnitState>,
}

#[derive(Clone, PartialEq)]
pub(crate) struct Plan {
    before: Installed,
    package: String,
    version: String,
    running: String,
    instance: String,
    selected: u32,
    sessions: u64,
}

fn source(method: Installation, text: &str) -> Option<Channel> {
    let field = |prefix: &str| {
        let mut choices = text.lines().filter_map(|line| line.trim().strip_prefix(prefix)).map(str::trim);
        let value = choices.next()?;
        choices.next().is_none().then_some(value)
    };
    let name = match method {
        Installation::Apt
            if field("URIs:")?.trim_end_matches('/') == "https://pkgs.superlogical.com/rex/apt"
                && matches!(field("Signed-By:")?, "/usr/share/keyrings/rex-archive-keyring.gpg" | "/etc/apt/keyrings/rex-archive-keyring.gpg")
                && !text.lines().any(|l| l.to_ascii_lowercase().starts_with("trusted:")) =>
        {
            field("Suites:")?
        }
        Installation::Dnf if field("repo_gpgcheck=")? == "1" && field("gpgcheck=")? == "1" && field("gpgkey=")? == "https://pkgs.superlogical.com/rex/keys/rex.asc" => {
            field("baseurl=")?.strip_prefix("https://pkgs.superlogical.com/rex/rpm/")?.split_once('/')?.0
        }
        _ => return None,
    };
    Channel::parse(name)
}

// Check the entire reply before accepting the version or commit. An executable
// can close its output pipe without exiting, so the deadline covers both.
async fn build_commit(exe: &Path, version: &str, deadline: std::time::Duration) -> Result<String, &'static str> {
    use std::process::Stdio;
    use tokio::io::AsyncReadExt as _;
    const LIMIT: usize = 64 * 1024;

    let probe = async {
        let mut child = tokio::process::Command::new(exe).arg("version").env_clear().stdin(Stdio::null()).stderr(Stdio::null()).stdout(Stdio::piped()).kill_on_drop(true).spawn().map_err(|_| ADMIN)?;
        let mut bytes = Vec::new();
        let n = child.stdout.take().ok_or(ADMIN)?.take((LIMIT + 1) as u64).read_to_end(&mut bytes).await.map_err(|_| ADMIN)?;
        if n > LIMIT || !child.wait().await.map_err(|_| ADMIN)?.success() {
            return Err(ADMIN);
        }
        let report = std::str::from_utf8(&bytes).map_err(|_| ADMIN)?;
        let mut lines = report.lines();
        if report.contains('\0') || lines.next().and_then(|l| l.strip_prefix("rex ")) != Some(version) || lines.any(|l| l.starts_with("rex ")) {
            return Err(ADMIN);
        }
        let mut commits = report.lines().filter(|line| line.starts_with("commit:"));
        let commit = commits.next().and_then(|line| line.strip_prefix("commit: ")).ok_or(ADMIN)?;
        if commits.next().is_some() || commit.len() != 40 || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(ADMIN);
        }
        Ok(commit.to_owned())
    };
    tokio::time::timeout(deadline, probe).await.map_err(|_| ADMIN)?
}

/// The commit that build of the program reports. For a worker thread. The
/// app's runtime ends when the person quits, which can be during an
/// update, and waiting on it from here would panic then. So this has a
/// runtime of its own.
fn built_from(exe: &Path, version: &str) -> Result<String, &'static str> {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|_| ADMIN)?;
    runtime.block_on(build_commit(exe, version, std::time::Duration::from_secs(5)))
}

fn installed() -> Result<Installed, String> {
    let metadata = fs::symlink_metadata(EXE).map_err(|_| ADMIN)?;
    if !metadata.is_file() || metadata.uid() != 0 || metadata.mode() & 0o022 != 0 {
        return Err(ADMIN.into());
    }
    let mut directories = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()).collect::<Vec<_>>();
    directories.push("/usr/local/bin".into());
    if let Some(home) = std::env::var_os("HOME") {
        directories.push(PathBuf::from(home).join(".local/bin"));
    }
    if directories.iter().filter_map(|dir| dir.join("rex").metadata().ok()).any(|info| info.is_file() && info.mode() & 0o111 != 0 && (metadata.dev(), metadata.ino()) != (info.dev(), info.ino())) {
        return Err("More than one copy of Rex is installed. Choose which copy to keep on the host before updating.".into());
    }
    let system = olo_xdg::reference::try_read_text(Path::new("/etc/os-release"), 65536).map_err(|_| ADMIN)?;
    let distro = system.lines().find_map(|l| l.strip_prefix("ID=")).unwrap_or_default().trim_matches('"');
    let (method, file) = match distro {
        "ubuntu" => (Installation::Apt, APT),
        "fedora" => (Installation::Dnf, DNF),
        _ => return Err(ADMIN.into()),
    };
    let repo = olo_xdg::reference::try_read_text(Path::new(file), 65536).map_err(|_| ADMIN)?;
    let channel = source(method, &repo).ok_or(ADMIN)?;
    let mut matches = packages::resolve(&["rex"]).map_err(|_| ADMIN)?.into_iter().filter(|p| p.installed && p.name() == "rex");
    let package = matches.next().ok_or(ADMIN)?;
    if matches.next().is_some() {
        return Err(ADMIN.into());
    }
    let arch = package.id.split(';').nth(2).ok_or(ADMIN)?.to_owned();
    if !matches!((std::env::consts::ARCH, arch.as_str()), ("x86_64", "amd64" | "x86_64") | ("aarch64", "arm64" | "aarch64")) {
        return Err(ADMIN.into());
    }
    let version = upgrade::package_version(method, package.version()).ok_or(ADMIN)?;
    let commit = built_from(Path::new(EXE), &version)?;
    let units = UNITS.iter().map(|name| systemd::unit_state(name).map_err(|_| ADMIN)).collect::<Result<Vec<_>, _>>()?;
    Ok(Installed { method, channel, source: repo, id: package.id, arch, version, commit, units })
}

fn choose(before: &Installed, updates: &[Package]) -> Result<(String, String), String> {
    let mut choices = updates.iter().filter_map(|p| {
        let version = candidate::target(before.method, before.channel, &before.arch, &before.version, p)?;
        Some((p.id.clone(), version))
    });
    let first = choices.next().ok_or("PackageKit has no verified Rex update for this channel.")?;
    if choices.next().is_some() {
        return Err(ADMIN.into());
    }
    Ok(first)
}

fn local(host: &crate::hub::HostRuntime) -> Option<&ControlClient> {
    if !host.is_local || host.server_socket.is_none() || !matches!(host.endpoint, Some(RexEndpoint::Local { autostart: true })) || host.conn_state != crate::hub::HostConnState::Connected {
        return None;
    }
    host.control.as_ref().filter(|ctrl| !ctrl.is_closed())
}

fn control() -> Result<ControlClient, String> {
    let hub = crate::ui::app_hub().ok_or(CHANGED)?;
    let state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
    state.hosts.get("local").and_then(local).cloned().ok_or_else(|| CHANGED.into())
}

pub(crate) fn available() -> bool {
    crate::alternate::profile().is_some() && control().is_ok()
}

fn activation(version: &str, commit: &str, requested: &ControlClient, current: Option<&ControlClient>, reply: ServerVersion) -> Activation {
    if !current.is_some_and(|c| !c.is_closed() && c.same_connection(requested)) {
        return Activation::Unverified;
    }
    let runtime = Runtime { version: reply.version, commit: reply.commit, maximum: reply.api_revision, selected: requested.api_revision() };
    runtime.activation_against(version, commit)
}

async fn running(installed: &Installed) -> Activation {
    let Ok(client) = control() else { return Activation::Unverified };
    let Ok(Ok(reply)) = tokio::time::timeout(std::time::Duration::from_secs(8), client.server_version()).await else { return Activation::Unverified };
    activation(&installed.version, &installed.commit, &client, control().ok().as_ref(), reply.payload)
}

pub(crate) async fn check() -> Result<Plan, String> {
    crate::alternate::profile().ok_or(ADMIN)?;
    let ctrl = control()?;
    let (status, version) = tokio::try_join!(ctrl.server_status(), ctrl.server_version()).map_err(|_| CHANGED)?;
    let status = status.payload;
    let current = version.payload;
    let selected = ctrl.api_revision();
    let probe = tokio::task::spawn_blocking(move || {
        let process = fs::read_link(format!("/proc/{}/exe", status.pid)).map_err(|_| ADMIN)?;
        if process != Path::new(EXE) && process != Path::new("/usr/bin/rex (deleted)") {
            return Err(ADMIN.into());
        }
        let before = installed()?;
        let updates = packages::updates().map_err(|_| ADMIN)?;
        let (package, version) = choose(&before, &updates)?;
        Ok::<_, String>(Plan {
            before,
            package,
            version,
            running: format!("{} ({:.12})", current.version, current.commit),
            selected,
            instance: status.instance_id,
            sessions: status.session_count as u64,
        })
    })
    .await
    .map_err(|_| CHANGED)??;
    if !control()?.same_connection(&ctrl) {
        return Err(CHANGED.into());
    }
    Ok(probe)
}

impl Plan {
    // PackageKit changes the repository field of the ID on installation.
    // The name, package version and architecture must still match the offer.
    fn matches_installation(&self, after: &Installed) -> bool {
        let Some((expected, _)) = self.package.rsplit_once(';') else { return false };
        after.id.rsplit_once(';').is_some_and(|(id, _)| id == expected)
            && after.method == self.before.method
            && after.version == self.version
            && after.channel == self.before.channel
            && after.units == self.before.units
            && upgrade::verified_build(&after.version).is_none_or(|(commit, _)| commit == after.commit)
    }

    pub(crate) fn question(&self) -> String {
        let installed = format!("{} ({:.12})", self.before.version, self.before.commit);
        let route = format!("{} · {} · {}", self.before.method.name(), self.before.arch, self.before.channel.name());
        let target = if let Some((commit, api)) = upgrade::verified_build(&self.version) { format!("{} ({commit:.12}) · API {api}", self.version) } else { self.version.clone() };
        let mut impact = Vec::new();
        if self.before.units[0].active {
            impact.push(olo_kit::words::tr("Updating can restart the shared server and end every program on it. Save everyone’s work first."));
        }
        if self.before.units[2].active {
            impact.push(olo_kit::words::tr("The login service may restart. Each account keeps its running server until its clients and sessions close."));
        }
        if impact.is_empty() {
            impact.push(olo_kit::words::tr("Running servers keep their current build until they stop. Stopped services stay stopped."));
        }
        olo_kit::tr!("Update {} on this computer to {}?\n{}\nInstalled {} · Running {} · API {}\nOpen sessions on this connection · {}\n{}\nOTalk will save the settings in its private recovery folder. PackageKit may ask for authorization.",
            EXE, target, route, installed, self.running, self.selected, self.sessions, impact.join("\n")).to_string()
    }
}

// Save regular configuration files only. Never follow links into a
// different tree or copy a service socket, database or runtime directory.
fn copy_settings(path: &Path, backup: &Path, bytes: &mut u64, entries: &mut usize) -> io::Result<()> {
    let info = match path.symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        other => other?,
    };
    *entries = entries.checked_sub(1).ok_or(io::ErrorKind::InvalidData)?;
    let to = backup.join(path.strip_prefix("/").map_err(io::Error::other)?);
    if info.is_dir() {
        fs::create_dir_all(&to)?;
        for item in fs::read_dir(path)? {
            copy_settings(&item?.path(), backup, bytes, entries)?;
        }
    } else {
        if !info.is_file() || info.len() > *bytes {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let content = olo_xdg::reference::read_bytes(path, *bytes).ok_or(io::ErrorKind::InvalidData)?;
        *bytes -= content.len() as u64;
        fs::create_dir_all(to.parent().unwrap())?;
        private_write(&to, &content)?;
    }
    Ok(())
}

fn private_write(path: &Path, content: &[u8]) -> io::Result<()> {
    use std::io::Write;
    let mut file = fs::OpenOptions::new().create_new(true).write(true).mode(0o600).open(path)?;
    file.write_all(content)?;
    file.sync_all()
}

fn backup(before: &Installed, dir: &Path) -> io::Result<()> {
    fs::DirBuilder::new().mode(0o700).create(dir)?;
    let (mut bytes, mut entries) = (16 * 1024 * 1024, 512);
    for path in ["/etc/rex", "/etc/pam.d/rex-login-server", if before.method == Installation::Apt { APT } else { DNF }] {
        copy_settings(Path::new(path), dir, &mut bytes, &mut entries)?;
    }
    for name in UNITS {
        for suffix in ["", ".d"] {
            copy_settings(&PathBuf::from(format!("/etc/systemd/system/{name}{suffix}")), dir, &mut bytes, &mut entries)?;
        }
    }
    let record = serde_json::json!({"package":before.id, "commit":before.commit, "channel":before.channel, "units":before.units});
    private_write(&dir.join("previous.json"), &serde_json::to_vec_pretty(&record)?)
}

// A package request can finish after the client loses its reply. Only
// an independent receipt can establish the result of a submission.
fn install_checked<E>(
    plan: &Plan,
    recovery: &Path,
    cancel: &AtomicBool,
    progress: &impl Fn(String),
    mut inspect: impl FnMut() -> Result<Installed, String>,
    submit: impl FnOnce(Vec<String>, &mut dyn FnMut(Progress)) -> Result<(), E>,
) -> Result<Installed, String> {
    if inspect()? != plan.before {
        return Err(CHANGED.into());
    }
    if cancel.load(Ordering::Acquire) {
        return Err("Canceled before changing Rex.".into());
    }
    progress("Installing Rex…".into());
    let uncertain = || format!("Check PackageKit and the recovery copy in {} before retrying.", recovery.display());
    submit(vec![plan.package.clone()], &mut |stage| match stage {
        Progress::Percent(p) => progress(format!("{p}%")),
        Progress::Status(text) => progress(text.into()),
        Progress::Package(_) => {}
    })
    .map_err(|_| uncertain())?;
    progress("Checking the installed program…".into());
    let after = inspect().map_err(|_| uncertain())?;
    if !plan.matches_installation(&after) {
        return Err(uncertain());
    }
    Ok(after)
}

/// Cancels an update the app no longer waits for.
struct Unattended(Option<Arc<AtomicBool>>);

impl Drop for Unattended {
    fn drop(&mut self) {
        if let Some(cancel) = self.0.take() {
            cancel.store(true, Ordering::Release);
        }
    }
}

pub(crate) async fn apply(plan: Plan, cancel: Arc<AtomicBool>, progress: impl Fn(String) + Send + 'static) -> Result<String, String> {
    if check().await? != plan {
        return Err(CHANGED.into());
    }
    let recovery = crate::alternate::profile().ok_or(ADMIN)?.join(format!("rex-recovery-{}", uuid::Uuid::new_v4()));
    // When the person quits, this future is dropped but the thread runs on
    // for as long as the process does. It must not start an installation
    // then. One that PackageKit has already accepted is PackageKit's.
    let mut unattended = Unattended(Some(cancel.clone()));
    let updated = tokio::task::spawn_blocking(move || {
        if cancel.load(Ordering::Acquire) {
            return Err("Canceled before changing Rex.".into());
        }
        progress("Saving the old configuration…".into());
        backup(&plan.before, &recovery).map_err(|_| SAVING)?;
        let after = install_checked(&plan, &recovery, &cancel, &progress, installed, packages::update)?;
        Ok::<_, String>((after, recovery))
    })
    .await;
    unattended.0 = None;
    let (after, recovery) = updated.map_err(|_| "Check the installed and running versions before trying again.")??;
    let status = match running(&after).await {
        Activation::Active => "Rex is running the installed build.",
        Activation::Pending => "Rex is installed. Activation is pending.",
        Activation::Unverified => "The running build hasn’t been verified.",
    };
    Ok(format!("{} · {}\n{}", after.version, olo_kit::words::tr(status), recovery.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn package_version_needs_one_complete_bounded_report_and_a_successful_exit() {
        use std::{os::unix::fs::PermissionsExt, time::Duration};

        // (In a process of its own, as the one below.)
        if olo_kit::lint::own_program("server::local::tests::package_version_needs_one_complete_bounded_report_and_a_successful_exit").is_some() {
            return;
        }
        let private = crate::test_dir::with_limit("rx-", 70);
        let exe = private.path().join("rex");
        let script = |body: &str| {
            fs::write(&exe, format!("#!/bin/sh\n[ \"$1\" = version ] || exit 8\n{body}\n")).unwrap();
            fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
        };
        let commit = "a".repeat(40);
        let report = format!("rex 1.0.1\ncommit: {commit}\n");
        let print = format!("printf '%s' '{report}'");
        let room = 65536 - report.len();
        let probe = || build_commit(&exe, "1.0.1", Duration::from_secs(5));
        script(&format!("{print}\nprintf '%{room}s' ''"));
        assert_eq!(probe().await.unwrap(), commit);
        for body in [
            format!("{print}\nprintf '%{}s' ''", room + 1),
            format!("{print}\nprintf '\\000'"),
            format!("{print}\necho 'commit: {commit}'"),
            format!("{print}\necho 'rex 1.0.1'"),
            format!("{print}\nexit 3"),
            print.replace("1.0.1", "1.0.2"),
            print.replace(&commit, "a"),
            print.replace(&commit, &"x".repeat(40)),
        ] {
            script(&body);
            assert_eq!(probe().await.unwrap_err(), ADMIN);
        }
        for close in ["", "exec 1>&-"] {
            script(&format!("{print}\n{close}\nexec /usr/bin/sleep 10"));
            let hung = build_commit(&exe, "1.0.1", Duration::from_millis(200));
            assert_eq!(tokio::time::timeout(Duration::from_secs(2), hung).await.unwrap().unwrap_err(), ADMIN);
        }
    }

    /// The person quits while an update runs. The app's runtime ends, and the
    /// update's thread comes to check the installed program after that. A
    /// panic there is written up as a crash of the app.
    #[test]
    fn quitting_during_an_update_does_not_crash_the_check_of_the_installed_program() {
        use std::{os::unix::fs::PermissionsExt, sync::mpsc, time::Duration};

        // (In a process of its own: one that another test forks meanwhile
        // has the program open for writing, and it can't be run then.)
        if olo_kit::lint::own_program("server::local::tests::quitting_during_an_update_does_not_crash_the_check_of_the_installed_program").is_some() {
            return;
        }
        let private = crate::test_dir::with_limit("rx-", 70);
        let exe = private.path().join("rex");
        let commit = "b".repeat(40);
        fs::write(&exe, format!("#!/bin/sh\nprintf 'rex 1.0.1\\ncommit: {commit}\\n'\n")).unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();

        let app = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
        let (began, updating) = mpsc::channel();
        let (quit, has_quit) = mpsc::channel::<()>();
        let (said, answer) = mpsc::channel();
        app.spawn_blocking(move || {
            began.send(()).unwrap();
            has_quit.recv().unwrap();
            said.send(built_from(&exe, "1.0.1")).unwrap();
        });
        let patience = Duration::from_secs(30);
        updating.recv_timeout(patience).unwrap();
        app.shutdown_background();
        quit.send(()).unwrap();
        assert_eq!(answer.recv_timeout(patience).expect("the update's thread panicked").unwrap(), commit);
    }

    #[test]
    fn a_replaced_or_custom_local_connection_cannot_confirm_package_activation() {
        use crate::hub::{HostRuntime, RexHub};

        let hub = RexHub::test_offline(|_| {});
        let (checked, _first) = hub.rt.block_on(hub.test_requests_at(Some(19)));
        let (replacement, _next) = hub.rt.block_on(hub.test_requests_at(Some(75)));
        let mut host = HostRuntime::test_connected("local", Default::default());
        host.is_local = true;
        host.control = Some(checked.clone());
        host.server_socket = Some("/fixture/server.sock".into());
        host.endpoint = Some(RexEndpoint::Local { autostart: true });
        let candidate = "1.1.0-snapshot.3930";
        let (commit, maximum) = upgrade::verified_build(candidate).unwrap();
        let reply = |api_revision| ServerVersion { version: candidate.into(), commit: commit.into(), api_revision, ..Default::default() };
        assert_eq!(activation(candidate, commit, &checked, local(&host), reply(maximum)), Activation::Active);
        assert_eq!(activation(candidate, commit, &checked, local(&host), reply(69)), Activation::Unverified);
        assert_eq!(activation(candidate, "different", &checked, local(&host), reply(maximum)), Activation::Pending);

        host.control = Some(replacement.clone());
        assert_eq!(activation(candidate, commit, &checked, local(&host), reply(maximum)), Activation::Unverified);
        assert_eq!(activation(candidate, commit, &replacement, local(&host), reply(maximum)), Activation::Active);
        host.endpoint = Some(RexEndpoint::Unix("/fixture/other.sock".into()));
        assert!(local(&host).is_none());
        host.endpoint = Some(RexEndpoint::Local { autostart: false });
        assert!(local(&host).is_none());
    }

    fn local_plan() -> Plan {
        Plan {
            before: Installed {
                method: Installation::Dnf,
                channel: Channel::Snapshot,
                source: String::new(),
                id: "rex;1.1.0~alpha.3927-1;x86_64;installed".into(),
                arch: "x86_64".into(),
                version: "1.1.0-snapshot.3927".into(),
                commit: upgrade::verified_build("1.1.0-snapshot.3927").unwrap().0.into(),
                units: vec![UnitState::default(); 4],
            },
            package: "rex;1.1.0~alpha.3930-1;x86_64;rex".into(),
            version: "1.1.0-snapshot.3930".into(),
            running: "1.1.0-snapshot.3927".into(),
            instance: "private".into(),
            selected: 75,
            sessions: 3,
        }
    }

    #[test]
    fn a_denied_local_update_or_a_lost_receipt_never_resubmits_the_package() {
        let plan = local_plan();
        let recovery = Path::new("/private/backup");
        for (case, expected_checks, expected_calls) in [("service", 1, 0), ("cancel", 1, 0), ("denied", 1, 1), ("lost", 2, 1), ("unchanged", 2, 1), ("verified", 2, 1)] {
            let cancel = AtomicBool::new(false);
            let (mut checks, mut calls) = (0, 0);
            let notices = std::cell::RefCell::new(Vec::new());
            let result = install_checked(
                &plan,
                recovery,
                &cancel,
                &|text| notices.borrow_mut().push(text),
                || {
                    checks += 1;
                    let mut current = plan.before.clone();
                    match case {
                        "service" => current.units[2].active = true,
                        "cancel" => cancel.store(true, Ordering::Release),
                        "lost" if checks == 2 => return Err("private probe detail".into()),
                        "verified" if checks == 2 => return Ok(local_receipt(&plan)),
                        _ => {}
                    }
                    Ok(current)
                },
                |ids, progress| {
                    calls += 1;
                    assert_eq!(ids, [plan.package.clone()]);
                    progress(Progress::Package("private package detail".into()));
                    if case == "denied" { Err("private policy detail") } else { Ok(()) }
                },
            );
            assert_eq!((checks, calls), (expected_checks, expected_calls), "{case}");
            assert!(!notices.into_inner().iter().any(|text| text.contains("private")));
            if case == "verified" {
                assert!(result.unwrap() == local_receipt(&plan));
                continue;
            }
            let error = result.err().expect("no verified installation");
            match case {
                "service" => assert_eq!(error, CHANGED),
                "cancel" => assert_eq!(error, "Canceled before changing Rex."),
                _ => assert_eq!(error, "Check PackageKit and the recovery copy in /private/backup before retrying."),
            }
        }
    }

    fn local_receipt(plan: &Plan) -> Installed {
        let mut after = plan.before.clone();
        after.id = "rex;1.1.0~alpha.3930-1;x86_64;installed".into();
        after.version.clone_from(&plan.version);
        after.commit = upgrade::verified_build(&after.version).unwrap().0.into();
        after
    }

    #[test]
    fn a_local_package_receipt_needs_the_approved_build_and_service_states() {
        let plan = local_plan();
        let after = local_receipt(&plan);
        assert!(plan.matches_installation(&after));

        let reject = |change: fn(&mut Installed)| {
            let mut different = after.clone();
            change(&mut different);
            assert!(!plan.matches_installation(&different));
        };
        reject(|i| i.commit = upgrade::verified_build("1.1.0-snapshot.3927").unwrap().0.into());
        reject(|i| i.version = "1.1.0-snapshot.3927".into());
        reject(|i| i.id = "rex;1.1.0~alpha.3930-2;x86_64;installed".into());
        reject(|i| i.id = "rex;1.1.0~alpha.3930-1;aarch64;installed".into());
        reject(|i| i.channel = Channel::Preview);
        reject(|i| i.method = Installation::Apt);
        reject(|i| i.units[0].active = true);
        reject(|i| i.units[3].enabled = true);
    }

    #[test]
    fn local_package_confirmation_names_every_active_service() {
        let mut plan = local_plan();
        let shared = olo_kit::words::tr("Updating can restart the shared server and end every program on it. Save everyone’s work first.");
        let login = olo_kit::words::tr("The login service may restart. Each account keeps its running server until its clients and sessions close.");
        let stopped = olo_kit::words::tr("Running servers keep their current build until they stop. Stopped services stay stopped.");
        for (server, listener) in [(false, false), (true, false), (false, true), (true, true)] {
            plan.before.units[0].active = server;
            plan.before.units[2].active = listener;
            let question = plan.question();
            assert_eq!(question.contains(shared), server);
            assert_eq!(question.contains(login), listener);
            assert_eq!(question.contains(stopped), !server && !listener);
        }
    }

    #[test]
    fn trusted_update_pins_the_package_id_and_keeps_the_configured_channel() {
        let repository = "[rex]\nbaseurl=https://pkgs.superlogical.com/rex/rpm/snapshot/$basearch\ngpgcheck=1\nrepo_gpgcheck=1\ngpgkey=https://pkgs.superlogical.com/rex/keys/rex.asc\n";
        assert_eq!(source(Installation::Dnf, repository), Some(Channel::Snapshot));
        assert!(source(Installation::Dnf, &repository.replace("repo_gpgcheck=1", "repo_gpgcheck=0")).is_none());
        let apt = "URIs: https://pkgs.superlogical.com/rex/apt\nSuites: preview\nSigned-By: /usr/share/keyrings/rex-archive-keyring.gpg\n";
        assert_eq!(source(Installation::Apt, apt), Some(Channel::Preview));
        assert!(source(Installation::Apt, &format!("{apt}Trusted: yes\n")).is_none());
        let installed = Installed {
            method: Installation::Dnf,
            channel: Channel::Snapshot,
            source: repository.into(),
            id: "rex;1.1.0~alpha.3927-1;x86_64;installed".into(),
            arch: "x86_64".into(),
            version: "1.1.0-snapshot.3927".into(),
            commit: "a".repeat(40),
            units: vec![UnitState::default(); 4],
        };
        let package = |id: &str| Package { id: id.into(), summary: String::new(), installed: false };
        let desired = package("rex;1.1.0~alpha.3930-1;x86_64;rex");
        let (id, version) = choose(&installed, std::slice::from_ref(&desired)).unwrap();
        assert_eq!(id, desired.id);
        assert_eq!(upgrade::verified_build(&version).unwrap().1, 75);
        for other in ["rex;1.1.0~preview.4-1;x86_64;rex", "rex;1.1.0~alpha.10-1;x86_64;rex", "rex;1.1.0~alpha.3930-1;arm64;rex", "rex;1.1.0~alpha.3930-1;x86_64;third-party"] {
            assert!(choose(&installed, &[package(other)]).is_err());
        }
        assert!(choose(&installed, &[desired.clone(), desired]).is_err());
    }

    #[test]
    fn backup_requires_readable_regular_files_and_never_follows_links() {
        let private = crate::test_dir::with_limit("rx-", 70);
        let source = private.path().join("settings");
        let dest = private.path().join("copy");
        fs::write(&source, b"fixture").unwrap();
        copy_settings(&source, &dest, &mut 256, &mut 4).unwrap();
        let saved = dest.join(source.strip_prefix("/").unwrap());
        assert_eq!(fs::read(&saved).unwrap(), b"fixture");
        assert_eq!(saved.metadata().unwrap().mode() & 0o777, 0o600);
        let link = private.path().join("link");
        std::os::unix::fs::symlink(&source, &link).unwrap();
        assert!(copy_settings(&link, &dest, &mut 256, &mut 4).is_err());
        assert!(copy_settings(&source, &dest, &mut 3, &mut 4).is_err());
    }
}

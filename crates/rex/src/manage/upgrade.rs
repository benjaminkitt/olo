//! Rex upgrades run only on an authorized management connection. The
//! confirmation pins the release, installation, route and restart impact.

use super::{Ran, Server, Service};
use crate::provision::{self, Failed, Fetch, Runner, shell_word};
use crate::tune::RexScope;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};

pub const CHECKING: &str = "Checking the release and active work…";
pub const CANCELLED: &str = "Cancelled before changing Rex.";
const FEED: &str = "https://blob.superlogical.com/api/releases/rex";
const ARCHIVES: &str = "https://blob.superlogical.com/download/rex";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Channel {
    #[default]
    Stable,
    Preview,
    Snapshot,
}

impl Channel {
    pub const ALL: [Self; 3] = [Self::Stable, Self::Preview, Self::Snapshot];

    pub fn name(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Preview => "preview",
            Self::Snapshot => "snapshot",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.name() == s)
    }

    fn feed(self) -> String {
        format!("{FEED}/{}", self.name())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Installation {
    Apt,
    Dnf,
    User,
    Tarball,
}

impl Installation {
    pub fn root(self) -> bool {
        self != Self::User
    }

    pub fn packaged(self) -> bool {
        matches!(self, Self::Apt | Self::Dnf)
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Apt => "APT",
            Self::Dnf => "DNF",
            Self::User => "--user",
            Self::Tarball => "--tarball",
        }
    }
}

// The official .deb and .rpm repositories spell snapshot as ~alpha.
// Preserve the distinction between a tagged preview and a snapshot of
// the same release when the operator requests a channel change.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Version([u64; 3], u8, u64, u64);

fn version(text: &str) -> Option<Version> {
    let text = text.strip_prefix("rex ").unwrap_or(text);
    let (v, release) = match text.rsplit_once('-') {
        Some((v, release)) if release.bytes().all(|b| b.is_ascii_digit()) => (v, release.parse().ok()?),
        _ => (text, 0),
    };
    let (base, rank, n) = if let Some((base, suffix)) = v.split_once(['~', '-']) {
        let (tag, n) = suffix.split_once('.')?;
        let rank = match tag {
            "snapshot" | "alpha" => 0,
            "preview" => 1,
            _ => return None,
        };
        (base, rank, n.parse().ok()?)
    } else {
        (v, 2, 0)
    };
    let mut parts = base.split('.');
    let numbers = [parts.next()?.parse().ok()?, parts.next()?.parse().ok()?, parts.next()?.parse().ok()?];
    parts.next().is_none().then_some(Version(numbers, rank, n, release))
}

pub(super) fn newer(installed: &str, candidate: &str) -> bool {
    version(installed).zip(version(candidate)).is_some_and(|(old, new)| new > old)
}

pub(crate) fn version_channel(text: &str) -> Option<Channel> {
    Some(match version(text)? {
        Version([0, 0, _], ..) | Version(_, 0, ..) => Channel::Snapshot,
        Version(_, 1, ..) => Channel::Preview,
        _ => Channel::Stable,
    })
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Candidate {
    pub channel: Channel,
    pub version: String,
    pub commit: String,
    pub url: String,
    pub sha256: String,
    pub size: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Feed {
    schema_version: u32,
    product: String,
    channel: Channel,
    version: String,
    commit: String,
    artifacts: Vec<Artifact>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Artifact {
    os: String,
    arch: String,
    filename: String,
    download_url: String,
    sha256: String,
    size: u64,
}

pub(super) fn hex(s: &str, n: usize) -> bool {
    s.len() == n && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Published builds verified with a private server. A package index
/// carries its version. A release manifest carries the commit as well.
const VERIFIED: [(&str, &str, u32); 4] = [
    ("1.0.1", "fd6318a2a8b1aeb29f554dc25d55aaaa8febbdb0", 31),
    ("1.1.0-preview.4", "7d21151e83b8e4add3ca8c690a676058c9d47a90", 69),
    ("1.1.0-snapshot.3927", "0be549e9f9f2537082dd3f0bd0832907e12d4f89", 75),
    ("1.1.0-snapshot.3930", "bd39af3f1a26671e1a3581c77360bbeca6900d0e", 75),
];

pub fn verified_build(release: &str) -> Option<(&'static str, u32)> {
    VERIFIED.iter().find(|(name, _, _)| *name == release).map(|(_, commit, revision)| (*commit, *revision))
}

/// Check a PackageKit version against the actual installed program and
/// the configured release channel. RPM's last component is a packaging
/// revision and does not appear in the executable's version.
pub fn package_version(method: Installation, package: &str) -> Option<String> {
    let name = match method {
        Installation::Dnf => {
            let (name, release) = package.rsplit_once('-')?;
            release.parse::<u64>().ok()?;
            name
        }
        Installation::Apt => package,
        _ => return None,
    };
    let display = name.replace("~alpha.", "-snapshot.").replace("~preview.", "-preview.");
    version(&display)?;
    Some(display)
}

pub fn package_update(method: Installation, channel: Channel, installed: &str, package: &str) -> Option<String> {
    let target = package_version(method, package)?;
    (version_channel(&target) == Some(channel) && newer(installed, &target)).then_some(target)
}

impl Candidate {
    pub fn read(channel: Channel, architecture: &str, body: &str) -> Option<Self> {
        let arch = match architecture {
            "x86_64" | "amd64" => "amd64",
            "aarch64" | "arm64" => "arm64",
            _ => return None,
        };
        let feed = serde_json::from_str::<Feed>(body).ok()?;
        if feed.schema_version != 1
            || feed.product != "rex"
            || feed.channel != channel
            || !hex(&feed.commit, 40)
            || feed.version.len() > 64
            || version_channel(&feed.version) != Some(channel)
            || !feed.version.bytes().all(|b| b.is_ascii_alphanumeric() || b".-".contains(&b))
        {
            return None;
        }
        let file = format!("rex-linux-{arch}.tar.gz");
        let mut artifacts = feed.artifacts.into_iter().filter(|a| a.os == "linux" && a.arch == arch && a.filename == file);
        let artifact = artifacts.next()?;
        let url = format!("{ARCHIVES}/{}/{}/{file}", channel.name(), feed.commit);
        if artifacts.next().is_some() || artifact.download_url != url || !hex(&artifact.sha256, 64) || !(1..=256 * 1024 * 1024).contains(&artifact.size) {
            return None;
        }
        Some(Self { channel, version: feed.version, commit: feed.commit, url, size: artifact.size, sha256: artifact.sha256 })
    }

    // A manifest does not carry an API revision. Only label builds whose
    // exact commit has been checked, and use welcome for the connection.
    pub fn api(&self) -> Option<u32> {
        verified_build(&self.version).filter(|(commit, _)| *commit == self.commit).map(|(_, api)| api)
    }

    fn package(&self, method: Installation) -> String {
        let mut package = self.version.replace("-snapshot.", "~alpha.").replace("-preview.", "~preview.");
        if method == Installation::Dnf {
            package.push_str("-1");
        }
        package
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Runtime {
    pub version: String,
    pub commit: String,
    pub maximum: u32,
    pub selected: u32,
}

/// The account and executable a host check found. No command or
/// installation path from a management request is accepted as input.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Upgrade {
    pub address: String,
    pub scope: Option<RexScope>,
    pub method: Option<Installation>,
    pub channel: Option<Channel>,
    pub path: String,
    pub account: String,
    pub version: String,
    pub commit: String,
    pub queried: bool,
    pub candidates: Vec<Candidate>,
    pub blocked: Option<String>,
    pub running: Option<Runtime>,
    /// Shared and login service start times, in the host’s monotonic microseconds.
    #[serde(default)]
    pub service_starts: [Option<u64>; 2],
    pub accounts: Vec<(String, Runtime)>,
    pub recovery: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Activation {
    Active,
    Pending,
    Unverified,
}

impl Upgrade {
    pub fn pending_accounts(&self) -> impl Iterator<Item = &str> {
        self.accounts.iter().filter_map(|(name, runtime)| {
            let different = runtime.version != self.version || !runtime.commit.is_empty() && runtime.commit != self.commit;
            (different && !self.version.is_empty()).then_some(name.as_str())
        })
    }

    pub fn activation(&self) -> Activation {
        self.running.as_ref().map_or(Activation::Unverified, |running| running.activation_against(&self.version, &self.commit))
    }
}

impl Runtime {
    /// The connected process and installed program can be different
    /// during a personal or login service upgrade.
    pub fn activation_against(&self, version: &str, commit: &str) -> Activation {
        if version.is_empty() || self.version.is_empty() {
            return Activation::Unverified;
        }
        if self.version != version {
            return Activation::Pending;
        }
        if commit.is_empty() || self.commit.is_empty() {
            return Activation::Unverified;
        }
        if self.commit != commit {
            return Activation::Pending;
        }
        // A lower negotiated revision is normal for an older client.
        if !hex(commit, 40) || self.selected == 0 || self.selected > self.maximum || verified_build(version).is_some_and(|(known, max)| known == commit && max != self.maximum) {
            return Activation::Unverified;
        }
        Activation::Active
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    pub candidate: Candidate,
    pub method: Installation,
    pub downgrade: bool,
    pub shared_running: bool,
    pub login_running: bool,
    pub sessions: Option<usize>,
    pub path: String,
    pub account: String,
    channel: Channel,
    before: String,
    commit: String,
    repository: String,
    units: [provision::Unit; 4],
    service_starts: [Option<u64>; 2],
    scope: RexScope,
    fetch: Fetch,
    architecture: String,
    address: String,
}

impl Server {
    pub fn update_plan(&self, switch: Option<Channel>) -> Result<Plan, String> {
        let check = &self.upgrade;
        if let Some(reason) = &check.blocked {
            return Err(reason.clone());
        }
        let method = check.method.ok_or("Check the installation before updating Rex.")?;
        let channel = check.channel.ok_or("Check the release channel on the host.")?;
        let target = switch.unwrap_or(channel);
        let candidate = check.candidates.iter().find(|c| c.channel == target).ok_or("Rex did not publish a verified target for this host.")?;
        let downgrade = if check.version.is_empty() {
            false
        } else {
            let before = version(&check.version).ok_or("The installed version is unknown.")?;
            let after = version(&candidate.version).ok_or("The release version is unknown.")?;
            if before == after && candidate.commit == check.commit && target == channel {
                return Err("This build of Rex is already installed.".into());
            }
            if before > after && target == channel {
                return Err("The repository has an older build. Choose a channel explicitly to downgrade.".into());
            }
            after < before
        };
        Ok(Plan {
            candidate: candidate.clone(),
            method,
            downgrade,
            shared_running: method.packaged() && self.facts.shared.active,
            login_running: method.packaged() && self.facts.login.active,
            sessions: self.sessions_on(Service::Shared),
            account: check.account.clone(),
            path: check.path.clone(),
            before: check.version.clone(),
            commit: check.commit.clone(),
            repository: self.facts.repository_hash.clone(),
            units: [self.facts.shared, self.facts.login, self.facts.shared_socket, self.facts.login_socket],
            service_starts: if method.packaged() { check.service_starts } else { [None; 2] },
            channel,
            scope: check.scope.ok_or("Ask the administrator of this Rex server to update it.")?,
            address: check.address.clone(),
            fetch: self.facts.fetch.ok_or("The host needs curl or wget to check the release.")?,
            architecture: self.facts.architecture.clone(),
        })
    }
}

impl Upgrade {
    fn identify(&mut self, root: &provision::Facts, owner: &provision::Facts, package: Option<&str>) -> Result<(), String> {
        self.account = owner.user.clone();
        self.path = owner.rex.clone().unwrap_or_default();
        self.version = owner.version.as_deref().unwrap_or_default().trim_start_matches("rex ").to_owned();
        self.commit = owner.commit.clone();
        if self.scope.is_none() || root.os != "Linux" || !matches!(root.distro.as_str(), "ubuntu" | "fedora") {
            return Err("Ask the administrator of this Rex server to update it.".into());
        }
        if root.multiple || owner.multiple || root.bare && root.packaged || owner.personal && (root.packaged || root.bare || package.is_some()) {
            return Err("More than one copy of Rex is installed. Choose which copy to keep on the host before updating.".into());
        }
        if owner.architecture != root.architecture || owner.uid == 0 || owner.distro != root.distro || owner.os != root.os {
            return Err("Check the host and account before updating Rex.".into());
        }
        let method = match (self.path.as_str(), package) {
            ("/usr/bin/rex", Some(_)) if root.packaged && root.distro == "ubuntu" => Installation::Apt,
            ("/usr/bin/rex", Some(_)) if root.packaged && root.distro == "fedora" => Installation::Dnf,
            ("/usr/local/bin/rex", None) if root.bare && !root.packaged => Installation::Tarball,
            ("", None) if root.rex.is_none() && !root.packaged && self.scope == Some(RexScope::User) => {
                self.path = "~/.local/bin/rex".to_owned();
                Installation::User
            }
            (_, None) if owner.personal && self.scope == Some(RexScope::User) => Installation::User,
            _ => return Err("The copy of Rex on this account’s PATH doesn’t match a managed installation.".into()),
        };
        self.method = Some(method);
        if method.root() && (root.rex != owner.rex || root.commit != owner.commit || root.version != owner.version) {
            return Err("The account and administrator found different copies of Rex.".into());
        }
        if owner.rex.is_some() && (version(&self.version).is_none() || !hex(&self.commit, 40)) {
            return Err("The installed copy of Rex didn’t report its version and commit.".into());
        }
        self.channel = if method.packaged() {
            let matching = package.and_then(|p| package_version(method, p)).as_deref() == Some(self.version.as_str());
            if !matching {
                return Err("The installed package and program report different versions.".into());
            }
            if !hex(&root.repository_hash, 64) {
                return Err("Check Rex’s signed repository configuration on the host.".into());
            }
            root.repository_channel.as_deref().and_then(Channel::parse)
        } else if owner.rex.is_none() {
            Some(Channel::Stable)
        } else {
            version_channel(&self.version)
        };
        if self.channel.is_none() {
            return Err("Check the release channel on the host.".into());
        }
        Ok(())
    }
}

async fn fetch_release(runner: &mut impl Runner, root: bool, how: Fetch, architecture: &str, channel: Channel) -> Option<Candidate> {
    let url = channel.feed();
    let command = match how {
        Fetch::Curl => format!("curl -qfsS --proto '=https' --max-time 12 --max-filesize 262144 {url}"),
        Fetch::Wget => format!("wget --https-only -T 12 -t 1 -qO- {url}"),
    };
    let read = async { runner.run_bounded(root, &command, 262144, 262144, &mut |_| {}).await };
    let got = tokio::time::timeout(std::time::Duration::from_secs(15), read).await.ok()?.ok()?;
    if !got.ok() || got.truncated {
        return None;
    }
    Candidate::read(channel, architecture, got.stdout_only())
}

pub(super) async fn discover(runner: &mut impl Runner, server: &mut Server, check: bool, package: Option<&str>) {
    let root = &server.facts;
    let state = &mut server.upgrade;
    state.address = runner.management_address();
    state.scope = runner.rex_scope();
    state.queried = check;
    if state.scope.is_none() {
        state.blocked = Some("Ask the administrator of this Rex server to update it.".into());
        return;
    }
    let Ok(owner) = provision::probe(runner, false).await else {
        state.blocked = Some("Couldn’t check which Rex this account runs.".into());
        return;
    };
    if let Err(reason) = state.identify(root, &owner, server.installed.as_deref()) {
        state.blocked = Some(reason);
        server.newer = None;
        return;
    }
    if !check {
        return;
    }
    let Some(fetch) = root.fetch else {
        state.blocked = Some("The host needs curl or wget to check the release.".into());
        return;
    };
    let method = state.method.unwrap();
    for channel in Channel::ALL {
        if let Some(candidate) = fetch_release(runner, method.root(), fetch, &root.architecture, channel).await {
            state.candidates.push(candidate);
        }
    }
    let current = state.candidates.iter().find(|c| Some(c.channel) == state.channel);
    if !method.packaged() {
        server.checked = current.is_some();
        server.newer = current.filter(|c| state.version.is_empty() || newer(&state.version, &c.version)).map(|c| c.version.clone());
    } else if let Some(candidate) = current {
        // The public feed and the signed package index can roll over at
        // different times. Never advertise one and install the other.
        if !server.checked || package != Some(candidate.package(method).as_str()) {
            server.checked = false;
            server.newer = None;
            state.candidates.retain(|c| Some(c.channel) != state.channel);
        }
    } else {
        server.checked = false;
        server.newer = None;
    }
}

impl Plan {
    fn backup_dir(&self) -> &'static str {
        if self.method.root() { "/var/backups/olo-rex" } else { "~/.local/state/olo/rex-upgrades" }
    }

    pub fn summary(&self) -> String {
        let release = &self.candidate;
        let api = release.api().map(|n| format!(" · API {n}")).unwrap_or_default();
        let source = if self.method.packaged() { "pkgs.superlogical.com/rex" } else { "blob.superlogical.com" };
        format!(
            "{} · {} · {}{}\n{}\nLinux {} · {} · {:.12}\n{}",
            self.method.name(),
            release.channel.name(),
            release.version,
            api,
            self.path,
            self.architecture,
            source,
            release.commit,
            self.backup_dir()
        )
    }

    pub fn impact(&self) -> String {
        self.impact_with(str::to_owned)
    }

    /// One package can replace both services. Translate each warning
    /// separately so the shared session count stays in its own sentence.
    pub fn impact_with(&self, say: impl Fn(&str) -> String) -> String {
        let mut effects = Vec::new();
        if self.shared_running {
            let count = self.sessions.map_or_else(|| say("Session count unknown."), |n| say(&format!("Open shared sessions: {n}.")));
            effects.push(say(&format!("Updating restarts the shared server and ends every program on it. {count}")));
        }
        if self.login_running {
            effects.push(say("The login service may restart. Each account keeps its running server until its clients and sessions close."));
        }
        if effects.is_empty() {
            return say("Running servers keep their current build until they stop. Stopped services stay stopped.");
        }
        effects.join("\n")
    }

    fn command(&self, recovery: &str) -> String {
        let release = &self.candidate;
        let package = release.package(self.method);
        let started = self.service_starts.map(|time| time.map(|value| value.to_string()).unwrap_or_default());
        let args = [
            self.method.name(),
            self.channel.name(),
            release.channel.name(),
            &self.repository,
            &self.before,
            &self.commit,
            &release.version,
            &release.commit,
            &package,
            &release.url,
            &release.sha256,
            &release.size.to_string(),
            if self.downgrade { "yes" } else { "no" },
            if self.shared_running { "active" } else { "inactive" },
            recovery,
            if self.login_running { "active" } else { "inactive" },
            &started[0],
            &started[1],
        ]
        .map(shell_word)
        .join(" ");
        const UPDATE: &str = concat!(include_str!("version.sh"), include_str!("update.sh"));
        format!("sh -c {} olo-rex-update {args}", shell_word(UPDATE))
    }
}

/// Recheck the host after confirmation. A disconnected transaction can
/// finish on the host. Report uncertainty and never issue a second write.
pub async fn apply(runner: &mut impl Runner, plan: &Plan, accept_impact: bool, cancel: &AtomicBool, said: &mut (dyn FnMut(&str) + Send)) -> Result<Server, Failed> {
    let cancelled = || {
        if cancel.load(Ordering::Acquire) {
            return Err(Failed::from(CANCELLED.to_owned()));
        }
        Ok(())
    };
    cancelled()?;
    if (plan.shared_running || plan.downgrade) && !accept_impact {
        return Err("Confirm the effect on active work and saved state before proceeding.".to_owned().into());
    }
    said(CHECKING);
    let fresh = super::look(runner, true).await?;
    let current = fresh.update_plan(Some(plan.candidate.channel))?;
    if &current != plan {
        return Err("The host, release or active work changed. Check the details and confirm again.".to_owned().into());
    }
    cancelled()?;
    let id = uuid::Uuid::new_v4().to_string();
    let base = plan.backup_dir();
    let recovery = format!("{base}/{id}");
    let command = plan.command(&id);
    let mut phase = "preparing the update";
    said("Preparing the update…");
    cancelled()?;
    let run = runner
        .run_bounded(plan.method.root(), &command, 64 * 1024, 4096, &mut |line| {
            let (stage, message) = match line.trim() {
                "olo-rex:backup" => ("saving the old configuration", "Saving the old configuration…"),
                "olo-rex:download" => ("verifying the download", "Verifying the download…"),
                "olo-rex:install" => ("installing Rex", "Installing Rex…"),
                "olo-rex:verify" => ("verifying the installed program", "Checking the installed program…"),
                _ => return,
            };
            phase = stage;
            said(message);
        })
        .await;
    match run {
        Ok(ran) if ran.ok() => {}
        Ok(Ran { status: Some(status), .. }) => {
            return Err(format!("The host stopped while {phase} (exit {status}). Check the installation and any backup in {recovery} before retrying.").into());
        }
        _ => return Err(format!("The connection ended while {phase}. The update may still be running. Check Rex and {recovery} before retrying.").into()),
    }
    said("Verifying Rex on the host…");
    let mut after = super::look(runner, false).await.map_err(|_| Failed::from(format!("The update ran, but the host didn’t answer. Check Rex and {recovery} before retrying.")))?;
    let check = &mut after.upgrade;
    let units = [after.facts.shared, after.facts.login, after.facts.shared_socket, after.facts.login_socket];
    if plan.method.packaged() && (after.installed.as_ref() != Some(&plan.candidate.package(plan.method)) || units != plan.units) {
        return Err(format!("Check the installed package, services and sockets against {recovery} before retrying.").into());
    }
    if check.blocked.is_some()
        || check.method != Some(plan.method)
        || check.path != plan.path && !plan.before.is_empty()
        || check.version != plan.candidate.version
        || check.commit != plan.candidate.commit
        || check.channel != Some(plan.candidate.channel)
        || check.scope != Some(plan.scope)
        || check.account != plan.account
        || check.address != plan.address
    {
        return Err(format!("Rex didn’t report the confirmed installation. Check the running server and {recovery} before retrying.").into());
    }
    check.recovery = Some(recovery);
    check.candidates = fresh.upgrade.candidates;
    after.checked = true;
    after.newer = None;
    Ok(after)
}

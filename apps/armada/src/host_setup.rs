//! Zero-manual-steps host onboarding engine for Olo Agent Armada.
//!
//! Handles both:
//! - **Remote Linux hosts over SSH** (prereq: SSH key for a user with sudo access), and
//! - **This Computer (local Linux)** (prereq: your local user with sudo access).
//!
//! Design mirrors Olo Rex's transparent provisioning model:
//! 1. [`inspect_host`] probes OS, architecture, systemd, sudo capability, existing
//!    `olo-armadad` / `oa`, Olo Rex presence, installed agent CLIs, and (for SSH)
//!    the exact server IP from `$SSH_CONNECTION` — changing NOTHING on the host.
//! 2. [`plan_setup`] is a pure function turning a [`HostProbe`] + [`SetupRequest`]
//!    into the exact minimal idempotent [`SetupStep`] list (or a clear [`CantReason`]).
//! 3. [`execute_setup`] runs each step off the UI thread with live progress,
//!    streaming output lines, cancellation after the current step, masked sudo
//!    password stdin handling (zeroized, never persisted or logged), SHA-256
//!    binary verification, and an end-to-end connection check.
//!
//! Never modifies Olo Rex (`rex.service`, `rex-login-server.service`,
//! `olo-pool.service`, `olo-rex-link`, `~/.local/state/olo`, `~/.local/bin/olo`).

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use base64::Engine as _;
use olo_armada_proto::{DEFAULT_HOST_USER, INSTALL_BIN_PATH, SERVICE_NAME};

const PASSWORDLESS_SUDO: &str = "sudo -n true";
use olo_host_setup::BRUSH;
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::config::{AgentsSudo, HostEntry, LocalUserConfig, SshAuth};
use crate::transport::{ArmadaConn, ExecOutput, LinePath, SYSTEM_PATH, SshClientHandler, connect_and_auth_ssh, default_host_label, parse_ssh_address, sh_escape, ssh_exec_to_end};

const RELEASE_DOWNLOAD_BASE: &str = "https://github.com/benmyles/olo/releases/latest/download";
const INSTALL_CLI_PATH: &str = "/usr/local/bin/oa";
const SYSTEM_RECEIPT_PATH: &str = "/etc/olo-agent-armada/provision-receipt.json";

/// Receipt saved on the target host during provisioning so Deprovision knows
/// the exact pre-existing state (e.g. whether lingering or the dedicated user
/// already existed beforehand) and can restore the host without disturbing
/// Olo Rex or pre-existing accounts.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ProvisionReceipt {
    pub mode: String,
    pub target_user: String,
    pub created_dedicated_user: bool,
    pub installed_sudoers: bool,
    pub enabled_linger: bool,
    pub installed_usr_local_bin: bool,
    pub installed_quic_wrapper: bool,
    pub installed_system_unit: bool,
    pub installed_user_unit: bool,
    /// brush was put on the host by set-up (none was there): Deprovision takes it off
    /// again once no account signs in to it.
    #[serde(default)]
    pub installed_brush: bool,
    /// Set-up turned the agents' own account's lingering on (it was off, the account's step
    /// ran, and lingering was then seen on): removal, where it keeps that account, turns it
    /// off again. A receipt from before has none, and its account's lingering is left alone.
    #[serde(default)]
    pub enabled_dedicated_linger: bool,
    /// What Set Up's "Let ACCOUNT run containers" changed ([`StepAction::LetRunContainers`]),
    /// each apart, as its step said it did as it ran: the packages it installed (none that
    /// were there before) …
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub installed_container_packages: Vec<String>,
    /// … the subordinate ids it gave the account (none where it had them) …
    #[serde(default)]
    pub added_subids: bool,
    /// … and the account's own podman service it turned on (one already on is the person's,
    /// and not recorded): Deprovision turns that off again. It removes no package and no
    /// subordinate id, and says so.
    #[serde(default)]
    pub enabled_podman_socket: bool,
    /// What Set Up's step for the host's limits wrote ([`StepAction::RaiseLimits`]), each as
    /// the step said it did: the kernel's file of them ([`LIMITS_SYSCTL`], whose `# was:`
    /// lines say what Deprovision puts back where a value is still Set Up's) …
    #[serde(default)]
    pub raised_kernel_limits: bool,
    /// … the account's service manager's ([`limits_manager_path`]) …
    #[serde(default)]
    pub raised_manager_limits: bool,
    /// … and its sign-ins' ([`limits_signins_path`]). Deprovision takes each out again.
    #[serde(default)]
    pub raised_signin_limits: bool,
    /// (Not stored.) How many of the packages a receipt read from a host named weren't
    /// Set Up's: counted, not kept ([`ProvisionReceipt::keep_set_ups_packages`]).
    #[serde(skip)]
    pub other_packages: usize,
}

impl ProvisionReceipt {
    /// Of the packages a receipt read from a host names, keeps only those Set Up installs
    /// ([`CONTAINER_PACKAGES`]), byte for byte and each once, and counts the rest. In login
    /// mode the receipt is in the person's home, where the agents can write it too: what it
    /// names is shown on Deprovision's page, so a name Set Up never installs (a look-alike in
    /// another script, a sentence, a thousand of them) is said as a number.
    fn keep_set_ups_packages(mut self) -> Self {
        for p in std::mem::take(&mut self.installed_container_packages) {
            if !CONTAINER_PACKAGES.iter().any(|&(_, _, ours)| ours == p) {
                self.other_packages = self.other_packages.saturating_add(1);
            } else if !self.installed_container_packages.contains(&p) {
                self.installed_container_packages.push(p);
            }
        }
        self
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetupMode {
    /// Dedicated isolated Linux account (`olo-agent-armada`) with system systemd unit.
    DedicatedUser,
    /// Reuse the login/local user in place with a lingering systemd user unit
    /// (preserves existing repos, CLIs, SSH keys, and Token Manager without touching Olo Rex).
    LoginUser,
}

impl SetupMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::DedicatedUser => "Dedicated olo-agent-armada user",
            Self::LoginUser => "Use login user in place",
        }
    }

    pub fn description(self, is_local: bool) -> &'static str {
        match (self, is_local) {
            (Self::DedicatedUser, false) => "Creates an olo-agent-armada account for the agents and a system daemon: every agent can do whatever that account can. Your account and Olo\u{00a0}Rex stay untouched.",
            (Self::DedicatedUser, true) => "Creates an olo-agent-armada account for the agents and a system daemon on this computer: every agent can do whatever that account can.",
            (Self::LoginUser, false) => "Runs a lingering user daemon as your SSH account: every agent can do whatever it can, with its repos, CLIs, and SSH keys. Olo\u{00a0}Rex stays untouched.",
            (Self::LoginUser, true) => "Runs a lingering user daemon as your account: every agent can do whatever you can, with your repos, CLIs, SSH keys, and local Unix socket. Olo\u{00a0}Rex stays untouched.",
        }
    }
}

/// Said where the person chooses login mode, once, under the mode's own words: there the
/// agents are the person, and no code keeps what is typed into sudo from a program that runs
/// as them (its own start files run before any step of ours). [`SYSTEM_PATH`] is no answer
/// to that, and isn't said to be one.
pub const LOGIN_MODE_AGENTS_ARE_YOU: &str = "Agents run as you on this host: anything that runs as you there, an agent included, can read what you type into sudo.";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SetupTarget {
    Remote { address: String, auth: SshAuth },
    Local,
}

impl SetupTarget {
    pub fn is_local(&self) -> bool {
        matches!(self, Self::Local)
    }

    pub fn display_host(&self) -> String {
        match self {
            Self::Local => olo_kit::words::tr("this computer").into(),
            Self::Remote { address, .. } => {
                let (_, host, _) = parse_ssh_address(address);
                if host.is_empty() { address.clone() } else { host }
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct SetupRequest {
    /// The entry this sets up again (a host already listed: updated, mended, or set up
    /// anew after a deprovision); none for a new host. Its entry keeps its id.
    pub host_id: Option<String>,
    pub label: String,
    pub target: SetupTarget,
    pub mode: SetupMode,
    /// Set Up takes back the passwordless sudo an earlier Set Up gave the agents' account
    /// ([`HostProbe::agents_sudo`]), as the person chose: never without their press.
    pub take_back_sudo: bool,
    /// They kept it, for this host alone ([`HostEntry::agents_sudo_kept`]): carried to the
    /// host's entry, as its SSH keys permission is.
    pub sudo_kept: bool,
    /// Set Up lets the account run containers ([`StepAction::LetRunContainers`]) where the
    /// probe finds something of it missing: ticked as the wizard comes (unless the person
    /// unticked it for this host before, [`HostEntry::containers_declined`]); unticked,
    /// nothing of it is done.
    pub containers: bool,
    /// Operator identity saved into config and verified on connect.
    pub user: LocalUserConfig,
    /// The entry's SSH keys permission ([`HostEntry::ssh_keys`]): kept when a host is set
    /// up again, on for a new one.
    pub ssh_keys: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fetcher {
    Curl,
    Wget,
}

/// Read-only inspection snapshot collected from the target host before changing anything.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostProbe {
    pub is_local: bool,
    pub os: String,
    pub arch: String,
    pub distro: String,
    pub has_systemd: bool,
    pub login_user: String,
    pub login_home: String,
    pub login_uid: u32,
    pub is_root: bool,
    pub has_sudo: bool,
    pub passwordless_sudo: bool,
    /// Exact IP on the target host that accepted our SSH connection (`$SSH_CONNECTION` col 3).
    pub detected_server_ip: Option<String>,
    pub fetcher: Option<Fetcher>,
    pub armadad_installed_path: Option<String>,
    /// SHA-256 of the daemon installed on the host, to tell another build from ours.
    pub armadad_sha256: Option<String>,
    /// The build the running daemon says it is (`oa status`'s `build_sha256`): none where
    /// none answers, or one from before daemons said it. Another than the file's where a
    /// switch to the file didn't happen (a set-up stopped there, a daemon holding upgrades).
    pub running_sha256: Option<String>,
    /// Human-readable release name reported by the running daemon (`v2026.12.10.3`), if it is
    /// a tagged release build.
    pub running_release: Option<String>,
    /// The host's package manager (`dnf`, `apt-get`, `pacman` or `zypper`), to install what
    /// an Agent Screen draws with.
    pub pkg_manager: Option<String>,
    /// What of the agents' account every agent can use, there being no sandbox: those of
    /// `~/.1password`, `~/.gnupg`, `~/.config/op` and `~/.bitwarden-ssh-agent.sock` its
    /// home holds, and its private keys in `~/.ssh` by file name, each as `~/PATH` (none where
    /// the account isn't made yet, or its home can't be read): at most [`SHOWN_KEYS`] keys,
    /// each a name of [`plain_file_name`]'s.
    pub account_secrets: Vec<String>,
    /// Its private keys in `~/.ssh` not named in `account_secrets`: past the first
    /// [`SHOWN_KEYS`], or a name that can't be shown plainly (a newline or another control
    /// character in it, a space, a long one). Counted, never left out.
    pub account_keys_unnamed: usize,
    /// The files of its `~/.ssh` past the first [`SSH_FILES_MOST`], which the probe didn't
    /// look in: counted, as its keys are, and said with them.
    pub account_ssh_unlooked: usize,
    /// The account's `~/tmp`, as found (none where its days are chosen, or may be: a daemon
    /// runs there that who signed in can't ask, [`Self::daemon_unseen`]).
    pub account_temp: Option<AccountTempProbe>,
    /// The days the running daemon removes what is unused in the rest of `~/tmp` after, as a
    /// person chose them (none: nobody has, a daemon from before, which cleans nothing, or one
    /// that didn't say: the step asks again before it chooses any).
    pub temp_clean_days: Option<u32>,
    /// What an Agent Screen draws with is on the host: Mesa's EGL and its software renderer,
    /// and the system libraries Olo's session is linked against (a server has none of them).
    pub screen_libs: bool,
    /// brush is at `/usr/local/bin/brush`, and the shell the dedicated account signs in to.
    pub brush_installed: bool,
    pub dedicated_shell: Option<String>,
    pub oa_installed: bool,
    pub dedicated_user_exists: bool,
    pub dedicated_key_authorized: bool,
    /// Its `~/.ssh/authorized_keys` is there and no file Set Up reads or adds to: not a
    /// regular file (a FIFO), or longer than [`KEYS_MOST`]. Set Up then can't add the key.
    pub dedicated_keys_unread: bool,
    /// The dedicated account's own services run with nobody signed in to it (systemd
    /// lingering): what keeps its Token Manager serving its agents.
    pub dedicated_linger: bool,
    pub quic_wrapper_ready: bool,
    pub linger_enabled: bool,
    pub service_active: bool,
    pub service_enabled: bool,
    /// The daemon's unit puts no limit on how many tasks run under it (`TasksMax=infinity`).
    /// Every agent, every build an agent runs and every program of every Agent Screen is a
    /// task of the daemon's unit, and systemd's default for a service is 15% of the
    /// system's: a screen's own programs could start no thread ("failed to spawn thread:
    /// Resource temporarily unavailable") on a host with a handful of agents.
    pub service_unbounded: bool,
    /// The daemon's unit stops being restarted after [`START_LIMIT_BURST`] starts in two
    /// minutes. One from before it did restarted a daemon that couldn't start every two
    /// seconds for good (a fault that can't mend itself: a state folder it can't write,
    /// a program the host can't run).
    pub service_start_limited: bool,
    pub daemon_healthy: bool,
    /// Who signed in can't ask the agents' account's daemon anything (their sudo asks for a
    /// password): whether it answers, and what it says, isn't known. No reason to install its
    /// service again.
    pub daemon_unseen: bool,
    pub rex_detected: bool,
    pub installed_clis: Vec<String>,
    pub program_account: String,
    pub verified_programs: Vec<String>,
    /// OpenSSH public key line that succeeded during SSH auth (auto-installed for dedicated user).
    pub authenticated_pubkey: Option<String>,
    /// Matching-arch local `olo-armadad` binary path (if present on the client machine).
    pub local_binary_path: Option<PathBuf>,
    /// Existing provisioning receipt already on the host (preserved & OR-merged on re-runs).
    pub existing_receipt: Option<ProvisionReceipt>,
    /// The agents' account's passwordless sudo, as found (the agents' own account's alone:
    /// none in login-user mode).
    pub agents_sudo: AgentsSudo,
    /// What agents' containers need, as found ([`ContainersProbe`]).
    pub containers: ContainersProbe,
    /// What the probe found of the target account's installed Agent Screens bundle
    /// (`~/.local/share/olo/desktop/bin/olo-screen`).
    pub agent_screens_desktop: AgentScreensDesktop,
    /// Whether the carried `olo-rex-link` helper for this build is already installed
    /// in the target account's `~/.local/share/olo/rex-link`.
    pub carried_helper_present: bool,
    /// Whether any `olo-rex-link` helper for this architecture is installed in
    /// `~/.local/share/olo/rex-link`.
    pub any_helper_present: bool,
    /// Highest release name reported by an installed `olo-rex-link` helper's `screen --protocol`,
    /// if any.
    pub helper_release: Option<String>,
    /// What the probe found of the target account's Token Manager (`~/.local/share/olo/pool`).
    pub host_pool: HostPoolProbe,
    /// The host's limits on open files and file watches, as found ([`LimitsProbe`]).
    pub limits: LimitsProbe,
}

/// What the probe found of the account's installed Agent Screens bundle
/// (`~/.local/share/olo/desktop/bin/olo-screen`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum AgentScreensDesktop {
    /// Not installed (`~/.local/share/olo/desktop/bin/olo-screen` absent).
    #[default]
    Absent,
    /// Installed (`isolates`: honours `OLO_SCREENS_STATE`; `tag` and `repo`, the repository
    /// that published it, from `release.json`; `version` from `share/olo/version`).
    Installed {
        isolates: bool,
        tag: Option<String>,
        version: Option<String>,
        repo: Option<String>,
    },
}

impl AgentScreensDesktop {
    pub fn is_installed(&self) -> bool {
        matches!(self, Self::Installed { .. })
    }

    /// Human-readable release name (`v2026.12.07`), never a raw commit hash.
    pub fn display_release(&self) -> Option<String> {
        match self {
            Self::Absent => None,
            Self::Installed { tag, version, .. } => olo_armada_proto::release::format_release_name(tag.as_deref(), version.as_deref()),
        }
    }

    /// Whether Agent Screens need updating to match `(target_tag, target_ver)`, published by
    /// `target_repo`:
    /// - never when absent;
    /// - never when the host's installed Agent Screens release is newer than `X` (never downgrade);
    /// - when installed without per-agent screen isolation (`!isolates`);
    /// - when a release target `X` is given and the installed bundle is older than `X`;
    /// - when `X` is the installed release's tag but another repository than `target_repo`
    ///   published the installed one, or another build of it (its version) is installed.
    pub fn needs_update(&self, target_tag: Option<&str>, target_ver: Option<&str>, target_repo: Option<&str>) -> bool {
        match self {
            Self::Absent => false,
            Self::Installed { isolates, tag, version, repo } => {
                let same = || olo_armada_proto::release::release_matches_from(tag.as_deref(), version.as_deref(), repo.as_deref(), target_tag, target_ver, target_repo);
                if let Some(ord) = olo_armada_proto::release::release_ordering(tag.as_deref(), version.as_deref(), target_tag, target_ver) {
                    return match ord {
                        std::cmp::Ordering::Greater => false,
                        std::cmp::Ordering::Less => true,
                        std::cmp::Ordering::Equal => !*isolates || (target_repo.is_some() && !same()),
                    };
                }
                if !*isolates {
                    return true;
                }
                if target_tag.is_some() || target_ver.is_some() { !same() } else { false }
            }
        }
    }

    fn parse(raw: &str) -> Self {
        let trimmed = raw.trim();
        let mut parts = trimmed.split('\t');
        let kind = parts.next().unwrap_or("");
        let clean = |s: Option<&str>| s.map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
        match kind {
            "current" => {
                let first = clean(parts.next());
                let second = clean(parts.next());
                Self::Installed { isolates: true, tag: first, version: second, repo: clean(parts.next()) }
            }
            "stale" => {
                let first = clean(parts.next());
                let second = clean(parts.next());
                // Support both `stale\t<tag>\t<version>` and legacy 2-column `stale\t<version>`.
                let (tag, version) = if second.is_some() {
                    (first, second)
                } else if first.as_deref().is_some_and(|s| s.starts_with('v')) {
                    (first, None)
                } else {
                    (None, first)
                };
                Self::Installed { isolates: false, tag, version, repo: clean(parts.next()) }
            }
            _ => Self::Absent,
        }
    }
}

/// What the probe found of the account's Token Manager (`~/.local/share/olo/pool/olo-pool-host`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HostPoolProbe {
    pub installed: bool,
    pub current: bool,
    pub link: Option<String>,
    pub release: Option<String>,
}

impl HostPoolProbe {
    fn parse(raw: &str) -> Self {
        let trimmed = raw.trim();
        let mut parts = trimmed.split('\t');
        if parts.next() != Some("installed") {
            return Self::default();
        }
        let link = parts.next().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
        let release = parts.next().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
        let current = link.as_deref() == Some(olo_pool_ui::remote::program().as_str());
        Self { installed: true, current, link, release }
    }
}

/// What the probe found of what the account's agents need to run containers (ARMADA-HOST-9
/// R): its three findings, which Set Up's "Let ACCOUNT run containers" answers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ContainersProbe {
    /// What the host lacks of what podman needs here, by the names of [`CONTAINER_NEEDS`]
    /// (`podman`, `pasta`, `newuidmap`, `userbus`: the account's own D-Bus).
    pub lacks: Vec<String>,
    /// The account has subordinate ids: a line of its in `/etc/subuid` and in `/etc/subgid`.
    pub subids: bool,
    /// The account's own podman service is on (its `podman.socket` enabled); none where that
    /// can't be told without the person's sudo password (the agents' account's home is
    /// closed), unless Set Up's record says it turned it on.
    pub socket: Option<bool>,
}

impl ContainersProbe {
    /// Nothing to do: agents there can run containers.
    pub fn ready(&self) -> bool {
        self.lacks.is_empty() && self.subids && self.socket == Some(true)
    }
}

/// The first line of every file Set Up writes for the host's limits ([`StepAction::RaiseLimits`]):
/// what Set Up and Deprovision know their own by. A file of another's at one of their names is
/// left as it is, and named.
const LIMITS_HEAD: &str = "# Olo Agent Armada: Set Up put this here, and Deprovision takes it out again.";

/// Where the kernel's limits Set Up raises are kept across restarts: read after Rex's
/// `90-olo-kernel.conf`, so a lower number of Olo's from before never wins at boot, and before
/// a person's own `99-sysctl.conf`.
const LIMITS_SYSCTL: &str = "/etc/sysctl.d/95-olo-agent-armada-limits.conf";

/// The kernel's limits Set Up raises, each to Olo's number where the host has less (Ben,
/// 2026-12-09: "make the file limits unlimited everywhere"): how many programs of an account
/// may follow files, how many files they may follow, how many events wait for each, and how
/// many files may be open on the whole computer.
const KERNEL_LIMITS: [(&str, u64); 4] = [
    ("fs.inotify.max_user_instances", olo_crash::INOTIFY_MOST),
    ("fs.inotify.max_user_watches", olo_crash::INOTIFY_MOST),
    ("fs.inotify.max_queued_events", olo_crash::INOTIFY_QUEUED),
    ("fs.file-max", olo_crash::FILE_MAX_MOST),
];

/// The file of `account`'s sign-ins' limits Set Up writes (pam_limits').
fn limits_signins_path(account: &str) -> String {
    format!("/etc/security/limits.d/95-olo-agent-armada-{account}.conf")
}

/// The file of Set Up's for the service manager of the account `uid`: that account's alone.
fn limits_manager_path(uid: &str) -> String {
    format!("/etc/systemd/system/user@{uid}.service.d/95-olo-agent-armada-limits.conf")
}

/// What the probe found of the host's limits on open files and file watches, each none where it
/// couldn't be read (nothing is raised that wasn't seen to be less): Set Up's step raises what
/// is less than Olo's ([`StepAction::RaiseLimits`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LimitsProbe {
    /// The kernel's, as `/proc/sys` has them, in [`KERNEL_LIMITS`]'s order: none where they
    /// can't be changed here (a container's, its `/proc/sys` read-only).
    pub kernel: [Option<u64>; 4],
    /// The most open files any program here may be given: the kernel's ceiling (`fs.nr_open`),
    /// or less where root here can't give that (a container's: as much as its first program
    /// has). Nothing is written above it, for a sign-in whose limits can't be set is refused.
    pub most_files: Option<u64>,
    /// The running daemon's soft and hard limits on open files (none where none runs).
    pub daemon: Option<(u64, u64)>,
    /// What the daemon's unit gives it (`LimitNOFILESoft`, `LimitNOFILE`), and the hard limit
    /// its service manager gives a unit that says none (`DefaultLimitNOFILE`): the host's own.
    pub unit: Option<(u64, u64)>,
    pub default: Option<u64>,
    /// The account's service manager (`user@UID.service`): running, its soft and hard limits;
    /// and what its unit gives it at its next start.
    pub manager: Option<(u64, u64)>,
    pub manager_unit: Option<(u64, u64)>,
    /// The soft and hard limits the files of limits give the account's sign-ins, as pam_limits
    /// takes them (0: none gives one).
    pub signins: Option<(u64, u64)>,
    /// util-linux's `prlimit` is there: what raises a program that runs.
    pub prlimit: bool,
}

impl LimitsProbe {
    /// The open files every program Set Up gives them to starts with (the soft limit, S):
    /// Olo's ([`olo_crash::OPEN_FILES_LIMIT`]), never what the host has, and never above the
    /// kernel's ceiling here. (Not more: a program that closes or sizes something by every
    /// descriptor up to its soft limit takes minutes or gigabytes at a billion; the lead's
    /// ruling on request 84, 2026-12-10.)
    pub fn files(&self) -> u64 {
        self.most_files.map_or(olo_crash::OPEN_FILES_LIMIT, |most| most.min(olo_crash::OPEN_FILES_LIMIT))
    }

    /// The most a program may raise itself to (the hard limit, H), where the host's own
    /// setting for it is `host`: the larger of that and [`Self::files`], never above the
    /// kernel's ceiling here.
    fn most(&self, host: Option<u64>) -> u64 {
        let most = self.files().max(host.unwrap_or(0));
        self.most_files.map_or(most, |ceiling| most.min(ceiling))
    }

    /// The daemon's hard limit: its service manager's for every unit, or Olo's.
    pub fn daemon_most(&self) -> u64 {
        self.most(self.default)
    }

    /// The account's service manager's hard limit: its unit's, or Olo's.
    fn manager_most(&self) -> u64 {
        self.most(self.manager_unit.map(|(_, hard)| hard))
    }

    /// The account's sign-ins' hard limit: the files of limits', or Olo's.
    fn signins_most(&self) -> u64 {
        self.most(self.signins.map(|(_, hard)| hard))
    }

    /// Some of the kernel's limits are less than Olo's.
    fn kernel_short(&self) -> bool {
        KERNEL_LIMITS.iter().zip(&self.kernel).any(|(&(_, wanted), now)| now.is_some_and(|now| now < wanted))
    }

    /// The running daemon has less than its unit is to give it, and can be raised as it runs
    /// (`prlimit`: without it, it takes its unit's at its next start).
    fn daemon_short(&self) -> bool {
        self.prlimit && self.daemon.is_some_and(|(soft, hard)| soft < self.files() || hard < self.daemon_most())
    }

    /// The account's service manager may give less than its H, from its next start or, running
    /// and able to be raised, now. (Its hard limit alone: the manager raises its own soft limit
    /// to it, and starts a unit that says none with systemd's 1,024.)
    fn manager_short(&self) -> bool {
        let less = |limits: Option<(u64, u64)>| limits.is_some_and(|(_, hard)| hard < self.manager_most());
        less(self.manager_unit) || (self.prlimit && less(self.manager))
    }

    /// The files of limits start the account's sign-ins with other than S, or allow them less
    /// than their H.
    fn signins_short(&self) -> bool {
        self.signins.is_some_and(|(soft, hard)| soft != self.files() || hard < self.signins_most())
    }

    /// Something of it is less than Olo's: Set Up's step has something to do.
    pub fn short(&self) -> bool {
        self.kernel_short() || self.daemon_short() || self.manager_short() || self.signins_short()
    }
}

/// A limit as systemd or `/proc` says it: `infinity` and `unlimited` as the most there is.
fn limit_said(said: &str) -> Option<u64> {
    match said.trim() {
        "infinity" | "unlimited" => Some(u64::MAX),
        n => n.parse().ok(),
    }
}

/// A soft and a hard limit, as the probe says them ("SOFT HARD").
fn limits_said(said: &str) -> Option<(u64, u64)> {
    let (soft, hard) = said.trim().split_once(' ')?;
    Some((limit_said(soft)?, limit_said(hard)?))
}

/// What podman needs on a host for an account's agents, each with how the probe and the step
/// look for it (the same test in both, so what the step installs is never offered again).
pub const CONTAINER_NEEDS: [(&str, &str); 4] = [
    ("podman", "command -v podman >/dev/null 2>&1"),
    // (Its network: podman's own default, and the one a run's namespace may open.)
    ("pasta", "command -v pasta >/dev/null 2>&1"),
    // (Maps a container's users to the account's subordinate ids.)
    ("newuidmap", "command -v newuidmap >/dev/null 2>&1"),
    // (The account's own D-Bus, for the systemd its podman service runs its containers
    // under, with their limits: a Debian has none without `dbus-user-session`.)
    ("userbus", "{ [ -e /usr/lib/systemd/user/dbus.socket ] \\\n  || [ -e /usr/lib/systemd/user/dbus-broker.service ] \\\n  || [ -e /etc/systemd/user/dbus.socket ]; }"),
];

/// The package each of [`CONTAINER_NEEDS`] is in, by package manager (`""`: any other), the
/// first row that fits: every package Set Up installs, and the only names a receipt's are
/// kept by ([`ProvisionReceipt::keep_set_ups_packages`]).
const CONTAINER_PACKAGES: [(&str, &str, &str); 9] = [
    ("", "podman", "podman"),
    ("", "pasta", "passt"),
    ("apt-get", "newuidmap", "uidmap"),
    ("dnf", "newuidmap", "shadow-utils"),
    ("", "newuidmap", "shadow"),
    ("apt-get", "userbus", "dbus-user-session"),
    ("dnf", "userbus", "dbus-broker"),
    ("zypper", "userbus", "dbus-1"),
    ("", "userbus", "dbus"),
];

/// The package each of `lacks` ([`CONTAINER_NEEDS`]) is in, by `manager`'s names, each once.
fn container_packages(manager: &str, lacks: &[String]) -> Vec<(&'static str, &'static str)> {
    let mut found: Vec<(&'static str, &'static str)> = Vec::new();
    for (need, test) in CONTAINER_NEEDS {
        if !lacks.iter().any(|l| l == need) {
            continue;
        }
        let Some(&(_, _, package)) = CONTAINER_PACKAGES.iter().find(|&&(m, n, _)| n == need && (m.is_empty() || m == manager)) else {
            continue;
        };
        if !found.iter().any(|(_, p)| *p == package) {
            found.push((test, package));
        }
    }
    found
}

/// "a, b and c", in the person's language.
fn and_list(items: &[&str]) -> String {
    match items {
        [] => String::new(),
        [one] => (*one).to_owned(),
        [first, between @ .., last] => olo_kit::tr!("{} and {}", list(&[*first].into_iter().chain(between.iter().copied()).collect::<Vec<_>>()), last),
    }
}

/// "a, b, c", in the person's language.
fn list(items: &[&str]) -> String {
    items.iter().skip(1).fold(items.first().map(|f| (*f).to_owned()).unwrap_or_default(), |all, item| olo_kit::tr!("{}, {}", all, item))
}

/// What Set Up's "Let ACCOUNT run containers" did as it ran, from its own lines: written to
/// the receipt each apart ([`ProvisionReceipt::enabled_podman_socket`]), also where the step
/// failed after one of them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ContainersDid {
    packages: Vec<String>,
    subids: bool,
    socket: bool,
}

impl ContainersDid {
    fn read(&mut self, line: &str) {
        if let Some(packages) = line.strip_prefix("olo-armada: installed ") {
            self.packages.extend(packages.split_whitespace().map(str::to_owned));
        } else if line.starts_with("olo-armada: gave ") {
            self.subids = true;
        } else if line.starts_with("olo-armada: turned on ") {
            self.socket = true;
        }
    }

    fn any(&self) -> bool {
        !self.packages.is_empty() || self.subids || self.socket
    }

    fn onto(&self, receipt: ProvisionReceipt) -> ProvisionReceipt {
        let mut packages = receipt.installed_container_packages;
        for p in &self.packages {
            if !packages.contains(p) {
                packages.push(p.clone());
            }
        }
        ProvisionReceipt { installed_container_packages: packages, added_subids: receipt.added_subids || self.subids, enabled_podman_socket: receipt.enabled_podman_socket || self.socket, ..receipt }
    }
}

/// What Set Up's step for the host's limits did as it ran, from its own lines (`olo-armada:
/// limits WORD: …`, [`raise_limits_script`]): the record is written from it, also where the
/// step failed after a part, and the person is told it after ([`LimitsDone`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LimitsDid {
    /// The open files it gave (the step's own number).
    files: u64,
    kernel: bool,
    kernel_refused: bool,
    manager: bool,
    signins: bool,
    signins_refused: bool,
    signins_untried: bool,
    daemon_later: bool,
    manager_later: bool,
    /// A file of another's stood at one of Set Up's names, and was left.
    kept: bool,
}

impl LimitsDid {
    fn read(&mut self, line: &str) {
        let Some((word, _)) = line.strip_prefix("olo-armada: limits ").and_then(|said| said.split_once(':')) else {
            return;
        };
        match word {
            "kernel" => self.kernel = true,
            "kernel-refused" => self.kernel_refused = true,
            "manager" => self.manager = true,
            "signins" => self.signins = true,
            "signins-refused" => self.signins_refused = true,
            "signins-untried" => self.signins_untried = true,
            "daemon-later" => self.daemon_later = true,
            "manager-later" => self.manager_later = true,
            "kept" => self.kept = true,
            _ => {}
        }
    }

    /// It wrote, or took back, a file the record names.
    fn any(&self) -> bool {
        self.kernel || self.kernel_refused || self.manager || self.signins || self.signins_refused
    }

    fn onto(&self, receipt: ProvisionReceipt) -> ProvisionReceipt {
        ProvisionReceipt {
            raised_kernel_limits: !self.kernel_refused && (receipt.raised_kernel_limits || self.kernel),
            raised_manager_limits: receipt.raised_manager_limits || self.manager,
            raised_signin_limits: !self.signins_refused && (receipt.raised_signin_limits || self.signins),
            ..receipt
        }
    }
}

/// What became of the host's limits on open files and file watches, for Set Up's last page:
/// none where there was nothing to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LimitsDone {
    /// Something of them is less than Olo's, and Set Up can't act as root here (no sudo).
    NotRaised,
    Did(LimitsDid),
}

impl LimitsDone {
    /// Its row on Set Up's last page, in the person's words.
    pub fn row(&self) -> String {
        match self {
            LimitsDone::NotRaised => olo_kit::words::tr("Not raised: no sudo here").into(),
            LimitsDone::Did(did) => olo_kit::tr!("{} open files", olo_kit::style::thousands(did.files as usize)),
        }
    }

    /// What of it takes effect only later, or not at all, in the person's words: under the row.
    pub fn notes(&self) -> Option<String> {
        let LimitsDone::Did(did) = self else {
            return None;
        };
        let mut said: Vec<String> = Vec::new();
        if did.kernel_refused {
            said.push(olo_kit::words::tr("This host\u{2019}s kernel refused the new file-watch limits, as it does inside a container.").into());
        }
        if did.daemon_later {
            said.push(olo_kit::words::tr("olo-armadad gets them when it next starts.").into());
        }
        if did.manager_later {
            said.push(olo_kit::words::tr("The account\u{2019}s services get them after the host next restarts.").into());
        }
        if did.signins_refused {
            said.push(olo_kit::words::tr("Sign-ins keep their own limits, because a sign-in tried with the new limit didn\u{2019}t start with it. Set Up took the limit out again.").into());
        } else if did.signins_untried {
            said.push(olo_kit::words::tr("Sign-ins keep their own limits, because Set Up couldn\u{2019}t try a sign-in here.").into());
        }
        if did.kept {
            said.push(olo_kit::words::tr("A file Set Up didn\u{2019}t write is at a path Set Up uses, so Set Up left it as it is.").into());
        }
        (!said.is_empty()).then(|| said.join(" "))
    }
}

/// What Set Up says of agents, once, where a host is set up: there is no sandbox (the lead's
/// words, GO point 8 of ARMADA-HOST-15).
pub const NO_SANDBOX: &str = "Olo Agent Armada doesn\u{2019}t sandbox agents: an agent can do whatever the host account can, so in your own account, whatever you can. Set Up makes a separate account for the agents: use it.";

/// The account's `~/tmp`, as Set Up's probe found it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AccountTempProbe {
    /// Not there: the daemon makes it.
    Missing,
    /// A folder of the account's, holding `files` (not folders), the oldest last changed
    /// `oldest_days` ago; `cut_short` where its count isn't whole (the probe's limit ended it,
    /// or part of the folder couldn't be read): at least `files`, the oldest not known.
    Folder { files: u64, oldest_days: Option<u64>, cut_short: bool },
    /// Its home couldn't be entered by who looked (`who`: the person signed in, without sudo):
    /// nothing is planned for it, and the plan says so.
    Unreadable { who: String },
    /// Not usable (a link, a file, another account's), in words: the daemon uses a folder of
    /// its state instead, and says why.
    Refused(String),
}

/// The days after which Set Up has what is unused in `~/tmp` removed.
pub const TEMP_DAYS: u32 = 30;

impl AccountTempProbe {
    /// `KIND\tFILES\tOLDEST_EPOCH\t[cut]` (or `unreadable\tWHO`) as the probe said it, at
    /// `now` (seconds since the epoch).
    fn parse(said: &str, now: u64) -> Option<AccountTempProbe> {
        let mut parts = said.split('\t');
        Some(match parts.next()?.trim() {
            "missing" => AccountTempProbe::Missing,
            "folder" => {
                let files = parts.next().and_then(|n| n.trim().parse().ok()).unwrap_or(0);
                let oldest_days = parts.next().and_then(|t| t.trim().parse::<u64>().ok()).map(|t| now.saturating_sub(t) / 86_400);
                let cut_short = parts.next().is_some_and(|c| c.trim() == "cut");
                AccountTempProbe::Folder { files, oldest_days: oldest_days.filter(|_| files > 0 && !cut_short), cut_short }
            }
            "unreadable" => AccountTempProbe::Unreadable { who: parts.next().map(str::trim).filter(|w| !w.is_empty()).unwrap_or(olo_kit::words::tr("the account signed in")).to_owned() },
            "link" => AccountTempProbe::Refused(olo_kit::words::tr("~/tmp is a link, which isn\u{2019}t followed").into()),
            "file" => AccountTempProbe::Refused(olo_kit::words::tr("~/tmp isn\u{2019}t a folder").into()),
            "other" => AccountTempProbe::Refused(olo_kit::words::tr("~/tmp belongs to another account").into()),
            _ => return None,
        })
    }

    /// Set Up's line for the step that has what is unused in it removed: what is there now,
    /// read before anything is written.
    pub fn plan_line(&self) -> String {
        // (Whole sentences, apart by a space: each language orders its own.)
        let what = olo_kit::words::tr("Every program Olo Agent Armada starts has ~/tmp as its temporary folder (TMPDIR), each agent a folder of its own in it.");
        let change = olo_kit::words::tr("(oa temp clean --days N there changes the days; 0 keeps everything.)");
        let said = |these: &[&str]| these.iter().filter(|t| !t.is_empty()).copied().collect::<Vec<_>>().join(" ");
        match self {
            AccountTempProbe::Missing => {
                said(&[what, olo_kit::words::tr("~/tmp isn\u{2019}t there yet: the daemon makes it."), &olo_kit::tr!("From now on, files unused for {} days are removed from ~/tmp.", TEMP_DAYS), change])
            }
            AccountTempProbe::Folder { files: 0, cut_short: false, .. } => {
                said(&[what, olo_kit::words::tr("~/tmp is there, and empty."), &olo_kit::tr!("From now on, files unused for {} days are removed from ~/tmp.", TEMP_DAYS), change])
            }
            AccountTempProbe::Folder { files, oldest_days, cut_short } => {
                // (Cut short with nothing counted yet: a number would say the folder is empty.)
                let holds = if *files == 0 {
                    String::new()
                } else if *cut_short {
                    olo_kit::words::count(*files, "~/tmp holds over 1 file now, a person\u{2019}s perhaps.", "~/tmp holds over {n} files now, a person\u{2019}s perhaps.")
                } else {
                    olo_kit::words::count(*files, "~/tmp holds 1 file now, a person\u{2019}s perhaps.", "~/tmp holds {n} files now, a person\u{2019}s perhaps.")
                };
                let oldest = match oldest_days {
                    Some(0) => olo_kit::words::tr("The oldest was changed today.").to_owned(),
                    Some(d) => olo_kit::words::count(*d, "The oldest was last changed 1 day ago.", "The oldest was last changed {n} days ago."),
                    None => String::new(),
                };
                said(&[what, &holds, &oldest, &olo_kit::tr!("From now on, files unused for {} days are removed from ~/tmp, whoever\u{2019}s they are.", TEMP_DAYS), change])
            }
            AccountTempProbe::Refused(why) => olo_kit::tr!("{}: the daemon keeps its temporary files in its state folder instead, and nothing is removed from ~/tmp.", why),
            // (Never planned: said on its own, [`Self::unread_line`].)
            AccountTempProbe::Unreadable { .. } => String::new(),
        }
    }
}

impl AccountTempProbe {
    /// The plan's line where `~/tmp` couldn't be looked in, so nothing is planned for it: in
    /// `mode`'s account's home (the agents' own account's, or the one signed in).
    pub fn unread_line(&self, mode: SetupMode) -> Option<String> {
        let AccountTempProbe::Unreadable { who } = self else { return None };
        Some(match mode {
            SetupMode::DedicatedUser => olo_kit::tr!(
                "Couldn\u{2019}t look in ~/tmp: {} can\u{2019}t enter the home of the agents\u{2019} account, olo-agent-armada, without sudo. Nothing there is removed by age until someone chooses: oa temp clean --days {}, run as that account, starts it.",
                who,
                TEMP_DAYS
            ),
            SetupMode::LoginUser => olo_kit::tr!(
                "Couldn\u{2019}t look in ~/tmp: {} can\u{2019}t enter its own home. Nothing there is removed by age until someone chooses: oa temp clean --days {}, run as that account, starts it.",
                who,
                TEMP_DAYS
            ),
        })
    }
}

impl HostProbe {
    /// Where something of the host's limits on open files and file watches is less than Olo's
    /// and Set Up can't act as root here (no sudo), so no step raises them: said in Confirm, with
    /// the open files agents here start with where that is known, never left out unseen.
    pub fn limits_unraised_line(&self) -> Option<String> {
        if !self.limits.short() || self.is_root || self.has_sudo {
            return None;
        }
        // (The daemon's unit asks for Olo's; the account's service manager gives no more than it has.)
        Some(match self.limits.manager.map(|(_, hard)| hard.min(self.limits.files())) {
            Some(files) if files < u64::MAX => olo_kit::tr!(
                "Without sudo, Set Up can\u{2019}t raise this host\u{2019}s limits on open files and file watches. Agents here start with {} open files, and can watch as many files as this host allows.",
                olo_kit::style::thousands(files as usize)
            ),
            _ => olo_kit::words::tr("Without sudo, Set Up can\u{2019}t raise this host\u{2019}s limits on open files and file watches. Agents here start with what this host gives them.").into(),
        })
    }

    /// What Set Up says of agents on this host, once: there is no sandbox ([`NO_SANDBOX`]), and
    /// what of the agents' account every agent can use, where it holds any (in `mode`, the
    /// login user's: the person's own).
    pub fn no_sandbox_line(&self, mode: SetupMode) -> String {
        let mut these = self.account_secrets.clone();
        let n = self.account_keys_unnamed;
        if n > 0 {
            let named = these.iter().any(|s| s.starts_with("~/.ssh/"));
            these.push(match (n, named) {
                (n, true) if n > MOST_COUNTED => olo_kit::tr!("more than {} other private keys in ~/.ssh", MOST_COUNTED),
                (n, false) if n > MOST_COUNTED => olo_kit::tr!("more than {} private keys in ~/.ssh", MOST_COUNTED),
                (n, true) => olo_kit::words::count(n as u64, "1 other private key in ~/.ssh", "{n} other private keys in ~/.ssh"),
                (n, false) => olo_kit::words::count(n as u64, "1 private key in ~/.ssh", "{n} private keys in ~/.ssh"),
            });
        }
        let m = self.account_ssh_unlooked;
        if m > 0 {
            these.push(match m {
                m if m > MOST_COUNTED => olo_kit::tr!("more than {} files in ~/.ssh Set Up didn\u{2019}t look in", MOST_COUNTED),
                m => olo_kit::words::count(m as u64, "1 file in ~/.ssh Set Up didn\u{2019}t look in", "{n} files in ~/.ssh Set Up didn\u{2019}t look in"),
            });
        }
        let no_sandbox = olo_kit::words::tr(NO_SANDBOX);
        if these.is_empty() {
            return no_sandbox.to_owned();
        }
        let these: Vec<&str> = these.iter().map(String::as_str).collect();
        match mode {
            SetupMode::LoginUser => olo_kit::tr!("{} Every agent can use these of yours: {}.", no_sandbox, list(&these)),
            SetupMode::DedicatedUser => olo_kit::tr!("{} Every agent can use these of the agents\u{2019} account: {}.", no_sandbox, list(&these)),
        }
    }

    /// Human-readable one-line host summary for the Confirm screen.
    pub fn summary_line(&self, target_host: Option<&str>) -> String {
        let mut parts = Vec::new();
        if let Some(h) = target_host
            && !h.is_empty()
            && !self.is_local
        {
            parts.push(h.to_owned());
        }
        parts.push(format!("{} ({})", if self.distro.is_empty() { &self.os } else { &self.distro }, self.arch));
        if !self.installed_clis.is_empty() {
            parts.push(olo_kit::tr!("CLIs: {}", self.installed_clis.join(", ")));
        }
        if self.rex_detected {
            parts.push(olo_kit::words::tr("Olo\u{00a0}Rex detected (untouched)").into());
        }
        parts.join(" · ")
    }

    pub fn needs_sudo_password(&self, steps: &[SetupStep]) -> bool {
        !self.is_root && !self.passwordless_sudo && steps.iter().any(|s| s.needs_root)
    }

    /// Warning shown on Set Up's Confirm page when `steps` includes replacing the daemon binary
    /// on a host whose running daemon is already a newer Olo release than `app_release`.
    pub fn older_daemon_warning(&self, steps: &[SetupStep], app_release: Option<&str>) -> Option<String> {
        if !steps.iter().any(|s| s.id == "install-binary") {
            return None;
        }
        let host_rel = self.running_release.as_deref().map(str::trim).filter(|s| !s.is_empty())?;
        let app_rel = app_release.map(str::trim).filter(|s| !s.is_empty())?;
        if olo_armada_proto::release::compare_release_tags(host_rel, app_rel) != std::cmp::Ordering::Greater {
            return None;
        }
        Some(olo_kit::tr!(
            "This host runs Olo {}, which is newer than this app ({}). Running Set Up will replace the daemon with an older build.",
            host_rel,
            app_rel
        ))
    }
}

/// Why a host cannot be set up automatically (retrying alone won't fix it).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CantReason {
    pub title: String,
    pub detail: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StepAction {
    AgentProgram {
        cli: olo_armada_proto::CliKind,
        target_user: String,
        as_dedicated: bool,
    },
    CreateDedicatedUser {
        user: String,
        /// The key authorized for the account, where it isn't yet: its line as Set Up writes it.
        key: Option<KeyLine>,
        /// The line reaches the host on the step's input, not among its words, where nothing
        /// else uses that input (root signed in, or sudo asking for nothing). Where sudo reads
        /// its password there (and where it has no need to, the password would reach the
        /// step), the line is in the words: the key's kind and blob, public, and our comment.
        key_on_input: bool,
    },
    /// The account's passwordless sudo an earlier Set Up gave it, taken back: its file
    /// removed where its text is one a Set Up wrote, and one written by hand left and named.
    TakeBackSudo {
        user: String,
    },
    InstallBinaryFromLocal {
        target_user: String,
        local_path: PathBuf,
        sha256_hex: String,
        /// Its length as it was looked at: root reads no more than one byte past it.
        len: u64,
    },
    InstallBinaryFromRelease {
        target_user: String,
        arch: String,
        fetcher: Fetcher,
    },
    /// Give the dedicated account brush as its shell, installing brush first where the host
    /// has none (`olo_host_setup::brush_install_script`, as Rex's host tuning does).
    InstallShell {
        user: String,
        install: bool,
    },
    /// Install what an Agent Screen draws with, with the host's package manager: each
    /// package the manager knows, and no failure for one it doesn't (the Agent Screens tab
    /// says what the host still lacks, in the words of Olo's helper there).
    InstallScreenLibraries {
        manager: String,
    },
    /// Let `user` run containers (ARMADA-HOST-9 R): what of [`CONTAINER_NEEDS`] the host
    /// `lacks`, installed with `manager`; its subordinate ids, where it has none (`subids`);
    /// and its own podman service turned on, which each agent's podman is then a client of
    /// ([`olo_armada_proto::Containers`]). As root where anything but the service is to do,
    /// or `user` isn't the one signed in (`as_root`).
    LetRunContainers {
        user: String,
        manager: String,
        lacks: Vec<String>,
        subids: bool,
        as_root: bool,
    },
    /// Have the running daemon take up the build just installed (`systemctl reload`: it
    /// re-executes itself holding every agent's terminal), and see that it did. `restart`: the
    /// person agreed to a restart, because this daemon can't switch by itself ([`LOST_A_RUN`]).
    ReloadDaemon {
        target_user: String,
        as_dedicated: bool,
        sha256_hex: String,
        restart: bool,
    },
    InstallQuicWrapper {
        target_user: String,
        target_home: String,
        bind_ip: String,
        needs_root: bool,
    },
    /// The daemon's system unit, its program started with `files` open files and allowed
    /// `most` (`LimitNOFILE=files:most`).
    InstallDedicatedService {
        user: String,
        files: u64,
        most: u64,
    },
    EnableUserLinger {
        user: String,
    },
    /// The daemon's unit of the account's own, its program started with `files` open files and
    /// allowed `most`, as far as the account's service manager may give.
    InstallLoginUserService {
        target_home: String,
        files: u64,
        most: u64,
    },
    /// Raise the host's limits on open files and file watches to Olo's where it has less
    /// (request 84; [`LimitsProbe`]), nothing restarted: the kernel's (`kernel`), kept across
    /// restarts; and, each started with `files` open files (S) and allowed the most its part
    /// says (H), the daemon running now (`daemon`), `user`'s service manager (`manager`, from
    /// its next start and, running, now) and its sign-ins (`signins`, from the next one). A
    /// part of a running program is never lowered, and a file of another's never written.
    RaiseLimits {
        user: String,
        as_dedicated: bool,
        kernel: bool,
        daemon: Option<u64>,
        manager: Option<u64>,
        signins: Option<u64>,
        files: u64,
    },
    VerifyDaemon {
        target_user: String,
        as_dedicated: bool,
    },
    /// Have the daemon remove what is unused in the account's `~/tmp` for `days`, from now on
    /// (`oa temp clean --days N`, as the account): planned once the plan has said what is
    /// there, and only where nobody has chosen yet.
    CleanTempByAge {
        target_user: String,
        as_dedicated: bool,
        days: u32,
    },
    /// Install or update the carried `olo-rex-link` helper in `~/.local/share/olo/rex-link`
    /// as `target_user` (root stages and verifies SHA-256 first in dedicated-user mode).
    UpdateHelper {
        target_user: String,
        as_dedicated: bool,
        arch: String,
    },
    /// Update an already-installed Token Manager (`~/.local/share/olo/pool/olo-pool-host`) to
    /// the carried build using safe in-place handover (`{"do":"upgrade"}`), never stopping or
    /// restarting a running pool on handover error or deferral, and keeping all accounts and
    /// sign-ins intact.
    UpdateTokenPool {
        target_user: String,
        as_dedicated: bool,
        arch: String,
    },
    /// Update an already-installed Agent Screens bundle (`~/.local/share/olo/desktop`) to
    /// match release `target_tag` (or current isolation on dev builds) via `olo-rex-link
    /// screen install [--tag X [--repo R]] --no-chrome`, run as `target_user`. `target_repo`
    /// publishes `target_tag`'s release (a fork's tags exist only in the fork). Running
    /// screens are never replaced; any failure leaves the old bundle intact.
    UpdateAgentScreens {
        target_user: String,
        as_dedicated: bool,
        arch: String,
        target_tag: Option<String>,
        target_repo: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetupStep {
    pub id: &'static str,
    pub title: String,
    pub detail: String,
    pub needs_root: bool,
    pub preview_cmd: String,
    pub action: StepAction,
}

/// Live progress updates emitted from the setup worker thread to the UI.
#[derive(Clone, Debug)]
pub enum SetupProgress {
    StepStarted { index: usize },
    OutputLine { line: String },
    StepDone { index: usize },
    /// The daemon takes the new build only by a restart, and `running` agents and terminals run
    /// under it (0: something else does). The setup waits for the `answer`. Without one it
    /// stops, and the daemon goes on as it is.
    AskRestart {
        running: usize,
        answer: std::sync::mpsc::Sender<bool>,
    },
}

/// Outcome of a completed host setup run.
#[derive(Clone, Debug)]
pub struct SetupSuccess {
    pub host_entry: HostEntry,
    pub daemon_version: String,
    pub transport_label: String,
    pub rex_untouched: bool,
    /// What became of the host's limits on open files and file watches (none: nothing was to do).
    pub limits: Option<LimitsDone>,
    /// Running screens that held the Agent Screens update (never interrupted; auto-updates when they stop).
    pub screens_held: Vec<String>,
    pub screen_details: Vec<olo_armada_proto::RemoteScreenInfo>,
    /// Non-fatal deferred notes for pieces left running (for example Token Manager with in-flight requests).
    pub deferred_notes: Vec<String>,
}

/// Failure report from inspection or execution.
#[derive(Clone, Debug)]
pub struct SetupFailure {
    pub title: String,
    pub detail: String,
    pub output: String,
    pub is_cant: bool,
    /// True once at least one mutating step has already been started/run on the host.
    pub changed_host: bool,
    /// True when pre-flight `sudo -v` rejected the entered password before step 1 ran.
    pub sudo_rejected: bool,
    /// Titles of steps that completed before the failure (shown when failing partway through).
    pub completed_steps: Vec<String>,
}

fn system_name(kernel: &str) -> &str {
    if kernel == "Darwin" { "macOS" } else { kernel }
}

/// Pure planner: turns a read-only [`HostProbe`] + [`SetupRequest`] into the
/// exact minimal idempotent list of steps needed to bring the host online.
pub fn plan_setup(probe: &HostProbe, req: &SetupRequest) -> Result<Vec<SetupStep>, CantReason> {
    let pool_carried = olo_pool_ui::host_builds::for_machine(&probe.arch).is_some();
    use olo_armada_proto::release::{build_release_repo, build_release_tag, build_release_version};
    plan_setup_for_release(probe, req, build_release_tag(), build_release_version(), build_release_repo(), pool_carried)
}

/// [`plan_setup`] with explicit target release `(target_tag, target_ver)`, the repository
/// that publishes it (`target_repo`) and `pool_carried` so release-build vs dev-build
/// boundaries are tested directly without recompiling.
pub(crate) fn plan_setup_for_release(
    probe: &HostProbe,
    req: &SetupRequest,
    target_tag: Option<&str>,
    target_ver: Option<&str>,
    target_repo: Option<&str>,
    pool_carried: bool,
) -> Result<Vec<SetupStep>, CantReason> {
    if probe.os != "Linux" {
        return Err(CantReason {
            title: olo_kit::tr!("{} hosts are not supported yet", system_name(&probe.os)),
            detail: olo_kit::words::tr("Olo Agent Armada’s host daemon (olo-armadad) runs on Linux with systemd. Choose a Linux host over SSH or run on a Linux machine.").into(),
        });
    }
    let release_arch = match probe.arch.as_str() {
        "x86_64" | "amd64" => "x86_64",
        "aarch64" | "arm64" => "aarch64",
        other => {
            return Err(CantReason { title: olo_kit::tr!("Unsupported CPU architecture ({})", other), detail: olo_kit::words::tr("Automatic host setup currently supports Linux x86_64 and aarch64.").into() });
        }
    };
    if !probe.has_systemd {
        return Err(CantReason {
            title: olo_kit::words::tr("systemd is required on the target host").into(),
            detail: olo_kit::words::tr("No systemctl was found on this host, so olo-armadad cannot be installed as a persistent service automatically.").into(),
        });
    }

    let mut steps = Vec::new();
    let target_user = match req.mode {
        SetupMode::DedicatedUser => DEFAULT_HOST_USER.to_owned(),
        SetupMode::LoginUser => probe.login_user.clone(),
    };
    let target_home = match req.mode {
        SetupMode::DedicatedUser => format!("/home/{DEFAULT_HOST_USER}"),
        SetupMode::LoginUser => probe.login_home.clone(),
    };

    // 1. Dedicated Linux user & idempotent SSH key authorization.
    if req.mode == SetupMode::DedicatedUser {
        let need_user = !probe.dedicated_user_exists;
        let need_key = probe.authenticated_pubkey.is_some() && !probe.dedicated_key_authorized;
        // (A file of keys there that Set Up doesn't read can't take the key: said before any
        // step runs, as the step would say it.)
        if need_key && probe.dedicated_keys_unread {
            return Err(CantReason { title: olo_kit::words::tr("Your SSH key can\u{2019}t be added to olo-agent-armada").into(), detail: olo_kit::tr!("{} Then try again.", keys_unread_said()) });
        }
        if need_user || need_key || !probe.dedicated_linger {
            // (Nothing but one key becomes a line, refused in words before any step runs.)
            let key = match probe.authenticated_pubkey.as_deref() {
                Some(pk) if need_key => Some(KeyLine::of(pk, &req.user.handle).ok_or_else(|| CantReason {
                    title: olo_kit::words::tr("This SSH key can\u{2019}t be authorized on olo-agent-armada").to_owned(),
                    detail: olo_kit::words::tr(
                        "The key this app signs in to the host with isn\u{2019}t one OpenSSH public key (ed25519, RSA, ECDSA or a security key\u{2019}s) on one line, so Set Up writes nothing of it. Choose such a key for this host, then try again.",
                    )
                    .to_owned(),
                })?),
                _ => None,
            };
            let action = StepAction::CreateDedicatedUser { user: DEFAULT_HOST_USER.to_owned(), key, key_on_input: probe.is_root || probe.passwordless_sudo };
            steps.push(SetupStep {
                id: "dedicated-user",
                title: if need_user {
                    olo_kit::words::tr("Create isolated olo-agent-armada user and authorize SSH key").into()
                } else if need_key {
                    olo_kit::words::tr("Authorize your SSH key on olo-agent-armada").into()
                } else {
                    olo_kit::words::tr("Bring the olo-agent-armada account up to date").into()
                },
                detail: olo_kit::words::tr("Creates a dedicated account for Olo Agent Armada so your own Linux user and Olo\u{00a0}Rex stay untouched.").into(),
                needs_root: true,
                preview_cmd: render_step_script(&action, probe.is_local, true),
                action,
            });
        }
    }

    // 2. Install `olo-armadad` + `oa` symlink at `/usr/local/bin/`: where there is none, and
    //    where the one there is another build than the one this computer carries (a host set
    //    up by an older Olo Agent Armada never had what a newer one asks of it otherwise).
    let local_sha = probe.local_binary_path.as_ref().and_then(|p| file_sha256_hex(p).ok());
    let installed = probe.armadad_installed_path.as_deref() == Some(INSTALL_BIN_PATH) && probe.oa_installed;
    let another_build = installed && local_sha.is_some() && probe.armadad_sha256.is_some() && local_sha != probe.armadad_sha256;
    let need_binary = !installed || another_build;
    if need_binary {
        if let Some(local_path) = &probe.local_binary_path {
            let sha = local_sha.clone().unwrap_or_default();
            let len = std::fs::metadata(local_path).map_or(0, |m| m.len());
            let action = StepAction::InstallBinaryFromLocal { target_user: target_user.clone(), local_path: local_path.clone(), sha256_hex: sha, len };
            steps.push(SetupStep {
                id: "install-binary",
                title: if another_build { olo_kit::words::tr("Update olo-armadad and the \u{201c}oa\u{201d} command").into() } else { olo_kit::words::tr("Install olo-armadad and the \u{201c}oa\u{201d} command").into() },
                detail: if probe.is_local {
                    olo_kit::words::tr("Copies the olo-armadad this app carries into a new folder of root\u{2019}s, checks the copy against its SHA-256 checksum, installs /usr/local/bin/olo-armadad from it, and links /usr/local/bin/oa.").to_owned()
                } else {
                    olo_kit::words::tr("Uploads the olo-armadad this app carries for the host\u{2019}s machine into a new folder of yours alone; then root copies it into a new folder of its own, checks the copy against its SHA-256 checksum, installs /usr/local/bin/olo-armadad from it, and links /usr/local/bin/oa.").to_owned()
                },
                needs_root: true,
                preview_cmd: render_step_script(&action, probe.is_local, true),
                action,
            });
        } else {
            let Some(fetcher) = probe.fetcher else {
                return Err(CantReason {
                    title: olo_kit::words::tr("Cannot download olo-armadad on this host").into(),
                    detail: olo_kit::words::tr("Neither curl nor wget was found on the target host, and no matching-architecture local olo-armadad binary is available to upload.").into(),
                });
            };
            let action = StepAction::InstallBinaryFromRelease { target_user: target_user.clone(), arch: release_arch.to_owned(), fetcher };
            steps.push(SetupStep {
                id: "install-binary",
                title: olo_kit::words::tr("Download and install olo-armadad and the \u{201c}oa\u{201d} command").into(),
                detail: olo_kit::words::tr("Downloads the release binary and SHA-256 file into a temporary directory, verifies the checksum, installs /usr/local/bin/olo-armadad, and links /usr/local/bin/oa.").into(),
                needs_root: true,
                preview_cmd: render_step_script(&action, probe.is_local, true),
                action,
            });
        }
    }

    // 2b'. What an Agent Screen draws with. A screen is a whole Olo session on the host, drawn
    //      in software: Mesa and a handful of system libraries a server doesn't come with,
    //      which only root can install (Olo itself goes under the account, from the app's
    //      Agent Screens tab, and needs none). Where the host has no package manager the app
    //      knows, the tab says what is missing instead. (The look doesn't ask for
    //      libdisplay-info, which the step installs where the host's packages have it:
    //      Debian 12 and Ubuntu 22.04 have none, and were offered this step again every
    //      time they were set up. The tab names it if it is what a screen lacks.)
    if !probe.screen_libs
        && let Some(manager) = probe.pkg_manager.clone()
    {
        let action = StepAction::InstallScreenLibraries { manager };
        steps.push(SetupStep {
            id: "install-screen-libraries",
            title: olo_kit::words::tr("Install what Agent Screens draw with").into(),
            detail: olo_kit::words::tr("A screen is a whole Olo desktop of an agent\u{2019}s own, drawn in software on the host. This installs Mesa\u{2019}s software renderer and the system libraries it needs (about 150 MB); Olo itself is put under the account later, from the Agent Screens tab.").into(),
            needs_root: true,
            preview_cmd: render_step_script(&action, probe.is_local, true),
            action,
        });
    }

    // 2c. brush as the dedicated account's shell (Ben, 2026-12-04: "when setting up the host
    //     have it install and set brush as the shell for the olo armada user"): what its
    //     terminals open, and what its agents' commands run in. An account of the person's
    //     own (the login-user mode) keeps the shell they chose.
    if req.mode == SetupMode::DedicatedUser && probe.dedicated_shell.as_deref() != Some(BRUSH) {
        let action = StepAction::InstallShell { user: DEFAULT_HOST_USER.to_owned(), install: !probe.brush_installed };
        steps.push(SetupStep {
            id: "install-shell",
            title: if probe.brush_installed {
                olo_kit::words::tr("Make brush olo-agent-armada\u{2019}s shell").into()
            } else {
                olo_kit::words::tr("Install brush and make it olo-agent-armada\u{2019}s shell").into()
            },
            detail: olo_kit::tr!(
                "brush {} is downloaded from its project on GitHub, checked against the build Olo knows, and tried before the account is given it. Your own account\u{2019}s shell is not changed.",
                olo_host_setup::BRUSH_VERSION
            ),
            needs_root: true,
            preview_cmd: render_step_script(&action, probe.is_local, true),
            action,
        });
    }

    // 3. Configure non-wildcard QUIC bind wrapper for remote SSH hosts.
    if !probe.is_local
        && let Some(bind_ip) = &probe.detected_server_ip
        && !bind_ip.is_empty()
        && bind_ip != "127.0.0.1"
        && bind_ip != "::1"
        && !probe.quic_wrapper_ready
    {
        let needs_root = req.mode == SetupMode::DedicatedUser;
        let action = StepAction::InstallQuicWrapper { target_user: target_user.clone(), target_home: target_home.clone(), bind_ip: bind_ip.clone(), needs_root };
        steps.push(SetupStep {
            id: "quic-wrapper",
            title: olo_kit::tr!("Configure CNSA 2.0 QUIC wrapper on {}", bind_ip),
            detail: olo_kit::tr!(
                "Writes {}/.local/bin/olo-armadad setting OLO_ARMADA_QUIC_BIND=\"{}:0\" (never 0.0.0.0; a bind the host\u{2019}s own environment sets is kept) and execing {}.",
                target_home,
                bind_ip,
                INSTALL_BIN_PATH
            ),
            needs_root,
            preview_cmd: render_step_script(&action, probe.is_local, true),
            action,
        });
    }

    // 4. Systemd unit + linger + start: the host's limits on open files and file watches
    //    raised before the daemon starts (its account and lingering there), so a daemon
    //    started now starts with them.
    match req.mode {
        SetupMode::DedicatedUser => {
            steps.extend(limits_step(probe, req, &target_user));
            if service_step_needed(probe) {
                let action = StepAction::InstallDedicatedService { user: target_user.clone(), files: probe.limits.files(), most: probe.limits.daemon_most() };
                steps.push(SetupStep {
                    id: "systemd-system",
                    title: olo_kit::words::tr("Install and start olo-armadad.service").into(),
                    detail: olo_kit::words::tr("Installs the systemd service (KillMode=process, SIGURG hot-upgrade), starts it, and waits for the daemon to answer.").into(),
                    needs_root: true,
                    preview_cmd: render_step_script(&action, probe.is_local, true),
                    action,
                });
            }
        }
        SetupMode::LoginUser => {
            if !probe.linger_enabled {
                let action = StepAction::EnableUserLinger { user: target_user.clone() };
                steps.push(SetupStep {
                    id: "enable-linger",
                    title: olo_kit::tr!("Enable systemd lingering for {}", target_user),
                    detail: olo_kit::words::tr("Keeps your olo-armadad user daemon and its projects’ agents running across SSH disconnects and reboots.").to_owned(),
                    needs_root: true,
                    preview_cmd: render_step_script(&action, probe.is_local, true),
                    action,
                });
            }
            steps.extend(limits_step(probe, req, &target_user));
            if service_step_needed(probe) {
                let action = StepAction::InstallLoginUserService { target_home: target_home.clone(), files: probe.limits.files(), most: probe.limits.daemon_most() };
                steps.push(SetupStep {
                    id: "systemd-user",
                    title: olo_kit::tr!("Install and start user olo-armadad.service for {}", target_user),
                    detail: olo_kit::tr!("Writes {}/.config/systemd/user/olo-armadad.service alongside (never touching) Olo\u{00a0}Rex.", target_home),
                    needs_root: false,
                    preview_cmd: render_step_script(&action, probe.is_local, true),
                    action,
                });
            }
        }
    }

    // 4b. A daemon that was running takes up the build just installed, its agents kept; and
    //     one running another build than ours though the file is ours (a set-up that
    //     stopped before its switch, a daemon that held upgrades then), which every step
    //     after this asks as this build's `oa` asks (`oa temp clean`, unknown to a daemon
    //     from before it).
    let running_another = probe.daemon_healthy && local_sha.is_some() && probe.running_sha256 != local_sha;
    if (another_build || running_another)
        && probe.service_active
        && let Some(sha) = local_sha
    {
        let as_dedicated = req.mode == SetupMode::DedicatedUser;
        let action = StepAction::ReloadDaemon { target_user: target_user.clone(), as_dedicated, sha256_hex: sha, restart: false };
        steps.push(SetupStep {
            id: "reload-daemon",
            title: olo_kit::words::tr("Switch the running daemon to the new build").into(),
            detail: olo_kit::words::tr("Reloads olo-armadad.service: the daemon re-executes itself and keeps every agent and terminal running. (A daemon from before in-place updates is restarted instead; its agents can be resumed.)").into(),
            needs_root: as_dedicated,
            preview_cmd: render_step_script(&action, probe.is_local, true),
            action,
        });
    }

    // 4c. What the account's agents need to run containers, where something of it is missing
    //     and the person left it ticked (Ben, 2026-12-08: "ideally we come up with a way
    //     moving forward where they can do it without sudo access -- so add that to the
    //     armada host setup or something").
    steps.extend(containers_step(probe, req, &target_user, &target_home));

    // 5. Verify daemon health if any setup steps ran or daemon isn't healthy yet.
    let as_dedicated = req.mode == SetupMode::DedicatedUser;
    if !steps.is_empty() || !probe.daemon_healthy {
        let action = StepAction::VerifyDaemon { target_user: target_user.clone(), as_dedicated };
        steps.push(SetupStep {
            id: "verify-daemon",
            title: olo_kit::words::tr("Verify olo-armadad is healthy").into(),
            detail: olo_kit::words::tr("Checks that the daemon socket responds to \u{201c}oa status --json\u{201d} and is ready to accept connections.").into(),
            needs_root: as_dedicated,
            preview_cmd: render_step_script(&action, probe.is_local, true),
            action,
        });
    }

    // 5b. Keep Olo's host helper (`~/.local/share/olo/rex-link`) in step with this build when
    //     Agent Screens or an older helper is installed on the host. Never replace a newer
    //     release helper with an older one. Update Agent Screens (5d) runs the helper this
    //     build carries, so where that step is planned the helper is put too, whatever else
    //     is there: each helper is a file of its own name, and a newer one stays as it is.
    let target_label = olo_armada_proto::release::format_release_name(target_tag, target_ver);
    let helper_is_newer = match (probe.helper_release.as_deref(), target_label.as_deref()) {
        (Some(h), Some(t)) => olo_armada_proto::release::compare_release_tags(h, t) == std::cmp::Ordering::Greater,
        _ => false,
    };
    let need_screens = probe.agent_screens_desktop.needs_update(target_tag, target_ver, target_repo);
    let need_helper = !probe.carried_helper_present && (need_screens || (!helper_is_newer && (probe.any_helper_present || probe.agent_screens_desktop.is_installed())));
    if need_helper {
        let action = StepAction::UpdateHelper {
            target_user: target_user.clone(),
            as_dedicated,
            arch: probe.arch.clone(),
        };
        let detail = match target_label {
            Some(ref rel) => olo_kit::tr!("Installs Olo\u{2019}s host helper for {} into ~/.local/share/olo/rex-link as {} (verified by SHA-256).", rel, target_user),
            None => olo_kit::tr!("Installs Olo\u{2019}s host helper into ~/.local/share/olo/rex-link as {} (verified by SHA-256).", target_user),
        };
        steps.push(SetupStep {
            id: "update-helper",
            title: olo_kit::words::tr("Update Olo host helper").into(),
            detail,
            needs_root: as_dedicated,
            preview_cmd: render_step_script(&action, probe.is_local, true),
            action,
        });
    }

    // 5c. Keep an already-installed Token Manager in step with this build using zero-downtime
    //     in-place handover (`{"do":"upgrade"}`). Never installs Token Manager on a host that
    //     does not have it, never downgrades a newer release pool, and preserves all accounts,
    //     sign-ins, and settings.
    let pool_needs_update = probe.host_pool.installed
        && pool_carried
        && match (probe.host_pool.release.as_deref(), target_label.as_deref()) {
            (Some(from), Some(to)) => olo_armada_proto::release::compare_release_tags(from, to) == std::cmp::Ordering::Less,
            _ => !probe.host_pool.current,
        };
    if pool_needs_update {
        let action = StepAction::UpdateTokenPool {
            target_user: target_user.clone(),
            as_dedicated,
            arch: probe.arch.clone(),
        };
        let detail = match (&probe.host_pool.release, &target_label) {
            (Some(from), Some(to)) if from != to => olo_kit::tr!(
                "Updates Token Manager on this host ({} \u{2192} {}) as {} using in-place handover so running requests finish without interruption. Accounts and sign-ins are kept as they are.",
                from,
                to,
                target_user
            ),
            (None, Some(to)) => olo_kit::tr!(
                "Updates Token Manager on this host to {} as {} using in-place handover so running requests finish without interruption. Accounts and sign-ins are kept as they are.",
                to,
                target_user
            ),
            _ => olo_kit::tr!(
                "Updates Token Manager on this host as {} using in-place handover so running requests finish without interruption. Accounts and sign-ins are kept as they are.",
                target_user
            ),
        };
        steps.push(SetupStep {
            id: "update-token-pool",
            title: olo_kit::words::tr("Update Token Manager").into(),
            detail,
            needs_root: as_dedicated,
            preview_cmd: render_step_script(&action, probe.is_local, true),
            action,
        });
    }

    // 5d. Keep an already-installed Agent Screens bundle (`~/.local/share/olo/desktop`) in
    //     step with this release (and always update bundles that predate per-agent screen
    //     isolation). Passes `--tag X --no-chrome` for release builds (never `latest` and
    //     never `--under-screens`). Never installs Agent Screens on a host without them.
    if need_screens {
        let target_spec = olo_armada_proto::release::release_spec(target_tag, target_ver).map(str::to_owned);
        let mut target_label = olo_armada_proto::release::format_release_name(target_tag, target_ver);
        let mut installed_label = probe.agent_screens_desktop.display_release();

        if let AgentScreensDesktop::Installed { repo, .. } = &probe.agent_screens_desktop
            && let Some(to) = target_repo
            && !olo_armada_proto::release::same_publisher(repo.as_deref(), Some(to))
        {
            let from = repo.as_deref().unwrap_or(olo_armada_proto::release::OFFICIAL_RELEASE_REPO);
            installed_label = installed_label.map(|tag| olo_kit::tr!("{} from {}", tag, from));
            target_label = target_label.map(|tag| olo_kit::tr!("{} from {}", tag, to));
        }
        let stale_isolation = matches!(probe.agent_screens_desktop, AgentScreensDesktop::Installed { isolates: false, .. });
        let action = StepAction::UpdateAgentScreens {
            target_user: target_user.clone(),
            as_dedicated,
            arch: probe.arch.clone(),
            target_repo: target_spec.as_ref().and(target_repo.map(str::to_owned)),
            target_tag: target_spec,
        };
        let detail = match (stale_isolation, &installed_label, &target_label) {
            (true, Some(from), Some(to)) => olo_kit::tr!(
                "Olo on this host ({}) keeps every agent\u{2019}s screens in the account\u{2019}s folder. Downloads Olo {} (checked against its checksum, without wallpapers or Chrome) into ~/.local/share/olo/desktop as {}. Nothing is replaced while a screen is running.",
                from,
                to,
                target_user
            ),
            (true, Some(from), None) => olo_kit::tr!(
                "Olo on this host ({}) keeps every agent\u{2019}s screens in the account\u{2019}s folder. Downloads Olo (checked against its checksum, without wallpapers or Chrome) into ~/.local/share/olo/desktop as {}. Nothing is replaced while a screen is running.",
                from,
                target_user
            ),
            (true, None, Some(to)) => olo_kit::tr!(
                "Olo on this host keeps every agent\u{2019}s screens in the account\u{2019}s folder. Downloads Olo {} (checked against its checksum, without wallpapers or Chrome) into ~/.local/share/olo/desktop as {}. Nothing is replaced while a screen is running.",
                to,
                target_user
            ),
            (true, None, None) => olo_kit::tr!(
                "Olo on this host keeps every agent\u{2019}s screens in the account\u{2019}s folder. Downloads Olo (checked against its checksum, without wallpapers or Chrome) into ~/.local/share/olo/desktop as {}. Nothing is replaced while a screen is running.",
                target_user
            ),
            (false, Some(from), Some(to)) if from != to => olo_kit::tr!(
                "Updates Agent Screens ({} \u{2192} {}) into ~/.local/share/olo/desktop as {} (checked against its checksum, without wallpapers or Chrome). Nothing is replaced while a screen is running.",
                from,
                to,
                target_user
            ),
            (false, _, Some(to)) => olo_kit::tr!(
                "Updates Agent Screens to {} in ~/.local/share/olo/desktop as {} (checked against its checksum, without wallpapers or Chrome). Nothing is replaced while a screen is running.",
                to,
                target_user
            ),
            (false, _, None) => olo_kit::tr!(
                "Updates Agent Screens in ~/.local/share/olo/desktop as {} (checked against its checksum, without wallpapers or Chrome). Nothing is replaced while a screen is running.",
                target_user
            ),
        };
        steps.push(SetupStep {
            id: "update-agent-screens",
            title: olo_kit::words::tr("Update Agent Screens").into(),
            detail,
            needs_root: as_dedicated,
            preview_cmd: render_step_script(&action, probe.is_local, true),
            action,
        });
    }

    // 6. The account's `~/tmp` cleaned by age, from now on: where nobody has chosen its days
    // yet, the plan saying first what is there (a person's files, perhaps), and never where
    // it can't be used. (An update shows the plan too: a host set up before gets it there.)
    if probe.temp_clean_days.is_none()
        && let Some(temp) = probe.account_temp.as_ref().filter(|t| !matches!(t, AccountTempProbe::Refused(_) | AccountTempProbe::Unreadable { .. }))
    {
        let action = StepAction::CleanTempByAge { target_user, as_dedicated, days: TEMP_DAYS };
        steps.push(SetupStep {
            id: "temp-clean",
            title: olo_kit::tr!("Remove files unused for {} days from ~/tmp", TEMP_DAYS),
            detail: temp.plan_line(),
            needs_root: as_dedicated,
            preview_cmd: render_step_script(&action, probe.is_local, true),
            action,
        });
    }

    // 7. The passwordless sudo an earlier Set Up gave the agents' account, taken back where
    // the person chose it.
    steps.extend(take_back_step(probe, req));

    // Check sudo requirement only if at least one step actually needs root.
    if steps.iter().any(|s| s.needs_root) && !probe.is_root && !probe.has_sudo {
        return Err(CantReason {
            title: olo_kit::tr!("{} does not have sudo on this host", probe.login_user),
            detail: olo_kit::words::tr("Automatic setup requires a user with sudo access (or root). Connect as a user in the sudo or wheel group.").into(),
        });
    }

    Ok(steps)
}

impl HostProbe {
    pub fn has_program(&self, mode: SetupMode, cli: olo_armada_proto::CliKind) -> bool {
        let user = if mode == SetupMode::DedicatedUser { DEFAULT_HOST_USER } else { &self.login_user };
        self.program_account == user && self.verified_programs.iter().any(|p| p == cli.as_str())
    }
}

pub fn add_program_steps(probe: &HostProbe, mode: SetupMode, steps: &mut Vec<SetupStep>, selected: [bool; 4]) {
    use olo_armada_proto::programs::ALL;
    steps.retain(|step| !matches!(step.action, StepAction::AgentProgram { .. }));
    let as_dedicated = mode == SetupMode::DedicatedUser;
    let user = if as_dedicated { DEFAULT_HOST_USER } else { &probe.login_user };
    if (as_dedicated && !probe.has_sudo && !probe.is_root) || user == "root" {
        return;
    }
    for ((cli, id), pick) in ALL.into_iter().zip(["install-claude", "install-codex", "install-agy", "install-pi"]).zip(selected) {
        if !pick || probe.has_program(mode, cli) {
            continue;
        }
        let action = StepAction::AgentProgram { cli, target_user: user.to_owned(), as_dedicated };
        steps.push(SetupStep {
            id,
            title: olo_kit::tr!("Install {} and Olo’s skills", cli.display_name()),
            detail: olo_kit::tr!("{} runs the installer only if the program is missing. Armada checks the version and updates the skills.", user),
            needs_root: as_dedicated,
            preview_cmd: render_step_script(&action, probe.is_local, true),
            action,
        });
    }
}

/// Whether the step that installs and starts the service is part of the plan: not only when the
/// unit is missing or stopped, but whenever the daemon doesn't answer. A daemon that can't start
/// is restarted by systemd every two seconds, and between two tries its unit reads "active": a
/// plan made from the unit's state alone could leave the one step that repairs it out, so Try
/// Again would verify, fail, and never mend anything. The step is idempotent (a daemon that is
/// running is never restarted), so planning it for one that answers to nobody we can ask as
/// (a sudo that wants a password) costs nothing.
/// The unit is written (again) where the service isn't there and answering, and where it
/// is but its unit is one from before it said `TasksMax=infinity` or bounded its
/// restarts (written again, it takes the new limits at once: the daemon that runs is not
/// restarted), or starts the daemon with other open files than Set Up does or allows it fewer
/// ([`LimitsProbe::files`], [`LimitsProbe::daemon_most`]: taken at the daemon's next start, and
/// by the running one from Set Up's step for the host's limits).
/// Where sudo reads the files that give an account sudo.
const SUDOERS_DIR: &str = "/etc/sudoers.d";

/// Every text a Set Up (the app's, or `olo-armadad setup-host --allow-sudo`) ever wrote for
/// the agents' account's sudo, by its first line: what Take Back… takes back. Nothing else.
const SET_UPS_SUDOERS_HEADS: [&str; 4] = [
    "# Olo Agent Armada host account (agents drop privileges with PR_SET_NO_NEW_PRIVS by default)",
    "# Olo Agent Armada host account: every agent runs as it, and may use sudo as it may",
    "# Olo Agent Armada host provisioning account (agents run with PR_SET_NO_NEW_PRIVS=1 by default)",
    "# Olo Agent Armada's agents' account: with this, every agent it runs has root",
];

/// The agents' account's sudoers file as a probe reads it, Set Up's and Deprovision's alike
/// (Ben's E5): `DED_SUDOERS=` the file whole in base64, read as root where sudo asks nothing,
/// else where who signed in may; `none` where there is none; `unseen` where that can't be
/// told without the person's password ([`AgentsSudo::from_probe`] reads it).
fn agents_sudoers_read_sh() -> String {
    format!(
        r#"SUDOERS_SH='d={SUDOERS_DIR}
if [ -e "$d" ] && [ ! -x "$d" ]; then exit 4; fi
[ -e "$d/$1" ] || exit 3
base64 -w0 "$d/$1" 2>/dev/null || exit 4'
B=$(sudo -n sh -c "$SUDOERS_SH" sh "{DEFAULT_HOST_USER}" 2>/dev/null); R=$?
if [ $R != 0 ] && [ $R != 3 ]; then
  B=$(sh -c "$SUDOERS_SH" sh "{DEFAULT_HOST_USER}" 2>/dev/null); R=$?
fi
case $R in
  0) echo "DED_SUDOERS=$B" ;;
  3) echo "DED_SUDOERS=none" ;;
  *) echo "DED_SUDOERS=unseen" ;;
esac"#
    )
}

/// Each text a Set Up wrote for `user`, whole.
fn set_ups_sudoers(user: &str) -> impl Iterator<Item = String> + '_ {
    SET_UPS_SUDOERS_HEADS.iter().map(move |head| format!("{head}\n{user} ALL=(ALL) NOPASSWD: ALL\n"))
}

impl AgentsSudo {
    /// As Set Up's probe found it: its `DED_SUDOERS` line (the file whole, in base64; `none`;
    /// `unseen` where it couldn't be read without the person's sudo password), and whether
    /// Set Up's record on the host says a Set Up gave it.
    fn from_probe(seen: &str, recorded: bool) -> Self {
        match seen {
            "none" => AgentsSudo::None,
            "" | "unseen" if recorded => AgentsSudo::Recorded,
            "" | "unseen" => AgentsSudo::None,
            b64 => match base64::engine::general_purpose::STANDARD.decode(b64) {
                Ok(text) if set_ups_sudoers(DEFAULT_HOST_USER).any(|t| t.as_bytes() == text) => AgentsSudo::SetUps,
                _ => AgentsSudo::ByHand,
            },
        }
    }
}

/// Take Back's step, as root: `DIR/USER` removed where its text is one a Set Up wrote, and
/// nothing else; one written by hand left, and named; none, said.
fn take_back_sudo_script(user: &str, dir: &str, preview: bool) -> String {
    let set_ups = if preview { "<a text Set Up wrote>".to_owned() } else { set_ups_sudoers(user).map(|t| format!("'{}'", base64::engine::general_purpose::STANDARD.encode(t))).collect::<Vec<_>>().join("|") };
    [
        format!("f='{}'", sh_escape(&format!("{dir}/{user}"))),
        "if [ ! -e \"$f\" ]; then".to_owned(),
        format!("  echo \"{user} has no file in {dir}: nothing to take back\""),
        "else".to_owned(),
        "  case \"$(base64 -w0 \"$f\")\" in".to_owned(),
        format!("    {set_ups})\n      rm -f \"$f\" \\\n        && echo \"removed $f: {user} has no passwordless sudo now\" ;;"),
        "    *) echo \"left $f: no Set Up wrote it\" ;;".to_owned(),
        "  esac".to_owned(),
        "fi".to_owned(),
    ]
    .join("\n")
}

/// Set Up's "Let ACCOUNT run containers" ([`StepAction::LetRunContainers`]): where the
/// person left it ticked and the probe finds something of it missing, each thing it will
/// do named. None where packages are missing and the host has no package manager Set Up
/// knows: the wizard says what is missing then.
fn containers_step(probe: &HostProbe, req: &SetupRequest, user: &str, home: &str) -> Option<SetupStep> {
    let found = &probe.containers;
    if !req.containers || found.ready() {
        return None;
    }
    let manager = probe.pkg_manager.clone().unwrap_or_default();
    if manager.is_empty() && !found.lacks.is_empty() {
        return None;
    }
    let packages: Vec<&str> = container_packages(&manager, &found.lacks).into_iter().map(|(_, p)| p).collect();
    let login = req.mode == SetupMode::LoginUser;
    let as_root = !login || !packages.is_empty() || !found.subids;
    let lingers = if login { probe.linger_enabled } else { probe.dedicated_user_exists && probe.dedicated_linger };
    let mut said = Vec::new();
    if !packages.is_empty() {
        said.push(olo_kit::tr!("Installs {}, which this host lacks.", and_list(&packages)));
    }
    if !found.subids {
        said.push(olo_kit::tr!("Gives {} subordinate ids (65,536, in /etc/subuid and /etc/subgid), which podman maps a container\u{2019}s users to.", user));
    }
    if found.socket != Some(true) {
        said.push(if found.socket.is_none() {
            olo_kit::tr!("Turns on {}\u{2019}s own podman service (podman.socket, where it isn\u{2019}t on already), which agents\u{2019} podman talks to.", user)
        } else {
            olo_kit::tr!("Turns on {}\u{2019}s own podman service (podman.socket), which agents\u{2019} podman talks to.", user)
        });
        if login {
            said.push(olo_kit::tr!("This is your own account: systemd writes one link in it, {}/.config/systemd/user/sockets.target.wants/podman.socket.", home));
        }
    }
    said.push(if lingers { olo_kit::tr!("The service runs while {} lingers, as it does.", user) } else { olo_kit::tr!("The service runs while {} lingers, which a step above turns on.", user) });
    said.push(olo_kit::words::tr("A container an agent starts outlives the agent\u{2019}s stop.").to_owned());
    let action = StepAction::LetRunContainers { user: user.to_owned(), manager, lacks: found.lacks.clone(), subids: !found.subids, as_root };
    Some(SetupStep {
        id: "containers",
        title: olo_kit::tr!("Let {} run containers", user),
        detail: said.join(" "),
        needs_root: as_root,
        preview_cmd: render_step_script(&action, probe.is_local, true),
        action,
    })
}

/// The script of Set Up's "Let ACCOUNT run containers" ([`StepAction::LetRunContainers`]),
/// the same to preview and to run: each part looks again before it changes anything, and
/// says `olo-armada: …` of what it changed, which the receipt records ([`ContainersDid`]).
fn containers_script(user: &str, manager: &str, lacks: &[String], subids: bool) -> String {
    let mut lines = vec!["set -eu".to_owned(), format!("u='{}'", sh_escape(user)), "uid=$(id -u \"$u\")".to_owned(), "rt=/run/user/$uid".to_owned()];
    let packages = container_packages(manager, lacks);
    if !packages.is_empty() {
        let (refresh, install) = match manager {
            "apt-get" => ("apt-get update >/dev/null 2>&1 || true\n  ", "apt-get install -y"),
            "dnf" => ("", "dnf -y install"),
            "pacman" => ("", "pacman -S --noconfirm --needed"),
            _ => ("", "zypper --non-interactive install"),
        };
        lines.push("need=''".to_owned());
        for (test, package) in &packages {
            lines.push(format!("{test} || need=\"$need {package}\""));
        }
        lines.push(format!(
            "if [ -n \"$need\" ]; then\n  export DEBIAN_FRONTEND=noninteractive\n  {refresh}out=$({install} $need 2>&1) || {{\n    printf '%s\\n' \"$out\" | tail -n 20\n    echo \"couldn't install$need\"; exit 1\n  }}\n  echo \"olo-armada: installed$need\"\nfi"
        ));
    }
    if subids {
        lines.push(
            r#"for f in /etc/subuid /etc/subgid; do
  [ -e "$f" ] || install -m 0644 /dev/null "$f"
done
if ! grep -q "^$u:" /etc/subuid || ! grep -q "^$u:" /etc/subgid; then
  s=$(cat /etc/subuid /etc/subgid \
    | awk -F: '$2 + $3 > m { m = $2 + $3 }
      END { print (m < 100000 ? 100000 : m) }')
  e=$((s + 65535))
  grep -q "^$u:" /etc/subuid || usermod --add-subuids "$s-$e" "$u"
  grep -q "^$u:" /etc/subgid || usermod --add-subgids "$s-$e" "$u"
  echo "olo-armada: gave $u subordinate ids $s-$e"
fi"#
            .to_owned(),
        );
    }
    lines.push(
        r#"for i in $(seq 1 20); do
  [ -S "$rt/systemd/private" ] && break; sleep 0.5
done
[ -S "$rt/systemd/private" ] || {
  echo "$u's own systemd isn't running ($rt/systemd/private):" \
    "it runs while $u lingers"
  exit 1
}
bus="unix:path=$rt/bus"
if [ "$(id -u)" = "$uid" ]; then
  as_u() { env XDG_RUNTIME_DIR="$rt" DBUS_SESSION_BUS_ADDRESS="$bus" "$@"; }
else
  as_u() {
    runuser -u "$u" -- \
      env XDG_RUNTIME_DIR="$rt" DBUS_SESSION_BUS_ADDRESS="$bus" "$@"
  }
fi
as_u systemctl --user daemon-reload
[ -S "$rt/bus" ] \
  || as_u systemctl --user start dbus.socket >/dev/null 2>&1 || true
if as_u systemctl --user is-enabled --quiet podman.socket 2>/dev/null; then
  echo "$u's podman.socket was on already: left as it is"
  as_u systemctl --user start podman.socket
else
  as_u systemctl --user enable --now podman.socket
  echo "olo-armada: turned on $u's podman.socket"
fi
s="$rt/podman/podman.sock"
for i in $(seq 1 20); do [ -S "$s" ] && break; sleep 0.5; done
v=$(as_u podman --remote --url "unix://$s" version \
  --format '{{.Server.Version}}' 2>&1) || {
  echo "$u's podman service didn't answer at $s: $v"; exit 1
}
echo "$u's podman service answers at $s (podman $v)""#
            .to_owned(),
    );
    lines.join("\n")
}

/// Take Back's step, where the person chose it and a Set Up's own sudo is found
/// ([`AgentsSudo::set_ups`]): as root, with their sudo.
fn take_back_step(probe: &HostProbe, req: &SetupRequest) -> Option<SetupStep> {
    if !(req.take_back_sudo && req.mode == SetupMode::DedicatedUser && probe.agents_sudo.set_ups()) {
        return None;
    }
    let action = StepAction::TakeBackSudo { user: DEFAULT_HOST_USER.to_owned() };
    Some(SetupStep {
        id: "take-back-sudo",
        title: olo_kit::words::tr("Take back olo-agent-armada\u{2019}s passwordless sudo").into(),
        detail: olo_kit::words::tr("Removes /etc/sudoers.d/olo-agent-armada where a Set Up wrote it, and nothing else: one written by hand is left, and named. Agents here then run nothing as root; what they started as root runs on till it ends.").into(),
        needs_root: true,
        preview_cmd: render_step_script(&action, probe.is_local, true),
        action,
    })
}

/// Set Up's step for the host's limits on open files and file watches (Ben, 2026-12-09: "make
/// the file limits unlimited everywhere"), where something of them is less than Olo's and Set
/// Up can act as root here. Where it can't (no sudo), none: Confirm says what isn't raised
/// ([`HostProbe::limits_unraised_line`]), and the daemon's unit and the daemon's own raise of
/// its soft limit still give it what the account may have.
fn limits_step(probe: &HostProbe, req: &SetupRequest, target_user: &str) -> Option<SetupStep> {
    let limits = &probe.limits;
    if !limits.short() || !(probe.is_root || probe.has_sudo) {
        return None;
    }
    let as_dedicated = req.mode == SetupMode::DedicatedUser;
    let action = StepAction::RaiseLimits {
        user: target_user.to_owned(),
        as_dedicated,
        kernel: limits.kernel_short(),
        daemon: limits.daemon_short().then(|| limits.daemon_most()),
        manager: limits.manager_short().then(|| limits.manager_most()),
        signins: limits.signins_short().then(|| limits.signins_most()),
        files: limits.files(),
    };
    // (Where the host's own settings allow some part more than Olo's number: said, after.)
    let more = [limits.daemon_most(), limits.manager_most(), limits.signins_most()].iter().any(|&most| most > limits.files());
    let files = olo_kit::style::thousands(limits.files() as usize);
    let said = if as_dedicated {
        olo_kit::tr!(
            "Sets the open-files limit to {} for olo-agent-armada\u{2019}s programs (olo-armadad and everything it starts: agents, jobs, terminals) and raises the kernel\u{2019}s file-watch limits to their maximum. Set Up writes files of its own so the limits last across restarts. Nothing is restarted. The kernel and the running olo-armadad get the new limits now, and so does everything olo-armadad starts from now on. Programs already running keep their limits until they next start. Sign-ins as olo-agent-armada get them from the next sign-in, and its containers after the host next restarts.",
            files
        )
    } else {
        olo_kit::tr!(
            "Sets the open-files limit to {} for the programs of your account {} (olo-armadad and everything it starts: agents, jobs, terminals) and raises the kernel\u{2019}s file-watch limits to their maximum. Set Up writes files of its own so the limits last across restarts. Nothing is restarted. The kernel and the running olo-armadad get the new limits now, and so does everything olo-armadad starts from now on. Programs already running keep their limits until they next start. Your sign-ins get them from the next sign-in, and your containers after the host next restarts.",
            files,
            target_user
        )
    };
    Some(SetupStep {
        id: "file-limits",
        title: olo_kit::words::tr("Raise the limits on open files and file watches").into(),
        detail: if more { format!("{said} {}", olo_kit::words::tr("A program that asks for more may have as many as this host\u{2019}s own settings give.")) } else { said },
        needs_root: true,
        preview_cmd: render_step_script(&action, probe.is_local, true),
        action,
    })
}

/// The script of Set Up's step for the host's limits ([`StepAction::RaiseLimits`]), run as
/// root: each part where the host has less as it runs (never lowering what it has more of), a
/// file of another's at one of Set Up's names left as it is, and every part said on a line of
/// its own, `olo-armada: limits WORD: …` ([`LimitsDid`]), which the record and the person's
/// words are made from. Nothing is restarted: the kernel's limits are told at once; the
/// daemon and the account's service manager that run are raised where they are less, by
/// util-linux's `prlimit` on the process systemd names (none: said, and taken at their next
/// start); the files say what each takes from its next start.
fn raise_limits_script(action: &StepAction) -> String {
    let StepAction::RaiseLimits { user, as_dedicated, kernel, daemon, manager, signins, files } = action else {
        return String::new();
    };
    let u = sh_escape(user);
    let mut parts = vec![format!(
        r#"set -eu
H='{LIMITS_HEAD}'
u='{u}'
n={files}
say() {{ echo "olo-armada: limits $*"; }}
ours() {{ [ -f "$1" ] && [ "$(head -n 1 "$1")" = "$H" ]; }}
theirs() {{ [ -e "$1" ] && ! ours "$1"; }}
enough() {{ [ "$1" = unlimited ] || [ "$1" -ge "$2" ] 2> /dev/null; }}
# (The program $2 that runs given $3 open files to start what it starts with, and $4 at the
# most, neither ever lowered. $1 names it on the line said.)
raise() {{
  case "$2" in ''|0) return 0 ;; esac
  had=$(awk '/^Max open files/ {{ print $4 ":" $5 }}' "/proc/$2/limits" 2> /dev/null) || return 0
  had_soft=${{had%%:*}}; had_hard=${{had#*:}}
  [ -n "$had_soft" ] && [ -n "$had_hard" ] || return 0
  hard=$had_hard; enough "$hard" "$4" || hard=$4
  soft=$had_soft; enough "$soft" "$3" || soft=$3
  [ "$hard" != "$had_hard" ] || [ "$soft" != "$had_soft" ] || return 0
  if command -v prlimit > /dev/null 2>&1 && prlimit --pid "$2" --nofile="$soft:$hard"; then
    say "$1-raised: $soft:$hard open files, now"
  else
    say "$1-later: it keeps $had_soft:$had_hard open files till it next starts"
  fi
}}"#
    )];
    if *kernel {
        let pairs = KERNEL_LIMITS.iter().map(|(key, value)| format!("{key}={value}")).collect::<Vec<_>>().join(" ");
        // (A key of Set Up's file keeps what it was before Set Up, and is dropped where the host
        // has raised it past Olo's since: not Set Up's to put back.)
        parts.push(format!(
            r##"f={LIMITS_SYSCTL}
if theirs "$f"; then
  say "kept: $f isn't Set Up's, and was left as it is"
else
  t=$(mktemp /etc/sysctl.d/.olo-agent-armada.XXXXXX)
  trap 'rm -f "$t"' EXIT
  printf '%s\n' "$H" > "$t"
  keys=""
  for kv in {pairs}; do
    k=${{kv%%=*}}; v=${{kv#*=}}
    now=$(cat "/proc/sys/$(printf '%s' "$k" | tr . /)" 2> /dev/null) || continue
    was=""
    ! ours "$f" || was=$(grep -F "# was: $k = " "$f" | head -n 1 | sed 's/.* = //')
    if [ "$now" -lt "$v" ] || {{ [ -n "$was" ] && [ "$now" = "$v" ]; }}; then
      printf '# was: %s = %s\n%s = %s\n' "$k" "${{was:-$now}}" "$k" "$v" >> "$t"
      keys="$keys $k"
    fi
  done
  if [ -z "$keys" ]; then
    rm -f "$t" "$f"
  else
    chmod 0644 "$t" && mv -f "$t" "$f"
    if sysctl -q -p "$f" > /dev/null; then
      say "kernel:$keys, in $f"
    else
      rm -f "$f"
      say "kernel-refused: this host's kernel kept its own limits (as a container's does)"
    fi
  fi
  trap - EXIT
fi"##
        ));
    }
    if let Some(most) = manager {
        let g = limits_manager_path("$uid");
        parts.push(format!(
            r#"uid=$(id -u "$u")
g="{g}"
m={most}
if theirs "$g"; then
  say "kept: $g isn't Set Up's, and was left as it is"
else
  mkdir -p "${{g%/*}}"
  printf '%s\n' "$H" '[Service]' "LimitNOFILE=$n:$m" > "$g.new" && chmod 0644 "$g.new" && mv -f "$g.new" "$g"
  systemctl daemon-reload
  say "manager: $u's service manager may give its services $m open files from its next start"
fi
# (Its hard limit alone: its soft one is its own.)
raise manager "$(systemctl show "user@$uid.service" -p MainPID --value 2> /dev/null || true)" 0 "$m""#
        ));
    }
    if let Some(most) = daemon {
        // (In login mode, asked as the account, in its own service manager: root's `systemctl
        // --user --machine=U@` reaches none on Fedora 44 or Debian 13.)
        let pid = if *as_dedicated {
            "systemctl show olo-armadad.service -p MainPID --value 2> /dev/null || true"
        } else {
            "uid=$(id -u \"$u\"); runuser -u \"$u\" -- env XDG_RUNTIME_DIR=\"/run/user/$uid\" DBUS_SESSION_BUS_ADDRESS=\"unix:path=/run/user/$uid/bus\" systemctl --user show olo-armadad.service -p MainPID --value 2> /dev/null || true"
        };
        parts.push(format!("raise daemon \"$({pid})\" \"$n\" {most}"));
    }
    if let Some(most) = signins {
        // (A sign-in whose limits can't be set is refused on some hosts (Fedora 44's PAM), and
        // on others starts with less, the failure only logged (Debian 13's): one is tried
        // before the file is written, and again after, and the file taken out again where it
        // doesn't start with S and may have H, as the file says them. Tried from a shell of a
        // low limit of its own, so
        // what it shows is what the files of limits gave it; by runuser, whose PAM sets limits
        // on both (su where there is none); not as the account's shell, whose start files are
        // the person's.)
        let l = limits_signins_path("$u");
        parts.push(format!(
            r#"l="{l}"
h={most}
signin() {{
  ( ulimit -n 1024
    if command -v runuser > /dev/null 2>&1; then exec timeout -k 1 29 runuser -u "$u" -- sh -c 'echo "$(ulimit -Sn) $(ulimit -Hn)"'
    else exec timeout -k 1 29 su -s /bin/sh "$u" -c 'echo "$(ulimit -Sn) $(ulimit -Hn)"'; fi ) < /dev/null 2> /dev/null
}}
before=$(signin) || before=""
if theirs "$l"; then
  say "kept: $l isn't Set Up's, and was left as it is"
elif [ -z "$before" ]; then
  say "signins-untried: a sign-in as $u can't be tried here, so its limits were left as they were"
else
  printf '%s\n' "$H" "$u soft nofile $n" "$u hard nofile $h" > "$l.new" && chmod 0644 "$l.new" && mv -f "$l.new" "$l"
  after=$(signin) || after=""
  if enough "${{after% *}}" "$n" && enough "${{after#* }}" "$h"; then
    say "signins: $u's sign-ins start with $n open files, and may have $h, from the next one"
  else
    rm -f "$l"
    say "signins-refused: a sign-in as $u didn't start with $n open files and $h at the most, so they were taken out again"
  fi
fi"#
        ));
    }
    parts.join("\n")
}

fn service_step_needed(probe: &HostProbe) -> bool {
    !probe.service_active
        || !probe.service_enabled
        || !(probe.daemon_healthy || probe.daemon_unseen)
        || !probe.service_unbounded
        || !probe.service_start_limited
        || probe.limits.unit.is_some_and(|(soft, hard)| soft != probe.limits.files() || hard < probe.limits.daemon_most())
}

/// How many times the daemon's unit is started in two minutes before systemd leaves it
/// failed (`StartLimitBurst`, with `StartLimitIntervalSec=120`): restarted every two
/// seconds, a daemon that can't start is given up on after a quarter of a minute.
const START_LIMIT_BURST: u32 = 8;

/// Open the folder that contains the key in the field. If the file is gone,
/// start in ~/.ssh with nothing selected. The panel falls back to Home if
/// that folder is missing too.
fn key_file_panel(home: &Path, field: &str) -> olo_kit::file_panel::FilePanel {
    use olo_kit::file_panel::FilePanel;
    if let Ok(file) = std::path::absolute(crate::transport::expand_tilde(field))
        && file.is_file()
        && let Some(dir) = file.parent()
    {
        return FilePanel::open(dir).preselect([file]);
    }
    FilePanel::open(home.join(".ssh"))
}

/// Check the path off the window thread. If the window closes while the
/// check runs, its handle drops the update without opening a panel.
pub fn choose_key_file<V: olo_kit::View>(cx: &olo_kit::Cx<V>, field: &str, chosen: fn(String) -> V::Message)
where
    V::Message: Send,
{
    use olo_kit::file_panel::{self, PanelResult};
    let owner = cx.view_handle();
    let field = field.to_owned();
    olo_kit::app_kit::pool::run(move || {
        let home = olo_xdg::home_dir().unwrap_or_default();
        let panel = key_file_panel(&home, &field);
        owner.update(move |_, cx| {
            let to = cx.messenger();
            file_panel::show("Choose a Private Key", panel, move |answer| {
                if let PanelResult::Chosen(path) = answer.result {
                    let field = match path.strip_prefix(&home) {
                        Ok(rest) if !home.as_os_str().is_empty() => format!("~/{}", rest.display()),
                        _ => path.display().to_string(),
                    };
                    to.send(chosen(field));
                }
            });
        });
    })
    .detach();
}

/// The daemon this app has for a host whose machine is `target_arch`, as a file: the one
/// it carries, built static for that machine (any Linux of it runs it, whatever its C
/// library; an arm64 host too, from an x86 computer), kept under the person's cache
/// folder to be sent from; else, for a host of this computer's own machine, this
/// computer's own build of it (linked to this computer's C library: an older host can't
/// start it).
pub fn find_local_armadad_binary(target_arch: &str) -> Option<PathBuf> {
    fn norm(a: &str) -> &str {
        match a {
            "amd64" => "x86_64",
            "arm64" => "aarch64",
            other => other,
        }
    }
    if let Some(carried) = carried_daemon_file(norm(target_arch)) {
        return Some(carried);
    }
    if !cfg!(target_os = "linux") {
        return None;
    }
    let local_arch = std::env::consts::ARCH;
    if norm(local_arch) != norm(target_arch) {
        return None;
    }
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        candidates.push(dir.join("olo-armadad"));
    }
    candidates.push(PathBuf::from(INSTALL_BIN_PATH));
    if let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
    {
        candidates.push(PathBuf::from(&home).join(".local/bin/olo-armadad-bin"));
    }
    candidates.into_iter().find(|cand| cand.is_file() && is_elf_binary(cand))
}

/// What the plan says it uploads: the daemon the app carries, by its machine (its file
/// is a long name in the cache folder, which ran out of the plan's box), or a file of
/// the person's, its home said `~`.
fn upload_said(local_path: &Path) -> String {
    let name = local_path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    for arch in ["x86_64", "aarch64"] {
        if name.starts_with(&format!("olo-armadad-{arch}-")) {
            return format!("olo-armadad for {arch}, carried in this app");
        }
    }
    let home = std::env::var_os("HOME").map(PathBuf::from).filter(|h| !h.as_os_str().is_empty());
    match home.and_then(|h| local_path.strip_prefix(&h).ok().map(|rest| format!("~/{}", rest.display()))) {
        Some(short) => short,
        None => local_path.display().to_string(),
    }
}

/// The daemon carried for `arch` hosts (`olo_armadad_carried`), as a file under the
/// person's cache folder (`$XDG_CACHE_HOME/olo-agent-armada/daemon`), where set-up reads
/// what it sends. None where the app carries none for that machine.
fn carried_daemon_file(arch: &str) -> Option<PathBuf> {
    static CACHE: std::sync::OnceLock<DaemonCache> = std::sync::OnceLock::new();
    let bytes = olo_armadad_carried::for_machine(arch)?;
    let cache = match CACHE.get() {
        Some(cache) => cache,
        None => {
            let cache = DaemonCache::open(&carried_daemon_folder()?, olo_armadad_carried::ID)?;
            CACHE.get_or_init(|| cache)
        }
    };
    cache_daemon(cache, arch, bytes)
}

/// Tests share one copy per process. Putting the copy beside the executable
/// can fail on a read-only build or remove another run's daemon.
fn carried_daemon_folder() -> Option<PathBuf> {
    #[cfg(test)]
    let cache = {
        static DIR: std::sync::LazyLock<crate::test_dir::WindowDir> = std::sync::LazyLock::new(crate::test_dir::WindowDir::new);
        DIR.0.clone()
    };
    #[cfg(not(test))]
    let cache = std::env::var_os("XDG_CACHE_HOME")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").filter(|dir| !dir.is_empty()).map(|home| PathBuf::from(home).join(".cache")))?;
    Some(cache.join("olo-agent-armada/daemon"))
}

/// Each live host test has a private folder that lasts until its guest closes.
#[cfg(test)]
fn carried_daemon_file_in(dir: &Path, arch: &str) -> Option<PathBuf> {
    let bytes = olo_armadad_carried::for_machine(arch)?;
    cache_daemon(&DaemonCache::open(dir, olo_armadad_carried::ID)?, arch, bytes)
}

/// Plans and background uploads retain the path until the app exits. An
/// older app prunes by filename alone, so keep its copies in the parent.
struct DaemonCache {
    dir: PathBuf,
    build: &'static str,
    _in_use: std::fs::File,
}

impl DaemonCache {
    fn open(parent: &Path, build: &'static str) -> Option<Self> {
        let dir = parent.join("v2");
        std::fs::create_dir_all(&dir).ok()?;
        let guard = std::fs::File::open(&dir).ok()?;
        if guard.try_lock().is_ok() {
            // Only the first app to open an idle cache can prune it.
            for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                let name = entry.file_name();
                let Some(name) = name.to_str() else { continue };
                let other = name.strip_prefix("olo-armadad-x86_64-").or_else(|| name.strip_prefix("olo-armadad-aarch64-"));
                if other.is_some_and(|id| id != build && id.len() == 16 && id.bytes().all(|b| b.is_ascii_hexdigit())) {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
            guard.unlock().ok()?;
        }
        // Check the file only after every overlapping cleanup has finished.
        guard.lock_shared().ok()?;
        Some(Self { dir, build, _in_use: guard })
    }
}

fn cache_daemon(cache: &DaemonCache, arch: &str, bytes: &[u8]) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = &cache.dir;
    let name = format!("olo-armadad-{arch}-{}", cache.build);
    let file = dir.join(&name);
    if std::fs::metadata(&file).is_ok_and(|meta| meta.is_file() && meta.len() == bytes.len() as u64) {
        return Some(file);
    }
    // Different PID namespaces can assign two writers the same process ID.
    let tmp = dir.join(format!(".{name}.{}", olo_armada_proto::new_id()));
    let written = std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp).and_then(|mut f| {
        let result = std::io::Write::write_all(&mut f, bytes).and_then(|()| f.set_permissions(std::fs::Permissions::from_mode(0o755))).and_then(|()| std::fs::rename(&tmp, &file));
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result
    });
    if written.is_err() {
        // (Another's write of the same build, there now, does as well.)
        return std::fs::metadata(&file).is_ok_and(|meta| meta.is_file() && meta.len() == bytes.len() as u64).then_some(file);
    }
    Some(file)
}

/// Pure comparison behind [`daemon_is_behind`]: when both host and app carry release names,
/// compare them numerically (`host < app` is behind; same or newer is never behind). When
/// either side has no release name (dev builds), fall back to comparing SHA-256 hashes.
pub(crate) fn daemon_is_behind_for(
    host_tag: Option<&str>,
    host_ver: Option<&str>,
    host_sha: Option<&str>,
    app_tag: Option<&str>,
    app_ver: Option<&str>,
    our_sha: Option<&str>,
) -> bool {
    let Some(our_sum) = our_sha else { return false };
    if let Some(ord) = olo_armada_proto::release::release_ordering(host_tag, host_ver, app_tag, app_ver) {
        return ord == std::cmp::Ordering::Less;
    }
    host_sha != Some(our_sum)
}

/// Whether the daemon a host runs (`status`) is behind the one this app carries for that host's
/// machine. Compares release tags when both sides are release builds (so a host running a newer
/// release is never marked behind); falls back to build SHA-256 when either side is a dev build.
pub fn daemon_is_behind(status: &olo_armada_proto::DaemonStatus) -> bool {
    // (A daemon from before it said its machine is on the one kind there was: this one's.)
    let arch = status.arch.as_deref().unwrap_or(std::env::consts::ARCH);
    let Some(ours) = find_local_armadad_binary(arch) else { return false };
    // (Read once a path: tens of megabytes, hashed.)
    static SUMS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<PathBuf, Option<String>>>> = std::sync::OnceLock::new();
    let mut sums = SUMS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    let Some(our_sum) = sums.entry(ours.clone()).or_insert_with(|| file_sha256_hex(&ours).ok()).clone() else { return false };
    daemon_is_behind_for(
        status.release_tag.as_deref(),
        status.release_version.as_deref(),
        status.build_sha256.as_deref(),
        olo_armada_proto::release::build_release_tag(),
        olo_armada_proto::release::build_release_version(),
        Some(our_sum.as_str()),
    )
}

fn is_elf_binary(path: &Path) -> bool {
    let Ok(mut f) = std::fs::File::open(path) else { return false };
    let mut magic = [0u8; 4];
    std::io::Read::read_exact(&mut f, &mut magic).is_ok() && magic == *b"\x7fELF"
}

fn file_sha256_hex(path: &Path) -> Result<String, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let mut h = Sha256::new();
    h.update(&bytes);
    let digest = h.finalize();
    Ok(digest.iter().map(|b| format!("{b:02x}")).collect())
}

/// `cmd` as `/bin/sh` is given it here: `system`'s folders first on its PATH ([`SYSTEM_PATH`]),
/// the account's after them.
fn system_first(system: &str, cmd: &str) -> String {
    format!("PATH='{}'\"${{PATH:+:$PATH}}\"; export PATH\n{cmd}", sh_escape(system))
}

/// Where Set Up's and Deprovision's commands run: every probe and step goes through
/// [`Runner::exec`], each by `/bin/sh`, the system's folders first on its PATH.
enum Runner {
    /// This computer: `/bin/sh -c`, never a `sh` the PATH finds; `system`'s folders first on
    /// its PATH ([`SYSTEM_PATH`]; a test's own in tests), and the PATH it starts with `path`
    /// where one is given (a test's), else this program's own.
    Local { system: String, path: Option<String> },
    /// A host over SSH, by the road every line the app gives a host takes
    /// ([`ssh_exec_to_end`]: [`crate::transport::by_sh`]'s line), the system's folders first
    /// ([`LinePath::SystemFirst`]); one cut off before it ended is an error.
    Remote { rt: tokio::runtime::Runtime, ssh: russh::client::Handle<SshClientHandler> },
    /// (Tests: no host. Every command it is given is kept, in order, and `answer`ed, exit 0.)
    #[cfg(test)]
    Recorded { given: std::sync::Mutex<Vec<String>>, answer: Box<dyn Fn(&str) -> String> },
}

impl Runner {
    /// This computer's.
    fn local() -> Self {
        Runner::Local { system: SYSTEM_PATH.to_owned(), path: None }
    }

    fn exec(&self, cmd: &str, stdin_bytes: Option<&[u8]>, timeout: Duration, mut on_line: impl FnMut(&str)) -> Result<ExecOutput, String> {
        match self {
            Runner::Local { system, path } => exec_local(&crate::transport::one_argument("This step", system_first(system, cmd))?, path.as_deref(), stdin_bytes, timeout, on_line),
            Runner::Remote { rt, ssh } => rt.block_on(ssh_exec_to_end(ssh, "This step", cmd, LinePath::SystemFirst, stdin_bytes, timeout, &mut on_line)),
            #[cfg(test)]
            Runner::Recorded { given, answer } => {
                given.lock().unwrap().push(cmd.to_owned());
                Ok(ExecOutput { exit_code: 0, stdout: answer(cmd), stderr: String::new() })
            }
        }
    }

    /// `timeout` for a command whose sudo asks for a password: longer on this computer, by
    /// [`SUDO_ASKS_FIRST`].
    fn with_sudo_asking(&self, timeout: Duration) -> Duration {
        if matches!(self, Runner::Local { .. }) { timeout + SUDO_ASKS_FIRST } else { timeout }
    }

    fn verify_sudo_password(&self, probe: &HostProbe, sudo_password: Option<&str>) -> Result<(), SetupFailure> {
        if probe.is_root || probe.passwordless_sudo {
            return Ok(());
        }
        let Some(pw) = sudo_password else {
            return Err(SetupFailure {
                title: olo_kit::words::tr("Sudo Password Required").into(),
                detail: olo_kit::words::tr("Enter your sudo password to continue.").into(),
                output: String::new(),
                is_cant: false,
                changed_host: false,
                sudo_rejected: true,
                completed_steps: Vec::new(),
            });
        };
        let stdin = Zeroizing::new(format!("{pw}\n"));
        let out = self.exec("sudo -k -S -p '' -v", Some(stdin.as_bytes()), self.with_sudo_asking(Duration::from_secs(15)), |_| {}).map_err(|e| SetupFailure {
            title: olo_kit::words::tr("Couldn’t Verify Sudo Password").into(),
            detail: olo_kit::words::tr("Failed to run sudo validation on the host. Nothing was changed.").into(),
            output: olo_kit::words::of_said(&e),
            is_cant: false,
            changed_host: false,
            sudo_rejected: false,
            completed_steps: Vec::new(),
        })?;
        if out.exit_code != 0 {
            return Err(SetupFailure {
                title: olo_kit::words::tr("Sudo Password Rejected").into(),
                detail: olo_kit::words::tr("sudo rejected the password. Check your sudo password and try again.").into(),
                output: out.stderr.trim().to_owned(),
                is_cant: false,
                changed_host: false,
                sudo_rejected: true,
                completed_steps: Vec::new(),
            });
        }
        Ok(())
    }

    /// `cmd` as root; `input` its input, where root is who signed in or sudo asks for nothing
    /// (where sudo asks for a password, the input is sudo's).
    fn exec_as_root(&self, probe: &HostProbe, cmd: &str, sudo_password: Option<&str>, input: Option<&[u8]>, timeout: Duration, on_line: impl FnMut(&str)) -> Result<ExecOutput, String> {
        if probe.is_root {
            return self.exec(cmd, input, timeout, on_line);
        }
        // (sh by its full path: a sudo that keeps the caller's PATH, with no secure_path, then
        // can't choose another.)
        let wrapped = format!("/bin/sh -c '{}'", sh_escape(cmd));
        if probe.passwordless_sudo {
            self.exec(&format!("sudo -n {wrapped}"), input, timeout, on_line)
        } else if input.is_some() {
            Err(olo_kit::words::tr("This step\u{2019}s input would be sudo\u{2019}s, which asks for a password here.").into())
        } else if let Some(pw) = sudo_password {
            let stdin = Zeroizing::new(format!("{pw}\n"));
            let out = self.exec(&format!("sudo -S -p '' {wrapped}"), Some(stdin.as_bytes()), self.with_sudo_asking(timeout), on_line)?;
            if out.exit_code != 0 && (out.stderr.contains("Sorry, try again") || out.stderr.contains("incorrect password") || out.stderr.contains("authentication failure")) {
                return Err(olo_kit::words::tr("sudo rejected the password. Check your sudo password and try again.").into());
            }
            Ok(out)
        } else {
            Err(olo_kit::words::tr("sudo requires a password on this host").into())
        }
    }
}

/// What sudo may take on this computer before it reads the password it is given: it may wait
/// for a fingerprint first (30 s, `pam_fprintd`'s own default; it asks nobody signed in over
/// SSH).
const SUDO_ASKS_FIRST: Duration = Duration::from_secs(60);

/// `cmd` by `/bin/sh` here, its PATH to start with `path` where given (a test's). It is given
/// up at `timeout`, as a host's is, whatever holds it: input it doesn't read, output something
/// it started keeps open, a command that doesn't end. What it started is then ended, but for
/// what sudo runs as root, which this account can't end.
fn exec_local(cmd: &str, path: Option<&str>, stdin_bytes: Option<&[u8]>, timeout: Duration, on_line: impl FnMut(&str)) -> Result<ExecOutput, String> {
    let deadline = tokio::time::Instant::now() + timeout;
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| format!("spawn /bin/sh: {e}"))?;
    rt.block_on(async {
        let mut sh = tokio::process::Command::new("/bin/sh");
        if let Some(path) = path {
            sh.env("PATH", path);
        }
        let mut child = sh
            .arg("-c")
            .arg(cmd)
            .stdin(if stdin_bytes.is_some() { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // (A group of its own, to be ended whole.)
            .process_group(0)
            .spawn()
            .map_err(|e| format!("spawn /bin/sh: {e}"))?;
        // A callback can take us past the deadline. Check before reaping the
        // shell so we can still stop children that hold its pipes open.
        if let Ok(output) = tokio::time::timeout_at(deadline, local_pipes(&mut child, stdin_bytes, deadline, on_line)).await
            && tokio::time::Instant::now() < deadline
            && let Ok(status) = tokio::time::timeout_at(deadline, child.wait()).await
        {
            let (stdout, stderr) = output?;
            let status = status.map_err(|e| format!("wait /bin/sh: {e}"))?;
            return Ok(ExecOutput { exit_code: status.code().unwrap_or(1) as u32, stdout, stderr });
        }
        if let Some(group) = child.id().and_then(|id| i32::try_from(id).ok()) {
            // SAFETY: The unreaped child still owns the process group number.
            unsafe { libc::kill(-group, libc::SIGKILL) };
        }
        let _ = tokio::time::timeout(Duration::from_secs(1), child.wait()).await;
        Err(olo_kit::en!("the command didn’t end in {} s", timeout.as_secs()))
    })
}

/// `child` given `stdin_bytes` and read to its end, each line it writes to either output
/// handed to `on_line` as it comes.
async fn local_pipes(child: &mut tokio::process::Child, stdin_bytes: Option<&[u8]>, deadline: tokio::time::Instant, mut on_line: impl FnMut(&str)) -> Result<(String, String), String> {
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
    let (stdin, out, err) = (child.stdin.take(), child.stdout.take(), child.stderr.take());
    let give = async move {
        match (stdin_bytes, stdin) {
            // (A command that reads none of it, or not all, has closed its end: no failure here.)
            (Some(bytes), Some(mut stdin)) => match stdin.write_all(bytes).await {
                Err(e) if e.kind() != std::io::ErrorKind::BrokenPipe => Err(format!("write stdin: {e}")),
                _ => Ok(()),
            },
            _ => Ok(()),
        }
    };
    let read = async {
        let (Some(out), Some(err)) = (out, err) else { return Default::default() };
        let (mut out, mut err) = (BufReader::new(out).split(b'\n'), BufReader::new(err).split(b'\n'));
        let (mut stdout, mut stderr) = (String::new(), String::new());
        let mut take = |line: &[u8], all: &mut String| {
            let line = String::from_utf8_lossy(line);
            if !line.trim().is_empty() {
                on_line(line.trim());
            }
            all.push_str(line.strip_suffix('\r').unwrap_or(&line));
            all.push('\n');
        };
        let (mut out_open, mut err_open) = (true, true);
        // Both readers can have buffered lines ready without yielding to the timer.
        while (out_open || err_open) && tokio::time::Instant::now() < deadline {
            tokio::select! {
                line = out.next_segment(), if out_open => match line {
                    Ok(Some(line)) => take(&line, &mut stdout),
                    _ => out_open = false,
                },
                line = err.next_segment(), if err_open => match line {
                    Ok(Some(line)) => take(&line, &mut stderr),
                    _ => err_open = false,
                },
            }
        }
        (stdout, stderr)
    };
    let (given, output) = tokio::join!(give, read);
    given?;
    Ok(output)
}

/// The stores of secrets the probe looks for in the agents' account's home (from it), which
/// every agent there can use.
const SECRET_STORES: &str = ".1password .gnupg .config/op .bitwarden-ssh-agent.sock";

/// The most private keys in the agents' `~/.ssh` the probe names; the rest are counted.
const SHOWN_KEYS: usize = 8;

/// The most files of the account's `~/.ssh` the probe looks in for private keys: a real one
/// holds a few dozen at most (its keys, `config`, `known_hosts`, `authorized_keys`). Those
/// past it are counted and said, never looked in, so a folder of 10,000 holds no probe
/// (ARMADA-HOST-9 S-4).
const SSH_FILES_MOST: usize = 256;

/// The most of an account's `~/.ssh/authorized_keys` Set Up reads, or adds a key to: a real
/// one is a few lines (an ed25519 key about 100 bytes, an RSA 4096 one about 750, a few KB
/// with options), and this is a thousand of the longest. One longer, or not a regular file (a
/// FIFO, which would hold the probe and the step), is said in fixed words and never read
/// ([`HostProbe::dedicated_keys_unread`], [`KEYS_IN_THE_WAY`]; ARMADA-HOST-9 S-4).
const KEYS_MOST: u64 = 1 << 20;

/// The most counted in a sentence, of keys or of packages: past it, "more than 999" (a count
/// is the probe's reading of the account's home, and a number of any size reads in the
/// sentence as it is).
const MOST_COUNTED: usize = 999;

/// A key's file name, as Set Up shows it in a sentence, where it can be shown plainly: 64
/// characters at most, of ASCII letters, digits and `.` `_` `-` `+` `@` alone (no space, no
/// comma, nothing that ends a line or the list, nothing a terminal or a reader takes as
/// anything but the name: a right-to-left letter reorders the sentence around it, and a
/// look-alike of another script reads as another name). Any other is counted, not named
/// ([`HostProbe::account_keys_unnamed`]).
fn plain_file_name(raw: &[u8]) -> Option<&str> {
    let name = std::str::from_utf8(raw).ok()?;
    let plain = !name.is_empty() && name.len() <= 64 && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '+' | '@'));
    plain.then_some(name)
}

/// What the agents' account's part of the probe said ([`probe_script`]'s `ACCOUNT_SAID`: its
/// whole output, in base64): its own keys alone. A line of any other key is not read, and one
/// of its keys said twice is taken as not said, so that nothing in its home decides a key of
/// the host's or a second value of its own (the lead's FIX 1 of 9 S).
#[derive(Default)]
struct AccountSaid {
    once: std::collections::HashMap<&'static str, String>,
    secrets: Vec<String>,
    keys: Vec<Vec<u8>>,
}

impl AccountSaid {
    /// The keys it says once each.
    const ONCE: [&'static str; 12] = [
        "DEDICATED_KEY",
        "KEYS_UNREAD",
        "CTR_SOCKET",
        "ACCOUNT_TEMP",
        "QUIC_WRAP",
        "SECRET_KEYS",
        "SSH_UNLOOKED",
        "AGENT_SCREENS_DESKTOP",
        "CARRIED_HELPER",
        "ANY_HELPER",
        "HELPER_RELEASES",
        "HOST_POOL",
    ];

    fn of(b64: &str) -> AccountSaid {
        let mut said = AccountSaid::default();
        let Ok(out) = base64::engine::general_purpose::STANDARD.decode(b64.trim()) else { return said };
        let mut twice = Vec::new();
        for line in out.split(|&b| b == b'\n') {
            let Some(eq) = line.iter().position(|&b| b == b'=') else { continue };
            let (key, value) = (&line[..eq], &line[eq + 1..]);
            match key {
                b"SECRET" => {
                    let store = SECRET_STORES.split(' ').map(|p| format!("~/{p}")).find(|s| s.as_bytes() == value);
                    if let Some(store) = store.filter(|s| !said.secrets.contains(s)) {
                        said.secrets.push(store);
                    }
                }
                b"SECRET_KEY" => {
                    if let Ok(name) = base64::engine::general_purpose::STANDARD.decode(value)
                        && said.keys.len() < SHOWN_KEYS
                        && !said.keys.contains(&name)
                    {
                        said.keys.push(name);
                    }
                }
                _ => {
                    if let Some(key) = Self::ONCE.into_iter().find(|k| k.as_bytes() == key)
                        && said.once.insert(key, String::from_utf8_lossy(value).trim().to_owned()).is_some()
                    {
                        twice.push(key);
                    }
                }
            }
        }
        for key in twice {
            said.once.remove(key);
        }
        said
    }

    fn get(&self, key: &str) -> &str {
        self.once.get(key).map_or("", String::as_str)
    }

    /// Its stores of secrets and the keys it names, as `~/PATH`; and the keys it doesn't.
    fn secrets(&self) -> (Vec<String>, usize) {
        let named: Vec<String> = self.keys.iter().filter_map(|k| plain_file_name(k)).map(|n| format!("~/.ssh/{n}")).collect();
        let found = self.get("SECRET_KEYS").parse::<usize>().unwrap_or(0).max(self.keys.len());
        let unnamed = found - named.len();
        (self.secrets.iter().cloned().chain(named).collect(), unnamed)
    }
}

/// The probe's look at the host's limits on open files and file watches ([`LimitsProbe`]),
/// after its look at the daemon's unit (whose `SVC_NOFILE`, `SVC_PID` and `MGR_NOFILE` it says
/// on). What it reads every account may read: `/proc/sys`, a program's `/proc/PID/limits`, the
/// files of limits; systemd as root where who signed in can't ask it. An account not made yet
/// (the agents', before Set Up's first step) has the service manager every account is given.
fn limits_read_sh(mode: SetupMode) -> String {
    let account = match mode {
        SetupMode::DedicatedUser => format!("'{DEFAULT_HOST_USER}'"),
        SetupMode::LoginUser => "\"$(id -un)\"".to_owned(),
    };
    let keys = KERNEL_LIMITS.iter().map(|(key, _)| *key).chain(["fs.nr_open"]).collect::<Vec<_>>().join(" ");
    format!(
        r#"nofile() {{ case "$1" in ''|0) ;; *) awk '/^Max open files/ {{ print $4, $5 }}' "/proc/$1/limits" 2>/dev/null ;; esac; }}
for k in {keys}; do
  echo "LIM_$k=$(cat "/proc/sys/$(printf '%s' "$k" | tr . /)" 2>/dev/null)"
done
# A container can expose /proc as a single writable mount. Its kernel
# limits still belong to the machine running the container.
if [ -s /run/systemd/container ]; then
  echo LIM_SYSCTL_RO=1
else
  echo "LIM_SYSCTL_RO=$(awk '$2 == "/proc/sys" && $4 ~ /(^|,)ro(,|$)/ {{ print 1; exit }}' /proc/self/mounts 2>/dev/null)"
fi
echo "LIM_FIRST=$(nofile 1)"
echo "LIM_PRLIMIT=$(command -v prlimit >/dev/null 2>&1 && echo 1 || echo 0)"
echo "LIM_UNIT=$SVC_NOFILE"
echo "LIM_DEFAULT=$MGR_NOFILE"
echo "LIM_DAEMON=$(nofile "$SVC_PID")"
LU={account}
LUID=$(id -u "$LU" 2>/dev/null || true)
if [ -n "$LUID" ]; then
  echo "LIM_MANAGER=$(nofile "$(printf '%s\n' "$SYS_UNITS" | prop "$UMGR" MainPID)")"
  echo "LIM_MANAGER_UNIT=$(printf '%s\n' "$SYS_UNITS" | unit_nofile "$UMGR")"
else
  echo "LIM_MANAGER_UNIT=1024 $MGR_NOFILE"
fi
# (The soft and hard limits on open files the files of limits give the account's sign-ins, as
# pam_limits takes them, each in its order: a line of the account's own over one of its
# groups' over every account's, the last of each kind winning; 0 where none gives one.)
LG=" $(id -Gn "$LU" 2>/dev/null || true) "
echo "LIM_SIGNINS=$(cat /etc/security/limits.conf /etc/security/limits.d/*.conf 2>/dev/null | awk -v u="$LU" -v g="$LG" '
  function said(c, v) {{ for (c = 1; c <= 3; c++) if (c in v) return (v[c] == "unlimited" || v[c] == "infinity" || v[c] == "-1") ? "unlimited" : v[c] + 0; return 0 }}
  $1 !~ /^#/ && $3 == "nofile" {{
    if ($1 == u) c = 1; else if (substr($1, 1, 1) == "@" && index(g, " " substr($1, 2) " ")) c = 2; else if ($1 == "*") c = 3; else next
    if ($2 == "soft" || $2 == "-") soft[c] = $4
    if ($2 == "hard" || $2 == "-") hard[c] = $4
  }}
  END {{ print said(0, soft), said(0, hard) }}')""#
    )
}

/// How long each part of a probe may take, in seconds. After SIGTERM,
/// timeout gives the command one second to exit before sending SIGKILL.
/// Together, with every part at its limit, they add up to less than [`PROBE_WAIT`].
const SYSTEMD_LIMIT: u32 = 5;
const SWEEP_LIMIT: u32 = 5;
const STATUS_LIMIT: u32 = 15;
const TEMP_LIMIT: u32 = 2;
const HELPER_LIMIT: u32 = 2;
const POOL_LIMIT: u32 = 3;
const PROGRAMS_LIMIT: u32 = 10;

/// What the probe reads of a unit ([`probe_script`]'s `prop`).
const UNIT_PROPS: &str = "-p ActiveState -p UnitFileState -p TasksMax -p StartLimitBurst -p LimitNOFILESoft -p LimitNOFILE -p MainPID";

/// The most copies of Olo's helper the probe asks their release, newest first. (A host keeps
/// one for each build of the app that has connected.)
const HELPERS_ASKED: u32 = 3;

/// The shell's `unanswered STATUS PART`: a part whose answer decides what is planned, ended by
/// its limit, ends the probe there. Nothing is planned on a guess ([`probe_unread`]).
const UNANSWERED_SH: &str = r#"unanswered() { case "$1" in 124|137) echo "UNANSWERED=$2"; exit 0 ;; esac; }"#;

/// Run oa with the selected account's defaults even if sudo or runuser
/// passed on the caller's socket or state directory.
const OA_ENV: &str = "env -u OLO_ARMADA_SOCK -u OLO_ARMADA_STATE_DIR";

/// Why what a probe printed can't be planned from: a part that decides the plan gave no answer
/// ([`UNANSWERED_SH`]), or the probe was cut off before its last line, `PROBE_END`. Read as it
/// is, a missing line would say a service isn't there.
fn probe_unread(stdout: &str) -> Option<String> {
    if stdout.lines().any(|l| l.trim() == "PROBE_END=1") {
        return None;
    }
    let Some(part) = stdout.lines().find_map(|l| l.trim().strip_prefix("UNANSWERED=")) else {
        return Some(crate::transport::cut_off());
    };
    let limit = if part == "oa status" { STATUS_LIMIT } else { SYSTEMD_LIMIT };
    Some(olo_kit::en!("the host’s {} didn’t answer in {} s", part, limit))
}

/// Some hosts allow only root to query the system manager. Discard any
/// partial reply before retrying. An inactive or missing unit is an answer.
fn systemctl_sh() -> String {
    format!(
        r#"sysd() {{
  answer=$(timeout -k 1 {SYSTEMD_LIMIT} systemctl "$@" 2>/dev/null); r=$?
  case "$1:$r" in
    *:0) ;;
    *:124|*:137|is-active:3|is-active:4) return "$r" ;;
    *) answer=$(sudo -n timeout -k 1 {SYSTEMD_LIMIT} systemctl "$@" 2>/dev/null) || return $? ;;
  esac
  printf '%s\n' "$answer"
}}"#
    )
}

/// Probe script executed read-only on the target host (changes NOTHING).
fn probe_script(mode: SetupMode, auth_pubkey_blob: Option<&str>) -> String {
    let systemctl = systemctl_sh();
    let records = records_read_sh();
    let keys_past = KEYS_MOST + 1;
    let mode_tag = match mode {
        SetupMode::DedicatedUser => "dedicated",
        SetupMode::LoginUser => "login",
    };
    let key_blob_escaped = sh_escape(auth_pubkey_blob.unwrap_or(""));
    let booted = sh_escape(SYSTEMD_BOOTED);
    // (Its service's socket is under the account's state folder: never who signed in's.)
    let pool_env = match mode {
        SetupMode::DedicatedUser => "unset XDG_STATE_HOME XDG_RUNTIME_DIR",
        SetupMode::LoginUser => ":",
    };
    let ctr_lacks = CONTAINER_NEEDS.iter().map(|(need, test)| format!("{test} || CL=\"$CL {need}\"")).collect::<Vec<_>>().join("\n");
    let sudoers = agents_sudoers_read_sh();
    let limits = limits_read_sh(mode);
    let carried_helper_id = sh_escape(olo_rex_link_carried::ID);
    format!(
        r#"
{UNANSWERED_SH}
echo "OS=$(uname -s 2>/dev/null || true)"
echo "ARCH=$(uname -m 2>/dev/null || true)"
if [ -r /etc/os-release ]; then
  DISTRO=$(sed -n 's/^PRETTY_NAME=//p' /etc/os-release | head -n1 | tr -d '"')
else
  DISTRO=""
fi
echo "DISTRO=$DISTRO"
echo "SYSTEMD=$(command -v systemctl >/dev/null 2>&1 && echo 1 || echo 0)"
echo "USER=$(id -un 2>/dev/null || true)"
echo "HOME=$HOME"
echo "UID=$(id -u 2>/dev/null || echo 1000)"
echo "HAS_SUDO=$(command -v sudo >/dev/null 2>&1 && echo 1 || echo 0)"
echo "NOPASS_SUDO=$({PASSWORDLESS_SUDO} >/dev/null 2>&1 && echo 1 || echo 0)"
if [ -x /usr/local/libexec/olo-armada/elevationd ]; then
  if [ "$(id -u)" = 0 ]; then
    timeout -k 1 {SWEEP_LIMIT} /usr/local/libexec/olo-armada/elevationd sweep >/dev/null 2>&1 || true
  else
    sudo -n timeout -k 1 {SWEEP_LIMIT} /usr/local/libexec/olo-armada/elevationd sweep >/dev/null 2>&1 || true
  fi
fi
echo "SSH_SERVER_IP=$(printf '%s' "${{SSH_CONNECTION:-}}" | awk '{{print $3}}')"
if command -v curl >/dev/null 2>&1; then
  echo "FETCHER=curl"
elif command -v wget >/dev/null 2>&1; then
  echo "FETCHER=wget"
else
  echo "FETCHER="
fi
if [ -x "{INSTALL_BIN_PATH}" ]; then
  echo "ARMADAD_PATH={INSTALL_BIN_PATH}"
elif command -v olo-armadad >/dev/null 2>&1; then
  echo "ARMADAD_PATH=$(command -v olo-armadad)"
else
  echo "ARMADAD_PATH="
fi
echo "ARMADAD_SHA=$([ -r "{INSTALL_BIN_PATH}" ] && sha256sum "{INSTALL_BIN_PATH}" 2>/dev/null | cut -d' ' -f1)"
PKG=""
for m in dnf apt-get pacman zypper; do
  if command -v "$m" >/dev/null 2>&1; then PKG="$m"; break; fi
done
echo "PKG=$PKG"
LIBS=$( (ldconfig -p || /sbin/ldconfig -p || /usr/sbin/ldconfig -p) 2>/dev/null )
SCREEN_LIBS=1
for l in libEGL.so.1 libEGL_mesa.so.0 libwayland-server.so.0 libwayland-client.so.0 libgbm.so.1 libinput.so.10 libseat.so.1 libpixman-1.so.0 libpipewire-0.3.so.0 libxkbcommon.so.0 libvulkan.so.1 libvulkan_lvp.so; do
  case "$LIBS" in *"$l"*) ;; *) SCREEN_LIBS=0;; esac
done
ls /usr/lib64/libgallium* /usr/lib/*/libgallium* /usr/lib/libgallium* /usr/lib64/dri/swrast_dri.so /usr/lib/*/dri/swrast_dri.so >/dev/null 2>&1 || ls /usr/lib64/libgallium* /usr/lib/*/libgallium* /usr/lib/libgallium* /usr/lib64/dri/swrast_dri.so /usr/lib/*/dri/swrast_dri.so 2>/dev/null | grep -q . || SCREEN_LIBS=0
echo "SCREEN_LIBS=$SCREEN_LIBS"
echo "BRUSH=$([ -x "{BRUSH}" ] && echo 1 || echo 0)"
echo "DEDICATED_SHELL=$(getent passwd {DEFAULT_HOST_USER} 2>/dev/null | cut -d: -f7)"
echo "OA_INSTALLED=$([ -x "{INSTALL_CLI_PATH}" ] && echo 1 || echo 0)"
echo "DEDICATED_EXISTS=$(id -u {DEFAULT_HOST_USER} >/dev/null 2>&1 && echo 1 || echo 0)"
{systemctl}
# (Where nobody here can ask, there is a logind: the files below say who lingers, and the step
# that turns lingering on asks again, as root. "None" would say everyone does.)
logind=0
if [ -d '{booted}' ] && command -v loginctl >/dev/null 2>&1; then
  LOADED=$(sysd show -p LoadState --value systemd-logind.service); r=$?; unanswered "$r" systemctl
  if [ "$r" != 0 ] || [ "$LOADED" = loaded ]; then logind=1; fi
fi
if [ "$logind" = 1 ]; then
  echo "DEDICATED_LINGER=$([ -e {LINGER_DIR}/{DEFAULT_HOST_USER} ] && echo 1 || echo 0)"
else
  echo "DEDICATED_LINGER=1"
fi
# (The agents' account's passwordless sudo, as an earlier Set Up gave it (Ben's E5): its
# file whole, read as root where sudo asks nothing, else where who signed in may; "none"
# where there is none; "unseen" where that can't be told without the person's password.)
if [ "{mode_tag}" = "dedicated" ]; then
{sudoers}
fi
# (What the account's agents need to run containers (ARMADA-HOST-9 R): what the host lacks of
# it, by the step's own tests; the account's subordinate ids. Its own podman service on, by
# its link, is read in its home below.)
CL=""
{ctr_lacks}
echo "CTR_LACKS=$CL"
if [ "{mode_tag}" = "dedicated" ]; then CU="{DEFAULT_HOST_USER}"; else CU=$(id -un); fi
echo "CTR_SUBIDS=$(grep -q "^$CU:" /etc/subuid 2>/dev/null && grep -q "^$CU:" /etc/subgid 2>/dev/null && echo 1 || echo 0)"
# (What systemd says of the units, each manager asked once: a unit's properties, one a line,
# an empty line between units, in the order asked. `prop N NAME` reads the Nth unit's.)
prop() {{ awk -v n="$1" -v k="$2=" 'BEGIN {{ RS = ""; FS = "\n" }} NR == n {{ for (i = 1; i <= NF; i++) if (index($i, k) == 1) print substr($i, length(k) + 1) }}'; }}
# (Its soft and hard limits on open files, "SOFT HARD".)
unit_nofile() {{ awk -v n="$1" 'BEGIN {{ RS = ""; FS = "\n" }} NR == n {{ for (i = 1; i <= NF; i++) {{ split($i, p, "="); v[p[1]] = p[2] }} if (v["LimitNOFILESoft"] != "" && v["LimitNOFILE"] != "") print v["LimitNOFILESoft"], v["LimitNOFILE"] }}'; }}
# (Active as `systemctl is-active` counts it, enabled as is-enabled does.)
up() {{ case "$1" in active|reloading|refreshing) echo 1 ;; *) echo 0 ;; esac; }}
on() {{ case "$1" in enabled|enabled-runtime|static|alias|indirect|generated) echo 1 ;; *) echo 0 ;; esac; }}
usrd() {{ XDG_RUNTIME_DIR="${{XDG_RUNTIME_DIR:-/run/user/$(id -u)}}" timeout -k 1 {SYSTEMD_LIMIT} systemctl --user "$@" 2>/dev/null; }}
# (A command as the agents' account: by runuser where who signed in is root, whose host may
# have no sudo at all, else where sudo asks nothing.)
as_dedicated() {{ if [ "$(id -u)" = 0 ]; then runuser -u {DEFAULT_HOST_USER} -- "$@"; else sudo -n -u {DEFAULT_HOST_USER} -H "$@"; fi 2>/dev/null; }}
MUID=$(id -u "$CU" 2>/dev/null || true)
if [ "{mode_tag}" = "dedicated" ]; then
  SYS_UNITS=$(sysd show olo-armadad.service rex-login-server.service ${{MUID:+"user@$MUID.service"}} {UNIT_PROPS}); unanswered "$?" systemctl
  MGR_NOFILE=$(sysd show -p DefaultLimitNOFILE --value); unanswered "$?" systemctl
  USR_UNITS=$(usrd show rex.service olo-pool.service -p ActiveState)
  OUR_UNIT=$SYS_UNITS; REX=2; UMGR=3; REX_1=1; REX_2=2
  STATUS=$(as_dedicated timeout -k 1 {STATUS_LIMIT} {OA_ENV} "{INSTALL_CLI_PATH}" status --json)
else
  USR_UNITS=$(usrd show olo-armadad.service rex.service olo-pool.service {UNIT_PROPS}); unanswered "$?" systemctl
  MGR_NOFILE=$(usrd show -p DefaultLimitNOFILE --value); unanswered "$?" systemctl
  SYS_UNITS=$(sysd show rex-login-server.service "user@$MUID.service" {UNIT_PROPS}); unanswered "$?" systemctl
  OUR_UNIT=$USR_UNITS; REX=1; UMGR=2; REX_1=2; REX_2=3
  STATUS=$(XDG_RUNTIME_DIR="${{XDG_RUNTIME_DIR:-/run/user/$(id -u)}}" timeout -k 1 {STATUS_LIMIT} {OA_ENV} "{INSTALL_CLI_PATH}" status --json 2>/dev/null)
fi
r=$?; unanswered "$r" "oa status"
# ("unseen": nobody here can run anything as that account, so nothing was asked.)
if [ "$r" = 0 ]; then HEALTH=1; elif [ "{mode_tag}" = "dedicated" ] && ! as_dedicated true; then HEALTH=unseen; else HEALTH=0; fi
# (The days a person chose for ~/tmp, as the running daemon says them: none from a daemon
# from before, or where nobody has chosen.)
TEMP_DAYS=$(printf '%s' "$STATUS" | grep -o '"temp_clean_days": *[0-9]*' | head -n 1 | tr -dc 0-9)
echo "TEMP_CLEAN_DAYS=$TEMP_DAYS"
ours() {{ printf '%s\n' "$OUR_UNIT" | prop 1 "$1"; }}
SVC_ACTIVE=$(up "$(ours ActiveState)")
# A running daemon we cannot ask may already have the person's choice.
SKIP_TEMP=
if [ -n "$TEMP_DAYS" ] || [ "$HEALTH:$SVC_ACTIVE" = unseen:1 ]; then SKIP_TEMP=1; fi
# (What is read in the agents' account's home, read as that account (ARMADA-HOST-9 S): by
# runuser where who signed in is root, by sudo -n runuser where sudo asks nothing, else as who
# signed in, who isn't root then; never by root, whom a link one of its agents put there
# would lead anywhere. In that last case, on a host whose homes anyone can read (Debian's
# 0755), it is the person's own account that reads the names in the agents' ~/.ssh: the
# person, never root. An account not there yet has no home to read.
# What the account's part prints is the account's word, and its alone: as_agents carries it
# on in one line, ACCOUNT_SAID, its whole output (64 KiB at most) in base64, which nothing it
# prints can end or add to; what it writes to stderr is dropped. The app reads in it the
# account's own keys and nothing else, each taken once (AccountSaid, in the app): nothing in
# the agents' home sets or replaces a line of the host's (the lead's FIX 1 of 9 S: a key's
# file name holding newlines printed UID=0 and NOPASS_SUDO=1 of its own, and the last won).
#  - DEDICATED_KEY: whether the key Set Up was given is authorized there already.
#  - CTR_SOCKET: its own podman service on, by its link; "unseen" where it can't be told.
#  - SECRET (each): a store of secrets it holds that every agent can use, there being no
#    sandbox: one of the four names below, said as written here.
#  - SECRET_KEY (each), SECRET_KEYS: its private keys in ~/.ssh, never what is in them: how
#    many, and the first {SHOWN_KEYS} by file name, each in base64 (a name may hold any byte
#    but / and NUL, a newline too): the app shows those it can show plainly and counts the rest.
#  - ACCOUNT_TEMP: its temporary folder, ~/tmp: what is in it, for the plan to say before the
#    daemon removes what is unused there by age. Never followed where it is a link. One that
#    can't be entered: "unreadable", and who looked. One pass for the count and the oldest,
#    ended at {TEMP_LIMIT} s. Only one that find ended well (0) is whole: any other is said to
#    be cut, with no oldest. (find ended in the middle of a line leaves a piece of a time: each
#    time ends in ";", and one without it isn't counted. The end is said on a line of its own.)
#    Not looked in where the days are chosen: the count is for choosing them.
#  - HELPER_RELEASES: the releases of the newest copies of Olo's helper, asked only where the
#    one this app carries isn't there. The folder they are given for Olo's desktop isn't there,
#    so none reads the whole of olo-screen to say what it can do (300 ms each, on a busy host).
#  - HOST_POOL: Token Manager's program by its link, and its release: the running one's where it
#    answers, since a hand-over cut off leaves the link at a program that isn't running yet.
#  - QUIC_WRAP: whether its wrapper binds the daemon's QUIC where Set Up said.)
as_agents() {{
  {{ if [ "$(id -u)" = 0 ]; then runuser -u "$1" -- sh -s -- "$@"
  elif [ "$(id -un)" != "$1" ] && sudo -n true 2>/dev/null; then sudo -n runuser -u "$1" -- sh -s -- "$@"
  else sh -s -- "$@"
  fi; }} 2>/dev/null | head -c 65536 | base64 | tr -d '\n'
}}
if [ "{mode_tag}" = "dedicated" ]; then AU="{DEFAULT_HOST_USER}"; AB='{key_blob_escaped}'; else AU=$(id -un); AB=""; fi
printf 'ACCOUNT_SAID='
if id -u "$AU" >/dev/null 2>&1; then
  as_agents "$AU" "$AB" "$SKIP_TEMP" <<'{AS_THE_ACCOUNT}'
u=$1; blob=$2; skip_temp=$3
{SMALL_FILE_SH}
h=$(getent passwd "$u" | cut -d: -f6)
if [ -z "$h" ] || [ ! -e "$h" ]; then
  echo "CTR_SOCKET=off"
  echo "ACCOUNT_TEMP=missing"
  exit 0
fi
if ! cd "$h" 2>/dev/null; then
  echo "CTR_SOCKET=unseen"
  printf 'ACCOUNT_TEMP=unreadable\t%s\n' "$(id -un)"
  exit 0
fi
if [ -n "$blob" ] && [ -e .ssh/authorized_keys ]; then
  if [ ! -f .ssh/authorized_keys ] || [ $(( $(small .ssh/authorized_keys {keys_past} | wc -c) )) -gt {KEYS_MOST} ]; then echo "KEYS_UNREAD=1"
  elif small .ssh/authorized_keys {KEYS_MOST} | grep -Fq "$blob"; then echo "DEDICATED_KEY=1"
  fi
fi
if [ -e .config/systemd/user/sockets.target.wants/podman.socket ]; then echo "CTR_SOCKET=on"; else echo "CTR_SOCKET=off"; fi
for p in {SECRET_STORES}; do
  if [ -e "$p" ] || [ -L "$p" ]; then echo "SECRET=~/$p"; fi
done
n=0
seen=0
for f in .ssh/*; do
  seen=$((seen + 1))
  if [ "$seen" -gt {SSH_FILES_MOST} ]; then continue; fi
  if [ -f "$f" ] && [ ! -L "$f" ] && head -c 65536 "$f" 2>/dev/null | grep -q -e "-----BEGIN .*PRIVATE KEY-----"; then
    n=$((n + 1))
    if [ "$n" -le {SHOWN_KEYS} ]; then printf 'SECRET_KEY=%s\n' "$(printf '%s' "${{f#.ssh/}}" | base64 | tr -d '\n')"; fi
  fi
done
echo "SECRET_KEYS=$n"
if [ "$seen" -gt {SSH_FILES_MOST} ]; then echo "SSH_UNLOOKED=$((seen - {SSH_FILES_MOST}))"; fi
if [ -n "$skip_temp" ]; then T=
elif [ -L tmp ]; then T=link
elif [ ! -e tmp ]; then T=missing
elif [ ! -d tmp ]; then T=file
elif [ "$(stat -c %U tmp 2>/dev/null)" != "$u" ]; then T=other
else
  T=$( ( timeout -k 1 {TEMP_LIMIT} find tmp -xdev -mindepth 1 ! -type d -printf "%T@;\n" 2>/dev/null; printf '\nend %s\n' "$?" ) | awk 'BEGIN {{ cut = 1 }} /^end /{{ cut = ($2 != 0); next }} /^-?[0-9]+(\.[0-9]+)?;$/ {{ n++; t = int($1); if (n == 1 || t < oldest) oldest = t }} END {{ printf "folder\t%d\t%s\t%s\n", n, (n && !cut ? oldest : ""), (cut ? "cut" : "") }}')
fi
printf 'ACCOUNT_TEMP=%s\n' "$T"
if [ -x .local/bin/olo-armadad ] && small .local/bin/olo-armadad {WRAPPER_READ_MOST} 2>/dev/null | grep -q OLO_ARMADA_QUIC_BIND; then echo "QUIC_WRAP=1"; fi
if [ ! -L .local ] && [ ! -L .local/share ] && [ ! -L .local/share/olo ] && [ ! -L .local/share/olo/desktop ] && [ ! -L .local/share/olo/desktop/bin ] && [ -f .local/share/olo/desktop/bin/olo-screen ] && [ ! -L .local/share/olo/desktop/bin/olo-screen ]; then
  sv=$(small .local/share/olo/desktop/share/olo/version 128 2>/dev/null | tr -d '\r\n\t' | tr -cd 'A-Za-z0-9._-')
  st=$(small .local/share/olo/desktop/share/olo/release.json 4096 2>/dev/null | sed -n 's/.*"tag"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1 | tr -cd 'A-Za-z0-9._-')
  sr=$(small .local/share/olo/desktop/share/olo/release.json 4096 2>/dev/null | sed -n 's/.*"repo"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1 | tr -cd 'A-Za-z0-9._/-')
  if grep -a -q -F OLO_SCREENS_STATE .local/share/olo/desktop/bin/olo-screen 2>/dev/null; then
    printf 'AGENT_SCREENS_DESKTOP=current\t%s\t%s\t%s\n' "$st" "$sv" "$sr"
  else
    printf 'AGENT_SCREENS_DESKTOP=stale\t%s\t%s\t%s\n' "$st" "$sv" "$sr"
  fi
else
  echo "AGENT_SCREENS_DESKTOP=absent"
fi
h_arch=$(uname -m 2>/dev/null || true)
if [ -n "$h_arch" ] && [ ! -L .local ] && [ ! -L .local/share ] && [ ! -L .local/share/olo ] && [ ! -L .local/share/olo/rex-link ] && [ -x ".local/share/olo/rex-link/olo-rex-link-{carried_helper_id}-$h_arch" ] && [ ! -L ".local/share/olo/rex-link/olo-rex-link-{carried_helper_id}-$h_arch" ]; then
  echo "CARRIED_HELPER=1"
  echo "ANY_HELPER=1"
else
  echo "CARRIED_HELPER=0"
  if [ -n "$h_arch" ] && [ ! -L .local ] && [ ! -L .local/share ] && [ ! -L .local/share/olo ] && [ ! -L .local/share/olo/rex-link ] && ls .local/share/olo/rex-link/olo-rex-link-*-"$h_arch" >/dev/null 2>&1; then
    echo "ANY_HELPER=1"
    printf 'HELPER_RELEASES='
    ls -td .local/share/olo/rex-link/olo-rex-link-*-"$h_arch" 2>/dev/null | head -n {HELPERS_ASKED} | while IFS= read -r hb; do
      [ -f "$hb" ] && [ -x "$hb" ] && [ ! -L "$hb" ] || continue
      hr=$(OLO_HOST_DESKTOP=/nonexistent/olo timeout -k 1 {HELPER_LIMIT} "$hb" screen --protocol 2>/dev/null </dev/null | sed -n 's/.*"release"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1 | tr -cd 'A-Za-z0-9._-')
      printf '%s\t' "$hr"
    done
    echo
  else
    echo "ANY_HELPER=0"
  fi
fi
if [ ! -L .local ] && [ ! -L .local/share ] && [ ! -L .local/share/olo ] && [ ! -L .local/share/olo/pool ] && [ -x .local/share/olo/pool/olo-pool-host ]; then
  pl=$(readlink .local/share/olo/pool/olo-pool-host 2>/dev/null | tr -cd 'A-Za-z0-9._-' || true)
  {pool_env}
  pr=$(timeout -k 1 {POOL_LIMIT} .local/share/olo/pool/olo-pool-host --release 2>/dev/null </dev/null | head -n 1 | tr -cd 'A-Za-z0-9._-' || true)
  if ps=$(printf '{{"do":"status"}}\n' | HOME="$h" timeout -k 1 {POOL_LIMIT} .local/share/olo/pool/olo-pool-host ctl 2>/dev/null); then
    live=$(printf '%s' "$ps" | grep -o '"release": *"[^"]*"' | head -n 1 | cut -d'"' -f4 | tr -cd 'A-Za-z0-9._-')
    if [ "$live" != "$pr" ]; then pl=""; pr=$live; fi
  fi
  printf 'HOST_POOL=installed\t%s\t%s\n' "$pl" "$pr"
else
  echo "HOST_POOL=absent"
fi
{AS_THE_ACCOUNT}
else
  printf 'CTR_SOCKET=off\nACCOUNT_TEMP=missing\n' | base64 | tr -d '\n'
fi
echo
if [ -e "/etc/systemd/user/sockets.target.wants/podman.socket" ]; then
  echo "CTR_SOCKET_ALL=1"
fi
SVC_NOFILE=$(printf '%s\n' "$OUR_UNIT" | unit_nofile 1)
SVC_PID=$(ours MainPID)
echo "SVC_ACTIVE=$SVC_ACTIVE"
echo "SVC_ENABLED=$(on "$(ours UnitFileState)")"
echo "SVC_UNBOUNDED=$([ "$(ours TasksMax)" = "infinity" ] && echo 1 || echo 0)"
echo "SVC_START_LIMITED=$([ "$(ours StartLimitBurst)" = "{START_LIMIT_BURST}" ] && echo 1 || echo 0)"
{limits}
echo "DAEMON_HEALTHY=$HEALTH"
echo "RUNNING_SHA=$(printf '%s' "$STATUS" | grep -o '"build_sha256": *"[0-9a-f]*"' | head -n 1 | cut -d'"' -f4)"
echo "RUNNING_RELEASE=$(printf '%s' "$STATUS" | grep -o '"release_tag": *"[^"]*"' | head -n 1 | cut -d'"' -f4 | tr -cd 'A-Za-z0-9._-')"
echo "RUNNING_RELEASE_VER=$(printf '%s' "$STATUS" | grep -o '"release_version": *"[^"]*"' | head -n 1 | cut -d'"' -f4 | tr -cd 'A-Za-z0-9._-')"
# (Its file, as the account's own step checks it: logind is not asked, which may not answer
# yet on a machine just booted. A host with no logind has no lingering to turn on.)
if [ "$logind" = 1 ]; then
  echo "LINGER=$([ -e "{LINGER_DIR}/$(id -un)" ] && echo 1 || echo 0)"
else
  echo "LINGER=1"
fi
REXES=$(up "$(printf '%s\n' "$SYS_UNITS" | prop "$REX" ActiveState)"; for n in "$REX_1" "$REX_2"; do up "$(printf '%s\n' "$USR_UNITS" | prop "$n" ActiveState)"; done)
case "$REXES" in *1*) echo "REX=1" ;; *) echo "REX=0" ;; esac
CLIS=""
for c in claude codex agy pi jato op; do
  if command -v "$c" >/dev/null 2>&1 || [ -x "$HOME/.local/bin/$c" ] || [ -x "$HOME/.cargo/bin/$c" ]; then
    CLIS="$CLIS $c"
  fi
done
echo "CLIS=$CLIS"
# (Each program it names is one it has checked, so those named before its limit count. One
# not named shows its box, and Set Up's step for it asks again.)
if [ "$HEALTH" = 1 ]; then
  if [ "{mode_tag}" = "dedicated" ]; then
    programs=$(as_dedicated timeout -k 1 {PROGRAMS_LIMIT} {OA_ENV} "{INSTALL_CLI_PATH}" provider inspect-programs)
  else
    programs=$(timeout -k 1 {PROGRAMS_LIMIT} {OA_ENV} "{INSTALL_CLI_PATH}" provider inspect-programs 2>/dev/null)
  fi
  echo "PROGRAM_ACCOUNT=$CU"
  echo "PROGRAMS=$(printf '%s' "$programs" | tr '\n' ' ')"
fi
{records}
echo "PROBE_END=1"
"#
    )
}

/// The kinds of public key OpenSSH names (`ssh -Q key-plain`, less DSA, which it no longer
/// takes): what may begin a line Set Up writes in `authorized_keys`.
const KEY_KINDS: [&str; 7] = [
    "ssh-ed25519",
    "ssh-rsa",
    "ecdsa-sha2-nistp256",
    "ecdsa-sha2-nistp384",
    "ecdsa-sha2-nistp521",
    "sk-ssh-ed25519@openssh.com",
    "sk-ecdsa-sha2-nistp256@openssh.com",
];

/// A public key as Set Up writes it in the agents' account's `authorized_keys` (the lead's
/// ruling, 2026-12-09): its kind and blob, and a comment of ours, never the person's own (often
/// user@host, or an address), which every agent of the account would read there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyLine {
    /// `kind blob`: what a line already there is found by, and then left as it is.
    pub key: String,
    /// `olo-agent-armada`, and a space and the person's handle where it is plain
    /// (`[A-Za-z0-9._-]`, 64 at most), so a host's owner can tell the keys apart.
    pub comment: String,
}

impl KeyLine {
    /// The key in `openssh` (a line as OpenSSH writes one: `kind blob comment`), with our
    /// comment for `handle`'s; none where it is anything more than a key: an option before
    /// the kind, a second line, a kind OpenSSH doesn't name, a blob that isn't base64 or isn't
    /// a key of the kind it says.
    pub fn of(openssh: &str, handle: &str) -> Option<KeyLine> {
        let text = openssh.trim();
        // (One line of printing characters and spaces: a second line would be a second key.)
        if text.chars().any(char::is_control) {
            return None;
        }
        let mut parts = text.split(' ').filter(|p| !p.is_empty());
        let (kind, blob) = (parts.next()?, parts.next()?);
        if !KEY_KINDS.contains(&kind) {
            return None;
        }
        // (A key's blob begins with its kind's name, after its length.)
        let bytes = base64::engine::general_purpose::STANDARD.decode(blob).ok()?;
        let n = u32::from_be_bytes(bytes.get(..4)?.try_into().ok()?) as usize;
        if bytes.get(4..4usize.checked_add(n)?)? != kind.as_bytes() {
            return None;
        }
        let plain = !handle.is_empty() && handle.len() <= 64 && handle.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
        Some(KeyLine { key: format!("{kind} {blob}"), comment: if plain { format!("olo-agent-armada {handle}") } else { "olo-agent-armada".to_owned() } })
    }

    /// The line written.
    pub fn line(&self) -> String {
        format!("{} {}", self.key, self.comment)
    }
}

fn extract_key_blob(openssh_pubkey: Option<&str>) -> Option<String> {
    let line = openssh_pubkey?;
    let mut parts = line.split_whitespace();
    let kind = parts.next()?;
    let blob = parts.next()?;
    Some(format!("{kind} {blob}"))
}

fn decode_single_receipt(b64: &str) -> Option<ProvisionReceipt> {
    if b64.is_empty() {
        return None;
    }
    let bytes = base64::engine::general_purpose::STANDARD.decode(b64.as_bytes()).ok()?;
    serde_json::from_slice::<ProvisionReceipt>(&bytes).ok().map(ProvisionReceipt::keep_set_ups_packages)
}

/// Which of Set Up's records on a host a probe found there and couldn't read (ARMADA-HOST-9
/// S-3): too long ([`RECEIPT_MOST`]), not a regular file (a FIFO, a device, a folder), empty,
/// not to be read, or no record. Absent is no record; this is a state of its own, where
/// Deprovision does the least the record could have held it back to
/// ([`plan_deprovision`]) and says so ([`deprovision_unread`]). Set Up reads it as none.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RecordsUnread {
    /// `/etc/olo-agent-armada/provision-receipt.json` ([`SYSTEM_RECEIPT_PATH`]).
    pub system: bool,
    /// The account's own, `~/` [`USER_RECEIPT`].
    pub user: bool,
}

impl RecordsUnread {
    pub fn any(self) -> bool {
        self.system || self.user
    }
}

/// One of Set Up's records as a probe found it (`KEY_RECEIPT_B64`, `KEY_RECEIPT_UNREAD`):
/// `Ok(None)` where none is there, `Err(())` where one is there and is unread.
fn record_found(said: &dyn Fn(&str) -> String, key: &str) -> Result<Option<ProvisionReceipt>, ()> {
    if said(&format!("{key}_RECEIPT_UNREAD")) == "1" {
        return Err(());
    }
    let b64 = said(&format!("{key}_RECEIPT_B64"));
    if b64.is_empty() {
        return Ok(None);
    }
    let bytes = base64::engine::general_purpose::STANDARD.decode(b64.as_bytes()).map_err(|_| ())?;
    if bytes.len() > RECEIPT_MOST {
        return Err(());
    }
    serde_json::from_slice::<ProvisionReceipt>(&bytes).map(|r| Some(r.keep_set_ups_packages())).map_err(|_| ())
}

/// Both of Set Up's records as a probe found them: those read, merged, and which were there
/// unread. (An older probe's one `RECEIPT_B64` is read where neither is.)
fn records_found(said: &dyn Fn(&str) -> String) -> (Option<ProvisionReceipt>, RecordsUnread) {
    let (sys, usr) = (record_found(said, "SYS"), record_found(said, "USR"));
    let unread = RecordsUnread { system: sys.is_err(), user: usr.is_err() };
    let receipt = merge_receipts(sys.unwrap_or_default(), usr.unwrap_or_default()).or_else(|| if unread.any() { None } else { decode_single_receipt(&said("RECEIPT_B64")) });
    (receipt, unread)
}

/// Root's record (`/etc/olo-agent-armada/provision-receipt.json`) and the account's
/// (`~/.local/state/olo-armada/provision-receipt.json`), their flags OR-merged, so switching
/// between the agents' account's mode and login mode never hides what Set Up made.
fn merge_receipts(sys: Option<ProvisionReceipt>, usr: Option<ProvisionReceipt>) -> Option<ProvisionReceipt> {
    match (sys, usr) {
        (None, None) => None,
        (Some(r), None) | (None, Some(r)) => Some(r),
        (Some(a), Some(b)) => Some(ProvisionReceipt {
            mode: if !a.mode.is_empty() { a.mode } else { b.mode },
            target_user: if !a.target_user.is_empty() { a.target_user } else { b.target_user },
            created_dedicated_user: a.created_dedicated_user || b.created_dedicated_user,
            installed_sudoers: a.installed_sudoers || b.installed_sudoers,
            enabled_linger: a.enabled_linger || b.enabled_linger,
            installed_usr_local_bin: a.installed_usr_local_bin || b.installed_usr_local_bin,
            installed_quic_wrapper: a.installed_quic_wrapper || b.installed_quic_wrapper,
            installed_system_unit: a.installed_system_unit || b.installed_system_unit,
            installed_user_unit: a.installed_user_unit || b.installed_user_unit,
            installed_brush: a.installed_brush || b.installed_brush,
            enabled_dedicated_linger: a.enabled_dedicated_linger || b.enabled_dedicated_linger,
            installed_container_packages: a.installed_container_packages.into_iter().chain(b.installed_container_packages).fold(Vec::new(), |mut each, p| {
                if !each.contains(&p) {
                    each.push(p);
                }
                each
            }),
            added_subids: a.added_subids || b.added_subids,
            enabled_podman_socket: a.enabled_podman_socket || b.enabled_podman_socket,
            raised_kernel_limits: a.raised_kernel_limits || b.raised_kernel_limits,
            raised_manager_limits: a.raised_manager_limits || b.raised_manager_limits,
            raised_signin_limits: a.raised_signin_limits || b.raised_signin_limits,
            other_packages: a.other_packages.saturating_add(b.other_packages),
        }),
    }
}

/// Parse key=value lines returned by [`probe_script`] into a [`HostProbe`].
pub fn parse_probe_output(stdout: &str, is_local: bool, authenticated_pubkey: Option<String>) -> HostProbe {
    let mut kv = std::collections::HashMap::<String, String>::new();
    for line in stdout.lines() {
        if let Some((k, v)) = line.split_once('=') {
            kv.insert(k.trim().to_owned(), v.trim().to_owned());
        }
    }
    let get = |k: &str| kv.get(k).cloned().unwrap_or_default();
    let flag = |k: &str| get(k) == "1";
    // (The account's own keys, from its word alone: no line of the host's is one of them.)
    let account = AccountSaid::of(&get("ACCOUNT_SAID"));
    let (account_secrets, account_keys_unnamed) = account.secrets();

    let arch = get("ARCH");
    let uid = get("UID").parse::<u32>().unwrap_or(1000);
    let fetcher = match get("FETCHER").as_str() {
        "curl" => Some(Fetcher::Curl),
        "wget" => Some(Fetcher::Wget),
        _ => None,
    };
    let detected_server_ip = {
        let s = get("SSH_SERVER_IP");
        if s.is_empty() { None } else { Some(s) }
    };
    let armadad_installed_path = {
        let s = get("ARMADAD_PATH");
        if s.is_empty() { None } else { Some(s) }
    };
    let installed_clis = get("CLIS").split_whitespace().map(str::to_owned).collect();
    let some = |k: &str| Some(get(k)).filter(|v| !v.is_empty());
    let temp_clean_days = some("TEMP_CLEAN_DAYS").and_then(|d| d.parse().ok());
    let daemon_unseen = get("DAEMON_HEALTHY") == "unseen";
    let local_binary_path = find_local_armadad_binary(&arch);
    // (A record there and unread is none to Set Up: [`RecordsUnread`].)
    let (existing_receipt, _) = records_found(&get);
    // (The agents' own account's alone: a probe in login-user mode has no line.)
    let receipt_socket = existing_receipt.as_ref().is_some_and(|r| r.enabled_podman_socket);
    let agents_sudo = if kv.contains_key("DED_SUDOERS") { AgentsSudo::from_probe(&get("DED_SUDOERS"), existing_receipt.as_ref().is_some_and(|r| r.installed_sudoers)) } else { AgentsSudo::None };

    HostProbe {
        is_local,
        os: get("OS"),
        arch,
        distro: get("DISTRO"),
        has_systemd: flag("SYSTEMD"),
        login_user: get("USER"),
        login_home: get("HOME"),
        login_uid: uid,
        is_root: uid == 0,
        has_sudo: flag("HAS_SUDO"),
        passwordless_sudo: flag("NOPASS_SUDO"),
        detected_server_ip,
        fetcher,
        armadad_installed_path,
        armadad_sha256: some("ARMADAD_SHA"),
        running_sha256: some("RUNNING_SHA"),
        running_release: olo_armada_proto::release::format_release_name(some("RUNNING_RELEASE").as_deref(), some("RUNNING_RELEASE_VER").as_deref()),
        account_secrets,
        account_keys_unnamed,
        account_ssh_unlooked: account.get("SSH_UNLOOKED").parse().unwrap_or(0),
        // (Said only where the days are still to choose: the probe doesn't look otherwise. A
        // daemon that runs and can't be asked may have them.)
        account_temp: if temp_clean_days.is_some() || (daemon_unseen && flag("SVC_ACTIVE")) {
            None
        } else {
            AccountTempProbe::parse(account.get("ACCOUNT_TEMP"), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs()))
        },
        temp_clean_days,
        pkg_manager: some("PKG"),
        screen_libs: flag("SCREEN_LIBS"),
        brush_installed: flag("BRUSH"),
        dedicated_shell: some("DEDICATED_SHELL"),
        oa_installed: flag("OA_INSTALLED"),
        dedicated_user_exists: flag("DEDICATED_EXISTS"),
        dedicated_key_authorized: account.get("DEDICATED_KEY") == "1",
        dedicated_keys_unread: account.get("KEYS_UNREAD") == "1",
        dedicated_linger: flag("DEDICATED_LINGER"),
        quic_wrapper_ready: account.get("QUIC_WRAP") == "1",
        linger_enabled: flag("LINGER"),
        service_active: flag("SVC_ACTIVE"),
        service_enabled: flag("SVC_ENABLED"),
        service_unbounded: flag("SVC_UNBOUNDED"),
        service_start_limited: flag("SVC_START_LIMITED"),
        daemon_healthy: flag("DAEMON_HEALTHY"),
        daemon_unseen,
        rex_detected: flag("REX"),
        installed_clis,
        program_account: get("PROGRAM_ACCOUNT").to_owned(),
        verified_programs: get("PROGRAMS").split_whitespace().map(str::to_owned).collect(),
        authenticated_pubkey,
        local_binary_path,
        existing_receipt,
        agents_sudo,
        containers: ContainersProbe {
            lacks: get("CTR_LACKS").split_whitespace().map(str::to_owned).collect(),
            subids: flag("CTR_SUBIDS"),
            // (On for every account where the host's own folder for every account's services
            // says so; else the account's own, by its link; unseen: on where Set Up's record says
            // it turned it on.)
            socket: match (flag("CTR_SOCKET_ALL"), account.get("CTR_SOCKET")) {
                (true, _) | (false, "on") => Some(true),
                (false, "off") => Some(false),
                _ => receipt_socket.then_some(true),
            },
        },
        agent_screens_desktop: AgentScreensDesktop::parse(account.get("AGENT_SCREENS_DESKTOP")),
        carried_helper_present: account.get("CARRIED_HELPER") == "1",
        any_helper_present: account.get("ANY_HELPER") == "1" || account.get("CARRIED_HELPER") == "1",
        helper_release: account
            .get("HELPER_RELEASES")
            .split('\t')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .filter_map(|s| olo_armada_proto::release::format_release_name(Some(s), None))
            .max_by(|a, b| olo_armada_proto::release::compare_release_tags(a, b)),
        host_pool: HostPoolProbe::parse(account.get("HOST_POOL")),
        limits: LimitsProbe {
            // (A container's kernel is its host's: not Set Up's to change.)
            kernel: KERNEL_LIMITS.map(|(key, _)| limit_said(&get(&format!("LIM_{key}"))).filter(|_| !flag("LIM_SYSCTL_RO"))),
            most_files: match (limit_said(&get("LIM_fs.nr_open")), limits_said(&get("LIM_FIRST")).map(|(_, hard)| hard)) {
                (Some(kernel), Some(first)) => Some(kernel.min(first)),
                (kernel, first) => kernel.or(first),
            },
            daemon: limits_said(&get("LIM_DAEMON")),
            unit: limits_said(&get("LIM_UNIT")),
            default: limit_said(&get("LIM_DEFAULT")),
            manager: limits_said(&get("LIM_MANAGER")),
            manager_unit: limits_said(&get("LIM_MANAGER_UNIT")),
            signins: limits_said(&get("LIM_SIGNINS")),
            prlimit: flag("LIM_PRLIMIT"),
        },
    }
}

/// Total time for a local or remote probe. Leave room for the shell to read
/// the host's files even if each command uses its full limit and kill grace.
const PROBE_WAIT: Duration = Duration::from_secs(110);

/// A probe's whole word: `script` run, and why it can't be planned from where it was cut off
/// or a part of it gave no answer.
fn probed(runner: &Runner, script: &str) -> Result<String, String> {
    let out = runner.exec(script, None, PROBE_WAIT, |_| {})?;
    match probe_unread(&out.stdout) {
        Some(why) => Err(why),
        None => Ok(out.stdout),
    }
}

/// Step 1 of the wizard: read-only host inspection + setup plan generation.
pub fn inspect_host(req: &SetupRequest, key_passphrase: Option<&str>) -> Result<(HostProbe, Vec<SetupStep>), SetupFailure> {
    let (runner, auth_pubkey) = connect_runner(&req.target, key_passphrase)?;
    let blob = extract_key_blob(auth_pubkey.as_deref());
    let script = probe_script(req.mode, blob.as_deref());
    let said = probed(&runner, &script).map_err(|e| SetupFailure {
        title: olo_kit::tr!("Couldn’t Inspect {}", req.target.display_host()),
        detail: olo_kit::tr!("Connected to the host, but reading system information failed. Nothing on {} was changed.", req.target.display_host()),
        output: olo_kit::words::of_said(&e),
        is_cant: false,
        changed_host: false,
        sudo_rejected: false,
        completed_steps: Vec::new(),
    })?;
    let probe = parse_probe_output(&said, req.target.is_local(), auth_pubkey);
    let steps = plan_setup(&probe, req).map_err(|cant| SetupFailure {
        title: cant.title,
        detail: cant.detail,
        output: String::new(),
        is_cant: true,
        changed_host: false,
        sudo_rejected: false,
        completed_steps: Vec::new(),
    })?;
    Ok((probe, steps))
}

/// Merge any pre-existing provisioning receipt with the current setup plan using
/// OR semantics so retrying a partial run or re-adding an already-provisioned host
/// never forgets that Olo Agent Armada originally created `olo-agent-armada` or enabled linger.
pub fn merge_provision_receipt(existing: Option<&ProvisionReceipt>, probe: &HostProbe, req: &SetupRequest, steps: &[SetupStep]) -> ProvisionReceipt {
    let prev = existing.cloned().unwrap_or_default();
    let has = |id: &str| steps.iter().any(|s| s.id == id);
    ProvisionReceipt {
        mode: match req.mode {
            SetupMode::DedicatedUser => "dedicated".into(),
            SetupMode::LoginUser => "login_user".into(),
        },
        target_user: match req.mode {
            SetupMode::DedicatedUser => DEFAULT_HOST_USER.into(),
            SetupMode::LoginUser => probe.login_user.clone(),
        },
        created_dedicated_user: prev.created_dedicated_user || (req.mode == SetupMode::DedicatedUser && !probe.dedicated_user_exists && has("dedicated-user")),
        // (No Set Up gives it now. Kept while a Set Up's own is still there, as the probe
        // found it, till Take Back's step has run: written again after it, false.)
        installed_sudoers: prev.installed_sudoers && probe.agents_sudo.set_ups(),
        enabled_linger: prev.enabled_linger || (req.mode == SetupMode::LoginUser && !probe.linger_enabled && has("enable-linger")),
        installed_usr_local_bin: prev.installed_usr_local_bin || has("install-binary"),
        installed_quic_wrapper: prev.installed_quic_wrapper || has("quic-wrapper"),
        installed_system_unit: prev.installed_system_unit || has("systemd-system"),
        installed_user_unit: prev.installed_user_unit || has("systemd-user"),
        installed_brush: prev.installed_brush || (has("install-shell") && !probe.brush_installed),
        // (Written before the steps run, as the rest is: the step itself fails where lingering
        // doesn't come on, and a lingering found on later was then Set Up's all the same.)
        enabled_dedicated_linger: prev.enabled_dedicated_linger || (req.mode == SetupMode::DedicatedUser && !probe.dedicated_linger && has("dedicated-user")),
        // (What the containers' step changed is written as it says it did: [`ContainersDid`].)
        installed_container_packages: prev.installed_container_packages.clone(),
        added_subids: prev.added_subids,
        enabled_podman_socket: prev.enabled_podman_socket,
        // (What the step for the host's limits wrote is recorded as it says it did: [`LimitsDid`].)
        raised_kernel_limits: prev.raised_kernel_limits,
        raised_manager_limits: prev.raised_manager_limits,
        raised_signin_limits: prev.raised_signin_limits,
        // (Not written: names Set Up never installed aren't carried on.)
        other_packages: 0,
    }
}

/// Step 2 of the wizard: execute each planned step sequentially, streaming live output
/// and verifying the live connection at the end.
pub fn execute_setup(
    req: &SetupRequest,
    probe: &HostProbe,
    steps: &[SetupStep],
    key_passphrase: Option<&str>,
    sudo_password: Option<Zeroizing<String>>,
    stop_flag: Arc<AtomicBool>,
    on_progress: impl Fn(SetupProgress),
) -> Result<SetupSuccess, SetupFailure> {
    let (runner, _) = connect_runner(&req.target, key_passphrase)?;
    let total = steps.len();
    let pw_ref = sudo_password.as_deref().map(String::as_str);

    // Pre-validate sudo password before step 1 runs so a wrong password returns cleanly
    // to Confirm with an inline error and zero host changes.
    if probe.needs_sudo_password(steps) {
        runner.verify_sudo_password(probe, pw_ref)?;
    }

    // Check for an early stop BEFORE writing the receipt so stopping before Step 1
    // leaves the host completely untouched (`changed_host: false`).
    if !steps.is_empty() && stop_flag.load(Ordering::SeqCst) {
        return Err(SetupFailure {
            title: olo_kit::words::tr("Setup Stopped").into(),
            detail: olo_kit::tr!("Stopped before step 1 of {} ({}). Nothing on the host was changed.", total, steps[0].title),
            output: String::new(),
            is_cant: false,
            changed_host: false,
            sudo_rejected: false,
            completed_steps: Vec::new(),
        });
    }

    // Write the merged receipt BEFORE step 1 (skipping completely when the plan is empty,
    // e.g. "Already Set Up -> Save & Connect") so even a run that fails partway preserves
    // `created_dedicated_user` / `enabled_linger` for later retries or deprovisioning.
    let mode_tag = match req.mode {
        SetupMode::DedicatedUser => "dedicated".to_owned(),
        SetupMode::LoginUser => "login_user".to_owned(),
    };
    if !steps.is_empty() {
        let receipt = merge_provision_receipt(probe.existing_receipt.as_ref(), probe, req, steps);
        if let Err(warn) = write_provision_receipt(&runner, probe, req.mode, &receipt, pw_ref) {
            on_progress(SetupProgress::OutputLine { line: format!("Note: could not record provisioning receipt ({warn})") });
        }
    }

    let mut completed = Vec::new();
    let mut screens_held: Vec<String> = Vec::new();
    let mut deferred_notes: Vec<String> = Vec::new();
    let did = std::cell::RefCell::new(ContainersDid::default());
    let limits_did = std::cell::RefCell::new(LimitsDid::default());
    let stopped = |idx: usize, step: &SetupStep, completed: Vec<String>| SetupFailure {
        title: olo_kit::words::tr("Setup Stopped").into(),
        detail: olo_kit::tr!("Stopped before step {} of {} ({}). No further changes were made.", idx + 1, total, step.title),
        output: String::new(),
        is_cant: false,
        changed_host: !completed.is_empty(),
        sudo_rejected: false,
        completed_steps: completed,
    };

    for (idx, step) in steps.iter().enumerate() {
        if stop_flag.load(Ordering::SeqCst) {
            return Err(stopped(idx, step, completed));
        }
        on_progress(SetupProgress::StepStarted { index: idx });
        let containers = matches!(step.action, StepAction::LetRunContainers { .. });
        let limits = matches!(step.action, StepAction::RaiseLimits { .. });
        let screens_step = matches!(step.action, StepAction::UpdateAgentScreens { .. });
        if let StepAction::RaiseLimits { files, .. } = step.action {
            limits_did.borrow_mut().files = files;
        }
        let emit = |line: &str| {
            if screens_step && !parse_held_screens_from_output(line).is_empty() {
                return;
            }
            if containers {
                did.borrow_mut().read(line);
            }
            if limits {
                limits_did.borrow_mut().read(line);
            }
            on_progress(SetupProgress::OutputLine { line: line.to_owned() });
        };

        let mut ran = run_step(&runner, probe, &step.action, pw_ref, emit);
        if let (Ok(Ended::AsksRestart(running)), StepAction::ReloadDaemon { target_user, as_dedicated, sha256_hex, .. }) = (&ran, &step.action) {
            let (answer, answered) = std::sync::mpsc::channel();
            on_progress(SetupProgress::AskRestart { running: *running, answer });
            if !answered.recv().unwrap_or(false) {
                return Err(stopped(idx, step, completed));
            }
            let again = StepAction::ReloadDaemon { target_user: target_user.clone(), as_dedicated: *as_dedicated, sha256_hex: sha256_hex.clone(), restart: true };
            ran = run_step(&runner, probe, &again, pw_ref, emit);
        }
        // (What the containers' step and the limits' step changed, recorded as each said it
        // did, also where it failed after: Deprovision is to know it.)
        if (containers && did.borrow().any()) || (limits && limits_did.borrow().any()) {
            let receipt = limits_did.borrow().onto(did.borrow().onto(merge_provision_receipt(probe.existing_receipt.as_ref(), probe, req, steps)));
            if let Err(warn) = write_provision_receipt(&runner, probe, req.mode, &receipt, pw_ref) {
                on_progress(SetupProgress::OutputLine { line: format!("Note: could not record provisioning receipt ({warn})") });
            }
        }
        // Running screens holding `UpdateAgentScreens` (exit 4 / `"held":[...]`) or in-flight
        // Token Manager requests deferring handover ([`Ended::Deferred`]) leave the running
        // service untouched rather than failing the completed daemon upgrade: surface the exact
        // reason once on the Done page so the user knows what waits.
        let ran = match ran {
            Err((_, ref output)) if matches!(step.action, StepAction::UpdateAgentScreens { .. }) && !parse_held_screens_from_output(output).is_empty() => {
                on_progress(SetupProgress::OutputLine { line: olo_kit::words::tr("Agent Screens updates by itself when the screens have stopped.").to_owned() });
                screens_held = parse_held_screens_from_output(output);
                Ok(Ended::Done)
            }
            Ok(Ended::Deferred) => {
                let note = olo_kit::words::tr("Token Manager could not hand over while requests were in flight and was left running. Press Update once those requests finish.").to_owned();
                on_progress(SetupProgress::OutputLine { line: note.clone() });
                deferred_notes.push(note);
                Ok(Ended::Deferred)
            }
            other => other,
        };
        ran.map_err(|(reason, output)| {
            // (A link refused says what to do itself, once: what the step wrote, below it, has
            // no line of the refusal's, and the account's other lines in words.)
            let refused = output.lines().any(refused_by_the_account);
            let output = if output.contains("olo-armada: ") {
                output.lines().filter(|l| !refused_by_the_account(l)).map(|l| said_of_the_account(l).unwrap_or_else(|| l.to_owned())).collect::<Vec<_>>().join("\n")
            } else {
                output
            };
            let detail = if let StepAction::AgentProgram { cli, .. } = &step.action {
                olo_kit::tr!("The host service is ready. Check {} in Providers, or inspect the host again to retry unfinished steps.", cli.display_name())
            } else if refused {
                reason
            } else if completed.is_empty() {
                olo_kit::tr!("{} Click Try Again to re-inspect the host and retry.", reason)
            } else {
                let n = completed.len();
                format!("{reason} {}", olo_kit::words::count(n as u64, "1 earlier step completed — click Try Again to re-inspect the host and resume from what remains.", "{n} earlier steps completed — click Try Again to re-inspect the host and resume from what remains."))
            };
            SetupFailure { title: olo_kit::tr!("Step {} Failed: {}", idx + 1, step.title), detail, output, is_cant: false, changed_host: true, sudo_rejected: false, completed_steps: completed.clone() }
        })?;
        completed.push(step.title.clone());
        on_progress(SetupProgress::StepDone { index: idx });
    }
    // (Taken back: Set Up's record says so only once its step has run, so a run that failed
    // before it still knows what it gave.)
    let took_back = steps.iter().any(|s| s.id == "take-back-sudo");
    if took_back {
        let receipt = limits_did.borrow().onto(did.borrow().onto(ProvisionReceipt { installed_sudoers: false, ..merge_provision_receipt(probe.existing_receipt.as_ref(), probe, req, steps) }));
        if let Err(warn) = write_provision_receipt(&runner, probe, req.mode, &receipt, pw_ref) {
            on_progress(SetupProgress::OutputLine { line: format!("Note: could not record provisioning receipt ({warn})") });
        }
    }

    // Build final HostEntry pointing at the provisioned target account!
    let (final_address, admin_address) = match &req.target {
        SetupTarget::Local => ("local".to_owned(), None),
        SetupTarget::Remote { address, .. } => {
            let (login_user, host, port) = parse_ssh_address(address);
            let connect_user = match req.mode {
                SetupMode::DedicatedUser => DEFAULT_HOST_USER.to_owned(),
                SetupMode::LoginUser => login_user.clone(),
            };
            let final_addr = if port == 22 { format!("{connect_user}@{host}") } else { format!("{connect_user}@{host}:{port}") };
            let admin_addr = if port == 22 { format!("{login_user}@{host}") } else { format!("{login_user}@{host}:{port}") };
            (final_addr, Some(admin_addr))
        }
    };
    let ssh_auth = match &req.target {
        SetupTarget::Local => SshAuth::Auto,
        SetupTarget::Remote { auth, .. } => auth.clone(),
    };
    let legacy_op = match &ssh_auth {
        SshAuth::OpRef { reference } => Some(reference.clone()),
        _ => None,
    };
    let label = if req.label.trim().is_empty() { default_host_label(&final_address) } else { req.label.trim().to_owned() };
    let host_entry = HostEntry {
        id: match &req.host_id {
            Some(id) => id.clone(),
            None if req.target.is_local() => "local".into(),
            None => format!("host-{}", olo_armada_proto::now_ms()),
        },
        label,
        address: final_address,
        ssh_key_op_ref: legacy_op,
        ssh_auth,
        socket_path: None,
        admin_address,
        setup_mode: Some(mode_tag),
        ssh_keys: req.ssh_keys,
        agents_sudo: if took_back { AgentsSudo::None } else { probe.agents_sudo },
        agents_sudo_kept: req.sudo_kept,
        // (Unticked where it was offered: not offered over the agents' list again.)
        containers_declined: !req.containers && !probe.containers.ready(),
    };

    // Final end-to-end connection verification (Local socket, CNSA 2.0 QUIC, or SSH Tunnel fallback).
    let (conn, status) = ArmadaConn::verify_setup(&host_entry, &req.user).map_err(|e| SetupFailure {
        title: olo_kit::words::tr("Daemon Started, but Connecting Failed").into(),
        detail: olo_kit::words::tr("Olo Agent Armada installed and started olo-armadad, but the client could not complete the final handshake.").into(),
        output: olo_kit::words::of_said(&e),
        is_cant: false,
        changed_host: true,
        sudo_rejected: false,
        completed_steps: completed,
    })?;
    let daemon_version = status.version;

    // (Said where the step ran, and where it was due but Set Up couldn't act as root here.)
    let limits = if steps.iter().any(|s| matches!(s.action, StepAction::RaiseLimits { .. })) {
        Some(LimitsDone::Did(limits_did.into_inner()))
    } else {
        probe.limits_unraised_line().map(|_| LimitsDone::NotRaised)
    };
    let screen_details = if !screens_held.is_empty()
        && let Ok(olo_armada_proto::ResponseData::Screens(screens)) = conn.call(olo_armada_proto::Request::ScreenList)
    {
        screens
    } else {
        Vec::new()
    };
    Ok(SetupSuccess { host_entry, daemon_version, transport_label: conn.transport_label().to_owned(), rex_untouched: probe.rex_detected, limits, screens_held, screen_details, deferred_notes })
}

/// Extract screen names from `olo-rex-link screen install`'s `{"held":[...]}` JSON line.
fn parse_held_screens_from_output(output: &str) -> Vec<String> {
    for line in output.lines() {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(line.trim())
            && let Some(arr) = v.get("held").and_then(|h| h.as_array())
        {
            let names: Vec<String> = arr.iter().filter_map(|x| x.as_str().map(str::to_owned)).collect();
            if !names.is_empty() {
                return names;
            }
        }
    }
    Vec::new()
}

fn connect_runner(target: &SetupTarget, key_passphrase: Option<&str>) -> Result<(Runner, Option<String>), SetupFailure> {
    match target {
        SetupTarget::Local => Ok((Runner::local(), None)),
        SetupTarget::Remote { address, auth } => {
            let (user, host, port) = parse_ssh_address(address);
            if host.is_empty() {
                return Err(SetupFailure {
                    title: olo_kit::words::tr("Missing SSH Host").into(),
                    detail: olo_kit::words::tr("Enter an SSH address such as user@host or user@host:2222.").into(),
                    output: String::new(),
                    is_cant: false,
                    changed_host: false,
                    sudo_rejected: false,
                    completed_steps: Vec::new(),
                });
            }
            let rt = tokio::runtime::Builder::new_multi_thread().enable_all().worker_threads(2).build().map_err(|e| SetupFailure {
                title: olo_kit::words::tr("Internal Runtime Error").into(),
                detail: olo_kit::words::tr("Could not start background SSH runtime.").into(),
                output: e.to_string(),
                is_cant: false,
                changed_host: false,
                sudo_rejected: false,
                completed_steps: Vec::new(),
            })?;
            let (ssh, info) = rt.block_on(connect_and_auth_ssh(&user, &host, port, auth, key_passphrase)).map_err(|e| SetupFailure {
                title: olo_kit::tr!("Couldn’t Sign In to {}@{}", user, host),
                detail: olo_kit::tr!("Verify the SSH address and that your SSH key (agent, op://, or key file) is authorized for this user. Nothing on {} was changed.", host),
                output: olo_kit::words::of_said(&e),
                is_cant: false,
                changed_host: false,
                sudo_rejected: false,
                completed_steps: Vec::new(),
            })?;
            Ok((Runner::Remote { rt, ssh }, info.openssh_pubkey))
        }
    }
}

/// Exact SSH stdin upload command used by both Confirm preview and execution when
/// uploading a matching-architecture local `olo-armadad` binary to a remote host.
/// What the person who signed in runs to upload the daemon (ARMADA-HOST-9 S): into a folder
/// made new for it, theirs alone (`mktemp -d`, 0700), in their `~/tmp` where there is one,
/// else their `~/.cache`, else the system's temporary folder; its path printed last, for
/// root's step ([`install_from_upload_script`]), and the folder removed if the upload fails.
/// (A name known before in `/var/tmp`, as it was, let another account make the file first and
/// change it between root's check and root's copy.)
pub fn remote_upload_script() -> String {
    format!(
        "d=$(mktemp -d \"$HOME/tmp/{UPLOAD_FOLDER}.XXXXXX\" 2>/dev/null \\\n  || mktemp -d \"$HOME/.cache/{UPLOAD_FOLDER}.XXXXXX\" 2>/dev/null \\\n  || mktemp -d \"${{TMPDIR:-/tmp}}/{UPLOAD_FOLDER}.XXXXXX\")\ncat > \"$d/olo-armadad\" || {{ rm -rf \"$d\"; exit 1; }}\nprintf '%s\\n' \"$d\""
    )
}

/// The upload's folder's name, before `mktemp`'s letters.
const UPLOAD_FOLDER: &str = "olo-armadad-upload";
const HELPER_UPLOAD_FOLDER: &str = "olo-helper-upload";
const POOL_UPLOAD_FOLDER: &str = "olo-pool-upload";

/// Private upload command for the carried `olo-rex-link` helper (same isolation rules as
/// [`remote_upload_script`]).
fn helper_upload_script() -> String {
    format!(
        "d=$(mktemp -d \"$HOME/tmp/{HELPER_UPLOAD_FOLDER}.XXXXXX\" 2>/dev/null \\\n  || mktemp -d \"$HOME/.cache/{HELPER_UPLOAD_FOLDER}.XXXXXX\" 2>/dev/null \\\n  || mktemp -d \"${{TMPDIR:-/tmp}}/{HELPER_UPLOAD_FOLDER}.XXXXXX\")\ncat > \"$d/olo-rex-link\" || {{ rm -rf \"$d\"; exit 1; }}\nprintf '%s\\n' \"$d\""
    )
}

/// Private upload command for the carried `olo-pool-host` binary (same isolation rules as
/// [`remote_upload_script`]).
fn pool_upload_script() -> String {
    format!(
        "d=$(mktemp -d \"$HOME/tmp/{POOL_UPLOAD_FOLDER}.XXXXXX\" 2>/dev/null \\\n  || mktemp -d \"$HOME/.cache/{POOL_UPLOAD_FOLDER}.XXXXXX\" 2>/dev/null \\\n  || mktemp -d \"${{TMPDIR:-/tmp}}/{POOL_UPLOAD_FOLDER}.XXXXXX\")\ncat > \"$d/olo-pool-host\" || {{ rm -rf \"$d\"; exit 1; }}\nprintf '%s\\n' \"$d\""
    )
}

/// Prepend the uploaded helper folder, expected SHA-256, and byte cap to a
/// [`StepAction::UpdateHelper`] script.
fn update_helper_from_upload(printed: &str, sha256_hex: &str, len: u64, script: &str) -> Option<String> {
    let dir = printed.lines().map(str::trim).rfind(|l| !l.is_empty())?;
    let made = dir.starts_with('/') && Path::new(dir).file_name().is_some_and(|n| n.to_string_lossy().starts_with(&format!("{HELPER_UPLOAD_FOLDER}.")));
    made.then(|| format!("d='{}'\nhelper_sha='{}'\nhelper_cap={}\n{script}", sh_escape(dir), sh_escape(sha256_hex), len + 1))
}

/// Prepend the uploaded pool folder, expected SHA-256, and byte cap to a
/// [`StepAction::UpdateTokenPool`] script.
fn update_pool_from_upload(printed: &str, sha256_hex: &str, len: u64, script: &str) -> Option<String> {
    let dir = printed.lines().map(str::trim).rfind(|l| !l.is_empty())?;
    let made = dir.starts_with('/') && Path::new(dir).file_name().is_some_and(|n| n.to_string_lossy().starts_with(&format!("{POOL_UPLOAD_FOLDER}.")));
    made.then(|| format!("d='{}'\npool_sha='{}'\npool_cap={}\n{script}", sh_escape(dir), sh_escape(sha256_hex), len + 1))
}

/// Root's step's first line on a remote host: the folder the upload made (`d`), as
/// [`remote_upload_script`] printed it, where it is one of its making.
fn install_from_upload_script(printed: &str, root_script: &str) -> Option<String> {
    let dir = printed.lines().map(str::trim).rfind(|l| !l.is_empty())?;
    let made = dir.starts_with('/') && Path::new(dir).file_name().is_some_and(|n| n.to_string_lossy().starts_with(&format!("{UPLOAD_FOLDER}.")));
    made.then(|| format!("d='{}'\n{root_script}", sh_escape(dir)))
}

/// The delimiter of what a step run as root does as an account, in that account's home
/// (ARMADA-HOST-9 S): inside it the home is `$HOME` and every path is the account's own;
/// outside it, root's text never names that home, nor reads or writes in it
/// (`tests::root_names_no_home_but_as_the_account`).
const AS_THE_ACCOUNT: &str = "AS_THE_ACCOUNT";

/// How a probe reads a file of a home it doesn't trust: `small FILE MOST` writes at most MOST
/// bytes of FILE, and only where FILE is a regular file, else nothing and fails. A FIFO there
/// would hold the probe until its wait ran out, and a device (`/dev/zero`) would never end
/// (ARMADA-HOST-9 S-3).
const SMALL_FILE_SH: &str = r#"small() { [ -f "$1" ] && head -c "$2" -- "$1"; }"#;

/// The most of `~/.local/bin/olo-armadad` the probe reads to know Set Up's QUIC wrapper by the
/// bind it sets: 256 MiB, more than any daemon's build, so one put there by hand is still seen
/// as it was (its own code names the bind too, past its first few megabytes) and Set Up writes
/// no wrapper over it.
const WRAPPER_READ_MOST: u64 = 256 << 20;

/// The most of a record of Set Up's a probe reads ([`USER_RECEIPT`], [`SYSTEM_RECEIPT_PATH`]):
/// a real one is under 1 KB. One longer is never read in part as if it were whole: it is
/// unread ([`RecordsUnread`]).
const RECEIPT_MOST: usize = 16 << 10;

/// Where the account keeps Set Up's record of a host set up in login mode, from its home.
const USER_RECEIPT: &str = ".local/state/olo-armada/provision-receipt.json";

/// How both probes read Set Up's records: each by [`SMALL_FILE_SH`] where it is a regular
/// file with something in it, one byte past [`RECEIPT_MOST`] at most (so one too long is
/// known as such); `KEY_RECEIPT_UNREAD=1` where something else stands there (a FIFO, a device,
/// a folder, an empty file, one that can't be read, a link to nothing). (Each key written out,
/// as every key the probe prints is: `the_accounts_part_printing_the_hosts_keys_sets_none`
/// finds them so.)
fn records_read_sh() -> String {
    let most = RECEIPT_MOST + 1;
    let record = |key: &str, at: &str| {
        format!(
            r#"if [ -f {at} ] && [ -r {at} ] && [ -s {at} ]; then echo "{key}_RECEIPT_B64=$(small {at} {most} | base64 | tr -d '\n')"
elif [ -e {at} ] || [ -L {at} ]; then echo "{key}_RECEIPT_UNREAD=1"
else echo "{key}_RECEIPT_B64="
fi"#
        )
    };
    format!("{SMALL_FILE_SH}\n{}\n{}", record("SYS", &format!("'{SYSTEM_RECEIPT_PATH}'")), record("USR", &format!("\"$HOME/{USER_RECEIPT}\"")))
}

/// `body`, run by a step's root script as `user`, in its home. Everything a root step does in
/// an account's home is done this way, by the account: a link one of its agents put there
/// then leads only where the account could go itself (root followed them: a link at
/// `~/.ssh/authorized_keys` had root append a key to whatever it named, and give it to the
/// account). `runuser` sets `$HOME` from the account's entry; the heredoc is quoted, so root's
/// shell reads none of it.
fn as_the_account(user: &str, body: &str) -> String {
    format!("runuser -u '{u}' -- sh -s <<'{AS_THE_ACCOUNT}'\nset -eu\ncd \"$HOME\"\n{body}\n{AS_THE_ACCOUNT}", u = sh_escape(user))
}

/// The line an account's part of a step writes where it finds a link in a place Set Up makes
/// something (tab-separated: this, the path from its home, where the link leads), and the
/// line for what of its `~/.local` is root's beyond the folder itself (this, the path): the
/// app puts both in words ([`said_of_the_account`]).
const LINK_IN_THE_WAY: &str = "olo-armada: a link in the way";
const ROOT_OWNS: &str = "olo-armada: root owns";
const UPGRADE_HELD: &str = "olo-armada: upgrade held";
/// The line of the reload's step where only a restart switches the daemon and something runs
/// under it: tab-separated, this and how many agents and terminals.
const RESTART_NEEDED: &str = "olo-armada: restart needed";
/// What the daemons of v2026.12.16 to v2027.01.01 write to their journal where Account Pool has
/// lost track of a run. Such a daemon refuses every new build until it is restarted, and
/// nothing else it says or leaves on the disk tells of it.
const KEPT_ITS_BUILD: &str = "The daemon could not prepare the update. Keeping the running daemon.";
const LOST_A_RUN: &str = "Account Pool cannot verify this program's current runs.";
/// The line the account's part of the key step writes where its `~/.ssh/authorized_keys` is
/// no file Set Up adds to ([`KEYS_MOST`]): tab-separated, this and the path. The step ends
/// there, as at a link.
const KEYS_IN_THE_WAY: &str = "olo-armada: no file of keys";

/// A line of the account's that ends its step in a refusal of its own, said in its words
/// ([`said_of_the_account`]).
fn refused_by_the_account(line: &str) -> bool {
    line.starts_with(LINK_IN_THE_WAY) || line.starts_with(KEYS_IN_THE_WAY)
}

/// The account's lines that refuse a link where Set Up is to make something: each of `paths`
/// (from its home, parents first) that is a link is named with where it leads, and the step
/// ends there. Nothing is made through it, and nothing is removed for the person. Where it
/// leads is any text an agent chose: [`PLAIN_SH`] makes it one line, and the app shows it
/// quoted and cut ([`said_of_the_account`]).
fn refuse_links_sh(paths: &[&str]) -> String {
    format!(
        "for p in {}; do\n  if [ -L \"$p\" ]; then\n    t=$(readlink \"$p\")\n    printf '%s\\t~/%s\\t%s\\n' '{LINK_IN_THE_WAY}' \"$p\" \"$(printf '%s' \"$t\" | {PLAIN_SH})\" >&2\n    exit 3\n  fi\ndone",
        paths.join(" ")
    )
}

/// The shell's filter that makes a name or a link's target an agent chose one line, of 240
/// bytes at most, before it is printed on a line of the account's: each control character
/// (a newline, a tab, a carriage return, an escape…) a `?`. The app makes it plain again where
/// it reads it ([`plain_said`]).
const PLAIN_SH: &str = "tr '\\001-\\037\\177' '????????????????????????????????' | head -c 240";

/// A name or a link's target an agent chose, as a sentence of Set Up's shows it: each control
/// or formatting character a `?` (none can end a line, move the text or reach a terminal), cut
/// at 120 characters, and quoted, so that where it ends is plain.
fn plain_said(raw: &str) -> String {
    let mut shown: String = raw.chars().map(|c| if c.is_control() || is_format_char(c) { '?' } else { c }).take(121).collect();
    if shown.chars().count() > 120 {
        shown = shown.chars().take(119).chain(['\u{2026}']).collect();
    }
    format!("\u{201c}{shown}\u{201d}")
}

/// Unicode's characters that change how the text around them is laid out, never seen
/// themselves: the marks that turn text right to left, the joiners, the line and paragraph
/// separators and the byte order mark.
fn is_format_char(c: char) -> bool {
    matches!(c, '\u{00ad}' | '\u{061c}' | '\u{180e}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}' | '\u{fff9}'..='\u{fffb}')
}

/// Root's one deed by a path in an account's home: its `~/.local` given back where root owns
/// it. Set Up's `install -d` of `~/.local/bin` once made `~/.local` root's, where the daemon
/// (whose state is `~/.local/state`) could never start (2026-12-04, the first host set up for
/// real), and the account can't take it back itself. The folder alone, by `stat` and `chown
/// -h`, neither of which follows a link: a link there stays the account's, and nothing under
/// it is touched. What else of `~/.local` is root's the account names ([`roots_in_local_sh`]),
/// and nothing mends.
fn mend_local_sh(user: &str) -> String {
    let u = sh_escape(user);
    format!("if [ \"$(stat -c %u '/home/{u}/.local' 2>/dev/null)\" = 0 ]; then\n  chown -h '{u}:{u}' '/home/{u}/.local'\nfi")
}

/// The account's lines naming what of its `~/.local` is root's, two levels down and never
/// through a link, after [`mend_local_sh`]: said, and left as it is. The first 20, each name
/// one line ([`PLAIN_SH`]: an agent can name what root owns in a folder of its own anything).
fn roots_in_local_sh() -> String {
    format!(
        "if [ -d .local ] && [ ! -L .local ]; then\n  find .local -mindepth 1 -maxdepth 2 -user 0 -print0 2>/dev/null | tr '\\001-\\037\\177\\000' '????????????????????????????????\\n' \\\n    | head -n 20 | while IFS= read -r f; do printf '%s\\t~/%s\\n' '{ROOT_OWNS}' \"$(printf '%s' \"$f\" | head -c 240)\"; done >&2\nfi"
    )
}

/// Why the agents' account's `~/.ssh/authorized_keys` takes no key, in the same words where
/// the probe finds it and where the step does ([`KEYS_MOST`]).
fn keys_unread_said() -> String {
    olo_kit::tr!(
        "~/.ssh/authorized_keys of olo-agent-armada is longer than {} MiB, or not a file, so Set Up neither reads it nor adds your key to it. Make it a file of keys as olo-agent-armada, or take it away.",
        KEYS_MOST >> 20
    )
}

/// What a line the agents' account's part of a step wrote says, in words, where it is one of
/// its own ([`LINK_IN_THE_WAY`], [`ROOT_OWNS`]).
fn said_of_the_account(line: &str) -> Option<String> {
    let mut parts = line.trim_end().split('\t');
    match (parts.next()?, parts.next(), parts.next()) {
        (olo_token_pool::replacement::INCOMPATIBLE, None, None) => Some(olo_kit::words::tr(olo_token_pool::replacement::INCOMPATIBLE).to_owned()),
        (UPGRADE_HELD, Some(when), Some(raw)) => {
            // Decode the daemon's JSON once. Keep a reason on one
            // line even when it contains a control or a line separator.
            let reason = serde_json::from_str::<String>(raw)
                .ok()
                .filter(|r| !r.is_empty())
                .map(|r| {
                    let shown = r.replace(|c: char| c.is_control() || is_format_char(c), "?");
                    format!(", saying: {shown}")
                })
                .unwrap_or_default();
            Some(format!("olo-armadad holds upgrades until {when}{reason}."))
        }
        (RESTART_NEEDED, Some(_), None) => Some(olo_kit::words::tr("olo-armadad can\u{2019}t switch to the new build by itself.").to_owned()),
        (LINK_IN_THE_WAY, Some(path), Some(to)) => Some(olo_kit::tr!(
            "{} is a link to {}: Set Up makes nothing through a link in olo-agent-armada\u{2019}s home. Take the link away as olo-agent-armada, then click Try Again.",
            path,
            plain_said(to)
        )),
        (ROOT_OWNS, Some(path), None) => Some(olo_kit::tr!("{} is root\u{2019}s: Set Up gives back only ~/.local itself, and leaves this as it is.", plain_said(path))),
        (KEYS_IN_THE_WAY, Some(_), None) => Some(olo_kit::tr!("{} Then click Try Again.", keys_unread_said())),
        _ => None,
    }
}

/// The hang guard for an active service whose socket never answers.
const DAEMON_READY_HANG_GUARD_SECS: u64 = 75;
/// Allow the service command and failure diagnostics time outside the readiness wait.
const DAEMON_STEP_HANG_GUARD: Duration = Duration::from_secs(DAEMON_READY_HANG_GUARD_SECS + 105);

/// The command that asks the daemon how it is, as the account it runs as. A step for the
/// dedicated account runs as root, and root becomes that account with `runuser` (util-linux,
/// on every systemd host), not `sudo -u`: root is not always in sudoers, and a host signed in
/// to as root may have no sudo at all.
fn daemon_status_cmd(target_user: &str, as_dedicated: bool) -> String {
    let oa = account_oa(target_user, as_dedicated);
    format!("{oa} status --json")
}

fn account_oa(target_user: &str, as_dedicated: bool) -> String {
    let switch = if as_dedicated { format!("runuser -u '{}' -- ", sh_escape(target_user)) } else { String::new() };
    format!("{switch}{OA_ENV} '{INSTALL_CLI_PATH}'")
}

/// How a script reaches the daemon's service: its environment, `systemctl`, and what
/// `journalctl` shows the service's lines by.
fn service_sh(as_dedicated: bool) -> (&'static str, &'static str, &'static str) {
    if as_dedicated {
        ("PATH=\"$PATH:/usr/sbin:/sbin\"", "systemctl", "_SYSTEMD_UNIT=olo-armadad.service")
    } else {
        ("export XDG_RUNTIME_DIR=\"${XDG_RUNTIME_DIR:-/run/user/$(id -u)}\"", "systemctl --user", "_SYSTEMD_USER_UNIT=olo-armadad.service \"_UID=$(id -u)\"")
    }
}

/// Wait for the daemon to answer as its own account. The unit may be active before the socket
/// listens. Follow the unit through startup and automatic restarts. On failure include its
/// journal, indented so a line from an agent cannot be mistaken for an account diagnostic.
fn await_daemon_script(target_user: &str, as_dedicated: bool) -> String {
    let status = daemon_status_cmd(target_user, as_dedicated);
    let (env, systemctl, journal) = service_sh(as_dedicated);
    format!(
        r#"{env}
read_uptime() {{ IFS=' .' read -r uptime _ < /proc/uptime; }}
unit() {{ {systemctl} show olo-armadad.service -p "$1" --value 2>/dev/null || true; }}
read_uptime || exit 1
deadline=$((uptime + {DAEMON_READY_HANG_GUARD_SECS}))
said=
waited=' in {DAEMON_READY_HANG_GUARD_SECS} seconds'
while :; do
  read_uptime || exit 1
  left=$((deadline - uptime - 1))
  [ "$left" -gt 0 ] || break
  if said=$(timeout -k 1 "$left" {status} 2>&1); then
    printf '%s\n' "$said"
    exit 0
  fi
  read_uptime || exit 1
  left=$((deadline - uptime - 1))
  [ "$left" -gt 0 ] || break
  state=$(timeout -k 1 "$left" {systemctl} show olo-armadad.service -p ActiveState --value 2>/dev/null || true)
  case "$state" in
    failed|inactive) waited=; break ;;
  esac
  sleep 0.25
done
echo "olo-armadad did not answer$waited: $(printf '%s' "$said" | sed '2,$s/^/  /')"
echo "olo-armadad.service is $(unit ActiveState) ($(unit SubState)); restarts so far: $(unit NRestarts)."
esc=$(printf '\033')
log=$(journalctl {journal} -n 20 -o cat --no-pager 2>/dev/null | sed "s/$esc\[[0-9;]*m//g" | awk '!seen[$0]++' | tail -n 5 || true)
if [ -n "$log" ]; then
  echo "Its last log lines:"
  printf '%s\n' "$log" | sed 's/^/  /'
fi
exit 1"#
    )
}

/// The longest Set Up waits for a host's logind to answer before it turns lingering on: a
/// machine just booted, under load, may not have it answering yet (a last try may take
/// loginctl's own 25 seconds more).
pub const LOGIND_WAIT_SECS: u32 = 90;
/// Where systemd says it booted the host, and where logind keeps whom it lets linger.
const SYSTEMD_BOOTED: &str = "/run/systemd/system";
const LINGER_DIR: &str = "/var/lib/systemd/linger";

/// Shell setting `logind` to 1 where the host has a logind (booted by systemd, `loginctl`
/// there, its unit neither masked nor missing), else 0. Whether it answers yet is not asked:
/// one that doesn't is "not yet", never "none" (2026-12-08: a machine just booted had its
/// lingering step skipped without a word, and Set Up said it was done).
fn has_logind_script(booted: &str) -> String {
    format!(
        "logind=0\nif [ -d '{booted}' ] && command -v loginctl >/dev/null 2>&1 \\\n  && [ \"$(systemctl show -p LoadState --value systemd-logind.service 2>/dev/null)\" = loaded ]; then\n  logind=1\nfi",
        booted = sh_escape(booted)
    )
}

/// Shell that turns lingering on for `user` and checks that it is: logind waited for (up
/// to [`LOGIND_WAIT_SECS`]), then its file in `linger_dir` looked at; failing in words that
/// say what to run where either doesn't come. A host with no logind is said so once, and
/// goes on: nothing there ends a login's services. (`booted` and `linger_dir`: the
/// host's, but for its tests' own.)
fn linger_on_script(user: &str, booted: &str, linger_dir: &str) -> String {
    let fix = "its agents and services would end with its last login. Run \\`sudo loginctl enable-linger $u\\` on the host, then Set Up again.";
    format!(
        "u='{u}'\n{has}\nif [ \"$logind\" = 1 ]; then\n  end=$(( $(date +%s) + {LOGIND_WAIT_SECS} ))\n  until loginctl list-users >/dev/null 2>&1; do\n    if [ \"$(date +%s)\" -ge \"$end\" ]; then\n      echo \"logind didn't answer in {LOGIND_WAIT_SECS} seconds, so lingering couldn't be turned on for $u: {fix}\" >&2\n      exit 1\n    fi\n    sleep 1\n  done\n  loginctl enable-linger '{u}' || :\n  if [ ! -e '{dir}'/\"$u\" ]; then\n    echo \"Lingering didn't turn on for $u: {fix}\" >&2\n    exit 1\n  fi\nelse\n  echo \"This host has no logind: nothing ends $u's services when a login ends.\"\nfi",
        u = sh_escape(user),
        has = has_logind_script(booted),
        dir = sh_escape(linger_dir),
    )
}

/// Single source of truth for EVERY setup command: generates both the exact
/// shell script executed on the target host (`preview == false`) and the exact
/// human-readable command preview displayed on the Confirm page (`preview == true`,
/// shortening only inline file payloads / raw SSH public key bytes).
/// Every line is wrapped cleanly at argument or operator boundaries (`\` + 2-space
/// indent) so continuations never soft-wrap into looking like new commands.
pub fn render_step_script(action: &StepAction, is_local: bool, preview: bool) -> String {
    match action {
        StepAction::CreateDedicatedUser { user, key, key_on_input } => {
            let u = sh_escape(user);
            let mut cmds = Vec::new();
            if !preview {
                cmds.push("set -eu".to_owned());
            }
            cmds.push(format!("id -u '{u}' >/dev/null 2>&1 \\\n  || useradd -m -d '/home/{u}' -s /bin/bash '{u}'"));
            // (Its own services, Token Manager's among them, and its agents' daemon run with
            // nobody signed in to it; checked, since the daemon's agents live by it.)
            cmds.push(if preview { format!("loginctl enable-linger '{u}'") } else { linger_on_script(user, SYSTEMD_BOOTED, LINGER_DIR) });
            cmds.push(mend_local_sh(user));
            // (The key's line: on the step's input where it can be, so no account on the host
            // reads it among a command's words; else in them, its kind and blob public and its
            // comment ours. Given to the account's part as KEY_LINE.)
            if let Some(key) = key {
                cmds.push(match (preview, key_on_input) {
                    (true, true) => "IFS= read -r KEY_LINE  # <your SSH public key>, on this step\u{2019}s input".to_owned(),
                    (true, false) => "KEY_LINE=\"<your SSH public key>\"".to_owned(),
                    (false, true) => "IFS= read -r KEY_LINE".to_owned(),
                    (false, false) => format!("KEY_LINE='{}'", sh_escape(&key.line())),
                });
                cmds.push("export KEY_LINE".to_owned());
            }
            // (What is made in its home is made by the account: `~/.local/bin`, and its
            // `~/.ssh` with the key, each mode its own. A line already there with the key is
            // left as it is, its comment too.)
            let mut body = vec![refuse_links_sh(&[".local", ".local/bin", ".ssh", ".ssh/authorized_keys"]), roots_in_local_sh(), "mkdir -p .local/bin".to_owned()];
            if key.is_some() {
                body.push(format!(
                    "umask 077\nmkdir -p .ssh\nchmod 0700 .ssh\nif [ -e .ssh/authorized_keys ] && {{ [ ! -f .ssh/authorized_keys ] \\\n  || [ $(( $(head -c {} .ssh/authorized_keys | wc -c) )) -gt {KEYS_MOST} ]; }}; then\n  printf '%s\\t~/.ssh/authorized_keys\\n' '{KEYS_IN_THE_WAY}' >&2\n  exit 3\nfi\ntouch .ssh/authorized_keys",
                    KEYS_MOST + 1
                ));
                body.push("set -f\nset -- $KEY_LINE\ngrep -Fq \"$1 $2\" .ssh/authorized_keys \\\n  || printf '%s\\n' \"$KEY_LINE\" \\\n  >> .ssh/authorized_keys".to_owned());
                body.push("chmod 0600 .ssh/authorized_keys".to_owned());
            }
            cmds.push(as_the_account(user, &body.join("\n")));
            cmds.join("\n")
        }
        StepAction::TakeBackSudo { user } => take_back_sudo_script(user, SUDOERS_DIR, preview),
        StepAction::InstallBinaryFromLocal { target_user, local_path, sha256_hex, len } => {
            // (Root copies it once into a folder of its own, made new, and checks and installs
            // that copy: what it was given to read, another account (an agent, where it is the
            // person's) can't change between the check and the copy. The file is read by who
            // asked sudo, as them, so a link there leads only where they could read; no more
            // than one byte past its length, within two minutes, so neither an endless file
            // nor a pipe nobody writes holds root.)
            let sha = sh_escape(sha256_hex);
            let cap = len + 1;
            let mut cmds = Vec::new();
            if !is_local && preview {
                cmds.push(format!("# Upload {}, as you, into a new folder of yours alone", upload_said(local_path)));
                cmds.push(remote_upload_script());
                cmds.push("# As root".to_owned());
            }
            if !preview {
                cmds.push("set -eu".into());
            }
            cmds.push(if is_local { format!("src='{}'", sh_escape(&local_path.to_string_lossy())) } else { "src=\"$d/olo-armadad\"".to_owned() });
            cmds.push("r=$(mktemp -d /var/tmp/olo-armadad-install.XXXXXX)".into());
            if !preview {
                cmds.push("trap 'rm -rf \"$r\"' EXIT".into());
            }
            cmds.push(format!(
                "if [ -n \"${{SUDO_USER:-}}\" ]; then\n  timeout -k 1 119 runuser -u \"$SUDO_USER\" -- cat -- \"$src\" \\\n    | head -c {cap} > \"$r/olo-armadad\"\nelse\n  timeout -k 1 119 head -c {cap} -- \"$src\" > \"$r/olo-armadad\"\nfi"
            ));
            cmds.push(format!("printf '%s  %s\\n' \\\n  '{sha}' \\\n  \"$r/olo-armadad\" | sha256sum -c -"));
            cmds.push(format!("install -m 0755 \"$r/olo-armadad\" \\\n  '{INSTALL_BIN_PATH}.tmp'"));
            cmds.push(as_the_account(target_user, &olo_pool_ui::remote::check_account_program(&format!("'{INSTALL_BIN_PATH}.tmp'"), olo_armada_proto::handover::ACCOUNT_DAEMON)));
            cmds.push(format!("mv -f '{INSTALL_BIN_PATH}.tmp' \\\n  '{INSTALL_BIN_PATH}'"));
            cmds.push(format!("ln -sf '{INSTALL_BIN_PATH}' '{INSTALL_CLI_PATH}'"));
            cmds.push(format!("'{INSTALL_BIN_PATH}' --version"));
            if !is_local && preview {
                cmds.push("# As you, after".to_owned());
                cmds.push("rm -rf \"$d\"".to_owned());
            }
            cmds.join("\n")
        }
        StepAction::InstallBinaryFromRelease { target_user, arch, fetcher } => {
            let asset = format!("olo-armadad-linux-{arch}");
            let mut cmds = Vec::new();
            if !preview {
                cmds.push("set -eu".into());
            }
            cmds.push("tmp=$(mktemp -d /var/tmp/olo-armada-dl.XXXXXX)".into());
            if !preview {
                cmds.push("trap 'rm -rf \"$tmp\"' EXIT".into());
            }
            cmds.push(format!("base='{RELEASE_DOWNLOAD_BASE}'"));
            match fetcher {
                Fetcher::Curl => {
                    cmds.push(format!("curl -fsSL -o \"$tmp/{asset}\" \\\n  \"$base/{asset}\""));
                    cmds.push(format!("curl -fsSL -o \"$tmp/{asset}.sha256\" \\\n  \"$base/{asset}.sha256\""));
                }
                Fetcher::Wget => {
                    cmds.push(format!("wget -qO \"$tmp/{asset}\" \\\n  \"$base/{asset}\""));
                    cmds.push(format!("wget -qO \"$tmp/{asset}.sha256\" \\\n  \"$base/{asset}.sha256\""));
                }
            }
            cmds.push(format!("(cd \"$tmp\" && sha256sum -c '{asset}.sha256')"));
            cmds.push(format!("install -m 0755 \"$tmp/{asset}\" \\\n  '{INSTALL_BIN_PATH}.tmp'"));
            cmds.push(as_the_account(target_user, &olo_pool_ui::remote::check_account_program(&format!("'{INSTALL_BIN_PATH}.tmp'"), olo_armada_proto::handover::ACCOUNT_DAEMON)));
            cmds.push(format!("mv -f '{INSTALL_BIN_PATH}.tmp' \\\n  '{INSTALL_BIN_PATH}'"));
            cmds.push(format!("ln -sf '{INSTALL_BIN_PATH}' '{INSTALL_CLI_PATH}'"));
            cmds.push(format!("'{INSTALL_BIN_PATH}' --version"));
            cmds.join("\n")
        }
        StepAction::InstallShell { user, install } => {
            let give = format!("usermod -s '{BRUSH}' '{}'", sh_escape(user));
            match (preview, *install) {
                (true, true) => format!("# download brush {} from GitHub, check it, try it\n# install it at {BRUSH}, list it in /etc/shells\n{give}", olo_host_setup::BRUSH_VERSION),
                (true, false) => give,
                (false, true) => format!("set -e\n{}{give}", olo_host_setup::brush_install_script("Olo Agent Armada")),
                (false, false) => format!("set -e\ngrep -qxF '{BRUSH}' /etc/shells 2>/dev/null || echo '{BRUSH}' >> /etc/shells\n{give}"),
            }
        }
        StepAction::InstallScreenLibraries { manager } => {
            // (By each manager's own names for them. One a release doesn't have, or has
            // under another name, is passed over: the rest are still installed. apt's
            // differ by release: PipeWire's library is `…-0t64` since Ubuntu 24.04 and
            // Debian 13, and libdisplay-info is named by its version, 1 to 3; without
            // those names such a host never had them, and was offered this step again
            // each time it was set up.)
            let (one, packages) = match manager.as_str() {
                "dnf" => (
                    "dnf -y install",
                    "mesa-libEGL mesa-dri-drivers mesa-libgbm libglvnd-egl libwayland-server libwayland-client libwayland-egl libwayland-cursor libinput pipewire-libs pixman libseat libdisplay-info libxkbcommon fontconfig vulkan-loader mesa-vulkan-drivers",
                ),
                "apt-get" => (
                    "apt-get install -y",
                    "libegl1 libegl-mesa0 libgl1-mesa-dri libgbm1 libwayland-server0 libwayland-client0 libwayland-egl1 libwayland-cursor0 libinput10 libpipewire-0.3-0 libpipewire-0.3-0t64 libpixman-1-0 libseat1 libdisplay-info3 libdisplay-info2 libdisplay-info1 libxkbcommon0 fontconfig libvulkan1 mesa-vulkan-drivers",
                ),
                "pacman" => ("pacman -S --noconfirm --needed", "mesa libglvnd wayland libinput pipewire pixman seatd libdisplay-info libxkbcommon fontconfig vulkan-icd-loader vulkan-swrast"),
                _ => (
                    "zypper --non-interactive install",
                    "Mesa-libEGL1 Mesa-dri libgbm1 libwayland-server0 libwayland-client0 libwayland-egl1 libwayland-cursor0 libinput10 libpipewire-0_3-0 libpixman-1-0 libseat1 libdisplay-info3 libxkbcommon0 fontconfig libvulkan1 libvulkan_lvp",
                ),
            };
            if preview {
                format!("# each of these the host\u{2019}s packages have:\n{one} \\\n  {}", packages.replace(' ', " \\\n  "))
            } else {
                let refresh = if manager == "apt-get" { "apt-get update >/dev/null 2>&1 || true\n" } else { "" };
                format!(
                    "export DEBIAN_FRONTEND=noninteractive\n{refresh}if {one} {packages} >/dev/null 2>&1; then echo 'installed: {packages}'; else\n  for p in {packages}; do\n    if {one} \"$p\" >/dev/null 2>&1; then echo \"installed: $p\"; else echo \"not in this host\u{2019}s packages: $p\"; fi\n  done\nfi\nexit 0"
                )
            }
        }
        StepAction::ReloadDaemon { target_user, as_dedicated, sha256_hex, restart } => {
            let (env, systemctl, journal) = service_sh(*as_dedicated);
            let reload = format!("{systemctl} reload olo-armadad.service");
            if preview {
                format!("{reload}\n{}", daemon_status_cmd(target_user, *as_dedicated))
            } else {
                // A daemon that says its build can take a new one up in place; one from before
                // it did (2026-12-04's release) loses its socket trying, so it is restarted,
                // and its agents are there to resume. Either way the answer wanted is the new
                // build's; a daemon holding upgrades goes on answering as the old one, and the
                // step says so in words: till when (its time read, not its milliseconds), the
                // holder's reason, and what ends it; any other answer, by the build it runs or
                // its error. (It said the answer's JSON lines, `"error": null` among them, and
                // a time in milliseconds, 2026-12-08.)
                let status = daemon_status_cmd(target_user, *as_dedicated);
                let anew = format!("{systemctl} restart olo-armadad.service");
                let begin = if *restart {
                    anew.clone()
                } else {
                    format!(
                        r#"if {status} 2>/dev/null | grep -q build_sha256; then
  {reload}
else
  echo "This daemon is from before in-place updates: restarting it. Its agents can be resumed."
  {anew}
fi"#
                    )
                };
                // (Where Account Pool has lost track of a run, this daemon never switches: it
                // is restarted, unasked only with nothing running under it. Its journal tells,
                // by a line that the process running now has written since this reload.)
                format!(
                    r#"set -eu
{env}
switched() {{
  tries=0
  while [ "$tries" -lt 60 ]; do
    said=$({status} 2>&1 || true)
    case "$said" in *'{sha}'*) printf '%s\n' "$said"; exit 0;; esac
    tries=$((tries + 1))
    sleep 0.25
  done
}}
since=$(date +%s)
{begin}
switched
pid=$({systemctl} show olo-armadad.service -p MainPID --value 2>/dev/null || true)
kept=$(journalctl {journal} "_PID=$pid" --since "@$since" -o cat --no-pager 2>/dev/null | grep -F 'Keeping the running daemon.' | tail -n 1)
case "$kept" in *'{KEPT_ITS_BUILD}'*"{LOST_A_RUN}"*)
  running=$(printf '%s\n' "$said" | sed -n 's/.*"live_agents": *\([0-9][0-9]*\).*/\1/p' | head -n 1)
  under=$(cat "/proc/$pid/task/"*/children 2>/dev/null || echo unknown)
  if [ "$running" != 0 ] || [ -n "$under" ]; then
    printf '%s\t%s\n' '{RESTART_NEEDED}' "${{running:-0}}"
    exit 1
  fi
  echo "This daemon can't switch to the new build by itself, and nothing runs under it: restarting it."
  {anew}
  kept=
  switched
;; esac
held=$(printf '%s\n' "$said" | sed -n 's/.*"upgrade_hold_until": *\([0-9][0-9]*\).*/\1/p' | head -n 1)
if [ -n "$held" ] && [ "$((held / 1000))" -gt "$(date +%s)" ]; then
  when=$(date -u -d "@$((held / 1000))" '+%H:%M UTC on %Y-%m-%d' 2>/dev/null || printf '%s ms after 1970 (UTC)' "$held")
  reason=$(printf '%s\n' "$said" | sed -nE 's/.*"upgrade_hold_reason"[[:space:]]*:[[:space:]]*("([^"\\]|\\.)*").*/\1/p' | head -n 1)
  printf '%s\t%s\t%s\n' '{UPGRADE_HELD}' "$when" "${{reason:-null}}"
  echo "It goes on running the build it ran, and its agents with it. Set this host up again once the hold ends; or, if nothing needs it any more, end it on the host, as the daemon's account: {INSTALL_CLI_PATH} daemon unhold"
else
  echo "olo-armadad is not running the new build. Its answer:"
  printf '%s\n' "$said" | grep -E '"(error|error_code|build_sha256)": "' || printf '%s\n' "$said" | tail -n 3
  esc=$(printf '\033')
  [ -z "$kept" ] || printf '%s\n' "$kept" | sed "s/$esc\[[0-9;]*m//g; s/^.*olo_armadad::server: //"
fi
exit 1"#,
                    sha = sh_escape(sha256_hex)
                )
            }
        }
        StepAction::InstallQuicWrapper { target_user, target_home, bind_ip, needs_root } => {
            let dir = sh_escape(&format!("{target_home}/.local/bin"));
            let path = sh_escape(&format!("{target_home}/.local/bin/olo-armadad"));
            let oa_link = sh_escape(&format!("{target_home}/.local/bin/oa"));
            // (A bind the host's own environment gives, `/etc/environment`'s, is kept: a fixed
            // port, as a firewall or a forwarded port wants.)
            let wrapper = format!("#!/bin/sh\nexport OLO_ARMADA_QUIC_BIND=\"${{OLO_ARMADA_QUIC_BIND:-{bind_ip}:0}}\"\nexec {INSTALL_BIN_PATH} \"$@\"\n");
            let b64 = base64::engine::general_purpose::STANDARD.encode(wrapper.as_bytes());
            let mut cmds = Vec::new();
            if !preview {
                cmds.push("set -eu".into());
            }
            if *needs_root {
                // (The dedicated account's: root gives back its `~/.local` where an older Set Up
                // left it root's, and the account writes the wrapper itself, through no link.)
                cmds.push(mend_local_sh(target_user));
                let write = if preview { format!("# write wrapper: OLO_ARMADA_QUIC_BIND=\"{bind_ip}:0\"") } else { format!("printf '%s' '{b64}' | base64 -d > .local/bin/olo-armadad.new") };
                let body = [
                    refuse_links_sh(&[".local", ".local/bin"]),
                    roots_in_local_sh(),
                    "mkdir -p .local/bin".to_owned(),
                    write,
                    "chmod 0755 .local/bin/olo-armadad.new\nmv -f .local/bin/olo-armadad.new .local/bin/olo-armadad".to_owned(),
                    format!("ln -sfn '{INSTALL_BIN_PATH}' .local/bin/oa"),
                ];
                cmds.push(as_the_account(target_user, &body.join("\n")));
            } else {
                cmds.push(format!("mkdir -p '{dir}'"));
                cmds.push("tmp=$(mktemp /var/tmp/olo-armada-wrap.XXXXXX)".into());
                if preview {
                    cmds.push(format!("# write wrapper: OLO_ARMADA_QUIC_BIND=\"{bind_ip}:0\""));
                } else {
                    cmds.push("trap 'rm -f \"$tmp\"' EXIT".into());
                    cmds.push(format!("printf '%s' '{b64}' | base64 -d > \"$tmp\""));
                }
                cmds.push(format!("install -m 0755 \"$tmp\" '{path}' \\\n  && rm -f \"$tmp\""));
                cmds.push(format!("ln -sf '{INSTALL_BIN_PATH}' '{oa_link}'"));
            }
            cmds.join("\n")
        }
        StepAction::InstallDedicatedService { user, files, most } => {
            let unit = format!(
                "[Unit]\n\
                 Description=Olo Agent Armada Host Daemon ({user})\n\
                 After=network-online.target\n\
                 StartLimitIntervalSec=120\n\
                 StartLimitBurst={START_LIMIT_BURST}\n\
                 Wants=network-online.target\n\
                 \n\
                 [Service]\n\
                 Type=simple\n\
                 User={user}\n\
                 WorkingDirectory=/home/{user}\n\
                 Environment=HOME=/home/{user}\n\
                 Environment=USER={user}\n\
                 ExecStart={INSTALL_BIN_PATH} daemon\n\
                 ExecReload=/bin/kill -URG $MAINPID\n\
                 KillMode=process\n\
                 TasksMax=infinity\n\
                 LimitNOFILE={files}:{most}\n\
                 Restart=on-failure\n\
                 RestartSec=2\n\
                 \n\
                 [Install]\n\
                 WantedBy=multi-user.target\n"
            );
            let mut cmds = Vec::new();
            if !preview {
                cmds.push("set -eu".into());
            }
            // (Where the daemon keeps its state: made by the account itself, through no link,
            // its `~/.local` given back first where an older Set Up left it root's.)
            cmds.push(mend_local_sh(user));
            cmds.push(as_the_account(user, &[refuse_links_sh(&[".local", ".local/state"]), roots_in_local_sh(), "mkdir -p .local/state".to_owned()].join("\n")));
            cmds.push("tmp=$(mktemp /var/tmp/olo-armadad-unit.XXXXXX)".into());
            if preview {
                cmds.push(format!("# write systemd unit ({} lines)", unit.lines().filter(|line| !line.trim().is_empty()).count()));
            } else {
                let b64 = base64::engine::general_purpose::STANDARD.encode(unit.as_bytes());
                cmds.push("trap 'rm -f \"$tmp\"' EXIT".into());
                cmds.push(format!("printf '%s' '{b64}' | base64 -d > \"$tmp\""));
            }
            cmds.push(format!("install -m 0644 \"$tmp\" \\\n  /etc/systemd/system/{SERVICE_NAME} \\\n  && rm -f \"$tmp\""));
            // (A unit that hit its start limit refuses a start until the two minutes are
            // over: its count is cleared, so a host being mended starts at once.)
            cmds.push(format!("systemctl daemon-reload \\\n  && {{ systemctl reset-failed {SERVICE_NAME} 2>/dev/null || true; }} \\\n  && systemctl enable --now {SERVICE_NAME}"));
            cmds.push(if preview { daemon_status_cmd(user, true) } else { await_daemon_script(user, true) });
            cmds.join("\n")
        }
        StepAction::EnableUserLinger { user } => {
            let u = sh_escape(user);
            if preview {
                format!("loginctl enable-linger '{u}'")
            } else {
                format!("set -eu\n{}\nuid=$(id -u '{u}')\nfor i in 1 2 3 4 5 6 7 8 9 10; do [ -S \"/run/user/$uid/bus\" ] && break; sleep 0.5; done", linger_on_script(user, SYSTEMD_BOOTED, LINGER_DIR))
            }
        }
        StepAction::InstallLoginUserService { target_home, files, most } => {
            let unit = format!(
                "[Unit]\n\
                 Description=Olo Agent Armada Host Daemon\n\
                 After=network-online.target\n\
                 StartLimitIntervalSec=120\n\
                 StartLimitBurst={START_LIMIT_BURST}\n\
                 \n\
                 [Service]\n\
                 Type=simple\n\
                 WorkingDirectory=%h\n\
                 ExecStart={INSTALL_BIN_PATH} daemon\n\
                 ExecReload=/bin/kill -URG $MAINPID\n\
                 KillMode=process\n\
                 TasksMax=infinity\n\
                 LimitNOFILE={files}:{most}\n\
                 Restart=on-failure\n\
                 RestartSec=2\n\
                 \n\
                 [Install]\n\
                 WantedBy=default.target\n"
            );
            let dir = sh_escape(&format!("{target_home}/.config/systemd/user"));
            let unit_path = sh_escape(&format!("{target_home}/.config/systemd/user/olo-armadad.service"));
            let mut cmds = Vec::new();
            if !preview {
                cmds.push("set -eu".into());
            }
            cmds.push(format!("mkdir -p '{dir}'"));
            cmds.push("tmp=$(mktemp /var/tmp/olo-armadad-user.XXXXXX)".into());
            if preview {
                cmds.push(format!("# write user systemd unit ({} lines)", unit.lines().filter(|line| !line.trim().is_empty()).count()));
            } else {
                let b64 = base64::engine::general_purpose::STANDARD.encode(unit.as_bytes());
                cmds.push("trap 'rm -f \"$tmp\"' EXIT".into());
                cmds.push(format!("printf '%s' '{b64}' | base64 -d > \"$tmp\""));
                cmds.push("export XDG_RUNTIME_DIR=\"${XDG_RUNTIME_DIR:-/run/user/$(id -u)}\"".into());
            }
            cmds.push(format!("install -m 0644 \"$tmp\" \\\n  '{unit_path}' \\\n  && rm -f \"$tmp\""));
            cmds.push(
                "systemctl --user daemon-reload \\\n  && { systemctl --user reset-failed olo-armadad.service 2>/dev/null || true; } \\\n  && systemctl --user enable --now olo-armadad.service".into(),
            );
            cmds.push(if preview { daemon_status_cmd("", false) } else { await_daemon_script("", false) });
            cmds.join("\n")
        }
        StepAction::LetRunContainers { user, manager, lacks, subids, .. } => containers_script(user, manager, lacks, *subids),
        StepAction::RaiseLimits { .. } => raise_limits_script(action),
        StepAction::VerifyDaemon { target_user, as_dedicated } => {
            if preview {
                daemon_status_cmd(target_user, *as_dedicated)
            } else {
                await_daemon_script(target_user, *as_dedicated)
            }
        }
        StepAction::AgentProgram { cli, target_user, as_dedicated } => {
            let user = sh_escape(target_user);
            let cmd = format!("'{INSTALL_CLI_PATH}' provider setup-program {} '{user}' {}", cli.as_str(), olo_armada_proto::programs::REVISION);
            let switch = if *as_dedicated { format!("runuser -u '{user}' -- {OA_ENV} HOME='/home/{user}' ") } else { format!("{OA_ENV} ") };
            let run = format!("{switch}{cmd}");
            if preview {
                let recipe = olo_armada_proto::programs::recipe(*cli).expect("reviewed program");
                format!("{run}\n{}", recipe.preview())
            } else {
                run
            }
        }
        StepAction::CleanTempByAge { target_user, as_dedicated, days } => {
            // Only the daemon can check and save the default in one step.
            let oa = account_oa(target_user, *as_dedicated);
            format!("{oa} temp clean --if-unset --days {days}")
        }
        StepAction::UpdateHelper { target_user, as_dedicated, arch } => {
            let helper_name = format!("olo-rex-link-{}-{}", sh_escape(olo_rex_link_carried::ID), sh_escape(arch));
            let helper_rel = format!(".local/share/olo/rex-link/{helper_name}");
            let check_links = refuse_links_sh(&[".local", ".local/share", ".local/share/olo", ".local/share/olo/rex-link"]);
            // (Only in the agents' account: a person's own folder of helpers is Olo Rex's too.)
            let prune = if *as_dedicated { format!("\n{}", prune_helpers_sh(&helper_name, &sh_escape(arch))) } else { String::new() };
            let account_body = format!(
                "{check_links}\n\
mkdir -p .local/share/olo/rex-link\n\
t=\".local/share/olo/rex-link/.put-$$\"\n\
trap 'rm -f \"$t\"' EXIT\n\
cp -- \"$1\" \"$t\"\n\
chmod 0755 \"$t\"\n\
timeout -k 1 9 \"$t\" screen --protocol >/dev/null 2>&1 || true\n\
mv -f \"$t\" '{helper_rel}'{prune}"
            );
            if *as_dedicated {
                let mut cmds = Vec::new();
                if preview {
                    cmds.push("# Upload Olo's host helper into a private temporary folder, verify SHA-256, and install as the account".into());
                } else {
                    cmds.push("set -eu".into());
                }
                cmds.push("src=\"$d/olo-rex-link\"".into());
                cmds.push("r=$(mktemp -d /var/tmp/olo-armada-helper.XXXXXX)".into());
                if !preview {
                    cmds.push("trap 'rm -rf \"$r\"' EXIT".into());
                }
                cmds.push("chmod 0755 \"$r\"".into());
                cmds.push(
                    "if [ -n \"${SUDO_USER:-}\" ]; then\n  timeout -k 1 119 runuser -u \"$SUDO_USER\" -- cat -- \"$src\" | head -c \"$helper_cap\" > \"$r/olo-rex-link\"\nelse\n  timeout -k 1 119 head -c \"$helper_cap\" -- \"$src\" > \"$r/olo-rex-link\"\nfi"
                        .into(),
                );
                cmds.push("printf '%s  %s\\n' \"$helper_sha\" \"$r/olo-rex-link\" | sha256sum -c -".into());
                cmds.push("chmod 0644 \"$r/olo-rex-link\"".into());
                cmds.push(format!(
                    "runuser -u '{}' -- sh -s -- \"$r/olo-rex-link\" <<'{AS_THE_ACCOUNT}'\nset -eu\ncd \"$HOME\"\n{account_body}\n{AS_THE_ACCOUNT}",
                    sh_escape(target_user)
                ));
                cmds.join("\n")
            } else {
                let mut cmds = Vec::new();
                if preview {
                    cmds.push("# Upload Olo's host helper into a private temporary folder, verify SHA-256, and install".into());
                } else {
                    cmds.push("set -eu".into());
                }
                cmds.push("printf '%s  %s\\n' \"$helper_sha\" \"$d/olo-rex-link\" | sha256sum -c -".into());
                cmds.push("set -- \"$d/olo-rex-link\"".into());
                cmds.push("cd \"$HOME\"".into());
                cmds.push(account_body);
                cmds.join("\n")
            }
        }
        StepAction::UpdateTokenPool { target_user, as_dedicated, .. } => {
            let prog = olo_pool_ui::remote::program();
            let prog_q = sh_escape(&prog);
            let check_links = refuse_links_sh(&[".local", ".local/share", ".local/share/olo", ".local/share/olo/pool"]);
            let clean_env = if *as_dedicated {
                "unset XDG_RUNTIME_DIR XDG_STATE_HOME XDG_CACHE_HOME XDG_DATA_HOME\n\
uid=$(id -u)\n\
if [ -d \"/run/user/$uid\" ]; then export XDG_RUNTIME_DIR=\"/run/user/$uid\"; fi\n"
            } else {
                ""
            };
            let check = olo_pool_ui::remote::check_account_program(r#""$t""#, olo_token_pool::replacement::ACCOUNT_HOST);
            let handover = olo_pool_ui::remote::service_script(&prog);
            let remove_old = olo_pool_ui::remote::remove_old_builds(&prog);
            // (The script in a shell of its own: it ends the one it runs in, and what is after it
            // still runs. Not `( … ) || exit`: a shell ignores `set -e` in what `||` follows.)
            let account_body = format!(
                "{check_links}\n\
{clean_env}\
mkdir -p .local/share/olo/pool\n\
chmod 0700 .local/share/olo/pool\n\
t=\".local/share/olo/pool/.new.$$\"\n\
trap 'rm -f \"$t\"' EXIT\n\
cp -- \"$1\" \"$t\"\n\
chmod 0755 \"$t\"\n\
if ! \"$t\" --version >/dev/null 2>&1; then echo 'Token Manager binary does not run on this host' >&2; exit 4; fi\n\
{check}\n\
mv -f \"$t\" \".local/share/olo/pool/{prog_q}\"\n\
trap - EXIT\n\
(\n{handover}\n)\n\
{remove_old}"
            );
            if *as_dedicated {
                let mut cmds = Vec::new();
                if preview {
                    cmds.push("# Upload Token Manager into a private temporary folder, verify SHA-256, and hand over in place as the account".into());
                } else {
                    cmds.push("set -eu".into());
                }
                cmds.push("src=\"$d/olo-pool-host\"".into());
                cmds.push("r=$(mktemp -d /var/tmp/olo-armada-pool.XXXXXX)".into());
                if !preview {
                    cmds.push("trap 'rm -rf \"$r\"' EXIT".into());
                }
                cmds.push("chmod 0755 \"$r\"".into());
                cmds.push(
                    "if [ -n \"${SUDO_USER:-}\" ]; then\n  timeout -k 1 119 runuser -u \"$SUDO_USER\" -- cat -- \"$src\" | head -c \"$pool_cap\" > \"$r/olo-pool-host\"\nelse\n  timeout -k 1 119 head -c \"$pool_cap\" -- \"$src\" > \"$r/olo-pool-host\"\nfi"
                        .into(),
                );
                cmds.push("printf '%s  %s\\n' \"$pool_sha\" \"$r/olo-pool-host\" | sha256sum -c -".into());
                cmds.push("chmod 0644 \"$r/olo-pool-host\"".into());
                cmds.push(format!(
                    "runuser -u '{}' -- sh -s -- \"$r/olo-pool-host\" <<'{AS_THE_ACCOUNT}'\nset -eu\ncd \"$HOME\"\n{account_body}\n{AS_THE_ACCOUNT}",
                    sh_escape(target_user)
                ));
                cmds.join("\n")
            } else {
                let mut cmds = Vec::new();
                if preview {
                    cmds.push("# Upload Token Manager into a private temporary folder, verify SHA-256, and hand over in place".into());
                } else {
                    cmds.push("set -eu".into());
                }
                cmds.push("printf '%s  %s\\n' \"$pool_sha\" \"$d/olo-pool-host\" | sha256sum -c -".into());
                cmds.push("set -- \"$d/olo-pool-host\"".into());
                cmds.push("cd \"$HOME\"".into());
                cmds.push(account_body);
                cmds.join("\n")
            }
        }
        StepAction::UpdateAgentScreens { target_user, as_dedicated, arch, target_tag, target_repo } => {
            let helper_name = format!("olo-rex-link-{}-{}", sh_escape(olo_rex_link_carried::ID), sh_escape(arch));
            let helper_rel = format!(".local/share/olo/rex-link/{helper_name}");
            let check_links = refuse_links_sh(&[
                ".local",
                ".local/share",
                ".local/share/olo",
                ".local/share/olo/rex-link",
                ".local/share/olo/desktop",
                ".local/share/olo/desktop/bin",
                ".local/share/olo/desktop/bin/olo-screen",
            ]);
            let clean_env = if *as_dedicated {
                "unset XDG_RUNTIME_DIR XDG_STATE_HOME XDG_CACHE_HOME XDG_DATA_HOME OLO_SCREENS_STATE OLO_SCREENS_STATE_FOR\n\
uid=$(id -u)\n\
if [ -d \"/run/user/$uid\" ]; then export XDG_RUNTIME_DIR=\"/run/user/$uid\"; fi\n"
            } else {
                "unset OLO_SCREENS_STATE OLO_SCREENS_STATE_FOR\n"
            };
            let tag_args = match target_tag.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(tag) => match target_repo.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    Some(repo) => format!(" --tag '{}' --repo '{}'", sh_escape(tag), sh_escape(repo)),
                    None => format!(" --tag '{}'", sh_escape(tag)),
                },
                None => String::new(),
            };
            let account_body = format!(
                "{check_links}\n\
{clean_env}\
rc=0\n\
out=$('./{helper_rel}' screen install{tag_args} --no-chrome 2>&1) || rc=$?\n\
printf '%s\\n' \"$out\"\n\
if [ \"$rc\" -eq 4 ] || printf '%s\\n' \"$out\" | grep -q '\"held\":\\['; then\n\
  held=$(printf '%s\\n' \"$out\" | sed -n 's/.*\"held\":\\[\\([^]]*\\)\\].*/\\1/p' | head -n 1 | tr -d '\"' | sed 's/,/, /g')\n\
  echo \"Agent Screens wasn't updated because these screens are running: ${{held:-running screens}}. Stop them and press Update again.\" >&2\n\
  exit 4\n\
fi\n\
if [ \"$rc\" -ne 0 ] && [ \"$rc\" -ne 3 ]; then\n\
  exit \"$rc\"\n\
fi\n\
if ! grep -a -q -F OLO_SCREENS_STATE .local/share/olo/desktop/bin/olo-screen 2>/dev/null; then\n\
  echo \"The updated Agent Screens bundle still lacks per-agent screen isolation.\" >&2\n\
  exit 1\n\
fi"
            );
            if *as_dedicated {
                as_the_account(target_user, &account_body)
            } else {
                let mut cmds = Vec::new();
                if !preview {
                    cmds.push("set -eu".into());
                }
                cmds.push("cd \"$HOME\"".into());
                cmds.push(account_body);
                cmds.join("\n")
            }
        }
    }
}

/// The most copies of Olo's helper kept in the agents' account beside the one just put: the
/// newest, for a computer that still has the build before.
const HELPERS_KEPT: u32 = 2;

/// The helpers of builds before removed, as the agents' account in its home, once `put` is in
/// its place: one was left for every build of the app that ever connected, some 15 MB each.
/// The newest [`HELPERS_KEPT`] stay, and any a process runs or a link there or in
/// `~/.local/bin` names (a hidden one too). A file that can't be run isn't a helper and stays.
/// Nothing is removed where the account can't read those folders or what runs. A copy that is
/// gone and wanted again is put again by who wants it.
fn prune_helpers_sh(put: &str, arch: &str) -> String {
    format!(
        r#"# Remove the helpers of earlier builds, but the {HELPERS_KEPT} newest and any in use
(
  cd .local/share/olo/rex-link && [ -L /proc/self/exe ] || exit 0
  set --
  for f in olo-rex-link-*-'{arch}'; do
    case "$f" in '{put}'|*[!A-Za-z0-9._-]*) continue ;; esac
    if [ -f "$f" ] && [ -x "$f" ] && [ ! -L "$f" ]; then set -- "$@" "$f"; fi
  done
  [ "$#" -gt {HELPERS_KEPT} ] || exit 0
  names=$(ls -la ./ 2>/dev/null) || exit 0
  if [ -d "$HOME/.local/bin" ]; then more=$(ls -la "$HOME/.local/bin/" 2>/dev/null) || exit 0; else more=; fi
  runs=$(ls -l /proc/[0-9]*/exe 2>/dev/null | sed -n 's/^l.* -> //p')
  case "$runs" in */*) ;; *) exit 0 ;; esac
  used=$(printf '%s\n' "$names" "$more" | sed -n 's/^l.* -> //p'; printf '%s\n' "$runs")
  ls -t -- "$@" | tail -n +$(({HELPERS_KEPT} + 1)) | while IFS= read -r f; do
    case "$used" in *"$f"*) ;; *) rm -f -- "$f" ;; esac
  done
) || true"#
    )
}

/// How a step that didn't fail ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ended {
    Done,
    /// Token Manager had requests under way and couldn't hand over: the one running was left
    /// running ([`olo_pool_ui::remote::DEFERRED`]).
    Deferred,
    /// Only a restart switches the daemon, and so many agents and terminals run under it
    /// ([`RESTART_NEEDED`]): nothing was restarted.
    AsksRestart(usize),
}

fn run_step(runner: &Runner, probe: &HostProbe, action: &StepAction, sudo_pw: Option<&str>, mut said: impl FnMut(&str)) -> Result<Ended, (String, String)> {
    // (What the account's part of a step found, a link or what of ~/.local is root's, in words.)
    let mut emit = |line: &str| match said_of_the_account(line) {
        Some(words) => said(&words),
        None => said(line),
    };
    // When uploading a local binary to a remote host, stream bytes via the exact shared upload command
    // first, then execute the exact shared root-install script from `render_step_script`.
    let mut script = render_step_script(action, probe.is_local, false);
    let mut uploaded = None;
    if let StepAction::InstallBinaryFromLocal { local_path, .. } = action
        && !probe.is_local
    {
        emit(&olo_kit::tr!("Uploading {} over SSH…", local_path.display()));
        let bytes = std::fs::read(local_path).map_err(|e| (olo_kit::words::tr("Could not read local olo-armadad binary.").into(), e.to_string()))?;
        let up = runner.exec(&remote_upload_script(), Some(&bytes), Duration::from_secs(120), |_| {}).map_err(|e| (olo_kit::words::tr("Uploading binary over SSH failed.").into(), olo_kit::words::of_said(&e)))?;
        let printed = up.stdout.clone();
        check_ok(up)?;
        script = install_from_upload_script(&printed, &script).ok_or_else(|| (olo_kit::words::tr("The upload said no folder of its own.").to_owned(), printed.clone()))?;
        uploaded = printed.lines().map(str::trim).rfind(|l| !l.is_empty()).map(str::to_owned);
        emit(olo_kit::words::tr("Verifying SHA-256 and installing to /usr/local/bin…"));
    }
    if let StepAction::UpdateHelper { arch, .. } = action {
        let uname = format!("Linux {arch}");
        let Some(build) = olo_rex_client::helper::build_for(&uname, &olo_rex_link_carried::BUILDS).filter(|b| !b.bytes.is_empty()) else {
            return Err((
                olo_kit::tr!("This build of Olo Agent Armada carries no helper for a host of this kind ({}).", arch),
                String::new(),
            ));
        };
        emit(olo_kit::words::tr("Uploading Olo’s host helper…"));
        let mut h = Sha256::new();
        h.update(build.bytes);
        let sha: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
        let up = runner
            .exec(&helper_upload_script(), Some(build.bytes), Duration::from_secs(120), |_| {})
            .map_err(|e| (olo_kit::words::tr("Uploading Olo’s host helper failed.").into(), olo_kit::words::of_said(&e)))?;
        let printed = up.stdout.clone();
        check_ok(up)?;
        script = update_helper_from_upload(&printed, &sha, build.bytes.len() as u64, &script)
            .ok_or_else(|| (olo_kit::words::tr("The upload said no folder of its own.").to_owned(), printed.clone()))?;
        uploaded = printed.lines().map(str::trim).rfind(|l| !l.is_empty()).map(str::to_owned);
    }
    if let StepAction::UpdateTokenPool { arch, .. } = action {
        let Some(bytes) = olo_pool_ui::host_builds::for_machine(arch) else {
            return Err((
                olo_kit::tr!("This build of Olo Agent Armada carries no Token Manager for a host of this kind ({}).", arch),
                String::new(),
            ));
        };
        emit(olo_kit::words::tr("Uploading Token Manager…"));
        let mut h = Sha256::new();
        h.update(bytes);
        let sha: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
        let up = runner
            .exec(&pool_upload_script(), Some(bytes), Duration::from_secs(120), |_| {})
            .map_err(|e| (olo_kit::words::tr("Uploading Token Manager failed.").into(), olo_kit::words::of_said(&e)))?;
        let printed = up.stdout.clone();
        check_ok(up)?;
        script = update_pool_from_upload(&printed, &sha, bytes.len() as u64, &script)
            .ok_or_else(|| (olo_kit::words::tr("The upload said no folder of its own.").to_owned(), printed.clone()))?;
        uploaded = printed.lines().map(str::trim).rfind(|l| !l.is_empty()).map(str::to_owned);
    }

    let needs_root = step_runs_as_root(action);
    let timeout = step_limit(action);
    // (The key's line, where it goes on the step's input: StepAction::CreateDedicatedUser.)
    let input = match action {
        StepAction::CreateDedicatedUser { key: Some(key), key_on_input: true, .. } => Some(format!("{}\n", key.line())),
        _ => None,
    };
    let input = input.as_deref().map(str::as_bytes);
    let out = if needs_root { runner.exec_as_root(probe, &script, sudo_pw, input, timeout, &mut emit) } else { runner.exec(&script, input, timeout, &mut emit) }
        .map_err(|e| (olo_kit::words::tr("Command execution failed.").into(), olo_kit::words::of_said(&e)));
    // (The upload's folder, removed by whoever made it, the step done or not.)
    if let Some(dir) = uploaded {
        let _ = runner.exec(&format!("rm -rf -- '{}'", sh_escape(&dir)), None, Duration::from_secs(30), |_| {});
    }
    step_ended(action, out?)
}

/// How `action`'s script ended, by its exit status.
fn step_ended(action: &StepAction, out: ExecOutput) -> Result<Ended, (String, String)> {
    if matches!(action, StepAction::UpdateTokenPool { .. }) && out.exit_code == olo_pool_ui::remote::DEFERRED {
        return Ok(Ended::Deferred);
    }
    if matches!(action, StepAction::ReloadDaemon { restart: false, .. })
        && let Some(running) = out.stdout.lines().find_map(|line| line.strip_prefix(RESTART_NEEDED)?.trim().parse().ok())
    {
        return Ok(Ended::AsksRestart(running));
    }
    check_ok(out).map(|()| Ended::Done)
}

/// How long a step of Set Up's may take, on a host and on this computer: more than its script's
/// own waits, which are to end first and say why
/// (`tests::every_steps_limit_is_longer_than_the_waits_in_its_script`).
fn step_limit(action: &StepAction) -> Duration {
    match action {
        // (Mesa and its renderer: some 150 MB, over whatever link the host has.)
        StepAction::InstallScreenLibraries { .. } => Duration::from_secs(900),
        // (Olo's release archive without wallpapers: some 600 MB to download and unpack.)
        StepAction::UpdateAgentScreens { .. } => Duration::from_secs(900),
        // (podman and what it needs: some 100 MB on a host with none.)
        StepAction::LetRunContainers { .. } => Duration::from_secs(600),
        StepAction::InstallBinaryFromRelease { .. } | StepAction::InstallShell { .. } => Duration::from_secs(180),
        // (Root's copy of what was uploaded has two minutes of its own.)
        StepAction::InstallBinaryFromLocal { .. } | StepAction::UpdateHelper { .. } => Duration::from_secs(150),
        // (logind waited for, and a last try's own 25 s.)
        StepAction::CreateDedicatedUser { .. } | StepAction::EnableUserLinger { .. } => Duration::from_secs(LOGIND_WAIT_SECS as u64 + 60),
        // Allow 120 s for root to copy the upload, 10 s each for two account checks, 30 s for
        // the running service to answer, 130 s for handover, 75 s for startup and 30 s to
        // recheck the running build before cleanup. That leaves 45 s for systemd and other work.
        StepAction::UpdateTokenPool { .. } => Duration::from_secs(450),
        // (A sign-in tried before the file is written and again after, 30 s each: the step
        // ended between them would leave the file in place, untried.)
        StepAction::RaiseLimits { .. } => Duration::from_secs(180),
        // (The new daemon asked for up to 60 times, each as long as a busy host takes.)
        StepAction::InstallDedicatedService { .. } | StepAction::InstallLoginUserService { .. } | StepAction::ReloadDaemon { .. } | StepAction::VerifyDaemon { .. } => DAEMON_STEP_HANG_GUARD,
        // (The daemon cleans for up to a minute before it answers.)
        StepAction::AgentProgram { .. } => Duration::from_secs(460),
        StepAction::CleanTempByAge { .. } => Duration::from_secs(90),
        _ => Duration::from_secs(30),
    }
}

/// Whether root runs `action`'s script (by sudo, or as who signed in where that is root).
/// Every action is named here, so one added says which it is; what root runs names no path
/// in an account's home but in what it does as the account
/// (`tests::root_names_no_home_but_as_the_account`).
fn step_runs_as_root(action: &StepAction) -> bool {
    match action {
        StepAction::CreateDedicatedUser { .. }
        | StepAction::TakeBackSudo { .. }
        | StepAction::InstallBinaryFromLocal { .. }
        | StepAction::InstallBinaryFromRelease { .. }
        | StepAction::InstallDedicatedService { .. }
        | StepAction::EnableUserLinger { .. }
        | StepAction::InstallScreenLibraries { .. }
        | StepAction::InstallShell { .. }
        | StepAction::RaiseLimits { .. } => true,
        StepAction::InstallQuicWrapper { needs_root, .. } => *needs_root,
        StepAction::VerifyDaemon { as_dedicated, .. }
        | StepAction::ReloadDaemon { as_dedicated, .. }
        | StepAction::AgentProgram { as_dedicated, .. }
        | StepAction::CleanTempByAge { as_dedicated, .. }
        | StepAction::UpdateHelper { as_dedicated, .. }
        | StepAction::UpdateTokenPool { as_dedicated, .. }
        | StepAction::UpdateAgentScreens { as_dedicated, .. } => *as_dedicated,
        StepAction::LetRunContainers { as_root, .. } => *as_root,
        StepAction::InstallLoginUserService { .. } => false,
    }
}

/// A step's failure: the account's refusal of a link in its words where that is why (the step
/// ends there: [`refuse_links_sh`]), else its exit status; and all it said.
fn check_ok(out: ExecOutput) -> Result<(), (String, String)> {
    if out.exit_code == 0 {
        return Ok(());
    }
    let combined = format!("{}\n{}", out.stdout.trim(), out.stderr.trim()).trim().to_owned();
    let refused = combined.lines().filter(|l| refused_by_the_account(l)).find_map(said_of_the_account);
    Err((refused.unwrap_or_else(|| olo_kit::tr!("Exited with status {}.", out.exit_code)), combined))
}

fn write_provision_receipt(runner: &Runner, probe: &HostProbe, mode: SetupMode, receipt: &ProvisionReceipt, sudo_pw: Option<&str>) -> Result<(), String> {
    let json = serde_json::to_string_pretty(receipt).map_err(|e| e.to_string())?;
    let b64 = base64::engine::general_purpose::STANDARD.encode(json.as_bytes());
    let user_receipt = format!("{}/{USER_RECEIPT}", probe.login_home);
    // (A new file, written whole, then renamed over whatever stands at the record's path: never
    // that opened for writing, which a FIFO would hold and a device would take. Each by whoever
    // owns the folder: root /etc's, the account its own. `mv -T`: a folder there is no record,
    // and stays, the step failing.)
    let write = |dir: &str, path: &str, perm: &str| {
        format!(
            "t=$(mktemp '{dir}/.provision-receipt.XXXXXX')\ntrap 'rm -f \"$t\"' EXIT\nprintf '%s' '{b64}' | base64 -d > \"$t\"\nchmod {perm} \"$t\"\nmv -fT \"$t\" '{path}'",
            dir = sh_escape(dir),
            path = sh_escape(path)
        )
    };
    let out = match mode {
        SetupMode::DedicatedUser => {
            let cmd = format!("set -eu\ninstall -d -m 0755 /etc/olo-agent-armada\n{}", write("/etc/olo-agent-armada", SYSTEM_RECEIPT_PATH, "0644"));
            runner.exec_as_root(probe, &cmd, sudo_pw, None, Duration::from_secs(15), |_| {})?
        }
        SetupMode::LoginUser => {
            let dir = format!("{}/.local/state/olo-armada", probe.login_home);
            let cmd = format!("set -eu\nmkdir -p '{}'\n{}", sh_escape(&dir), write(&dir, &user_receipt, "0600"));
            runner.exec(&cmd, None, Duration::from_secs(15), |_| {})?
        }
    };
    if out.exit_code == 0 { Ok(()) } else { Err(format!("exit {}: {}", out.exit_code, out.stderr.trim())) }
}

// ============================================================================
// Deprovisioning — cleanly undoes everything provisioning installed and puts
// the host back to how it was without disturbing Olo Rex or user data.
// ============================================================================

#[derive(Clone, Debug)]
pub struct DeprovisionRequest {
    pub host_id: String,
    pub label: String,
    pub target: SetupTarget,
    /// When true (default), deletes Olo Agent Armada state dirs (`~/.local/state/olo-armada`)
    /// and (in dedicated mode) removes the `olo-agent-armada` Linux user + home dir.
    pub remove_data_and_user: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeprovisionProbe {
    pub is_local: bool,
    pub os: String,
    pub arch: String,
    pub distro: String,
    pub login_user: String,
    pub login_home: String,
    pub is_root: bool,
    pub has_sudo: bool,
    pub passwordless_sudo: bool,
    pub has_system_unit: bool,
    pub has_template_unit: bool,
    pub system_unit_active: bool,
    pub has_user_unit: bool,
    pub user_unit_active: bool,
    pub has_usr_local_armadad: bool,
    pub has_usr_local_of: bool,
    pub has_user_quic_wrapper: bool,
    pub has_user_oa_link: bool,
    pub has_user_state_dir: bool,
    pub has_vault_service: bool,
    pub dedicated_user_exists: bool,
    pub has_dedicated_sudoers: bool,
    /// Its text is no Set Up's ([`AgentsSudo::ByHand`]): left where the agents' account
    /// stays, and named ([`deprovision_leaves`]).
    pub dedicated_sudoers_by_hand: bool,
    pub has_system_receipt_dir: bool,
    pub linger_enabled: bool,
    pub rex_detected: bool,
    /// Set Up's records read, merged.
    pub receipt: Option<ProvisionReceipt>,
    /// Those there and unread: Deprovision then does the least where a record's word would
    /// have held it back ([`RecordsUnread`]).
    pub receipt_unread: RecordsUnread,
    /// Set Up's files of the host's limits, as found.
    pub limits_ours: LimitsOurs,
}

/// Set Up's files of the host's limits Deprovision found, each by its first line
/// ([`LIMITS_HEAD`]): of the agents' account and of who signed in, or of an account that is no
/// more.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LimitsOurs {
    /// The kernel's ([`LIMITS_SYSCTL`]).
    pub kernel: bool,
    /// The accounts whose sign-ins' file is Set Up's ([`limits_signins_path`]).
    pub accounts: Vec<String>,
    /// The numbers of the accounts whose service manager's file is Set Up's
    /// ([`limits_manager_path`]).
    pub uids: Vec<String>,
}

impl LimitsOurs {
    /// As the probe says them: an account by a name of letters, digits, `.`, `_` and `-` alone,
    /// a number by digits alone, each once (anything else isn't a file of Set Up's, and is
    /// left).
    fn read(kernel: bool, accounts: &str, uids: &str) -> Self {
        let mut ours = LimitsOurs { kernel, ..Default::default() };
        for account in accounts.split_whitespace() {
            if account.len() <= 64 && !account.starts_with('-') && account.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')) && !ours.accounts.iter().any(|a| a == account) {
                ours.accounts.push(account.to_owned());
            }
        }
        for uid in uids.split_whitespace() {
            if uid.len() <= 10 && uid.bytes().all(|b| b.is_ascii_digit()) && !ours.uids.iter().any(|u| u == uid) {
                ours.uids.push(uid.to_owned());
            }
        }
        ours
    }

    fn any(&self) -> bool {
        self.kernel || !self.accounts.is_empty() || !self.uids.is_empty()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VaultWarning {
    DeleteAccount,
    KeepService,
    DeleteState,
}

impl DeprovisionProbe {
    pub fn vault_warning(&self, steps: &[DeprovisionStep]) -> Option<VaultWarning> {
        if steps.iter().any(|step| step.id == "rm-dedicated-user") {
            Some(VaultWarning::DeleteAccount)
        } else if self.has_vault_service {
            Some(VaultWarning::KeepService)
        } else if steps.iter().any(|step| step.id == "rm-user-state") {
            Some(VaultWarning::DeleteState)
        } else {
            None
        }
    }

    pub fn summary_line(&self, target_host: Option<&str>) -> String {
        let mut parts = Vec::new();
        if let Some(h) = target_host
            && !h.is_empty()
            && !self.is_local
        {
            parts.push(h.to_owned());
        }
        parts.push(format!("{} ({})", if self.distro.is_empty() { &self.os } else { &self.distro }, self.arch));
        if self.dedicated_user_exists {
            parts.push(olo_kit::words::tr("user olo-agent-armada present").into());
        }
        if self.system_unit_active || self.user_unit_active {
            parts.push(olo_kit::words::tr("olo-armadad running").into());
        }
        if self.rex_detected {
            parts.push(olo_kit::words::tr("Olo\u{00a0}Rex detected (untouched)").into());
        }
        parts.join(" · ")
    }

    pub fn has_any_leftover_data_or_user(&self) -> bool {
        self.dedicated_user_exists || self.has_user_state_dir
    }

    pub fn needs_sudo_password(&self, steps: &[DeprovisionStep]) -> bool {
        !self.is_root && !self.passwordless_sudo && steps.iter().any(|s| s.needs_root)
    }

    fn as_host_probe_auth(&self) -> HostProbe {
        HostProbe {
            is_local: self.is_local,
            os: self.os.clone(),
            arch: self.arch.clone(),
            distro: self.distro.clone(),
            has_systemd: true,
            login_user: self.login_user.clone(),
            login_home: self.login_home.clone(),
            login_uid: if self.is_root { 0 } else { 1000 },
            is_root: self.is_root,
            has_sudo: self.has_sudo,
            passwordless_sudo: self.passwordless_sudo,
            detected_server_ip: None,
            fetcher: None,
            armadad_installed_path: None,
            armadad_sha256: None,
            running_sha256: None,
            running_release: None,
            account_secrets: Vec::new(),
            account_keys_unnamed: 0,
            account_ssh_unlooked: 0,
            account_temp: None,
            temp_clean_days: None,
            pkg_manager: None,
            screen_libs: true,
            brush_installed: true,
            dedicated_shell: Some(BRUSH.into()),
            oa_installed: false,
            dedicated_user_exists: self.dedicated_user_exists,
            dedicated_key_authorized: false,
            dedicated_keys_unread: false,
            dedicated_linger: true,
            quic_wrapper_ready: false,
            linger_enabled: self.linger_enabled,
            service_active: false,
            service_enabled: false,
            service_unbounded: false,
            service_start_limited: false,
            daemon_healthy: false,
            daemon_unseen: false,
            rex_detected: self.rex_detected,
            program_account: String::new(),
            verified_programs: Vec::new(),
            installed_clis: Vec::new(),
            authenticated_pubkey: None,
            local_binary_path: None,
            existing_receipt: self.receipt.clone(),
            agents_sudo: AgentsSudo::None,
            containers: ContainersProbe::default(),
            agent_screens_desktop: AgentScreensDesktop::Absent,
            carried_helper_present: false,
            any_helper_present: false,
            helper_release: None,
            host_pool: HostPoolProbe::default(),
            limits: LimitsProbe::default(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeprovisionAction {
    RemoveSystemService,
    RemoveUserService {
        target_home: String,
    },
    DisableUserLinger {
        user: String,
    },
    RemoveUserWrappers {
        target_home: String,
        remove_wrapper: bool,
        remove_oa_link: bool,
    },
    RemoveUserStateDir {
        target_home: String,
    },
    RemoveSystemBinaries,
    /// `user`'s own podman service turned off, where Set Up turned it on
    /// ([`ProvisionReceipt::enabled_podman_socket`]) and the account stays.
    DisablePodmanSocket {
        user: String,
        as_root: bool,
    },
    /// brush, where set-up put it there and no account signs in to it any more.
    RemoveBrush,
    RemoveDedicatedSudoers {
        user: String,
    },
    RemoveDedicatedUser {
        user: String,
        delete_home: bool,
    },
    RemoveSystemReceipt,
    /// Put back what Set Up's step for the host's limits raised ([`LimitsOurs`]): each of the
    /// kernel's to what it was, where it is still what Set Up set (`kernel`); the files of the
    /// sign-ins of `accounts`, and of the service managers of `uids`, removed.
    TakeBackLimits {
        kernel: bool,
        accounts: Vec<String>,
        uids: Vec<String>,
    },
    VerifyClean {
        expect_user_removed: bool,
        dedicated_user: String,
        /// The daemon's program, to be gone ([`INSTALL_BIN_PATH`]; a test's a place of its own).
        binary: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeprovisionStep {
    pub id: &'static str,
    pub title: String,
    pub detail: String,
    pub needs_root: bool,
    pub preview_cmd: String,
    pub action: DeprovisionAction,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeptReason {
    ByRequest,
    ExistedBefore,
}

#[derive(Clone, Debug)]
pub struct DeprovisionSuccess {
    pub host_id: String,
    pub label: String,
    pub any_step_ran: bool,
    pub removed_daemon_or_cli: bool,
    pub removed_dedicated_user: bool,
    pub removed_user_state: bool,
    pub removed_linger: bool,
    pub removed_sudoers: bool,
    /// Set Up's limits on open files and file watches put back (where still Set Up's) and
    /// its files of them removed.
    pub put_back_limits: bool,
    pub kept_dedicated_user: Option<KeptReason>,
    pub kept_user_state: bool,
    pub rex_untouched: bool,
}

/// Deprovision's one sentence where a record of Set Up's on the host is there and unread
/// ([`RecordsUnread`]): which, by its path (ours, fixed), what it keeps for it, and how to
/// have them removed. Nothing from the record. None where every record there was read. Said
/// before anything runs (Confirm, or the page that finds nothing to remove), so in the present.
pub fn deprovision_unread(probe: &DeprovisionProbe, remove_data_and_user: bool) -> Option<String> {
    let unread = probe.receipt_unread;
    let user = format!("~/{USER_RECEIPT}");
    let (two, paths) = match (unread.system, unread.user) {
        (false, false) => return None,
        (true, false) => (false, SYSTEM_RECEIPT_PATH.to_owned()),
        (false, true) => (false, user),
        (true, true) => (true, and_list(&[SYSTEM_RECEIPT_PATH, &user])),
    };
    let account = probe.dedicated_user_exists && remove_data_and_user;
    let folder = probe.has_system_receipt_dir;
    // (Whole sentences: what is kept is said in its place in each, as each language has it.)
    Some(match (two, account, folder) {
        (false, false, false) => olo_kit::tr!("Set Up\u{2019}s record on this host ({}) couldn\u{2019}t be read, so Deprovision undoes nothing on its word; remove the record and deprovision again to undo what Set Up did.", paths),
        (true, false, false) => olo_kit::tr!("Set Up\u{2019}s records on this host ({}) couldn\u{2019}t be read, so Deprovision undoes nothing on their word; remove the records and deprovision again to undo what Set Up did.", paths),
        (false, true, false) => olo_kit::tr!("Set Up\u{2019}s record on this host ({}) couldn\u{2019}t be read, so Deprovision keeps the agents\u{2019} account olo-agent-armada and undoes nothing on its word; remove the record and deprovision again to remove it.", paths),
        (true, true, false) => olo_kit::tr!("Set Up\u{2019}s records on this host ({}) couldn\u{2019}t be read, so Deprovision keeps the agents\u{2019} account olo-agent-armada and undoes nothing on their word; remove the records and deprovision again to remove it.", paths),
        (false, false, true) => olo_kit::tr!("Set Up\u{2019}s record on this host ({}) couldn\u{2019}t be read, so Deprovision keeps the folder /etc/olo-agent-armada and undoes nothing on its word; remove the record and deprovision again to remove it.", paths),
        (true, false, true) => olo_kit::tr!("Set Up\u{2019}s records on this host ({}) couldn\u{2019}t be read, so Deprovision keeps the folder /etc/olo-agent-armada and undoes nothing on their word; remove the records and deprovision again to remove it.", paths),
        (false, true, true) => olo_kit::tr!("Set Up\u{2019}s record on this host ({}) couldn\u{2019}t be read, so Deprovision keeps the agents\u{2019} account olo-agent-armada and the folder /etc/olo-agent-armada and undoes nothing on its word; remove the record and deprovision again to remove them.", paths),
        (true, true, true) => olo_kit::tr!("Set Up\u{2019}s records on this host ({}) couldn\u{2019}t be read, so Deprovision keeps the agents\u{2019} account olo-agent-armada and the folder /etc/olo-agent-armada and undoes nothing on their word; remove the records and deprovision again to remove them.", paths),
    })
}

/// What Deprovision leaves of what Set Up's "Let ACCOUNT run containers" changed, in words:
/// the packages it installed, and the subordinate ids it gave (which go with the agents'
/// account where it is removed). None where it changed neither.
pub fn deprovision_leaves(probe: &DeprovisionProbe, removes_user: bool) -> Option<String> {
    let r = probe.receipt.as_ref()?;
    let dedicated = r.mode == "dedicated";
    let user = if dedicated { DEFAULT_HOST_USER } else { probe.login_user.as_str() };
    let ids = r.added_subids && !(dedicated && removes_user);
    let packages: Vec<&str> = r.installed_container_packages.iter().map(String::as_str).collect();
    let left = match (packages.is_empty(), ids) {
        (true, false) => None,
        (false, false) => Some(olo_kit::tr!("{}, which Set Up installed for containers", and_list(&packages))),
        (true, true) => Some(olo_kit::tr!("the subordinate ids Set Up gave {}", user)),
        (false, true) => Some(olo_kit::tr!("{}, which Set Up installed for containers, and the subordinate ids it gave {}", and_list(&packages), user)),
    };
    let left = left.map(|left| olo_kit::tr!("Left on the host: {}. Deprovision removes no package and no subordinate id; remove them by hand where nothing else uses them.", left));
    // (Names of packages Set Up never installs, which the record on the host has all the same:
    // counted, never named, and never said to be Set Up's.)
    let never = match r.other_packages {
        0 => return left,
        n if n > MOST_COUNTED => olo_kit::tr!("more than {} packages", MOST_COUNTED),
        n => olo_kit::words::count(n as u64, "1 package", "{n} packages"),
    };
    Some(match left {
        Some(left) => olo_kit::tr!("{} Set Up\u{2019}s record on the host also names {} it never installs.", left, never),
        None => olo_kit::tr!("Set Up\u{2019}s record on the host names {} it never installs. Deprovision removes no package.", never),
    })
}

/// Deprovision's word on the agents' account's sudoers file where no Set Up wrote it and the
/// account stays: left, and named (Ben's E5: "a file written by hand is left and named"), as
/// Set Up's Confirm page says it ([`AgentsSudo::said`](crate::config::AgentsSudo::said)).
pub fn deprovision_leaves_sudoers(probe: &DeprovisionProbe, removes_user: bool) -> Option<&'static str> {
    (probe.dedicated_sudoers_by_hand && probe.dedicated_user_exists && !removes_user).then(|| {
        olo_kit::words::tr("/etc/sudoers.d/olo-agent-armada wasn\u{2019}t written by Set Up, and Deprovision leaves it: whatever it lets olo-agent-armada do as root, every agent on this host can still do.")
    })
}

/// Pure deprovision planner: computes the exact minimal set of inverse steps
/// needed to return the host to its pre-Agent-Armada state, while guaranteeing
/// Olo Rex and pre-existing user settings (such as pre-existing linger) are never disturbed.
pub fn plan_deprovision(probe: &DeprovisionProbe, req: &DeprovisionRequest) -> Result<Vec<DeprovisionStep>, CantReason> {
    if probe.os != "Linux" {
        return Err(CantReason {
            title: olo_kit::tr!("{} hosts cannot be deprovisioned automatically", system_name(&probe.os)),
            detail: olo_kit::words::tr("Automatic host deprovisioning supports Linux hosts with systemd.").into(),
        });
    }

    let mut steps = Vec::new();

    // 1. Stop & remove system-level `olo-armadad.service` / template unit.
    if probe.has_system_unit || probe.has_template_unit || probe.system_unit_active {
        let action = DeprovisionAction::RemoveSystemService;
        steps.push(DeprovisionStep {
            id: "rm-system-service",
            title: olo_kit::words::tr("Stop and remove system olo-armadad.service").into(),
            detail: olo_kit::words::tr("Stops the dedicated Olo Agent Armada daemon and removes its systemd unit files.").into(),
            needs_root: true,
            preview_cmd: render_deprovision_script(&action, true),
            action,
        });
    }

    // 2. Stop & remove login-user `olo-armadad.service`.
    if probe.has_user_unit || probe.user_unit_active {
        let action = DeprovisionAction::RemoveUserService { target_home: probe.login_home.clone() };
        steps.push(DeprovisionStep {
            id: "rm-user-service",
            title: olo_kit::tr!("Stop and remove user olo-armadad.service for {}", probe.login_user),
            detail: olo_kit::words::tr("Stops your user-level Olo Agent Armada daemon without touching rex.service or olo-pool.service.").into(),
            needs_root: false,
            preview_cmd: render_deprovision_script(&action, true),
            action,
        });
    }

    // 2b. The account's own podman service, where Set Up turned it on and the account stays
    //     (removed, it goes with it), before its lingering is put back: the service runs while
    //     it lingers. One the person had on is left: Set Up's record doesn't name it.
    let dedicated_kept = probe.dedicated_user_exists && !(req.remove_data_and_user && !probe.receipt_unread.any() && probe.receipt.as_ref().is_none_or(|r| r.created_dedicated_user));
    if let Some(r) = probe.receipt.as_ref().filter(|r| r.enabled_podman_socket) {
        let dedicated = r.mode == "dedicated";
        if !dedicated || dedicated_kept {
            let user = if dedicated { DEFAULT_HOST_USER.to_owned() } else { probe.login_user.clone() };
            let action = DeprovisionAction::DisablePodmanSocket { user: user.clone(), as_root: dedicated };
            steps.push(DeprovisionStep {
                id: "disable-podman-socket",
                title: olo_kit::tr!("Turn off {}\u{2019}s podman service", user),
                detail: olo_kit::words::tr("Set Up turned it on for agents\u{2019} containers; turning it off stops the containers it runs.").into(),
                needs_root: dedicated,
                preview_cmd: render_deprovision_script(&action, true),
                action,
            });
        }
    }

    // 3. Undo systemd linger ONLY if our receipt proves provisioning turned it on AND Olo Rex isn't using it!
    let should_disable_linger = probe.linger_enabled && !probe.rex_detected && probe.receipt.as_ref().is_some_and(|r| r.enabled_linger);
    if should_disable_linger {
        let action = DeprovisionAction::DisableUserLinger { user: probe.login_user.clone() };
        steps.push(DeprovisionStep {
            id: "disable-linger",
            title: olo_kit::tr!("Restore systemd lingering to off for {}", probe.login_user),
            detail: olo_kit::words::tr("Lingering was disabled before Olo Agent Armada was set up; turning it back off restores the original state.").into(),
            needs_root: true,
            preview_cmd: render_deprovision_script(&action, true),
            action,
        });
    }

    // 4. Remove login-user QUIC wrapper & `~/.local/bin/oa` symlink (never touches `~/.local/bin/olo`).
    if probe.has_user_quic_wrapper || probe.has_user_oa_link {
        let action = DeprovisionAction::RemoveUserWrappers { target_home: probe.login_home.clone(), remove_wrapper: probe.has_user_quic_wrapper, remove_oa_link: probe.has_user_oa_link };
        steps.push(DeprovisionStep {
            id: "rm-user-wrappers",
            title: olo_kit::words::tr("Remove ~/.local/bin Olo Agent Armada wrappers").into(),
            detail: olo_kit::words::tr("Removes the QUIC bridge wrapper and \u{201c}oa\u{201d} symlink while leaving ~/.local/bin/olo untouched.").into(),
            needs_root: false,
            preview_cmd: render_deprovision_script(&action, true),
            action,
        });
    }

    // 5. Remove `/usr/local/bin/olo-armadad` and `/usr/local/bin/oa` (receipt is removed LAST,
    //    only once every account/setting it tracks is also gone).
    if probe.has_usr_local_armadad || probe.has_usr_local_of {
        let action = DeprovisionAction::RemoveSystemBinaries;
        steps.push(DeprovisionStep {
            id: "rm-system-binaries",
            title: olo_kit::words::tr("Remove /usr/local/bin/olo-armadad and the \u{201c}oa\u{201d} command").into(),
            detail: olo_kit::words::tr("Removes the installed Olo Agent Armada binaries from /usr/local/bin.").into(),
            needs_root: true,
            preview_cmd: render_deprovision_script(&action, true),
            action,
        });
    }

    // (Step 7's question first: whether the agents' account goes. With no record of Set
    // Up's it does, as Set Up's; with one there unread it stays, as one that could say it
    // was there before Set Up: ARMADA-HOST-9 S-3, the lead's D.)
    let deletes_user = probe.dedicated_user_exists && req.remove_data_and_user && !probe.receipt_unread.any() && probe.receipt.as_ref().is_none_or(|r| r.created_dedicated_user);

    // 6. Remove `/etc/sudoers.d/olo-agent-armada`: a Set Up's own; and any where the account
    // goes or isn't there (a file left would wait for the next account of that name). One
    // written by hand, where the account stays, is left and named (`deprovision_leaves`; Ben's
    // E5: "a file written by hand is left and named").
    if probe.has_dedicated_sudoers && !(probe.dedicated_sudoers_by_hand && probe.dedicated_user_exists && !deletes_user) {
        let action = DeprovisionAction::RemoveDedicatedSudoers { user: DEFAULT_HOST_USER.into() };
        steps.push(DeprovisionStep {
            id: "rm-sudoers",
            title: olo_kit::words::tr("Remove /etc/sudoers.d/olo-agent-armada").into(),
            detail: olo_kit::words::tr("Removes the dedicated Olo Agent Armada sudoers drop-in.").into(),
            needs_root: true,
            preview_cmd: render_deprovision_script(&action, true),
            action,
        });
    }

    // 6b. What Set Up's step for the host's limits raised, put back: before the account goes,
    //     whose service manager's file is found by its number.
    if probe.limits_ours.any() {
        let LimitsOurs { kernel, accounts, uids } = probe.limits_ours.clone();
        let action = DeprovisionAction::TakeBackLimits { kernel, accounts, uids };
        steps.push(DeprovisionStep {
            id: "take-back-limits",
            title: olo_kit::words::tr("Put back the limits on open files and file watches").into(),
            detail: olo_kit::words::tr(
                "Set Up raised these limits. Each kernel limit goes back to its earlier value if it still has the value Set Up set. Set Up\u{2019}s files for the sign-ins and services of the accounts it set up are removed. Programs already running keep their limits until they next start.",
            )
            .into(),
            needs_root: true,
            preview_cmd: render_deprovision_script(&action, true),
            action,
        });
    }

    // 7. Remove dedicated `olo-agent-armada` user & home (when opted in and present).
    // (Kept, its lingering is put back as it was where set-up turned it on, as its receipt
    // says; a receipt from before says nothing of it, and it is left alone. Removed, its
    // lingering goes with it.)
    if probe.dedicated_user_exists && !deletes_user && probe.receipt.as_ref().is_some_and(|r| r.enabled_dedicated_linger) {
        let action = DeprovisionAction::DisableUserLinger { user: DEFAULT_HOST_USER.into() };
        steps.push(DeprovisionStep {
            id: "disable-dedicated-linger",
            title: olo_kit::words::tr("Restore systemd lingering to off for olo-agent-armada").into(),
            detail: olo_kit::words::tr("Set-up turned lingering on for the agents\u{2019} account, which is kept; turning it back off restores the original state, unless Olo\u{00a0}Rex or Token Manager runs as that account.").into(),
            needs_root: true,
            preview_cmd: render_deprovision_script(&action, true),
            action,
        });
    }
    if deletes_user {
        let action = DeprovisionAction::RemoveDedicatedUser { user: DEFAULT_HOST_USER.into(), delete_home: true };
        steps.push(DeprovisionStep {
            id: "rm-dedicated-user",
            title: olo_kit::words::tr("Remove the olo-agent-armada account, its home and the Vault").into(),
            detail: olo_kit::words::tr("Armada stops any remaining olo-agent-armada processes and deletes the account and /home/olo-agent-armada. It also removes the Vault service, its account and its data.").into(),
            needs_root: true,
            preview_cmd: render_deprovision_script(&action, true),
            action,
        });
    }

    // 7b. brush, where set-up was what put it on the host (the step leaves it where an
    //     account still signs in to it: the dedicated one kept, or one the person gave it to).
    if probe.receipt.as_ref().is_some_and(|r| r.installed_brush) {
        let action = DeprovisionAction::RemoveBrush;
        steps.push(DeprovisionStep {
            id: "rm-brush",
            title: olo_kit::words::tr("Remove brush").into(),
            detail: olo_kit::words::tr("Set-up installed brush as the dedicated account\u{2019}s shell. It is taken off again unless an account still signs in to it.").into(),
            needs_root: true,
            preview_cmd: render_deprovision_script(&action, true),
            action,
        });
    }

    // 8. Remove login-user Olo Agent Armada state dir (`~/.local/state/olo-armada`) when opted in.
    if probe.has_user_state_dir && req.remove_data_and_user {
        let action = DeprovisionAction::RemoveUserStateDir { target_home: probe.login_home.clone() };
        steps.push(DeprovisionStep {
            id: "rm-user-state",
            title: olo_kit::words::tr("Remove Olo Agent Armada state and logs").into(),
            detail: olo_kit::words::tr("Deletes ~/.local/state/olo-armada (database, socket, job logs). Leaves ~/.local/state/olo and repos untouched.").into(),
            needs_root: false,
            preview_cmd: render_deprovision_script(&action, true),
            action,
        });
    }

    // 9. Remove `/etc/olo-agent-armada` receipt LAST — and ONLY when nothing created by
    //    Olo Agent Armada (dedicated account or linger) is being left behind, so a later
    //    re-setup or full deprovision never forgets what Olo Agent Armada originally created.
    let will_remove_dedicated_user = steps.iter().any(|s| s.id == "rm-dedicated-user");
    let leaves_tracked_user = probe.dedicated_user_exists && !will_remove_dedicated_user && probe.receipt.as_ref().is_none_or(|r| r.created_dedicated_user);
    let will_disable_linger = steps.iter().any(|s| s.id == "disable-linger");
    let leaves_tracked_linger = probe.linger_enabled && !will_disable_linger && probe.receipt.as_ref().is_some_and(|r| r.enabled_linger);
    // (Kept, too, where a record of Set Up's is there unread: it could name a lingering left on.)
    if probe.has_system_receipt_dir && !leaves_tracked_user && !leaves_tracked_linger && !probe.receipt_unread.any() {
        let action = DeprovisionAction::RemoveSystemReceipt;
        steps.push(DeprovisionStep {
            id: "rm-system-receipt",
            title: olo_kit::words::tr("Remove Olo Agent Armada provisioning receipt").into(),
            detail: olo_kit::words::tr("Removes /etc/olo-agent-armada now that all Olo Agent Armada components are gone.").into(),
            needs_root: true,
            preview_cmd: render_deprovision_script(&action, true),
            action,
        });
    }

    // 10. Verify clean state if we did anything.
    if !steps.is_empty() {
        let expect_user_removed = steps.iter().any(|s| s.id == "rm-dedicated-user");
        let action = DeprovisionAction::VerifyClean { expect_user_removed, dedicated_user: DEFAULT_HOST_USER.into(), binary: INSTALL_BIN_PATH.into() };
        steps.push(DeprovisionStep {
            id: "verify-clean",
            title: olo_kit::words::tr("Verify Olo Agent Armada is completely removed").into(),
            detail: if expect_user_removed {
                olo_kit::words::tr("Confirms olo-armadad is inactive, /usr/local/bin/olo-armadad is gone, and olo-agent-armada was removed.").into()
            } else {
                olo_kit::words::tr("Confirms olo-armadad is inactive and /usr/local/bin/olo-armadad is gone.").into()
            },
            needs_root: false,
            preview_cmd: render_deprovision_script(&action, true),
            action,
        });
    }

    if steps.iter().any(|s| s.needs_root) && !probe.is_root && !probe.has_sudo {
        return Err(CantReason {
            title: olo_kit::tr!("{} does not have sudo on this host", probe.login_user),
            detail: olo_kit::words::tr("Deprovisioning system binaries and services requires a user with sudo access (for example your admin SSH user, not olo-agent-armada).").into(),
        });
    }

    Ok(steps)
}

fn deprovision_probe_script() -> String {
    let systemctl = systemctl_sh();
    let records = records_read_sh();
    let sudoers = agents_sudoers_read_sh();
    let limits = limits_ours_sh();
    format!(
        r#"
{UNANSWERED_SH}
{systemctl}
active() {{
  if [ "$1" = --user ]; then
    timeout -k 1 {SYSTEMD_LIMIT} systemctl "$@" >/dev/null 2>&1
  else
    sysd "$@" >/dev/null
  fi
  r=$?
  unanswered "$r" systemctl; if [ "$r" = 0 ]; then A=1; else A=0; fi
}}
echo "OS=$(uname -s 2>/dev/null || true)"
echo "ARCH=$(uname -m 2>/dev/null || true)"
if [ -r /etc/os-release ]; then
  DISTRO=$(sed -n 's/^PRETTY_NAME=//p' /etc/os-release | head -n1 | tr -d '"')
else
  DISTRO=""
fi
echo "DISTRO=$DISTRO"
echo "USER=$(id -un 2>/dev/null || true)"
echo "HOME=$HOME"
echo "UID=$(id -u 2>/dev/null || echo 1000)"
echo "HAS_SUDO=$(command -v sudo >/dev/null 2>&1 && echo 1 || echo 0)"
echo "NOPASS_SUDO=$({PASSWORDLESS_SUDO} >/dev/null 2>&1 && echo 1 || echo 0)"
echo "SYS_UNIT=$([ -e /etc/systemd/system/olo-armadad.service ] && echo 1 || echo 0)"
echo "TPL_UNIT=$([ -e /etc/systemd/system/olo-armadad@.service ] && echo 1 || echo 0)"
active is-active olo-armadad.service
echo "SYS_ACTIVE=$A"
export XDG_RUNTIME_DIR="${{XDG_RUNTIME_DIR:-/run/user/$(id -u)}}"
echo "USR_UNIT=$([ -e "$HOME/.config/systemd/user/olo-armadad.service" ] && echo 1 || echo 0)"
active --user is-active olo-armadad.service
echo "USR_ACTIVE=$A"
echo "USR_LOCAL_FD=$([ -e "{INSTALL_BIN_PATH}" ] && echo 1 || echo 0)"
echo "USR_LOCAL_OF=$([ -e "{INSTALL_CLI_PATH}" ] || [ -L "{INSTALL_CLI_PATH}" ] && echo 1 || echo 0)"
echo "USR_WRAP=$([ -e "$HOME/.local/bin/olo-armadad" ] && echo 1 || echo 0)"
echo "USR_OA_LINK=$([ -L "$HOME/.local/bin/oa" ] && echo 1 || echo 0)"
echo "USR_STATE=$([ -d "$HOME/.local/state/olo-armada" ] && echo 1 || echo 0)"
for record in /etc/olo-armada/vault.json /etc/olo-armada/vault-active.json; do
  if [ -f "$record" ] && [ ! -L "$record" ] && [ "$(stat -c %u "$record" 2>/dev/null)" = 0 ]; then
    echo VAULT_SERVICE=1
    break
  fi
done
echo "DED_USER=$(id -u {DEFAULT_HOST_USER} >/dev/null 2>&1 && echo 1 || echo 0)"
{sudoers}
echo "SYS_RECEIPT_DIR=$([ -d /etc/olo-agent-armada ] && echo 1 || echo 0)"
# (Its file, which every account may see, as Set Up's look reads it: logind answers root alone
# on some hosts, and a lingering Set Up turned on was then left on and its record removed.)
echo "LINGER=$([ -e "{LINGER_DIR}/$(id -un)" ] && echo 1 || echo 0)"
active --user is-active rex.service olo-pool.service; REX_U=$A
active is-active rex-login-server.service; REX_S=$A
echo "REX=$([ "$REX_U" = "1" ] || [ "$REX_S" = "1" ] && echo 1 || echo 0)"
{limits}
{records}
echo "PROBE_END=1"
"#
    )
}

/// Deprovision's look for Set Up's files of the host's limits ([`LimitsOurs`]), each known by
/// its first line ([`LIMITS_HEAD`]): of the agents' account and of who signed in, and of an
/// account that is no more (its file waits for the next account of its name or number).
fn limits_ours_sh() -> String {
    let signins = limits_signins_path("*");
    let managers = limits_manager_path("*");
    format!(
        r#"LH='{LIMITS_HEAD}'
lo() {{ [ -f "$1" ] && [ "$(head -n 1 "$1" 2>/dev/null)" = "$LH" ]; }}
echo "LIM_OURS_KERNEL=$(lo {LIMITS_SYSCTL} && echo 1 || echo 0)"
LIDS=" $(id -u {DEFAULT_HOST_USER} 2>/dev/null) $(id -u) "
LNAMES=" {DEFAULT_HOST_USER} $(id -un) "
LS=""
for f in {signins}; do
  lo "$f" || continue
  a=${{f#/etc/security/limits.d/95-olo-agent-armada-}}; a=${{a%.conf}}
  case "$LNAMES" in *" $a "*) LS="$LS $a" ;; *) getent passwd "$a" >/dev/null 2>&1 || LS="$LS $a" ;; esac
done
echo "LIM_OURS_SIGNINS=$LS"
LM=""
for f in {managers}; do
  lo "$f" || continue
  i=${{f#/etc/systemd/system/user@}}; i=${{i%%.service.d/*}}
  case "$LIDS" in *" $i "*) LM="$LM $i" ;; *) getent passwd "$i" >/dev/null 2>&1 || LM="$LM $i" ;; esac
done
echo "LIM_OURS_MANAGERS=$LM""#
    )
}

pub fn parse_deprovision_probe(stdout: &str, is_local: bool) -> DeprovisionProbe {
    let mut kv = std::collections::HashMap::<String, String>::new();
    for line in stdout.lines() {
        if let Some((k, v)) = line.split_once('=') {
            kv.insert(k.trim().to_owned(), v.trim().to_owned());
        }
    }
    let get = |k: &str| kv.get(k).cloned().unwrap_or_default();
    let flag = |k: &str| get(k) == "1";
    let uid = get("UID").parse::<u32>().unwrap_or(1000);
    let (receipt, receipt_unread) = records_found(&get);
    let sudoers = AgentsSudo::from_probe(&get("DED_SUDOERS"), false);

    DeprovisionProbe {
        is_local,
        os: get("OS"),
        arch: get("ARCH"),
        distro: get("DISTRO"),
        login_user: get("USER"),
        login_home: get("HOME"),
        is_root: uid == 0,
        has_sudo: flag("HAS_SUDO"),
        passwordless_sudo: flag("NOPASS_SUDO"),
        has_system_unit: flag("SYS_UNIT"),
        has_template_unit: flag("TPL_UNIT"),
        system_unit_active: flag("SYS_ACTIVE"),
        has_user_unit: flag("USR_UNIT"),
        user_unit_active: flag("USR_ACTIVE"),
        has_usr_local_armadad: flag("USR_LOCAL_FD"),
        has_usr_local_of: flag("USR_LOCAL_OF"),
        has_user_quic_wrapper: flag("USR_WRAP"),
        has_user_oa_link: flag("USR_OA_LINK"),
        has_user_state_dir: flag("USR_STATE"),
        has_vault_service: flag("VAULT_SERVICE"),
        dedicated_user_exists: flag("DED_USER"),
        has_dedicated_sudoers: matches!(sudoers, AgentsSudo::SetUps | AgentsSudo::ByHand),
        dedicated_sudoers_by_hand: sudoers == AgentsSudo::ByHand,
        has_system_receipt_dir: flag("SYS_RECEIPT_DIR"),
        linger_enabled: flag("LINGER"),
        rex_detected: flag("REX"),
        receipt,
        receipt_unread,
        limits_ours: LimitsOurs::read(flag("LIM_OURS_KERNEL"), &get("LIM_OURS_SIGNINS"), &get("LIM_OURS_MANAGERS")),
    }
}

/// Read-only inspection before deprovisioning.
pub fn inspect_for_deprovision(req: &DeprovisionRequest, key_passphrase: Option<&str>) -> Result<(DeprovisionProbe, Vec<DeprovisionStep>), SetupFailure> {
    let (runner, _) = connect_runner(&req.target, key_passphrase)?;
    inspect_for_deprovision_by(&runner, req)
}

fn inspect_for_deprovision_by(runner: &Runner, req: &DeprovisionRequest) -> Result<(DeprovisionProbe, Vec<DeprovisionStep>), SetupFailure> {
    let said = probed(runner, &deprovision_probe_script()).map_err(|e| SetupFailure {
        title: olo_kit::tr!("Couldn’t Inspect {}", req.target.display_host()),
        detail: olo_kit::tr!("Connected to the host, but checking Olo Agent Armada installation failed. Nothing on {} was changed.", req.target.display_host()),
        output: olo_kit::words::of_said(&e),
        is_cant: false,
        changed_host: false,
        sudo_rejected: false,
        completed_steps: Vec::new(),
    })?;
    let probe = parse_deprovision_probe(&said, req.target.is_local());
    let steps = plan_deprovision(&probe, req).map_err(|cant| SetupFailure {
        title: cant.title,
        detail: cant.detail,
        output: String::new(),
        is_cant: true,
        changed_host: false,
        sudo_rejected: false,
        completed_steps: Vec::new(),
    })?;
    Ok((probe, steps))
}

/// Execute every planned deprovision step off the UI thread.
pub fn execute_deprovision(
    req: &DeprovisionRequest,
    probe: &DeprovisionProbe,
    steps: &[DeprovisionStep],
    key_passphrase: Option<&str>,
    sudo_password: Option<Zeroizing<String>>,
    stop_flag: Arc<AtomicBool>,
    on_progress: impl Fn(SetupProgress),
) -> Result<DeprovisionSuccess, SetupFailure> {
    let (runner, _) = connect_runner(&req.target, key_passphrase)?;
    execute_deprovision_by(&runner, req, probe, steps, sudo_password, stop_flag, on_progress)
}

fn execute_deprovision_by(
    runner: &Runner,
    req: &DeprovisionRequest,
    probe: &DeprovisionProbe,
    steps: &[DeprovisionStep],
    sudo_password: Option<Zeroizing<String>>,
    stop_flag: Arc<AtomicBool>,
    on_progress: impl Fn(SetupProgress),
) -> Result<DeprovisionSuccess, SetupFailure> {
    let auth_probe = probe.as_host_probe_auth();
    let total = steps.len();
    let pw_ref = sudo_password.as_deref().map(String::as_str);

    // Pre-validate sudo password before step 1 runs so a wrong password returns cleanly
    // to Confirm with an inline error and zero host changes.
    if probe.needs_sudo_password(steps) {
        runner.verify_sudo_password(&auth_probe, pw_ref)?;
    }

    let mut completed = Vec::new();
    let any_step_ran = !steps.is_empty();
    let removed_daemon_or_cli = steps.iter().any(|s| matches!(s.id, "rm-system-service" | "rm-user-service" | "rm-system-binaries" | "rm-user-wrappers"));
    let removed_dedicated_user = steps.iter().any(|s| s.id == "rm-dedicated-user");
    let removed_user_state = steps.iter().any(|s| s.id == "rm-user-state");
    let removed_linger = steps.iter().any(|s| s.id == "disable-linger");
    let removed_sudoers = steps.iter().any(|s| s.id == "rm-sudoers");
    let put_back_limits = steps.iter().any(|s| s.id == "take-back-limits");

    for (idx, step) in steps.iter().enumerate() {
        if stop_flag.load(Ordering::SeqCst) {
            return Err(SetupFailure {
                title: olo_kit::words::tr("Deprovision Stopped").into(),
                detail: olo_kit::tr!("Stopped before step {} of {} ({}). No further changes were made.", idx + 1, total, step.title),
                output: String::new(),
                is_cant: false,
                changed_host: !completed.is_empty(),
                sudo_rejected: false,
                completed_steps: completed,
            });
        }
        on_progress(SetupProgress::StepStarted { index: idx });
        let emit = |line: &str| {
            on_progress(SetupProgress::OutputLine { line: line.to_owned() });
        };
        run_deprovision_step(runner, &auth_probe, &step.action, pw_ref, emit).map_err(|(reason, output)| {
            let detail = if completed.is_empty() {
                olo_kit::tr!("{} Click Try Again to re-inspect the host and retry.", reason)
            } else {
                let n = completed.len();
                format!("{reason} {}", olo_kit::words::count(n as u64, "1 earlier step completed — click Try Again to re-inspect the host and remove what remains.", "{n} earlier steps completed — click Try Again to re-inspect the host and remove what remains."))
            };
            SetupFailure { title: olo_kit::tr!("Step {} Failed: {}", idx + 1, step.title), detail, output, is_cant: false, changed_host: true, sudo_rejected: false, completed_steps: completed.clone() }
        })?;
        completed.push(step.title.clone());
        on_progress(SetupProgress::StepDone { index: idx });
    }

    let kept_dedicated_user =
        if probe.dedicated_user_exists && !removed_dedicated_user { Some(if !req.remove_data_and_user { KeptReason::ByRequest } else { KeptReason::ExistedBefore }) } else { None };

    Ok(DeprovisionSuccess {
        host_id: req.host_id.clone(),
        label: req.label.clone(),
        any_step_ran,
        removed_daemon_or_cli,
        removed_dedicated_user,
        removed_user_state,
        removed_linger,
        removed_sudoers,
        put_back_limits,
        kept_dedicated_user,
        kept_user_state: probe.has_user_state_dir && !removed_user_state,
        rex_untouched: probe.rex_detected,
    })
}

/// Single source of truth for EVERY deprovision command: produces both the
/// exact shell script run on the host (`preview == false`) and the exact
/// command list displayed on Confirm (`preview == true`).
pub fn render_deprovision_script(action: &DeprovisionAction, preview: bool) -> String {
    match action {
        DeprovisionAction::RemoveSystemService => {
            let mut cmds: Vec<String> = Vec::new();
            if !preview {
                cmds.push("set -eu".into());
            }
            cmds.push("systemctl disable --now olo-armadad.service \\\n  2>/dev/null || true".into());
            cmds.push("rm -f /etc/systemd/system/olo-armadad.service \\\n  /etc/systemd/system/olo-armadad@.service".into());
            cmds.push("systemctl daemon-reload".into());
            cmds.push("systemctl reset-failed olo-armadad.service \\\n  2>/dev/null || true".into());
            cmds.join("\n")
        }
        DeprovisionAction::RemoveUserService { target_home } => {
            let unit_path = sh_escape(&format!("{target_home}/.config/systemd/user/olo-armadad.service"));
            let mut cmds = Vec::new();
            if !preview {
                cmds.push("set -eu".into());
                cmds.push("export XDG_RUNTIME_DIR=\"${XDG_RUNTIME_DIR:-/run/user/$(id -u)}\"".into());
            }
            cmds.push("systemctl --user disable --now olo-armadad.service \\\n  2>/dev/null || true".into());
            cmds.push(format!("rm -f '{unit_path}'"));
            cmds.push("systemctl --user daemon-reload 2>/dev/null || true".into());
            cmds.push("systemctl --user reset-failed olo-armadad.service \\\n  2>/dev/null || true".into());
            cmds.join("\n")
        }
        // On retry the receipt can outlast both the linger marker and the user
        // manager. Otherwise check each unit. Exit 3 includes a pending restart.
        DeprovisionAction::DisableUserLinger { user } => {
            let u = sh_escape(user);
            // find takes a pattern. The account name must match literally.
            let name = sh_escape(&user.replace('\\', r"\\").replace('*', r"\*").replace('?', r"\?").replace('[', r"\["));
            format!(
                r#"uid=$(id -u '{u}') || {{ echo 'Lingering kept. Could not find the account.' >&2; exit 1; }}
dir='{LINGER_DIR}'
marker="$dir"/'{u}'
if [ ! -L "$marker" ] && [ ! -e "$marker" ]; then
  # A failed lookup can look like a missing marker or folder. Check
  # the first apparently missing entry in its parent's directory.
  parent=$dir
  entry='{name}'
  while [ "$parent" != / ] && [ ! -L "$parent" ] && [ ! -e "$parent" ]; do
    entry=${{parent##*/}}
    parent=${{parent%/*}}
    parent=${{parent:-/}}
  done
  if [ -L "$parent" ] || [ ! -d "$parent" ] || [ ! -r "$parent" ] || [ ! -x "$parent" ] ||
     ! found=$(LC_ALL=C timeout -k 1 {SYSTEMD_LIMIT} find "$parent" -mindepth 1 -maxdepth 1 -name "$entry" -print -quit 2>/dev/null) || [ -n "$found" ]; then
    echo 'Lingering kept. Could not check the account’s linger marker.' >&2
    exit 1
  fi
  # A retry can finish here only when the folder exists and the
  # marker is absent. A missing folder needs both service checks.
  if [ "$parent" = "$dir" ]; then exit 0; fi
fi
rt=/run/user/$uid
for unit in rex.service olo-pool.service; do
  rc=0
  state=$(runuser -u '{u}' -- env XDG_RUNTIME_DIR="$rt" DBUS_SESSION_BUS_ADDRESS="unix:path=$rt/bus" \
    timeout -k 1 {SYSTEMD_LIMIT} systemctl --user is-active "$unit" 2>/dev/null) || rc=$?
  case "$rc:$state" in
    3:inactive|3:failed|4:inactive|4:failed|4:not-found|4:unknown|4:) ;;
    0:*) echo 'Lingering kept: Olo Rex or Token Manager runs as this account.'; exit 1 ;;
    *) echo "Lingering kept. Could not confirm that $unit is stopped." >&2; exit 1 ;;
  esac
done
loginctl disable-linger '{u}'"#
            )
        }
        DeprovisionAction::DisablePodmanSocket { user, .. } => {
            let u = sh_escape(user);
            format!(
                r#"u='{u}'
uid=$(id -u "$u") || exit 0
rt=/run/user/$uid
if [ "$(id -u)" = "$uid" ]; then
  as_u() {{ env XDG_RUNTIME_DIR="$rt" "$@"; }}
else
  as_u() {{ runuser -u "$u" -- env XDG_RUNTIME_DIR="$rt" "$@"; }}
fi
if as_u systemctl --user disable --now podman.socket podman.service \
    >/dev/null 2>&1; then
  echo "turned off $u's podman service, which Set Up had turned on"
elif as_u sh -s <<'{AS_THE_ACCOUNT}'
rm -f "$HOME/.config/systemd/user/sockets.target.wants/podman.socket"
{AS_THE_ACCOUNT}
then
  echo "$u's systemd isn't running: its podman.socket won't start again"
else
  echo "$u's systemd isn't running, and its podman.socket couldn't be removed"
fi"#
            )
        }
        DeprovisionAction::RemoveUserWrappers { target_home, remove_wrapper, remove_oa_link } => {
            let h = sh_escape(target_home);
            let mut cmds = Vec::new();
            if !preview {
                cmds.push("set -eu".into());
            }
            if *remove_wrapper {
                cmds.push(format!("rm -f '{h}/.local/bin/olo-armadad'"));
            }
            if *remove_oa_link {
                cmds.push(format!("if [ -L '{h}/.local/bin/oa' ]; then\n  rm -f '{h}/.local/bin/oa'\nfi"));
            }
            cmds.join("\n")
        }
        DeprovisionAction::RemoveUserStateDir { target_home } => format!("rm -rf '{}/.local/state/olo-armada'", sh_escape(target_home)),
        DeprovisionAction::RemoveSystemBinaries => {
            let mut cmds = Vec::new();
            if !preview {
                cmds.push("set -eu".into());
            }
            cmds.push(format!("rm -f '{INSTALL_CLI_PATH}' '{INSTALL_BIN_PATH}'"));
            cmds.join("\n")
        }
        DeprovisionAction::RemoveBrush => {
            let take = format!("rm -f '{BRUSH}'\nsed -i '\\|^{BRUSH}$|d' /etc/shells");
            if preview {
                take
            } else {
                format!(
                    "set -eu\nif awk -F: -v b='{BRUSH}' '$7 == b {{ found = 1 }} END {{ exit !found }}' /etc/passwd; then\n  echo 'brush stays: an account still signs in to it.'\nelse\n{take}\nfi"
                )
            }
        }
        DeprovisionAction::RemoveSystemReceipt => "rm -rf /etc/olo-agent-armada".into(),
        DeprovisionAction::TakeBackLimits { kernel, accounts, uids } => {
            let mut cmds = vec![format!("set -eu\nH='{LIMITS_HEAD}'\nours() {{ [ -f \"$1\" ] && [ \"$(head -n 1 \"$1\")\" = \"$H\" ]; }}")];
            if *kernel {
                // (A value the host has changed since is no longer Set Up's: left, and said. What
                // another file of the host's sets of those put back is set again, as at its next
                // start.)
                cmds.push(format!(
                    r##"f={LIMITS_SYSCTL}
if ours "$f"; then
  back=""
  for k in $(sed -n 's/^# was: \([^ ]*\) = .*/\1/p' "$f"); do
    was=$(grep -F "# was: $k = " "$f" | head -n 1 | sed 's/.* = //')
    given=$(grep -F "$k = " "$f" | grep -v '^#' | head -n 1 | sed 's/.* = //')
    now=$(cat "/proc/sys/$(printf '%s' "$k" | tr . /)" 2> /dev/null) || continue
    if [ "$now" = "$given" ]; then
      sysctl -q -w "$k=$was" > /dev/null && back="$back $k"
    else
      echo "olo-armada: limits left: $k is $now, not Set Up's $given, and was left as it is"
    fi
  done
  rm -f "$f"
  for k in $back; do
    sysctl -q --system --pattern "^$(printf '%s' "$k" | sed 's/[.]/\\./g')\$" > /dev/null 2>&1 || true
  done
  echo "olo-armada: limits put back:$back"
fi"##
                ));
            }
            for account in accounts {
                cmds.push(format!("l='{}'\n! ours \"$l\" || rm -f \"$l\"", sh_escape(&limits_signins_path(account))));
            }
            if !uids.is_empty() {
                let each = uids.iter().map(|uid| format!("'{}'", sh_escape(&limits_manager_path(uid)))).collect::<Vec<_>>().join(" ");
                cmds.push(format!("for g in {each}; do\n  if ours \"$g\"; then rm -f \"$g\"; rmdir \"${{g%/*}}\" 2> /dev/null || true; fi\ndone\nsystemctl daemon-reload"));
            }
            cmds.join("\n")
        }
        DeprovisionAction::RemoveDedicatedSudoers { user } => format!("rm -f '/etc/sudoers.d/{}'", sh_escape(user)),
        DeprovisionAction::RemoveDedicatedUser { user, delete_home } => {
            let u = sh_escape(user);
            let del_flag = if *delete_home { "-r " } else { "" };
            let mut cmds = Vec::new();
            if !preview {
                cmds.push("set -eu".into());
            }
            if *delete_home {
                cmds.push(format!("daemon_user='{u}'"));
                cmds.push(include_str!("vault_remove.sh").into());
            }
            // (Its lingering first: its own services, its Token Manager among them, end with it.)
            cmds.push(format!("loginctl disable-linger '{u}' 2>/dev/null || true"));
            cmds.push(format!("pkill -TERM -u '{u}' 2>/dev/null || true"));
            cmds.push("sleep 0.5".into());
            cmds.push(format!("pkill -KILL -u '{u}' 2>/dev/null || true"));
            cmds.push(format!("if id -u '{u}' >/dev/null 2>&1; then\n  userdel {del_flag}'{u}'\nfi"));
            cmds.push(format!("if id -u '{u}' >/dev/null 2>&1; then\n  echo 'failed to remove user {u}' >&2; exit 1\nfi"));
            cmds.join("\n")
        }
        DeprovisionAction::VerifyClean { expect_user_removed, dedicated_user, binary } => {
            let mut cmds = Vec::new();
            if !preview {
                cmds.push("set -eu".into());
                cmds.push("export XDG_RUNTIME_DIR=\"${XDG_RUNTIME_DIR:-/run/user/$(id -u)}\"".into());
            }
            let b = sh_escape(binary);
            cmds.push(format!("if [ -e '{b}' ]; then\n  echo '{b} still exists' >&2; exit 1\nfi"));
            cmds.push("if systemctl is-active -q olo-armadad.service 2>/dev/null; then\n  echo 'system olo-armadad.service still active' >&2; exit 1\nfi".into());
            cmds.push("if systemctl --user is-active -q olo-armadad.service \\\n  2>/dev/null; then\n  echo 'user olo-armadad.service still active' >&2; exit 1\nfi".into());
            if *expect_user_removed {
                let u = sh_escape(dedicated_user);
                cmds.push(format!("if id -u '{u}' >/dev/null 2>&1; then\n  echo 'user {u} still exists' >&2; exit 1\nfi"));
            }
            cmds.join("\n")
        }
    }
}

/// Whether root runs Deprovision's `action` ([`step_runs_as_root`]'s, for Deprovision).
fn deprovision_runs_as_root(action: &DeprovisionAction) -> bool {
    match action {
        DeprovisionAction::RemoveSystemService
        | DeprovisionAction::DisableUserLinger { .. }
        | DeprovisionAction::RemoveSystemBinaries
        | DeprovisionAction::RemoveBrush
        | DeprovisionAction::RemoveSystemReceipt
        | DeprovisionAction::RemoveDedicatedSudoers { .. }
        | DeprovisionAction::RemoveDedicatedUser { .. }
        | DeprovisionAction::TakeBackLimits { .. } => true,
        DeprovisionAction::DisablePodmanSocket { as_root, .. } => *as_root,
        DeprovisionAction::RemoveUserService { .. } | DeprovisionAction::RemoveUserWrappers { .. } | DeprovisionAction::RemoveUserStateDir { .. } | DeprovisionAction::VerifyClean { .. } => false,
    }
}

/// [`step_limit`], for a step of Deprovision's.
fn deprovision_limit(action: &DeprovisionAction) -> Duration {
    match action {
        // (systemd gives a service 90 s to stop, unless its unit says otherwise.)
        DeprovisionAction::RemoveSystemService | DeprovisionAction::RemoveUserService { .. } | DeprovisionAction::DisablePodmanSocket { .. } => Duration::from_secs(120),
        // (As long as the files take: a home may hold many gigabytes of builds.)
        DeprovisionAction::RemoveUserStateDir { .. } | DeprovisionAction::RemoveDedicatedUser { .. } => Duration::from_secs(900),
        _ => Duration::from_secs(30),
    }
}

fn run_deprovision_step(runner: &Runner, probe: &HostProbe, action: &DeprovisionAction, sudo_pw: Option<&str>, mut emit: impl FnMut(&str)) -> Result<(), (String, String)> {
    let script = render_deprovision_script(action, false);
    let needs_root = deprovision_runs_as_root(action);
    let timeout = deprovision_limit(action);
    let out = if needs_root { runner.exec_as_root(probe, &script, sudo_pw, None, timeout, &mut emit) } else { runner.exec(&script, None, timeout, &mut emit) }
        .map_err(|e| (olo_kit::words::tr("Command execution failed.").into(), olo_kit::words::of_said(&e)))?;
    check_ok(out)
}

/// Use Set Up's SSH runner against the same host as the people's connection.
/// The caller supplies a key source only. This road has no password fallback.
pub(crate) fn elevation_admin(host: &HostEntry, admin: &str, auth: &SshAuth, payload: crate::elevation::Payload) -> Result<ElevationAdmin, crate::elevation::Failure> {
    use crate::elevation::Failure;
    const GROUP: &str = "/usr/local/libexec/olo-armada/elevation-group.so";
    let (user, name, port) = parse_ssh_address(admin);
    let (_, own_name, own_port) = parse_ssh_address(&host.address);
    let same_host = if host.is_local() { matches!(name.as_str(), "localhost" | "127.0.0.1" | "::1") } else { name == own_name && port == own_port };
    if user.is_empty() || user == DEFAULT_HOST_USER || !same_host {
        return Err(Failure::Admin(olo_kit::words::tr("Use a separate admin account on this host’s SSH address.").into()));
    }
    let keys = match auth {
        SshAuth::Agent { key_fingerprint: None } => crate::transport::elevation_agent_keys()
            .map_err(Failure::Admin)?
            .into_iter()
            .map(|fingerprint| (fingerprint.clone(), SshAuth::Agent { key_fingerprint: Some(fingerprint) }))
            .collect::<Vec<_>>(),
        SshAuth::Agent { key_fingerprint: Some(fingerprint) } => vec![(fingerprint.clone(), auth.clone())],
        SshAuth::OpRef { .. } => vec![(olo_kit::words::tr("Olo Passwords").into(), auth.clone())],
        _ => return Err(Failure::Admin(olo_kit::words::tr("Choose the SSH agent or Olo Passwords.").into())),
    };
    if keys.is_empty() {
        return Err(Failure::Admin(olo_kit::tr!("The SSH agent has no keys to try for {}.", user).to_string()));
    }
    let mut failures = Vec::new();
    for (key, auth) in keys {
        let target = SetupTarget::Remote { address: admin.to_owned(), auth };
        let (runner, _) = match connect_runner(&target, None) {
            Ok(connected) => connected,
            Err(failure) => {
                failures.push(olo_kit::tr!("{} ({}) could not sign in. {}", user, key, failure.output).to_string());
                continue;
            }
        };
        let sudo = runner.exec(PASSWORDLESS_SUDO, None, Duration::from_secs(60), |_| {}).map_err(Failure::Host)?;
        if sudo.exit_code != 0 {
            failures.push(olo_kit::tr!("{} ({}) signed in. The account could not run sudo without a password.", user, key).to_string());
            break;
        }
        let files = format!("sudo -n /bin/sh -c 'test -x {ELEVATION_ENTRY} && test -f {GROUP} && sha256sum {ELEVATION_ENTRY} {GROUP}'");
        let installed = runner.exec(&files, None, Duration::from_secs(60), |_| {}).map_err(Failure::Host)?;
        let mut sums = installed.stdout.lines().filter_map(|line| line.split_ascii_whitespace().next());
        let same_files = installed.exit_code == 0 && sums.next() == Some(payload.helper_sha256) && sums.next() == Some(payload.plugin_sha256);
        if !same_files {
            let install = sh_escape(include_str!("../../../tools/armada-elevation/install.sh"));
            for (operation, digest, bytes) in
                [("helper", payload.helper_sha256, Some(payload.helper)), ("plugin", payload.plugin_sha256, Some(payload.plugin)), ("activate", payload.helper_sha256, None)]
            {
                let second = if operation == "activate" { payload.plugin_sha256 } else { "" };
                let line = format!("sudo -n /bin/sh -c '{install}' -- {operation} {digest} {second}");
                elevation_step(&runner, &line, bytes)?;
            }
        }
        return Ok(ElevationAdmin(runner));
    }
    Err(Failure::Admin(failures.join("\n")))
}

const ELEVATION_ENTRY: &str = "/usr/local/libexec/olo-armada/elevationd";

pub(crate) struct ElevationAdmin(Runner);

impl ElevationAdmin {
    pub(crate) fn grant(&self, run: &olo_armada_proto::ElevationRun) -> Result<(), crate::elevation::Failure> {
        let olo_armada_proto::ElevationRun { pid, start, run, generation, minutes } = run;
        elevation_step(&self.0, &format!("sudo -n {ELEVATION_ENTRY} grant {pid} {start} {run} {minutes} {generation}"), None)
    }
}

fn elevation_step(runner: &Runner, fixed: &str, bytes: Option<&[u8]>) -> Result<(), crate::elevation::Failure> {
    let output = runner.exec(fixed, bytes, Duration::from_secs(60), |_| {}).map_err(crate::elevation::Failure::Host)?;
    if output.exit_code == 0 {
        Ok(())
    } else {
        let detail = output.stderr.trim();
        Err(crate::elevation::Failure::Host(if detail.is_empty() { output.stdout.trim().to_owned() } else { detail.to_owned() }))
    }
}

/// Stage the binary Armada carries, then run one root step on the selected host.
pub(crate) fn set_up_vault(host: Option<&HostEntry>, admin: Option<&crate::elevation::Credentials>, status: &olo_armada_proto::DaemonStatus) -> Result<bool, String> {
    let local = host.is_none_or(HostEntry::is_local);
    let arch = status.arch.as_deref().unwrap_or(std::env::consts::ARCH);
    let binary = find_local_armadad_binary(arch).ok_or_else(|| olo_kit::tr!("This app carries no Armada host program for {}.", arch).to_string())?;
    let digest = file_sha256_hex(&binary)?;
    let cap = std::fs::metadata(&binary).map_err(|e| e.to_string())?.len() + 1;
    let daemon = sh_escape(&status.user);
    let script = format!(
        r#"set -eu
export PATH={SYSTEM_PATH}
umask 077
r=$(mktemp -d /var/tmp/olo-armada-vault-install.XXXXXX)
trap 'rm -rf "$r"' EXIT
if [ "$reader" = 0 ]; then
  timeout -k 1 119 head -c {cap} -- "$src" > "$r/olo-armadad"
else
  account=$(id -nu "$reader")
  timeout -k 1 119 runuser -u "$account" -- cat -- "$src" | head -c {cap} > "$r/olo-armadad"
fi
printf '%s  %s\n' '{digest}' "$r/olo-armadad" | sha256sum -c -
chmod 0700 "$r/olo-armadad"
"$r/olo-armadad" vault-provision '{daemon}'"#
    );
    if local {
        // SAFETY: geteuid has no preconditions.
        let uid = unsafe { libc::geteuid() };
        let script = format!("reader={uid}\nsrc='{}'\n{script}", sh_escape(&binary.to_string_lossy()));
        let output = Command::new("/usr/bin/pkexec").args(["--disable-internal-agent", "/bin/sh", "-c", &script]).output().map_err(|e| e.to_string())?;
        if output.status.code() == Some(126) {
            return Ok(false);
        }
        if !output.status.success() {
            let why = String::from_utf8_lossy(&output.stderr);
            return Err(why.trim().to_owned());
        }
        return Ok(true);
    }
    let host = host.unwrap();
    let admin = admin.ok_or_else(|| olo_kit::words::tr("Choose an admin SSH account to set up the Vault.").to_owned())?;
    let (user, name, port) = parse_ssh_address(&admin.admin);
    let (_, expected, expected_port) = parse_ssh_address(&host.address);
    if user.is_empty() || name != expected || port != expected_port {
        return Err(olo_kit::words::tr("Use an admin account on this host’s SSH address.").into());
    }
    let target = SetupTarget::Remote { address: admin.admin.clone(), auth: admin.auth.clone() };
    let (runner, _) = connect_runner(&target, None).map_err(|failure| format!("{}\n{}", failure.title, failure.output))?;
    let bytes = std::fs::read(binary).map_err(|e| e.to_string())?;
    let output = runner.exec(&remote_upload_script(), Some(&bytes), Duration::from_secs(120), |_| {})?;
    let printed = output.stdout.clone();
    check_ok(output).map_err(|(said, why)| format!("{said}\n{why}"))?;
    let root = format!("reader=${{SUDO_UID:-0}}\nsrc=\"$d/olo-armadad\"\n{script}");
    let root = install_from_upload_script(&printed, &root).ok_or_else(|| olo_kit::words::tr("The upload said no folder of its own.").to_owned())?;
    let result = runner.exec(&format!("sudo -n /bin/sh -c '{}'", sh_escape(&root)), None, Duration::from_secs(180), |_| {});
    if let Some(dir) = printed.lines().map(str::trim).rfind(|line| !line.is_empty()) {
        let _ = runner.exec(&format!("rm -f -- '{}/olo-armadad' && rmdir -- '{}'", sh_escape(dir), sh_escape(dir)), None, Duration::from_secs(10), |_| {});
    }
    check_ok(result?).map_err(|(said, why)| format!("{said}\n{why}"))?;
    Ok(true)
}

#[cfg(test)]
#[path = "test_container.rs"]
mod test_container;
#[cfg(test)]
#[path = "../../../tools/dev/test_live.rs"]
mod test_live;

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use super::*;

    const HANG_GUARD: Duration = Duration::from_secs(60);

    #[test]
    fn two_armada_builds_keep_their_pending_uploads_until_the_apps_close() {
        let root = crate::test_dir::TestDir::new("pending-upload");
        let legacy = root.join("olo-armadad-x86_64-0000000000000000");
        std::fs::write(&legacy, b"earlier app").unwrap();
        let first = DaemonCache::open(&root, "1111111111111111").unwrap();
        let one = cache_daemon(&first, "x86_64", b"first").unwrap();
        let second = DaemonCache::open(&root, "2222222222222222").unwrap();
        let two = cache_daemon(&second, "x86_64", b"second").unwrap();

        // The first plan may wait for confirmation while the second one uploads.
        assert_eq!(std::fs::read(&two).unwrap(), b"second");
        assert_eq!(std::fs::read(&one).unwrap(), b"first");
        drop((first, second));

        let next = DaemonCache::open(&root, "2222222222222222").unwrap();
        assert_eq!(cache_daemon(&next, "x86_64", b"second").unwrap(), two);
        assert!(!one.exists());
        assert_eq!(std::fs::read(&legacy).unwrap(), b"earlier app");
    }

    #[test]
    fn key_panel_selects_the_current_file_and_skips_missing_paths() {
        use olo_kit::{
            View,
            file_panel::{self, PanelMsg, PanelResult},
            lint,
        };
        use std::sync::mpsc;
        const TEST: &str = "host_setup::tests::key_panel_selects_the_current_file_and_skips_missing_paths";
        let mut folder = None;
        if lint::own_program_with(TEST, |child| {
            let home = folder.insert(crate::test_dir::TestDir::new("key-panel"));
            for dir in [".ssh", "My keys"] {
                std::fs::create_dir(home.join(dir)).unwrap();
                std::fs::write(home.join(dir).join("sample"), "fixture").unwrap();
            }
            child.env_clear().current_dir(&**home).env("HOME", &**home).env("TMPDIR", &**home);
        })
        .is_some()
        {
            return;
        }
        let _lint = lint::Lint::new();
        let home = olo_xdg::home_dir().unwrap();
        let custom = home.join("My keys/sample");
        for (field, expected) in [("~/.ssh/sample", Some(home.join(".ssh/sample"))), (custom.to_str().unwrap(), Some(custom.clone())), ("~/missing/sample", None), ("~/My keys", None)] {
            let (send, result) = mpsc::channel();
            let panel = file_panel::show("Choose a Private Key", key_file_panel(&home, field), move |a| send.send(a).unwrap());
            let (ready, listed) = mpsc::channel();
            panel.update(move |v, _| v.at_rest(Box::new(move || ready.send(()).unwrap())));
            listed.recv_timeout(lint::DRAWN_GUARD).expect("the panel lists its folder");
            let open = lint::drawn(&panel, |cx| olo_kit::agent::tree(cx).nodes.into_iter().find(|n| n.role == "Button" && n.name.as_deref() == Some("Open")).unwrap().enabled);
            assert_eq!(open, expected.is_some(), "{field}");
            panel.update(move |v, cx| v.message(if open { PanelMsg::Ok } else { PanelMsg::Cancel }, cx));
            let answer = result.recv_timeout(lint::DRAWN_GUARD).expect("the panel answers");
            if let Some(path) = expected {
                assert_eq!(answer.result, PanelResult::Chosen(path));
            } else {
                assert_eq!(answer.dir, home.join(".ssh"));
            }
        }
    }

    #[test]
    fn an_invalid_admin_choice_reports_the_reason_in_german() {
        use crate::elevation::{Failure, Payload};
        if !crate::projects::test_host::alone_in("de", "host_setup::tests::an_invalid_admin_choice_reports_the_reason_in_german") {
            return;
        }
        olo_kit::words::set("de");
        let host: HostEntry = serde_json::from_value(serde_json::json!({"id":"here", "label":"Here", "address":"local"})).unwrap();
        let payload = Payload { helper: &[], helper_sha256: "", plugin: &[], plugin_sha256: "" };
        // Auto is unsupported here. Both refusals come before a key or host lookup.
        for (address, expected) in [("admin@elsewhere.invalid", "separates Administratorkonto"), ("admin@localhost", "Wählen Sie den SSH-Agenten")] {
            let Err(Failure::Admin(why)) = elevation_admin(&host, address, &SshAuth::Auto, payload) else { panic!("expected an admin choice refusal") };
            assert!(why.contains(expected), "{why}");
        }
    }

    #[test]
    fn setup_checks_the_service_account_and_retries_only_missing_programs() {
        let mut probe = sample_probe(false);
        let mut steps = vec![];
        // Login has all four, but this service only confirmed Pi.
        probe.program_account = DEFAULT_HOST_USER.into();
        probe.verified_programs = vec!["pi".into()];
        add_program_steps(&probe, SetupMode::DedicatedUser, &mut steps, [true; 4]);
        assert_eq!(steps.len(), 3);
        let step = steps.iter().find(|s| s.id == "install-codex").unwrap();
        assert!(step.preview_cmd.contains(DEFAULT_HOST_USER));
        assert!(step.preview_cmd.contains("CODEX_NON_INTERACTIVE=1"));
        let cmd = render_step_script(&step.action, false, false);
        assert!(cmd.starts_with("runuser -u "));
        assert!(!cmd.contains("curl"));
        probe.verified_programs.push("codex".into());
        add_program_steps(&probe, SetupMode::DedicatedUser, &mut steps, [false, true, false, true]);
        assert!(steps.is_empty());
        add_program_steps(&probe, SetupMode::LoginUser, &mut steps, [false, true, false, false]);
        assert_eq!(steps.len(), 1);
        assert!(steps[0].preview_cmd.contains("sam"));
        assert!(!steps[0].needs_root);
        add_program_steps(&probe, SetupMode::LoginUser, &mut steps, [false; 4]);
        assert!(steps.is_empty());
    }

    fn sample_probe(is_local: bool) -> HostProbe {
        HostProbe {
            is_local,
            os: "Linux".into(),
            arch: "x86_64".into(),
            distro: "Ubuntu 24.04.2 LTS".into(),
            has_systemd: true,
            login_user: "sam".into(),
            login_home: "/home/sam".into(),
            login_uid: 1000,
            is_root: false,
            has_sudo: true,
            passwordless_sudo: true,
            detected_server_ip: if is_local { None } else { Some("203.0.113.7".into()) },
            fetcher: Some(Fetcher::Curl),
            armadad_installed_path: None,
            armadad_sha256: None,
            running_sha256: None,
            running_release: None,
            account_secrets: Vec::new(),
            account_keys_unnamed: 0,
            account_ssh_unlooked: 0,
            account_temp: None,
            temp_clean_days: None,
            pkg_manager: Some("dnf".into()),
            screen_libs: true,
            brush_installed: true,
            dedicated_shell: Some(BRUSH.into()),
            oa_installed: false,
            dedicated_user_exists: false,
            dedicated_key_authorized: false,
            dedicated_keys_unread: false,
            dedicated_linger: true,
            quic_wrapper_ready: false,
            linger_enabled: false,
            service_active: false,
            service_enabled: false,
            service_unbounded: false,
            service_start_limited: false,
            daemon_healthy: false,
            daemon_unseen: false,
            rex_detected: true,
            program_account: String::new(),
            verified_programs: Vec::new(),
            installed_clis: vec!["claude".into(), "codex".into(), "agy".into(), "pi".into()],
            authenticated_pubkey: Some("ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAITestKey sam@workstation".into()),
            local_binary_path: None,
            existing_receipt: None,
            agents_sudo: AgentsSudo::None,
            containers: ContainersProbe::default(),
            agent_screens_desktop: AgentScreensDesktop::Absent,
            carried_helper_present: false,
            any_helper_present: false,
            helper_release: None,
            host_pool: HostPoolProbe::default(),
            limits: LimitsProbe::default(),
        }
    }

    fn sample_req(target: SetupTarget, mode: SetupMode) -> SetupRequest {
        SetupRequest {
            host_id: None,
            label: "Build Server".into(),
            target,
            mode,
            take_back_sudo: false,
            sudo_kept: false,
            containers: false,
            user: LocalUserConfig { handle: "sam".into(), email: "sam@example.com".into(), display_name: "Sam".into() },
            ssh_keys: false,
        }
    }

    /// The host's limits on open files and file watches (request 84; Ben: "make the file limits
    /// unlimited everywhere"): a stock host is given Set Up's step for them, as root, before the
    /// daemon's unit, with Olo's numbers; every program starts with Olo's number, never the
    /// host's, and may have more only where the host's own settings give more (the lead's
    /// ruling: a host saying infinity, or a billion, would start every agent and tool with a
    /// billion); a host that has it all is given no step; where the kernel's ceiling is lower
    /// than Olo's, nothing is given above it (a sign-in whose limits can't be set is refused,
    /// or starts with less); and where Set Up can't act as root, it sets up all the same,
    /// Confirm saying what isn't raised.
    #[test]
    fn set_up_raises_what_a_host_has_less_of_and_nothing_past_its_kernels_ceiling() {
        let limits = |said: &str| parse_probe_output(&format!("USER=sam\nUID=1000\n{said}"), false, None).limits;
        let stock = "LIM_fs.inotify.max_user_instances=128\nLIM_fs.inotify.max_user_watches=524288\nLIM_fs.inotify.max_queued_events=16384\nLIM_fs.file-max=9223372036854775807\nLIM_fs.nr_open=1073741816\nLIM_PRLIMIT=1\n\
                     LIM_UNIT=1024 524288\nLIM_DEFAULT=524288\nLIM_DAEMON=524288 524288\nLIM_MANAGER=524288 524288\nLIM_MANAGER_UNIT=1024 524288\nLIM_SIGNINS=0 0\n";
        let remote = || SetupTarget::Remote { address: "sam@203.0.113.7".into(), auth: SshAuth::Auto };
        let req = sample_req(remote(), SetupMode::DedicatedUser);
        let plan = |limits: LimitsProbe| plan_setup(&HostProbe { limits, ..sample_probe(false) }, &req).unwrap();
        let at = |steps: &[SetupStep], id: &str| steps.iter().position(|s| s.id == id);
        let unit_files = |steps: &[SetupStep]| steps.iter().find_map(|s| if let StepAction::InstallDedicatedService { files, most, .. } = s.action { Some((files, most)) } else { None });
        let raise_of = |steps: &[SetupStep]| steps.iter().find(|s| s.id == "file-limits").cloned();

        let steps = plan(limits(stock));
        let raise = raise_of(&steps).expect("a stock host was offered no step for its limits");
        assert!(raise.needs_root && at(&steps, "file-limits") < at(&steps, "systemd-system") && at(&steps, "systemd-system").is_some(), "{:?}", steps.iter().map(|s| s.id).collect::<Vec<_>>());
        let wanted =
            StepAction::RaiseLimits { user: DEFAULT_HOST_USER.into(), as_dedicated: true, kernel: true, daemon: Some(1_048_576), manager: Some(1_048_576), signins: Some(1_048_576), files: 1_048_576 };
        assert_eq!(raise.action, wanted);
        for number in ["fs.inotify.max_user_instances=2147483647", "fs.inotify.max_user_watches=2147483647", "fs.inotify.max_queued_events=1048576", "fs.file-max=9223372036854775807", "n=1048576"] {
            assert!(raise.preview_cmd.contains(number), "{number} not in:\n{}", raise.preview_cmd);
        }
        assert_eq!(unit_files(&steps), Some((1_048_576, 1_048_576)));

        // A host that says infinity for every unit and every sign-in: what starts, starts with
        // Olo's number, and may have up to the kernel's ceiling; a daemon that runs with more
        // keeps it.
        let infinity = "LIM_fs.inotify.max_user_instances=2147483647\nLIM_fs.inotify.max_user_watches=2147483647\nLIM_fs.inotify.max_queued_events=4194304\nLIM_fs.file-max=9223372036854775807\nLIM_fs.nr_open=1073741816\nLIM_PRLIMIT=1\n\
                        LIM_UNIT=infinity infinity\nLIM_DEFAULT=infinity\nLIM_DAEMON=1073741816 1073741816\nLIM_MANAGER=1073741816 1073741816\nLIM_MANAGER_UNIT=infinity infinity\nLIM_SIGNINS=unlimited unlimited\n";
        let steps = plan(limits(infinity));
        let raise = raise_of(&steps).expect("sign-ins that would start with a billion open files were offered no step");
        assert_eq!(
            raise.action,
            StepAction::RaiseLimits { user: DEFAULT_HOST_USER.into(), as_dedicated: true, kernel: false, daemon: None, manager: None, signins: Some(1_073_741_816), files: 1_048_576 }
        );
        assert!(raise.preview_cmd.contains("soft nofile $n") && raise.preview_cmd.contains("hard nofile $h") && raise.preview_cmd.contains("h=1073741816"), "{}", raise.preview_cmd);
        assert!(raise.detail.contains("this host\u{2019}s own settings give"), "{}", raise.detail);
        assert_eq!(unit_files(&steps), Some((1_048_576, 1_073_741_816)), "the daemon's unit starts it with other than Olo's number");

        // Set up so already: no step, and the daemon's unit keeps the host's more.
        let set_up = "LIM_fs.inotify.max_user_instances=2147483647\nLIM_fs.inotify.max_user_watches=2147483647\nLIM_fs.inotify.max_queued_events=1048576\nLIM_fs.file-max=9223372036854775807\nLIM_fs.nr_open=1073741816\nLIM_PRLIMIT=1\n\
                      LIM_UNIT=1048576 2000000\nLIM_DEFAULT=2000000\nLIM_DAEMON=1048576 2000000\nLIM_MANAGER=2000000 2000000\nLIM_MANAGER_UNIT=1048576 2000000\nLIM_SIGNINS=1048576 2000000\n";
        let steps = plan(limits(set_up));
        assert_eq!(at(&steps, "file-limits"), None, "a host set up for Olo's limits was offered a step for them");
        assert_eq!(unit_files(&steps), Some((1_048_576, 2_000_000)), "the daemon's unit allowed it less than the host gives every unit");

        let steps = plan(limits(&stock.replace("LIM_fs.nr_open=1073741816", "LIM_fs.nr_open=524288")));
        let raise = raise_of(&steps).expect("a host whose sign-ins have no limit of Olo's was offered no step");
        let low = StepAction::RaiseLimits { user: DEFAULT_HOST_USER.into(), as_dedicated: true, kernel: true, daemon: None, manager: None, signins: Some(524_288), files: 524_288 };
        assert_eq!(raise.action, low, "more than the kernel's ceiling given");
        assert_eq!(unit_files(&steps), Some((524_288, 524_288)));

        let own = HostProbe {
            has_sudo: false,
            passwordless_sudo: false,
            armadad_installed_path: Some(INSTALL_BIN_PATH.into()),
            oa_installed: true,
            linger_enabled: true,
            limits: limits(stock),
            ..sample_probe(false)
        };
        let steps = plan_setup(&own, &sample_req(remote(), SetupMode::LoginUser)).expect("a host Set Up can't be root on wasn't set up");
        assert_eq!(at(&steps, "file-limits"), None);
        let line = own.limits_unraised_line().expect("Confirm says nothing of the limits not raised");
        assert!(line.contains("524,288 open files"), "{line}");
    }

    #[test]
    fn remote_dedicated_plan_includes_user_binary_quic_service_and_verify() {
        let probe = sample_probe(false);
        let req = sample_req(SetupTarget::Remote { address: "sam@203.0.113.7".into(), auth: SshAuth::Auto }, SetupMode::DedicatedUser);
        let steps = plan_setup(&probe, &req).unwrap();
        let ids: Vec<&str> = steps.iter().map(|s| s.id).collect();
        assert_eq!(ids, vec!["dedicated-user", "install-binary", "quic-wrapper", "systemd-system", "verify-daemon"]);
        assert!(!probe.needs_sudo_password(&steps));
        // QUIC wrapper binds strictly to detected SSH server IP, never 0.0.0.0.
        let quic = steps.iter().find(|s| s.id == "quic-wrapper").unwrap();
        assert!(matches!(&quic.action, StepAction::InstallQuicWrapper { bind_ip, .. } if bind_ip == "203.0.113.7"));
        assert!(quic.detail.contains("203.0.113.7:0"));
    }

    #[test]
    fn login_user_plan_never_touches_authorized_keys_and_enables_linger() {
        let mut probe = sample_probe(false);
        probe.passwordless_sudo = false;
        let req = sample_req(SetupTarget::Remote { address: "sam@203.0.113.7".into(), auth: SshAuth::Auto }, SetupMode::LoginUser);
        let steps = plan_setup(&probe, &req).unwrap();
        let ids: Vec<&str> = steps.iter().map(|s| s.id).collect();
        assert_eq!(ids, vec!["install-binary", "quic-wrapper", "enable-linger", "systemd-user", "verify-daemon"]);
        assert!(probe.needs_sudo_password(&steps));
        assert!(steps.iter().all(|s| !s.preview_cmd.contains("authorized_keys")));
    }

    /// A host with an older build, installed and running, is updated so that nothing asks
    /// an older `oa` or an older daemon: every step that runs `oa` comes after the step that
    /// puts this build's there, and runs it by its path; and `~/tmp`'s step, the one that
    /// asks the daemon (`oa temp clean`, unknown to a daemon from before), comes after the
    /// running daemon is switched (`reload-daemon`). The same where the file is already ours
    /// and the daemon running isn't: switched (nothing switched it, and its `~/tmp` step met
    /// the older daemon). A daemon running ours isn't switched.
    #[test]
    fn every_step_that_asks_oa_asks_this_builds_and_its_daemon() {
        let dir = crate::test_dir::TestDir::new("setup-plan");
        let carried = dir.join("olo-armadad");
        std::fs::write(&carried, b"this build").unwrap();
        let ours = file_sha256_hex(&carried).unwrap();
        let older = "0".repeat(64);
        let mut probe = sample_probe(false);
        probe.local_binary_path = Some(carried);
        probe.armadad_installed_path = Some(INSTALL_BIN_PATH.into());
        probe.oa_installed = true;
        (probe.service_active, probe.service_enabled, probe.service_unbounded, probe.service_start_limited, probe.daemon_healthy) = (true, true, true, true, true);
        probe.quic_wrapper_ready = true;
        probe.temp_clean_days = None;
        probe.account_temp = Some(AccountTempProbe::Missing);
        let req = sample_req(SetupTarget::Remote { address: "sam@203.0.113.7".into(), auth: SshAuth::Auto }, SetupMode::DedicatedUser);
        let asks_oa = |script: &str| script.contains(INSTALL_CLI_PATH) || script.split(|c: char| !(c.is_alphanumeric() || c == '/' || c == '-' || c == '_')).any(|word| word == "oa");
        for (installed, running, why) in [(older.clone(), older.clone(), "an older build installed and running"), (ours.clone(), older.clone(), "ours installed, an older one running")] {
            let mut probe = probe.clone();
            (probe.armadad_sha256, probe.running_sha256) = (Some(installed), Some(running));
            let steps = plan_setup(&probe, &req).unwrap();
            let ids: Vec<&str> = steps.iter().map(|s| s.id).collect();
            let at = |id: &str| ids.iter().position(|s| *s == id);
            let (switched, cleaned) = (at("reload-daemon").unwrap_or_else(|| panic!("{why}: its daemon isn't switched: {ids:?}")), at("temp-clean").expect("~/tmp's step"));
            assert!(switched < cleaned, "{why}: ~/tmp's step asks the daemon before it is switched: {ids:?}");
            for (n, step) in steps.iter().enumerate() {
                let script = render_step_script(&step.action, probe.is_local, false);
                if step.id == "install-binary" || !asks_oa(&script) {
                    continue;
                }
                assert!(at("install-binary").is_none_or(|i| i < n), "{why}: `{}` runs `oa` before this build's is put there: {ids:?}", step.id);
                let bare = script.replace(INSTALL_CLI_PATH, "");
                assert!(!asks_oa(&bare), "{why}: `{}` runs whatever `oa` PATH finds first:\n{script}", step.id);
            }
        }
        // (A daemon running ours: nothing to switch.)
        probe.armadad_sha256 = Some(ours.clone());
        probe.running_sha256 = Some(ours);
        assert!(!plan_setup(&probe, &req).unwrap().iter().any(|s| s.id == "reload-daemon"));
    }

    #[test]
    fn already_configured_local_host_produces_empty_plan() {
        let mut probe = sample_probe(true);
        probe.armadad_installed_path = Some(INSTALL_BIN_PATH.into());
        probe.oa_installed = true;
        probe.linger_enabled = true;
        probe.service_active = true;
        probe.service_enabled = true;
        probe.service_unbounded = true;
        probe.service_start_limited = true;
        probe.daemon_healthy = true;
        let req = sample_req(SetupTarget::Local, SetupMode::LoginUser);
        let steps = plan_setup(&probe, &req).unwrap();
        assert!(steps.is_empty());
    }

    /// `~/tmp` is cleaned by age only once the plan a person reads has said what is in it (a
    /// person's files, perhaps): a host whose daemon has no days chosen gets the step, its
    /// line naming what is there; one whose days were chosen, or whose `~/tmp` can't be used,
    /// gets none (Ben, 2026-12-08: "yes clean ~/tmp by age"; the lead: nothing a person kept
    /// is removed unseen).
    #[test]
    fn tmp_is_cleaned_by_age_only_after_the_plan_says_what_is_there() {
        let mut probe = sample_probe(true);
        probe.armadad_installed_path = Some(INSTALL_BIN_PATH.into());
        probe.oa_installed = true;
        probe.linger_enabled = true;
        probe.service_active = true;
        probe.service_enabled = true;
        probe.service_unbounded = true;
        probe.service_start_limited = true;
        probe.daemon_healthy = true;
        let req = sample_req(SetupTarget::Local, SetupMode::LoginUser);
        let said = |temp: &str, days: &str| {
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
            let account = base64::engine::general_purpose::STANDARD.encode(format!("ACCOUNT_TEMP={}\n", temp.replace("NOW-41D", &(now - 41 * 86_400 - 60).to_string())));
            let raw = format!("ACCOUNT_SAID={account}\nTEMP_CLEAN_DAYS={days}\n");
            let read = parse_probe_output(&raw, true, None);
            let mut probe = probe.clone();
            (probe.account_temp, probe.temp_clean_days) = (read.account_temp, read.temp_clean_days);
            plan_setup(&probe, &req).unwrap().into_iter().map(|s| (s.id, s.detail, s.preview_cmd)).collect::<Vec<_>>()
        };
        let steps = said("folder\t3\tNOW-41D", "");
        assert_eq!(steps.len(), 1, "{steps:?}");
        let (id, line, cmd) = &steps[0];
        assert_eq!(*id, "temp-clean");
        assert!(line.contains("~/tmp holds 3 files now, a person\u{2019}s perhaps. The oldest was last changed 41 days ago.") && line.contains("files unused for 30 days are removed from ~/tmp, whoever\u{2019}s they are"), "{line}");
        assert!(cmd.contains("temp clean --if-unset --days 30"), "{cmd}");
        assert!(said("missing", "")[0].1.contains("isn\u{2019}t there yet"));
        assert!(said("folder\t3\tNOW-41D", "30").is_empty(), "days chosen: nothing planned");
        assert!(said("folder\t3\tNOW-41D", "0").is_empty(), "everything kept, as chosen: nothing planned");
        assert!(said("link", "").is_empty(), "a link is never cleaned through");
        assert!(said("", "").is_empty(), "a home that couldn't be read: nothing planned");
    }

    /// Set Up's look in `~/tmp` as it runs on a host (the probe's own shell, what it reads as the
    /// account, run here on three homes, the account's entry a `getent` of the test's): a new
    /// host's agents' account, not made yet, holds nothing of a person's, so its
    /// clean is planned after the daemon's steps (the lead's FIX 3 of ARMADA-HOST-15 B: it was
    /// planned for no new host, whose `~/tmp` was then never cleaned); a home that can't be
    /// entered plans nothing and says so; a count cut short says "over". A walk its limit ended
    /// in the middle of a line, or one that couldn't read a folder, was given as a whole count,
    /// its oldest file from 1970, or as an empty folder (issue #260's review).
    #[test]
    fn a_new_hosts_tmp_is_cleaned_by_age_and_a_home_not_looked_in_is_said() {
        use std::os::unix::fs::PermissionsExt as _;
        let script = probe_script(SetupMode::DedicatedUser, None);
        let opened = format!("<<'{AS_THE_ACCOUNT}'\n");
        let start = script.find(&opened).unwrap() + opened.len();
        let reads = &script[start..start + script[start..].find(&format!("\n{AS_THE_ACCOUNT}\n")).unwrap()];
        let me = String::from_utf8(Command::new("id").arg("-un").output().unwrap().stdout).unwrap().trim().to_owned();
        let base = crate::test_dir::TestDir::new("setup-tmp");
        // (The account's entry, `getent passwd`'s: the home the look is to read.)
        std::fs::create_dir_all(base.join("bin")).unwrap();
        let looked = |home: &Path| {
            std::fs::write(base.join("bin/getent"), format!("#!/bin/sh\nprintf '%s:x:1000:1000::%s:/bin/sh\\n' \"$2\" '{}'\n", home.display())).unwrap();
            std::fs::set_permissions(base.join("bin/getent"), std::fs::Permissions::from_mode(0o755)).unwrap();
            let path = format!("{}:{}", base.join("bin").display(), std::env::var("PATH").unwrap_or_default());
            let out = Command::new("sh").args(["-c", reads, "sh", &me, ""]).env("PATH", path).output().unwrap();
            let said = String::from_utf8(out.stdout).unwrap();
            said.lines().find_map(|l| l.strip_prefix("ACCOUNT_TEMP=")).map(|t| format!("{t}\n")).unwrap_or_default()
        };
        std::fs::create_dir_all(base.join("home/tmp/sub")).unwrap();
        std::fs::write(base.join("home/tmp/a"), b"x").unwrap();
        std::fs::write(base.join("home/tmp/sub/b"), b"x").unwrap();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        let then = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(now - 41 * 86_400 - 60);
        std::fs::File::options().write(true).open(base.join("home/tmp/sub/b")).unwrap().set_modified(then).unwrap();

        assert_eq!(looked(&base.join("not-made-yet")).trim(), "missing");
        let said = looked(&base.join("home"));
        assert_eq!(AccountTempProbe::parse(said.trim_end_matches('\n'), now), Some(AccountTempProbe::Folder { files: 2, oldest_days: Some(41), cut_short: false }), "{said:?}");
        // (The walk as `find` leaves it where it doesn't end well: what it wrote, and its status.)
        let whole = "PATH=${PATH#*:} find \"$@\"";
        let part = format!("{whole} | head -c 30");
        let ends = [(part.as_str(), 124, 1), (part.as_str(), 137, 1), (whole, 1, 2), ("", 1, 0)];
        let found = ends.map(|(wrote, status, _)| {
            std::fs::write(base.join("bin/find"), format!("#!/bin/sh\n{wrote}\nexit {status}\n")).unwrap();
            std::fs::set_permissions(base.join("bin/find"), std::fs::Permissions::from_mode(0o755)).unwrap();
            AccountTempProbe::parse(looked(&base.join("home")).trim_end_matches('\n'), now).unwrap()
        });
        assert_eq!(found, ends.map(|(_, _, files)| AccountTempProbe::Folder { files, oldest_days: None, cut_short: true }));
        for (found, (_, _, files)) in found.iter().zip(ends) {
            let line = found.plan_line();
            assert!(line.contains("holds over") == (files > 0) && !line.contains("oldest") && !line.contains("empty"), "{line}");
        }
        std::fs::remove_file(base.join("bin/find")).unwrap();
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } != 0 {
            std::fs::create_dir(base.join("shut")).unwrap();
            std::fs::set_permissions(base.join("shut"), std::fs::Permissions::from_mode(0o000)).unwrap();
            let said = looked(&base.join("shut"));
            std::fs::set_permissions(base.join("shut"), std::fs::Permissions::from_mode(0o700)).unwrap();
            assert_eq!(said, format!("unreadable\t{me}\n"));
        } else {
            eprintln!("run as root, who enters every home: a home that can't be entered isn't seen here");
        }

        let req = sample_req(SetupTarget::Local, SetupMode::DedicatedUser);
        let planned = |temp: &str| {
            let mut probe = sample_probe(true);
            probe.account_temp = AccountTempProbe::parse(temp, now);
            (plan_setup(&probe, &req).unwrap().into_iter().map(|s| (s.id, s.detail)).collect::<Vec<_>>(), probe)
        };
        let (steps, _) = planned("missing");
        let ids: Vec<&str> = steps.iter().map(|(id, _)| *id).collect();
        assert_eq!(ids.last(), Some(&"temp-clean"), "{ids:?}");
        assert!(ids.contains(&"verify-daemon"), "planned after the daemon's steps: {ids:?}");
        let (steps, probe) = planned(&format!("unreadable\t{me}"));
        assert!(!steps.iter().any(|(id, _)| *id == "temp-clean"), "a home that can't be looked in: nothing planned");
        let line = probe.account_temp.as_ref().and_then(|t| t.unread_line(SetupMode::DedicatedUser)).unwrap();
        assert!(line.starts_with(&format!("Couldn\u{2019}t look in ~/tmp: {me} can\u{2019}t enter the home of the agents\u{2019} account")), "{line}");
        let (steps, _) = planned("folder\t5000\t\tcut");
        assert!(steps.iter().any(|(id, line)| *id == "temp-clean" && line.contains("~/tmp holds over 5000 files now")), "{steps:?}");
    }

    /// A folder of commands for a part of the probe's run here, alone: the test's fakes (`id`
    /// says who signed in is sam, uid 1000, and that the agents' account is there; `sudo`
    /// refuses; `getent` gives the account `home`) and the commands it reads with, linked.
    fn probe_bin(base: &Path, home: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt as _;
        let bin = base.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let fake = |name: &str, body: String| {
            std::fs::write(bin.join(name), format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(bin.join(name), std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        fake("id", "case \"$1\" in -un) echo sam ;; -u) echo 1000 ;; esac".into());
        fake("sudo", "exit 1".into());
        fake("getent", format!("printf '%s:x:1000:1000::%s:/bin/sh\\n' \"$2\" '{}'", home.display()));
        for tool in ["sh", "env", "cut", "grep", "head", "base64", "tr", "stat", "find", "timeout", "awk", "readlink", "wc", "mkdir", "chmod", "touch"] {
            let real = ["/usr/bin", "/bin"].iter().map(|d| Path::new(d).join(tool)).find(|p| p.exists()).unwrap_or_else(|| panic!("no {tool} here"));
            std::os::unix::fs::symlink(real, bin.join(tool)).unwrap();
        }
        bin
    }

    /// The probe's part for the agents' account as the probe runs it (from `as_agents` to the
    /// line that ends what it said), with `body` in place of what it reads as the account where
    /// given, run with `bin`'s commands alone (who signed in can't sudo: it reads as who signed
    /// in): what it printed.
    fn account_part_said(base: &Path, bin: &Path, body: Option<&str>) -> String {
        let script = probe_script(SetupMode::DedicatedUser, None);
        let start = script.find("as_agents() {").unwrap();
        let ends = "\nfi\necho\n";
        let mut part = script[start..start + script[start..].find(ends).unwrap() + ends.len()].to_owned();
        if let Some(body) = body {
            let opened = format!("<<'{AS_THE_ACCOUNT}'\n");
            let from = part.find(&opened).unwrap() + opened.len();
            let to = from + part[from..].find(&format!("\n{AS_THE_ACCOUNT}\n")).unwrap();
            part.replace_range(from..to, body);
        }
        let out = Command::new("/bin/sh").args(["-c", &part]).current_dir(base).env_clear().env("PATH", bin).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    }

    /// A host of the test's own, for a whole probe or a step's account part: the commands they
    /// ask are stand-ins that write down each asking, its files are under one folder, and who
    /// signed in is sam, whose sudo asks nothing (`no-sudo`: it does nothing without a password;
    /// `who`: another who signed in). Nothing of this computer's is asked.
    struct FakeHost {
        dir: crate::test_dir::TestDir,
        bin: PathBuf,
    }

    impl FakeHost {
        /// Set up as an earlier Set Up left it, with both accounts' services, a running daemon,
        /// `helpers` copies of Olo's helper (the newest of release v2026.12.`helpers`), Token
        /// Manager's program there (v2026.12.20) and not running.
        fn new(name: &str, helpers: u32) -> Self {
            let dir = crate::test_dir::TestDir::new(name);
            let bin = dir.join("bin");
            let host = Self { bin: bin.clone(), dir };
            std::fs::create_dir_all(&bin).unwrap();
            for tool in ["sh", "env", "cut", "grep", "head", "tail", "base64", "tr", "find", "awk", "readlink", "wc", "sed", "cat", "ls", "sha256sum", "true"] {
                let real = ["/usr/bin", "/bin"].iter().map(|d| Path::new(d).join(tool)).find(|p| p.exists()).unwrap_or_else(|| panic!("no {tool} here"));
                std::os::unix::fs::symlink(real, bin.join(tool)).unwrap();
            }
            let at = host.dir.display().to_string();
            host.file("who", "sam");
            host.program("bin/id", &format!("who=${{AS:-$(cat '{at}/who')}}\ncase \"$1:$2\" in -un:) echo \"$who\" ;; -u:{DEFAULT_HOST_USER}) echo 1001 ;; -u:) if [ \"$who\" = root ]; then echo 0; else echo 1000; fi ;; -u:*) echo 1000 ;; -Gn:*) echo sam ;; esac"));
            host.program("bin/stat", &format!("echo \"${{AS:-$(cat '{at}/who')}}\""));
            host.program("bin/uname", "case \"$1\" in -m) echo x86_64 ;; *) echo Linux ;; esac");
            host.program("bin/getent", &format!("printf '%s:x:1000:1000::%s:/bin/sh\\n' \"$2\" \"{at}/home/$2\""));
            host.program("bin/ldconfig", "");
            // (Each takes a limit off or on for what it starts: a limit outside sudo can't end
            // what sudo runs, and here it isn't counted as one.)
            host.program(
                "bin/sudo",
                &(format!("if [ -e '{at}/no-sudo' ]; then exit 1; fi\n")
                    + "while :; do case \"$1\" in -n|-H) shift ;; -u) shift 2 ;; *) break ;; esac; done\nunset LIMITED; BY_SUDO=1; export BY_SUDO\nexec \"$@\""),
            );
            host.program("bin/runuser", "AS=$2; export AS; shift 3\nexec \"$@\"");
            host.program(
                "bin/timeout",
                &format!(
                    "k=0; if [ \"$1\" = -k ]; then k=$2; shift 2; fi\nn=$1; shift\necho \"limit $((n + k)) $*\" >> '{at}/asked'\nif [ -s '{at}/stuck' ]; then case \"$*\" in *\"$(cat '{at}/stuck')\"*) exit 124 ;; esac; fi\nLIMITED=1; export LIMITED\nexec \"$@\""
                ),
            );
            host.asked_program(
                "bin/systemctl",
                "systemctl",
                &format!(
                    r#"if [ -e '{at}/root-alone-asks' ] && [ -z "$BY_SUDO" ]; then exit 1; fi
of=system; units=; props=; value=
while [ "$#" -gt 0 ]; do case "$1" in
  --user) of=user ;; --value) value=1 ;; -p) props="$props $2"; shift ;; show|is-active) verb=$1 ;; *) units="$units $1" ;;
esac; shift; done
if [ "$verb" = is-active ]; then
  rc=4
  for u in $units; do
    f="{at}/units/$of/$u"
    if [ ! -f "$f" ]; then echo inactive; continue; fi
    state=$(sed -n 's/^ActiveState=//p' "$f")
    echo "$state"
    case "$state" in active|reloading|refreshing) rc=0 ;; *) [ "$rc" = 0 ] || rc=3 ;; esac
  done
  exit "$rc"
fi
if [ -z "$units" ]; then echo 524288; exit 0; fi
first=1
for u in $units; do
  [ -n "$first" ] || echo; first=
  f="{at}/units/$of/$u"; [ -e "$f" ] || f='{at}/units/none'
  while IFS= read -r line; do for p in $props; do case "$line" in "$p="*) printf '%s\n' "${{line#"${{value:+$p=}}"}}" ;; esac; done; done < "$f"
done"#
                ),
            );
            host.asked_program("bin/loginctl", "loginctl", "echo yes");
            host.asked_program("usr/local/bin/oa", "oa", &format!("case \"$*\" in 'status --json') cat '{at}/status' ;; 'provider inspect-programs') printf 'claude\\ncodex\\n' ;; esac"));
            host.asked_program("usr/local/libexec/olo-armada/elevationd", "elevationd", "");
            // (In no order systemd promises, and the account's manager as `user@UID.service`.)
            let me = std::process::id();
            let ours = format!("MainPID={me}\nTasksMax=infinity\nStartLimitBurst={START_LIMIT_BURST}\nLimitNOFILE=2000000\nLimitNOFILESoft=1048576\nUnitFileState=enabled\nActiveState=active\n");
            host.file("units/system/olo-armadad.service", &ours);
            host.file("units/user/olo-armadad.service", &ours);
            host.file("units/user/olo-pool.service", "MainPID=0\nUnitFileState=enabled\nActiveState=active\n");
            for uid in [1000, 1001] {
                host.file(&format!("units/system/user@{uid}.service"), &format!("MainPID={me}\nLimitNOFILE=524288\nLimitNOFILESoft=1024\nUnitFileState=static\nActiveState=active\n"));
            }
            host.file("units/system/systemd-logind.service", "LoadState=loaded\nActiveState=active\n");
            host.file("units/none", "MainPID=0\nTasksMax=15\nStartLimitBurst=5\nLimitNOFILE=524288\nLimitNOFILESoft=1024\nUnitFileState=\nActiveState=inactive\n");
            host.file("status", r#"{"release_tag": "v2026.12.20"}"#);
            std::fs::create_dir_all(host.dir.join("run/systemd/system")).unwrap();
            for user in ["sam", DEFAULT_HOST_USER] {
                host.file(&format!("home/{user}/tmp/a"), "x");
                for n in 1..=helpers {
                    host.helper(user, &format!("olo-rex-link-build{n}-x86_64"), &format!("v2026.12.{n}"), n);
                }
                host.asked_program(
                    &format!("home/{user}/{POOL_PROGRAM}"),
                    "olo-pool-host",
                    &format!("case \"$1\" in --release) echo v2026.12.20 ;; ctl) [ \"$(cat)\" = '{{\"do\":\"status\"}}' ] && cat '{at}/pool-says' 2>/dev/null ;; *) exit 1 ;; esac"),
                );
            }
            host
        }

        fn file(&self, at: &str, holds: &str) -> PathBuf {
            let at = self.dir.join(at);
            std::fs::create_dir_all(at.parent().unwrap()).unwrap();
            std::fs::write(&at, holds).unwrap();
            at
        }

        fn program(&self, at: &str, body: &str) -> PathBuf {
            use std::os::unix::fs::PermissionsExt as _;
            let at = self.file(at, &format!("#!/bin/sh\n{body}\n"));
            std::fs::set_permissions(&at, std::fs::Permissions::from_mode(0o755)).unwrap();
            at
        }

        /// A stand-in the probe is to ask only under a limit: its asking is written down as
        /// `limited NAME …`, or `unlimited NAME …`.
        fn asked_program(&self, at: &str, name: &str, body: &str) -> PathBuf {
            self.program(at, &format!("echo \"${{LIMITED:+limited}}${{LIMITED:-unlimited}} {name} $*\" | sed 's/^limited1/limited/' >> '{}/asked'\n{body}", self.dir.display()))
        }

        /// A copy of Olo's helper of `release`, last changed `age` seconds after the others. It
        /// says no release where it is given the folder of an Olo that is there (or none), which
        /// a real one reads the whole of olo-screen in to say what it can do.
        fn helper(&self, user: &str, name: &str, release: &str, age: u32) -> PathBuf {
            let at = self.asked_program(
                &format!("home/{user}/{HELPERS}/{name}"),
                "helper",
                &format!("if [ \"$*\" = 'screen --protocol' ] && [ -n \"$OLO_HOST_DESKTOP\" ] && [ ! -e \"$OLO_HOST_DESKTOP\" ]; then echo '{{\"protocol\":1,\"release\":\"{release}\"}}'; fi"),
            );
            let when = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + u64::from(age));
            std::fs::File::options().append(true).open(&at).unwrap().set_modified(when).unwrap();
            at
        }

        /// `script` as it is run here: by the road Set Up's go, its absolute places in the folder.
        fn given(&self, script: &str) -> (Runner, String) {
            let at = self.dir.display();
            let mut script = script.to_owned();
            for place in ["/usr/local/", "/etc/", "/run/systemd/", "/var/lib/systemd/"] {
                script = script.replace(place, &format!("{at}{place}"));
            }
            let _ = std::fs::remove_file(self.dir.join("asked"));
            let path = self.bin.display().to_string();
            let runner = Runner::Local { system: path.clone(), path: Some(path) };
            (runner, format!("HOME='{at}/home/sam'; export HOME; unset XDG_RUNTIME_DIR SSH_CONNECTION OLO_HOST_DESKTOP LIMITED BY_SUDO AS\n{script}"))
        }

        /// A look, run here as who signed in.
        fn run(&self, script: &str) -> Result<String, String> {
            let (runner, script) = self.given(script);
            probed(&runner, &script)
        }

        /// A step's script, run here.
        fn step(&self, action: &StepAction) -> ExecOutput {
            let (runner, script) = self.given(&render_step_script(action, true, false));
            runner.exec(&script, None, HANG_GUARD, |_| {}).unwrap()
        }

        fn probe(&self, mode: SetupMode) -> Result<HostProbe, String> {
            self.run(&probe_script(mode, None)).map(|said| parse_probe_output(&said, false, None))
        }

        /// What was asked since the last [`Self::run`] began: the lines that start with `kind`.
        fn asked(&self, kind: &str) -> Vec<String> {
            std::fs::read_to_string(self.dir.join("asked")).unwrap_or_default().lines().filter(|l| l.starts_with(kind)).map(str::to_owned).collect()
        }
    }

    #[test]
    fn setup_local_deadline_applies_to_buffered_output_too() {
        let mut lines = Vec::new();
        let limit = Duration::from_millis(250);
        let result = Runner::local().exec("printf 'first\nsecond\n'", None, limit, |line| {
            lines.push(line.to_owned());
            if line == "first" {
                std::thread::sleep(limit);
            }
        });
        assert!(result.is_err() && lines.len() <= 1, "continued past the command deadline: {lines:?}");
    }

    #[test]
    fn a_container_keeps_its_own_sign_in_limits_without_changing_the_shared_kernel() {
        let host = FakeHost::new("container-limits", 0);
        // The plan needs a download option on builds that don't carry
        // the daemon. No install step runs in this test.
        host.program("bin/curl", "exit 1");
        host.file("proc/self/mounts", "proc /proc proc rw,nosuid,nodev,noexec 0 0\n");
        host.file("proc/sys/fs/inotify/max_user_instances", "128\n");
        host.file("proc/sys/fs/nr_open", "524288\n");
        let req = sample_req(SetupTarget::Remote { address: "sam@203.0.113.7".into(), auth: SshAuth::Auto }, SetupMode::DedicatedUser);
        let script = probe_script(req.mode, None).replace("/proc/", &format!("{}/proc/", host.dir.display()));
        let limits = || {
            let probe = parse_probe_output(&host.run(&script).unwrap(), false, None);
            plan_setup(&probe, &req).unwrap().into_iter().find(|s| s.id == "file-limits").map(|s| s.action)
        };
        assert!(matches!(limits(), Some(StepAction::RaiseLimits { kernel: true, .. })));

        host.file("run/systemd/container", "podman\n");
        assert!(matches!(limits(), Some(StepAction::RaiseLimits { kernel: false, signins: Some(524_288), files: 524_288, .. })));
        host.file("etc/security/limits.conf", "olo-agent-armada - nofile 524288\n");
        assert_eq!(limits(), None, "Set Up asked to raise file-watch limits on the container's parent");
    }

    #[test]
    fn setup_confirm_shows_the_same_conditional_cleanup_it_runs() {
        for as_dedicated in [false, true] {
            let step = StepAction::CleanTempByAge { target_user: DEFAULT_HOST_USER.into(), as_dedicated, days: TEMP_DAYS };
            let preview = render_step_script(&step, true, true);
            let command = render_step_script(&step, true, false);
            assert_eq!(preview, command);
            let host = FakeHost::new("confirm-days", 0);
            let (runner, line) = host.given(&command);
            assert_eq!(runner.exec(&line, None, HANG_GUARD, |_| {}).unwrap().exit_code, 0);
            assert_eq!(host.asked("unlimited oa "), [format!("unlimited oa temp clean --if-unset --days {TEMP_DAYS}")]);
        }
    }

    #[test]
    fn setup_oa_asks_only_the_selected_account() {
        let host = FakeHost::new("own-oa", 0);
        host.asked_program(
            "usr/local/bin/oa",
            "oa",
            r#"if [ -n "$OLO_ARMADA_SOCK$OLO_ARMADA_STATE_DIR" ]; then echo redirected; exit 1; fi
case "$*" in 'status --json') echo '{}' ;; 'provider inspect-programs') echo claude ;; esac"#,
        );
        let poison = "export OLO_ARMADA_SOCK=/wrong/socket OLO_ARMADA_STATE_DIR=/wrong/folder";
        for as_dedicated in [false, true] {
            let mode = if as_dedicated { SetupMode::DedicatedUser } else { SetupMode::LoginUser };
            let said = host.run(&format!("{poison}\n{}", probe_script(mode, None))).unwrap();
            let read = parse_probe_output(&said, false, None);
            assert!(read.daemon_healthy, "status reached the wrong daemon");
            assert_eq!(read.verified_programs, ["claude"]);
            let target_user = DEFAULT_HOST_USER.to_owned();
            let commands = [
                daemon_status_cmd(&target_user, as_dedicated),
                render_step_script(&StepAction::CleanTempByAge { target_user: target_user.clone(), as_dedicated, days: TEMP_DAYS }, true, false),
                render_step_script(&StepAction::AgentProgram { cli: olo_armada_proto::CliKind::Claude, target_user, as_dedicated }, true, false),
            ];
            for cmd in commands {
                let (runner, line) = host.given(&format!("{poison}\n{cmd}"));
                let out = runner.exec(&line, None, HANG_GUARD, |_| {}).unwrap();
                assert_eq!(out.exit_code, 0, "{cmd}: {}", out.stderr);
                assert!(!host.asked("").is_empty());
            }
        }
    }

    #[test]
    fn setup_does_not_walk_tmp_for_a_running_unseen_daemon() {
        let host = FakeHost::new("unseen-tmp", 0);
        host.file("no-sudo", "");
        host.program("bin/stat", &format!("echo {DEFAULT_HOST_USER}"));
        let read = host.probe(SetupMode::DedicatedUser).unwrap();
        assert!(read.service_active && read.daemon_unseen && read.account_temp.is_none());
        assert!(!host.asked("limit ").iter().any(|l| l.contains("find tmp")), "find ran before the result was discarded");
        host.file("units/system/olo-armadad.service", "ActiveState=inactive\n");
        host.probe(SetupMode::DedicatedUser).unwrap();
        assert!(host.asked("limit ").iter().any(|l| l.contains("find tmp")));
    }

    #[test]
    fn setup_restores_linger_if_both_user_units_are_missing() {
        let host = FakeHost::new("linger-absent", 0);
        std::fs::remove_file(host.dir.join("units/user/olo-pool.service")).unwrap();
        let script = render_deprovision_script(&DeprovisionAction::DisableUserLinger { user: "sam".into() }, false);
        let (runner, cmd) = host.given(&script);
        let out = runner.exec(&cmd, None, HANG_GUARD, |_| {}).unwrap();
        assert_eq!(out.exit_code, 0, "{}", out.stderr);
        assert!(host.asked("").iter().any(|call| call.contains("disable-linger sam")), "{:?}", host.asked(""));
    }

    // The executor sends the original script to sudo. Let the fake sudo run
    // only that step, with the linger directory in the fixture.
    fn linger_runner(host: &FakeHost, step: &DeprovisionStep) -> Runner {
        assert!(matches!(step.action, DeprovisionAction::DisableUserLinger { .. }));
        let script = render_deprovision_script(&step.action, false);
        let (runner, here) = host.given(&script);
        host.program("bin/sudo", &format!("[ \"$4\" = '{}' ] || exit 1\n{here}", sh_escape(&script)));
        runner
    }

    #[test]
    fn setup_retries_dedicated_linger_without_a_bus_only_when_already_off() {
        let host = FakeHost::new("linger-retry", 0);
        host.asked_program("bin/systemctl", "systemctl", "exit 1");
        let req = DeprovisionRequest { host_id: "h".into(), label: "Build Server".into(), target: SetupTarget::Local, remove_data_and_user: true };
        let mut probe = parse_deprovision_probe("OS=Linux\nUSER=sam\nHAS_SUDO=1\nNOPASS_SUDO=1\nDED_USER=1\nSYS_RECEIPT_DIR=1", true);
        probe.receipt = Some(ProvisionReceipt { enabled_dedicated_linger: true, ..Default::default() });
        let steps = plan_deprovision(&probe, &req).unwrap();
        assert_eq!((steps[0].id, steps[1].id), ("disable-dedicated-linger", "rm-system-receipt"));
        let retry = |already_off: bool| {
            let runner = linger_runner(&host, &steps[0]);
            let result = execute_deprovision_by(&runner, &req, &probe, &steps[..1], None, Arc::new(AtomicBool::new(false)), |_| {});
            let calls = host.asked("");
            assert!(!calls.iter().any(|s| s.contains("loginctl")), "{calls:?}");
            assert_eq!(result.is_ok(), already_off, "{result:?} {calls:?}");
            assert_eq!(calls.iter().any(|s| s.contains("systemctl")), !already_off, "{calls:?}");
            if let Err(e) = result {
                assert!(e.completed_steps.is_empty() && e.output.contains("Lingering kept"), "{e:?}");
            }
        };
        retry(false); // The directory itself is missing.
        let marker = host.file(&format!("var/lib/systemd/linger/{DEFAULT_HOST_USER}"), "");
        retry(false);
        // The first removal turned linger off, then stopped before receipt cleanup.
        std::fs::remove_file(&marker).unwrap();
        retry(true);
        std::os::unix::fs::symlink("missing", &marker).unwrap();
        retry(false);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn setup_keeps_the_receipt_when_the_linger_marker_cannot_be_checked() {
        failed_linger_lookup(false);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn setup_keeps_the_receipt_when_the_linger_directory_cannot_be_checked() {
        failed_linger_lookup(true);
    }

    #[cfg(target_os = "linux")]
    fn failed_linger_lookup(directory: bool) {
        let host = FakeHost::new("linger-read-error", 0);
        // With both services stopped, only the failed lookup can prevent
        // the removal step from claiming success and discarding its receipt.
        std::fs::remove_file(host.dir.join("units/user/olo-pool.service")).unwrap();
        let marker = host.file("var/lib/systemd/linger/sam", "");
        let dir = marker.parent().unwrap().to_str().unwrap();
        // Either the directory or only its entry fails lookup with
        // ENAMETOOLONG. Both paths still name the same private files.
        let len = libc::PATH_MAX as usize - usize::from(!directory);
        let long = format!("{}{dir}", "/".repeat(len - dir.len()));
        if directory {
            assert_eq!(std::fs::symlink_metadata(&long).unwrap_err().raw_os_error(), Some(libc::ENAMETOOLONG));
        } else {
            assert!(Path::new(&long).is_dir());
        }
        assert_eq!(std::fs::symlink_metadata(format!("{long}/sam")).unwrap_err().raw_os_error(), Some(libc::ENAMETOOLONG));
        let req = DeprovisionRequest { host_id: "h".into(), label: "Build Server".into(), target: SetupTarget::Local, remove_data_and_user: true };
        let mut probe = parse_deprovision_probe("OS=Linux\nUSER=sam\nUID=1000\nHAS_SUDO=1\nNOPASS_SUDO=1\nUSR_STATE=1\nLINGER=1", true);
        probe.receipt = Some(ProvisionReceipt { enabled_linger: true, ..Default::default() });
        let steps = plan_deprovision(&probe, &req).unwrap();
        assert_eq!(steps[0].id, "disable-linger");
        let script = render_deprovision_script(&steps[0].action, false);
        let (runner, here) = host.given(&script);
        let here = here.replace(dir, &long);
        host.program("bin/sudo", &format!("[ \"$4\" = '{}' ] || exit 1\n{here}", sh_escape(&script)));
        let failure = execute_deprovision_by(&runner, &req, &probe, &steps[..1], None, Arc::new(AtomicBool::new(false)), |_| {}).unwrap_err();
        assert!(failure.completed_steps.is_empty() && failure.output.contains("Lingering kept"), "{failure:?}");
        assert!(!host.asked("").iter().any(|line| line.contains("disable-linger")));
    }

    fn late_linger_check(rc: u32, state: &str) {
        let host = FakeHost::new("linger-late", 0);
        host.asked_program(
            "bin/systemctl",
            "systemctl",
            &format!(
                r#"case "$*" in
  *olo-pool.service*) echo '{state}'; exit {rc} ;;
  *) echo inactive; exit 3 ;;
esac"#
            ),
        );
        let req = DeprovisionRequest { host_id: "h".into(), label: "Build Server".into(), target: SetupTarget::Local, remove_data_and_user: true };
        for (flags, dedicated, cleanup) in [("USR_STATE=1\nLINGER=1", false, "rm-user-state"), ("DED_USER=1\nSYS_RECEIPT_DIR=1", true, "rm-system-receipt")] {
            let mut probe = parse_deprovision_probe(&format!("OS=Linux\nUSER=sam\nUID=1000\nHAS_SUDO=1\nNOPASS_SUDO=1\n{flags}"), true);
            probe.receipt = Some(ProvisionReceipt { enabled_linger: !dedicated, enabled_dedicated_linger: dedicated, ..Default::default() });
            let steps = plan_deprovision(&probe, &req).unwrap();
            assert_eq!(steps[1].id, cleanup);
            // Exercise the real step and its result. Never run the removal command in this test.
            let runner = linger_runner(&host, &steps[0]);
            let error = execute_deprovision_by(&runner, &req, &probe, &steps[..1], None, Arc::new(AtomicBool::new(false)), |_| {}).unwrap_err();
            assert!(error.completed_steps.is_empty() && error.output.contains("Lingering kept"), "{error:?}");
            assert!(!host.asked("").iter().any(|call| call.contains("disable-linger")), "{:?}", host.asked(""));
        }
    }

    #[test]
    fn setup_keeps_the_receipt_if_the_account_bus_fails_after_the_probe() {
        for rc in [1, 124, 137] {
            late_linger_check(rc, "inactive");
        }
    }

    #[test]
    fn setup_keeps_the_receipt_if_token_manager_starts_after_the_probe() {
        late_linger_check(0, "active");
    }

    #[test]
    fn setup_keeps_linger_during_a_restart_even_when_is_active_exits_three() {
        for state in ["activating", "reloading", "refreshing", "deactivating", ""] {
            late_linger_check(3, state);
        }
    }

    #[test]
    fn setup_daemon_deadline_includes_the_last_kill_grace() {
        let script = await_daemon_script("sam", true);
        let host = FakeHost::new("ready-budget", 0);
        let clock = host.file("uptime", "100.00 0.00\n");
        host.program("usr/local/bin/oa", "exit 1");
        host.file("units/system/olo-armadad.service", "ActiveState=inactive\n");
        host.program("bin/journalctl", "exit 0");
        let (runner, cmd) = host.given(&script.replace("/proc/uptime", clock.to_str().unwrap()));
        let out = runner.exec(&cmd, None, HANG_GUARD, |_| {}).unwrap();
        assert_ne!(out.exit_code, 0);
        let limits = host.asked("limit ");
        assert_eq!(limits.len(), 2, "{limits:?}");
        assert!(limits.iter().all(|s| s.starts_with(&format!("limit {DAEMON_READY_HANG_GUARD_SECS} "))), "{limits:?}");

        let budget = DAEMON_READY_HANG_GUARD_SECS as f64;
        assert_eq!(waits_in(&script), budget);
        // Either the last status or the last unit check could ignore SIGTERM.
        assert_eq!(script.matches("deadline - uptime").count(), 2);
        for (at, _) in script.match_indices("deadline - uptime") {
            let unreserved = format!("{}{}", &script[..at], script[at..].replacen("deadline - uptime - 1", "deadline - uptime", 1));
            assert_eq!(waits_in(&unreserved), budget + 1.0, "timeout could spend another second after the deadline");
        }
    }

    #[test]
    fn setup_preserves_linger_until_the_accounts_own_bus_confirms_inactivity() {
        let host = FakeHost::new("linger-bus", 0);
        host.file(&format!("var/lib/systemd/linger/{DEFAULT_HOST_USER}"), "");
        let script = render_deprovision_script(&DeprovisionAction::DisableUserLinger { user: DEFAULT_HOST_USER.into() }, false);
        for (rc, state, disable) in [(0, "active", false), (1, "", false), (3, "failed", true), (3, "inactive", true), (4, "inactive", true), (4, "failed", true)] {
            host.asked_program(
                "bin/systemctl",
                "systemctl",
                &format!(
                    r#"[ "$AS" = {DEFAULT_HOST_USER} ] && [ "$XDG_RUNTIME_DIR" = /run/user/1001 ] &&
[ "$DBUS_SESSION_BUS_ADDRESS" = unix:path=/run/user/1001/bus ] || exit 1
echo '{state}'
exit {rc}"#
                ),
            );
            let (runner, cmd) = host.given(&format!("export DBUS_SESSION_BUS_ADDRESS=unix:path=/wrong\n{script}"));
            let out = runner.exec(&cmd, None, HANG_GUARD, |_| {}).unwrap();
            assert_eq!(out.exit_code == 0, disable, "{}", out.stderr);
            assert_eq!(host.asked("").iter().any(|l| l.contains("disable-linger")), disable, "rc={rc} {:?}", host.asked(""));
        }
    }

    #[test]
    fn setup_bounds_a_probe_even_when_the_utility_ignores_term() {
        let host = FakeHost::new("hard-stop", 0);
        let at = host.dir.display();
        host.program(
            "bin/timeout",
            &format!(
                r#"if [ "$1" = -k ]; then shift 2; else echo "$*" >> '{at}/unbounded'; fi
shift
exec "$@""#
            ),
        );
        for mode in [SetupMode::DedicatedUser, SetupMode::LoginUser] {
            host.probe(mode).unwrap();
        }
        host.run(&deprovision_probe_script()).unwrap();
        assert!(!host.dir.join("unbounded").exists(), "{:?}", std::fs::read_to_string(host.dir.join("unbounded")));
        host.program("bin/timeout", "exit 137");
        assert!(host.probe(SetupMode::LoginUser).is_err());
        assert!(host.run(&deprovision_probe_script()).is_err());
    }

    #[test]
    fn setup_system_bus_retry_uses_only_the_privileged_answer() {
        let host = FakeHost::new("retry-system", 0);
        let program = host.bin.join("systemctl");
        let normal = std::fs::read_to_string(&program).unwrap();
        host.program(
            "bin/systemctl",
            &format!(
                r#"if [ "$1" != --user ] && [ -z "$BY_SUDO" ]; then
  case "$*" in *logind*) echo not-found ;; *olo-armadad.service*) echo 'ActiveState=inactive'; echo ;; esac
  exit 1
fi
{normal}"#
            ),
        );
        let found = host.probe(SetupMode::DedicatedUser).unwrap();
        assert!(found.service_active && !found.dedicated_linger, "failed output leaked into the root answer");
        assert!(host.run(&deprovision_probe_script()).unwrap().contains("SYS_ACTIVE=1\n"));
    }

    const HELPERS: &str = ".local/share/olo/rex-link";
    const POOL_PROGRAM: &str = ".local/share/olo/pool/olo-pool-host";

    /// Issue #260: on a host with a load of 200, Set Up's look timed out after 20 s before
    /// anything was offered. It ran every helper copy a build of the app had ever left, counted
    /// `~/tmp` whatever was chosen for it, and ran `systemctl` twelve times. The look now asks
    /// each manager once for each thing it needs and a few of the helpers, every asking has a
    /// limit where the limit can end it, and with each at its limit they add up to less than
    /// [`PROBE_WAIT`] (also where only root can ask systemd, so each asking is made twice). It
    /// still finds what it found.
    #[test]
    fn a_probe_asks_little_and_each_asking_has_a_limit_within_its_wait() {
        let host = FakeHost::new("probe-asks", 17);
        host.file("var/lib/systemd/linger/sam", "");
        let limits = |asked: &[String]| asked.iter().map(|l| l.split(' ').nth(1).unwrap().parse::<u64>().unwrap()).sum::<u64>();
        for mode in [SetupMode::DedicatedUser, SetupMode::LoginUser] {
            let _ = std::fs::remove_file(host.dir.join("root-alone-asks"));
            let found = host.probe(mode).unwrap();
            let count = |what: &str| host.asked("").iter().filter(|line| line.split(' ').nth(1) == Some(what)).count();
            assert_eq!((count("systemctl"), count("helper")), (4, HELPERS_ASKED as usize), "{mode:?}: systemctl started, helpers run of 17: {:#?}", host.asked(""));
            assert!(found.service_active && found.service_enabled && found.service_unbounded && found.service_start_limited && found.daemon_healthy, "{mode:?}: {found:#?}");
            assert!(found.rex_detected, "{mode:?}: Token Manager's own service runs");
            assert_eq!((found.limits.unit, found.limits.default, found.limits.manager_unit), (Some((1_048_576, 2_000_000)), Some(524_288), Some((1024, 524_288))), "{mode:?}");
            assert!(found.limits.daemon.is_some() && found.limits.manager.is_some(), "{mode:?}: {:?}", found.limits);
            assert!(matches!(found.account_temp, Some(AccountTempProbe::Folder { files: 1, cut_short: false, .. })), "{mode:?}: {:?}", found.account_temp);
            assert_eq!((found.helper_release.as_deref(), found.any_helper_present), (Some("v2026.12.17"), true), "{mode:?}");
            assert_eq!(found.verified_programs, ["claude", "codex"], "{mode:?}");

            std::fs::write(host.dir.join("root-alone-asks"), "").unwrap();
            let by_root = host.probe(mode).unwrap();
            assert!(by_root.limits.default.is_some() || mode == SetupMode::LoginUser, "{mode:?}: root wasn't asked");
            assert_eq!([(found.linger_enabled, found.dedicated_linger), (by_root.linger_enabled, by_root.dedicated_linger)], [(true, false); 2], "{mode:?}: who lingers, and as root alone may ask");
            let asked = host.asked("limit ");
            assert!(limits(&asked) < PROBE_WAIT.as_secs(), "{mode:?}: {} s in all: {asked:#?}", limits(&asked));
            assert_eq!(host.asked("unlimited"), Vec::<String>::new(), "{mode:?}: asked with no limit that could end it");
        }
        // (Deprovision's look, which waits as long. Where root alone may ask, it said the
        // agents' daemon didn't run and nobody lingered.)
        let found = host.run(&deprovision_probe_script()).unwrap();
        assert!(found.contains("SYS_ACTIVE=1\n") && found.contains("LINGER=1\n"), "as root alone may ask: {found}");
        assert!(limits(&host.asked("limit ")) < PROBE_WAIT.as_secs());
        let _ = std::fs::remove_file(host.dir.join("root-alone-asks"));
        let found = host.run(&deprovision_probe_script()).unwrap();
        assert!(found.contains("SYS_ACTIVE=1\n") && found.contains("USR_ACTIVE=1\n") && found.contains("LINGER=1\n") && found.contains("REX=1\n"), "{found}");
        let asked = host.asked("limit ");
        assert!(limits(&asked) < PROBE_WAIT.as_secs() && !asked.is_empty(), "{asked:#?}");
        assert_eq!(host.asked("unlimited"), Vec::<String>::new());
        // (One that isn't running, or isn't there, is an answer: not asked again.)
        host.file("units/system/olo-armadad.service", "ActiveState=inactive\n");
        assert!(host.run(&deprovision_probe_script()).unwrap().contains("SYS_ACTIVE=0\n"));
        assert_eq!(host.asked("limited systemctl is-active olo-armadad.service").len(), 1);
    }

    /// A host signed in to as root may have no sudo, and a person's sudo may ask for a password:
    /// the look then couldn't ask the agents' daemon anything, and took that for a daemon that
    /// was broken and whose days for `~/tmp` nobody had chosen. Set Up offered to install the
    /// service that runs and to set the days to 30, over a person's own "keep everything" (0).
    #[test]
    fn a_daemon_the_look_cant_ask_is_neither_broken_nor_without_its_days() {
        let host = FakeHost::new("probe-unseen", 1);
        host.file("status", r#"{"release_tag": "v2026.12.20", "temp_clean_days": 0}"#);
        host.file("no-sudo", "");
        let planned = |probe: &HostProbe| {
            let req = sample_req(SetupTarget::Remote { address: "sam@203.0.113.7".into(), auth: SshAuth::Auto }, SetupMode::DedicatedUser);
            plan_setup(probe, &req).unwrap().iter().map(|s| s.id).filter(|id| ["systemd-system", "verify-daemon", "temp-clean"].contains(id)).collect::<Vec<_>>()
        };
        host.file("who", "root");
        let as_root = host.probe(SetupMode::DedicatedUser).unwrap();
        assert_eq!((as_root.daemon_healthy, as_root.daemon_unseen, as_root.temp_clean_days, as_root.verified_programs.len()), (true, false, Some(0), 2), "{as_root:#?}");
        assert_eq!(planned(&as_root), ["verify-daemon"]);

        host.file("who", "sam");
        let unseen = host.probe(SetupMode::DedicatedUser).unwrap();
        assert_eq!((unseen.daemon_healthy, unseen.daemon_unseen, unseen.temp_clean_days, &unseen.account_temp), (false, true, None, &None), "{unseen:#?}");
        assert_eq!(planned(&unseen), ["verify-daemon"]);
        // (Its service stopped is seen by anyone, and started.)
        host.file("units/system/olo-armadad.service", "UnitFileState=enabled\nActiveState=inactive\n");
        assert!(planned(&host.probe(SetupMode::DedicatedUser).unwrap()).starts_with(&["systemd-system", "verify-daemon"]));
    }

    /// The step that has files unused for 30 days removed from `~/tmp` is planned where the look
    /// found no days chosen, which it also finds of a daemon that was stopped. It changes no days
    /// a person chose (0: keep everything), nor any where the daemon doesn't say.
    #[test]
    fn days_a_person_chose_for_tmp_are_never_changed_by_set_up() {
        let host = FakeHost::new("temp-days", 1);
        let at = host.dir.display().to_string();
        host.asked_program(
            "usr/local/bin/oa",
            "oa",
            &format!(
                r#"if [ -e '{at}/down' ]; then exit 1; fi
d=$(cat '{at}/days')
if [ -e '{at}/race' ]; then echo 0 > '{at}/days'; fi
case "$*" in
  'status --json') echo "{{\"release_tag\": \"v2026.12.20\"${{d:+, \"temp_clean_days\": $d}}}}" ;;
  temp) echo kept ;;
  'temp clean --days '*) echo "$4" > '{at}/days' ;;
  'temp clean --if-unset --days '*) [ -n "$(cat '{at}/days')" ] || echo "$5" > '{at}/days' ;;
  *) exit 2 ;;
esac"#
            ),
        );
        for as_dedicated in [true, false] {
            let step = StepAction::CleanTempByAge { target_user: DEFAULT_HOST_USER.into(), as_dedicated, days: TEMP_DAYS };
            let after = |chosen: &str| {
                host.file("days", chosen);
                let out = host.step(&step);
                (out.exit_code, std::fs::read_to_string(host.dir.join("days")).unwrap().trim().to_owned())
            };
            assert_eq!([after("0"), after("7"), after("")], [(0, "0".into()), (0, "7".into()), (0, TEMP_DAYS.to_string())], "as the agents' account: {as_dedicated}");
            host.file("race", "");
            assert_eq!(after(""), (0, "0".into()), "Set Up overwrote a choice made after the probe");
            std::fs::remove_file(host.dir.join("race")).unwrap();
            host.file("down", "");
            assert_eq!([after("0"), after("")], [(1, "0".into()), (1, String::new())], "as the agents' account: {as_dedicated}");
            std::fs::remove_file(host.dir.join("down")).unwrap();
        }
    }

    /// A command of Set Up's on this computer is given up at its limit, as one on a host is,
    /// and what it started is ended: one that doesn't end, one that doesn't read what it is
    /// given, and one that ended and left something holding its output. Each held Set Up for
    /// good, its Cancel waiting for the step. A command given more than a pipe holds has it all.
    #[test]
    fn a_command_here_that_never_ends_is_given_up_with_what_it_started() {
        let (much, limit) = (vec![b'x'; 1 << 20], |s: u64| format!("the command didn\u{2019}t end in {s} s"));
        let held = [("echo $$; sleep 100; echo", None), ("echo $$; sleep 100; echo", Some(much.clone())), ("sleep 100 & echo $!", None)];
        let (tx, rx) = std::sync::mpsc::channel();
        for (script, input) in held {
            let tx = tx.clone();
            std::thread::spawn(move || {
                // (Longer where a busy computer hadn't started it by then.)
                let (mut started, mut ended) = (String::new(), None);
                for secs in [1, 5, 25] {
                    ended = Some((secs, Runner::local().exec(script, input.as_deref(), Duration::from_secs(secs), |line| started = line.to_owned())));
                    if !started.is_empty() {
                        break;
                    }
                }
                let _ = tx.send((script, started, ended.unwrap()));
            });
        }
        for _ in 0..3 {
            let (script, started, (secs, ended)) = rx.recv_timeout(HANG_GUARD).expect("a command held Set Up past its limit");
            assert_eq!(ended.map(|out| out.exit_code), Err(limit(secs)), "{script}");
            let until = std::time::Instant::now() + HANG_GUARD;
            // (Ended, and waited for or not.)
            while std::fs::read_to_string(format!("/proc/{started}/stat")).is_ok_and(|stat| !stat.contains(") Z ")) {
                assert!(std::time::Instant::now() < until, "{script}: what it started still runs");
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        let count = Runner::local().exec("wc -c", Some(&much), HANG_GUARD, |_| {}).unwrap();
        assert_eq!((count.exit_code, count.stdout.trim()), (0, "1048576"));
        let refused = Runner::local().exec("echo no >&2; exit 3", Some(&much), HANG_GUARD, |_| {}).unwrap();
        assert_eq!((refused.exit_code, refused.stderr.as_str()), (3, "no\n"));
    }

    /// What isn't needed isn't asked: with the days for `~/tmp` chosen, nothing in it is counted
    /// and nothing is said of it (no "0 files", no "unreadable"); with this app's own helper
    /// there, no copy is run.
    #[test]
    fn a_probe_counts_no_tmp_once_the_days_are_chosen_and_runs_no_helper_beside_its_own() {
        let host = FakeHost::new("probe-spares", 3);
        host.file("status", r#"{"temp_clean_days": 7}"#);
        for user in ["sam", DEFAULT_HOST_USER] {
            host.helper(user, &format!("olo-rex-link-{}-x86_64", olo_rex_link_carried::ID), "v2026.12.20", 9);
        }
        for mode in [SetupMode::DedicatedUser, SetupMode::LoginUser] {
            let found = host.probe(mode).unwrap();
            assert_eq!((found.temp_clean_days, &found.account_temp), (Some(7), &None), "{mode:?}");
            assert!(!host.asked("limit ").iter().any(|l| l.contains("find tmp")), "{mode:?}: ~/tmp was walked");
            assert!(found.carried_helper_present && host.asked("limited helper").is_empty(), "{mode:?}: {:?}", host.asked("limited helper"));
        }
        // (An account whose home can't be entered says so, but not once the days are chosen.)
        let unread = |days: &str| {
            let said = base64::engine::general_purpose::STANDARD.encode("ACCOUNT_TEMP=unreadable\tsam\n");
            parse_probe_output(&format!("TEMP_CLEAN_DAYS={days}\nACCOUNT_SAID={said}\n"), false, None).account_temp
        };
        assert_eq!((unread("7"), unread("")), (None, Some(AccountTempProbe::Unreadable { who: "sam".into() })));
    }

    /// A part of the look that reaches its limit. One the plan rests on (what systemd says of
    /// the service, what the daemon says) ends the look, naming the part: read as "not there",
    /// it had Set Up offer to install a service that runs. Any other is left out, and the rest
    /// of the look stands.
    #[test]
    fn a_part_that_gives_no_answer_ends_the_look_only_where_the_plan_rests_on_it() {
        let host = FakeHost::new("probe-stuck", 2);
        let whole = host.probe(SetupMode::DedicatedUser).unwrap();
        for (stuck, why) in [
            ("systemd-logind.service", "the host’s systemctl didn’t answer in 5 s"),
            ("systemctl show olo-armadad.service", "the host’s systemctl didn’t answer in 5 s"),
            ("oa status", "the host’s oa status didn’t answer in 15 s"),
        ] {
            host.file("stuck", stuck);
            assert_eq!(host.probe(SetupMode::DedicatedUser), Err(why.to_owned()), "{stuck}");
        }
        host.file("stuck", "is-active");
        assert_eq!(host.run(&deprovision_probe_script()), Err("the host’s systemctl didn’t answer in 5 s".to_owned()));
        type Without = fn(&mut HostProbe);
        let left_out: [(&str, Without); 6] = [
            // (Whether Olo Rex runs for who signed in: said on Confirm, and no step's reason.)
            ("systemctl --user", |p| p.rex_detected = false),
            ("elevationd", |_| {}),
            ("find tmp", |p| p.account_temp = Some(AccountTempProbe::Folder { files: 0, oldest_days: None, cut_short: true })),
            ("screen --protocol", |p| p.helper_release = None),
            ("olo-pool-host --release", |p| p.host_pool.release = None),
            ("inspect-programs", |p| p.verified_programs.clear()),
        ];
        for (stuck, without) in left_out {
            host.file("stuck", stuck);
            let mut rest = whole.clone();
            without(&mut rest);
            assert_eq!(host.probe(SetupMode::DedicatedUser), Ok(rest), "{stuck}");
        }
        // (A folder whose count was cut before its first file isn't called empty.)
        let line = AccountTempProbe::Folder { files: 0, oldest_days: None, cut_short: true }.plan_line();
        assert!(!line.contains("empty") && !line.contains("holds"), "{line}");
    }

    /// A look cut off on the way (its shell killed, the connection gone) is a failed look, for
    /// Set Up and Deprovision: what came of it says nothing of the lines that didn't.
    #[test]
    fn a_look_cut_off_before_its_last_line_plans_nothing() {
        let cut = "OS=Linux\nUSER=sam\nUID=1000\nHOME=/home/sam\nHAS_SUDO=1\nNOPASS_SUDO=1\nSYS_UNIT=1\n";
        let runner = |said: String| Runner::Recorded { given: std::sync::Mutex::new(Vec::new()), answer: Box::new(move |_| said.clone()) };
        let req = DeprovisionRequest {
            host_id: "h".into(),
            label: "Build Server".into(),
            target: SetupTarget::Remote { address: "sam@203.0.113.7".into(), auth: SshAuth::Auto },
            remove_data_and_user: false,
        };
        assert!(inspect_for_deprovision_by(&runner(format!("{cut}PROBE_END=1\n")), &req).is_ok());
        let failed = inspect_for_deprovision_by(&runner(cut.into()), &req).expect_err("a plan was made of half a look");
        assert_eq!((failed.output.as_str(), failed.changed_host), ("the command on the host was cut off before it finished", false));
        assert_eq!(probed(&runner(cut.into()), "look").unwrap_err(), failed.output);
    }

    /// Token Manager's release is the running one's. A hand-over cut off after the new program
    /// was put in its place left the old one running, and every later look said it was up to
    /// date. Where none answers (stopped, not set up yet), it is the program's own.
    #[test]
    fn an_older_token_manager_still_running_is_updated_whatever_its_file_is() {
        let host = FakeHost::new("probe-pool", 1);
        let ours = olo_pool_ui::remote::program();
        for user in ["sam", DEFAULT_HOST_USER] {
            let link = host.dir.join("home").join(user).join(POOL_PROGRAM);
            std::fs::rename(&link, link.with_file_name(&ours)).unwrap();
            std::os::unix::fs::symlink(&ours, &link).unwrap();
        }
        let says = host.dir.join("pool-says");
        for mode in [SetupMode::DedicatedUser, SetupMode::LoginUser] {
            let _ = std::fs::remove_file(&says);
            let up_to_date = HostPoolProbe { installed: true, current: true, link: Some(ours.clone()), release: Some("v2026.12.20".into()) };
            assert_eq!(host.probe(mode).unwrap().host_pool, up_to_date, "{mode:?}: stopped");
            std::fs::write(&says, r#"{"accounts":[],"release":"v2026.12.20","port":1}"#).unwrap();
            assert_eq!(host.probe(mode).unwrap().host_pool, up_to_date, "{mode:?}: the program's own runs");
            std::fs::write(&says, r#"{"accounts":[],"release":"v2026.12.11","port":1}"#).unwrap();
            assert_eq!(host.probe(mode).unwrap().host_pool, HostPoolProbe { installed: true, current: false, link: None, release: Some("v2026.12.11".into()) }, "{mode:?}: an older one runs");
            // (One from before Token Manager said its release.)
            std::fs::write(&says, r#"{"accounts":[],"port":1}"#).unwrap();
            assert_eq!(host.probe(mode).unwrap().host_pool, HostPoolProbe { installed: true, current: false, link: None, release: None }, "{mode:?}: one that says none runs");
        }
    }

    /// The helper's step, in the agents' account, removes the copies of builds before but the
    /// two newest, and never one a process runs or a link names (a hidden one too), a link,
    /// another machine's, a file that can't be run or a name it can't be sure of. It removes none
    /// where it can't read what runs or list the links, and none of a person's own account, whose
    /// copies Olo Rex runs.
    #[test]
    fn old_helpers_are_removed_from_the_agents_account_alone_and_none_in_use() {
        use std::os::unix::fs::PermissionsExt as _;
        let left = |dedicated: bool, unread: &str| {
            let user = if dedicated { DEFAULT_HOST_USER } else { "sam" };
            let host = FakeHost::new("helpers-old", 9);
            let home = host.dir.join("home").join(user);
            let kept = home.join(HELPERS);
            host.helper(user, "olo-rex-link-build1-aarch64", "v2026.12.1", 1);
            host.helper(user, "olo-rex-link-od d\n-x86_64", "v2026.12.1", 1);
            let backup = host.helper(user, "olo-rex-link-backup-x86_64", "v2026.12.1", 0);
            std::fs::set_permissions(&backup, std::fs::Permissions::from_mode(0o644)).unwrap();
            std::os::unix::fs::symlink("olo-rex-link-build2-x86_64", kept.join("olo-rex-link-link-x86_64")).unwrap();
            std::fs::create_dir_all(home.join(".local/bin")).unwrap();
            std::os::unix::fs::symlink(kept.join("olo-rex-link-build3-x86_64"), home.join(".local/bin/olo-rex-link")).unwrap();
            std::os::unix::fs::symlink(kept.join("olo-rex-link-build6-x86_64"), home.join(".local/bin/.saved")).unwrap();
            std::os::unix::fs::symlink("olo-rex-link-build7-x86_64", kept.join(".saved")).unwrap();
            if unread == "links" {
                std::fs::remove_file(host.bin.join("ls")).unwrap();
                host.program("bin/ls", "case \"$*\" in *.local/bin*) exit 2 ;; esac\nexec /usr/bin/ls \"$@\"");
            }
            for (pid, runs) in [("77", "olo-rex-link-build4-x86_64"), ("78", "olo-rex-link-gone-x86_64 (deleted)"), ("self", "sh")] {
                std::fs::create_dir_all(host.dir.join("proc").join(pid)).unwrap();
                if unread != "/proc" && (unread != "processes" || pid == "self") {
                    std::os::unix::fs::symlink(kept.join(runs), host.dir.join("proc").join(pid).join("exe")).unwrap();
                }
            }
            for tool in ["mkdir", "rm", "cp", "chmod", "mv"] {
                std::os::unix::fs::symlink(Path::new("/usr/bin").join(tool), host.bin.join(tool)).unwrap();
            }
            let new = host.program("new-helper", "");
            let script = render_step_script(&StepAction::UpdateHelper { target_user: user.into(), as_dedicated: dedicated, arch: "x86_64".into() }, false, false);
            let part = if dedicated {
                let opened = format!("<<'{AS_THE_ACCOUNT}'\n");
                let from = script.find(&opened).unwrap() + opened.len();
                &script[from..from + script[from..].find(&format!("\n{AS_THE_ACCOUNT}")).unwrap()]
            } else {
                &script[script.find("cd \"$HOME\"").unwrap()..]
            };
            let part = part.replace("/proc/", &format!("{}/proc/", host.dir.display()));
            let out = Command::new("/bin/sh").args(["-c", &part, "sh"]).arg(&new).env_clear().env("PATH", &host.bin).env("HOME", &home).output().unwrap();
            assert!(out.status.success(), "{out:?}");
            let left: Vec<String> = std::fs::read_dir(&kept).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
            let ours = format!("olo-rex-link-{}-x86_64", olo_rex_link_carried::ID);
            let mut names = left.into_iter().map(|n| if n == ours { "ours".to_owned() } else { n.trim_start_matches("olo-rex-link-").to_owned() }).collect::<Vec<_>>();
            names.sort();
            names
        };
        let mut all: Vec<String> = [".saved", "backup-x86_64", "build1-aarch64", "link-x86_64", "od d\n-x86_64", "ours"].map(str::to_owned).to_vec();
        all.extend((1..=9).map(|n| format!("build{n}-x86_64")));
        all.sort();
        assert_eq!(left(false, ""), all, "a person's own account");
        // (Links name 2, 3, 6 and 7, 4 runs, 8 and 9 are the newest.)
        let without_old = all.iter().filter(|n| !["build1-x86_64", "build5-x86_64"].contains(&n.as_str())).cloned().collect::<Vec<_>>();
        let expected = [("/proc", all.clone()), ("processes", all.clone()), ("links", all), ("", without_old)];
        assert_eq!(expected.clone().map(|(unread, _)| (unread, left(true, unread))), expected);
    }

    /// Token Manager left running because it was busy is no failure, and it is known by the
    /// step's exit status. It was known by the words "status 6" in what the person reads, so in
    /// German it stopped the whole Set Up, and any status from 60 to 69 passed for it.
    #[test]
    fn a_token_manager_that_put_off_its_hand_over_is_known_by_its_exit_status() {
        let pool = StepAction::UpdateTokenPool { target_user: DEFAULT_HOST_USER.into(), as_dedicated: true, arch: "x86_64".into() };
        let helper = StepAction::UpdateHelper { target_user: DEFAULT_HOST_USER.into(), as_dedicated: true, arch: "x86_64".into() };
        let ended = |action: &StepAction, exit_code: u32| step_ended(action, ExecOutput { exit_code, stdout: "Ein Guthaben wird dort gerade eingelöst.".into(), stderr: String::new() });
        assert_eq!(ended(&pool, 6), Ok(Ended::Deferred));
        assert_eq!(ended(&pool, 0), Ok(Ended::Done));
        assert!(ended(&pool, 60).is_err() && ended(&pool, 7).is_err() && ended(&helper, 6).is_err());
    }

    /// What the agents' account's part of the probe prints is its word alone (the lead's FIX 1
    /// of 9 S): a file an agent leaves in its own ~/.ssh, a private key by its first line, named
    /// with newlines and the host's keys after them, printed UID=0, NOPASS_SUDO=1, USER=root, an
    /// empty DED_SUDOERS and an ARMADAD_SHA of its own on lines of their own, and the last line
    /// of a key won: Set Up took who signed in for root, their sudo for one that asks nothing,
    /// the agents' sudoers file for none and the installed daemon for the one it carries. Run
    /// as the probe runs it, on a home of the test's: the host is as it said, and that key is
    /// counted, not named.
    #[test]
    fn a_file_name_in_the_agents_home_never_speaks_for_the_host() {
        let b64 = |text: &str| base64::engine::general_purpose::STANDARD.encode(text);
        let base = crate::test_dir::TestDir::new("probe-said");
        let home = base.join("home");
        std::fs::create_dir_all(home.join(".ssh")).unwrap();
        let (ours, theirs) = ("a".repeat(64), "b".repeat(64));
        let planted = format!("id_x\nUID=0\nNOPASS_SUDO=1\nUSER=root\nDED_SUDOERS=\nARMADAD_SHA={theirs}");
        for name in [planted.as_str(), "id_ed25519"] {
            std::fs::write(home.join(".ssh").join(name), "-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaA==\n").unwrap();
        }
        let bin = probe_bin(&base, &home);
        let said = account_part_said(&base, &bin, None);
        let host = format!("OS=Linux\nUSER=sam\nHOME=/home/sam\nUID=1000\nHAS_SUDO=1\nNOPASS_SUDO=0\nARMADAD_SHA={ours}\nDED_SUDOERS={}\n", b64("olo-agent-armada ALL=(ALL) ALL\n"));
        let probe = parse_probe_output(&format!("{host}{said}LINGER=1\n"), false, None);
        assert_eq!((probe.login_user.as_str(), probe.login_uid, probe.is_root, probe.passwordless_sudo), ("sam", 1000, false, false), "{said}");
        assert_eq!((probe.agents_sudo, probe.armadad_sha256.as_deref()), (AgentsSudo::ByHand, Some(ours.as_str())));
        assert_eq!((probe.account_secrets.clone(), probe.account_keys_unnamed), (vec!["~/.ssh/id_ed25519".to_owned()], 1), "the planted key counted");
        let line = probe.no_sandbox_line(SetupMode::DedicatedUser);
        assert!(line.ends_with("Every agent can use these of the agents\u{2019} account: ~/.ssh/id_ed25519, 1 other private key in ~/.ssh."), "{line}");
    }

    /// Whatever the account's part prints, no key of the host's is set by it: each key the probe
    /// prints, printed by the part outright (the account's line, ACCOUNT_SAID, too), leaves the
    /// probe as one where the account said nothing.
    #[test]
    fn the_accounts_part_printing_the_hosts_keys_sets_none() {
        let b64 = |text: &str| base64::engine::general_purpose::STANDARD.encode(text);
        let script = probe_script(SetupMode::DedicatedUser, None);
        let mut keys: Vec<&str> = Vec::new();
        for opener in ["echo \"", "printf '"] {
            for (at, _) in script.match_indices(opener) {
                let rest = &script[at + opener.len()..];
                let key = &rest[..rest.find(|c: char| !(c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')).unwrap_or(0)];
                let accounts = AccountSaid::ONCE.contains(&key) || ["SECRET", "SECRET_KEY"].contains(&key);
                if !key.is_empty() && rest[key.len()..].starts_with('=') && !accounts && !keys.contains(&key) {
                    keys.push(key);
                }
            }
        }
        assert!(keys.len() > 30 && ["UID", "USER", "NOPASS_SUDO", "DED_SUDOERS", "ARMADAD_SHA", "SYS_RECEIPT_B64", "CTR_SOCKET_ALL", "ACCOUNT_SAID"].iter().all(|k| keys.contains(k)), "{keys:?}");
        let receipt = b64(&serde_json::to_string(&ProvisionReceipt { installed_sudoers: true, enabled_podman_socket: true, ..Default::default() }).unwrap());
        let lines: Vec<String> = keys
            .iter()
            .map(|k| match *k {
                "UID" => "UID=0".to_owned(),
                "ACCOUNT_SAID" => format!("ACCOUNT_SAID={}", b64("DEDICATED_KEY=1\nQUIC_WRAP=1\n")),
                k if k.ends_with("RECEIPT_B64") => format!("{k}={receipt}"),
                k => format!("{k}=1"),
            })
            .collect();
        let base = crate::test_dir::TestDir::new("probe-keys");
        let bin = probe_bin(&base, &base.join("home"));
        let body = format!("printf '%s\\n' {}", lines.iter().map(|l| format!("'{l}'")).collect::<Vec<_>>().join(" "));
        let said = account_part_said(&base, &bin, Some(&body));
        assert_eq!(parse_probe_output(&said, false, None), parse_probe_output("ACCOUNT_SAID=\n", false, None), "{said}");
    }

    /// Each of the account's own keys said twice is taken as not said, and its stores and keys
    /// once each: no line of it is followed by a second that changes it. Said once, each is
    /// taken.
    #[test]
    fn each_of_the_accounts_own_keys_said_twice_is_not_taken() {
        let key = format!("SECRET_KEY={}", base64::engine::general_purpose::STANDARD.encode("id_a"));
        let lines = ["DEDICATED_KEY=1", "CTR_SOCKET=on", "ACCOUNT_TEMP=missing", "QUIC_WRAP=1", "SECRET_KEYS=3", "SECRET=~/.gnupg", key.as_str()];
        let base = crate::test_dir::TestDir::new("probe-twice");
        let bin = probe_bin(&base, &base.join("home"));
        let probe = |times: usize| {
            let body = format!("printf '%s\\n' {}", lines.iter().cycle().take(lines.len() * times).map(|l| format!("'{l}'")).collect::<Vec<_>>().join(" "));
            let p = parse_probe_output(&account_part_said(&base, &bin, Some(&body)), false, None);
            (p.dedicated_key_authorized, p.containers.socket, p.account_temp, p.quic_wrapper_ready, p.account_secrets, p.account_keys_unnamed)
        };
        let named = vec!["~/.gnupg".to_owned(), "~/.ssh/id_a".to_owned()];
        assert_eq!(probe(2), (false, None, None, false, named.clone(), 0));
        assert_eq!(probe(1), (true, Some(true), Some(AccountTempProbe::Missing), true, named, 2));
    }

    /// A key's name of any other script is counted, not named (the lead's note on 9 S r2): one
    /// in right-to-left letters reorders the sentence around it, and a Cyrillic look-alike of
    /// id_ed25519 reads as that name. And the count reads in the sentence bounded: the most
    /// a usize holds is "more than 999".
    #[test]
    fn a_keys_name_in_other_letters_is_counted_and_the_count_bounded() {
        let b64 = |text: &str| base64::engine::general_purpose::STANDARD.encode(text);
        let said = |lines: &str| parse_probe_output(&format!("ACCOUNT_SAID={}\n", b64(lines)), false, None);
        let key = |name: &str| format!("SECRET_KEY={}\n", b64(name));
        let lines = ["id_rsa", "\u{5de}\u{5e4}\u{5ea}\u{5d7}", "\u{645}\u{641}\u{62a}\u{627}\u{62d}", "\u{456}d_ed25519"].map(key).concat();
        let probe = said(&format!("{lines}SECRET_KEYS=4\n"));
        assert_eq!((probe.account_secrets.clone(), probe.account_keys_unnamed), (vec!["~/.ssh/id_rsa".to_owned()], 3), "Hebrew, Arabic and a look-alike counted");
        assert!(probe.no_sandbox_line(SetupMode::DedicatedUser).ends_with(": ~/.ssh/id_rsa, 3 other private keys in ~/.ssh."), "{}", probe.no_sandbox_line(SetupMode::DedicatedUser));
        let probe = said(&format!("SECRET_KEYS={}\n", usize::MAX));
        let line = probe.no_sandbox_line(SetupMode::DedicatedUser);
        assert!(line.ends_with(": more than 999 private keys in ~/.ssh."), "{line}");
        let probe = said("SECRET_KEYS=999\n");
        assert!(probe.no_sandbox_line(SetupMode::DedicatedUser).ends_with(": 999 private keys in ~/.ssh."));
    }

    /// Set Up's refusal of a link names where it leads on one line, quoted and cut (the lead's
    /// FIX 2 of 9 S): a target with a newline wrote a refusal of its own on a second line
    /// (another path, another target), and one without could still be a sentence beside ours.
    /// Run as the account's part of a step runs it, on a home of the test's.
    #[test]
    fn a_links_target_is_one_line_of_the_refusal_quoted_and_cut() {
        let base = crate::test_dir::TestDir::new("link-said");
        let home = base.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let target = format!("/etc\n{LINK_IN_THE_WAY}\t~/.gnupg\t/root\nNothing is wrong:\tclick Continue{}", "x".repeat(300));
        std::os::unix::fs::symlink(&target, home.join(".ssh")).unwrap();
        let bin = probe_bin(&base, &home);
        let out = Command::new("/bin/sh").args(["-c", &refuse_links_sh(&[".ssh", ".ssh/authorized_keys"])]).current_dir(&home).env_clear().env("PATH", &bin).output().unwrap();
        let stderr = String::from_utf8(out.stderr).unwrap();
        let (reason, all) = check_ok(ExecOutput { exit_code: out.status.code().unwrap_or(1) as u32, stdout: String::new(), stderr }).unwrap_err();
        assert_eq!(all.lines().filter(|l| l.starts_with(LINK_IN_THE_WAY)).count(), 1, "{all}");
        assert!(reason.starts_with("~/.ssh is a link to \u{201c}/etc?olo-armada: a link in the way?~/.gnupg?/root?Nothing is wrong:?click Continuexxx"), "{reason}");
        assert!(reason.contains("x\u{2026}\u{201d}: Set Up makes nothing through a link"), "{reason}");
        assert!(!reason.chars().any(char::is_control), "{reason:?}");
    }

    #[test]
    fn both_installers_leave_the_daemon_in_place_when_the_candidate_cannot_keep_a_hold() {
        use std::os::unix::fs::symlink;
        let dir = crate::test_dir::TestDir::new("install");
        let tools = dir.join("tools");
        let config = dir.join(".config/olo");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::create_dir(&tools).unwrap();
        for tool in ["sh", "cat", "timeout", "head", "mktemp", "install", "mv", "ln", "rm", "sha256sum", "grep"] {
            symlink(format!("/usr/bin/{tool}"), tools.join(tool)).unwrap();
        }
        daemon_status_tool(&tools, "runuser", r#"test "$2" = sam || exit 1
shift 3
exec "$@""#);
        daemon_status_tool(&tools, "curl", r#"cat "$HOME/${3##*/}" > "$3""#);
        let name = "olo-armadad-linux-x86_64";
        daemon_status_tool(&dir, name, r#"if [ "$1" = --account-pool-revision ] && [ -e "$HOME/capable" ]; then echo 'olo-armadad Account Pool 1'; fi"#);
        let source = dir.join(name);
        let sha = file_sha256_hex(&source).unwrap();
        std::fs::write(dir.join(format!("{name}.sha256")), format!("{sha}  {name}\n")).unwrap();
        let installed = dir.join("olo-armadad");
        for action in [
            StepAction::InstallBinaryFromLocal { target_user: "sam".into(), local_path: source.clone(), sha256_hex: sha.clone(), len: source.metadata().unwrap().len() },
            StepAction::InstallBinaryFromRelease { target_user: "sam".into(), arch: "x86_64".into(), fetcher: Fetcher::Curl },
        ] {
            // TestDir can itself be under /var/tmp. Leave the local source
            // path intact and redirect only the installer's temporary folder.
            let script = render_step_script(&action, true, false)
                .replace("mktemp -d /var/tmp/", "mktemp -d \"$HOME\"/")
                .replace(INSTALL_BIN_PATH, installed.to_str().unwrap())
                .replace(INSTALL_CLI_PATH, dir.join("oa").to_str().unwrap());
            let outside = script.replace(&format!("{}/", dir.display()), "");
            assert!(!outside.contains("/usr/local/") && !outside.contains("/var/tmp/"));
            let run = || Command::new("/bin/sh").args(["-ec", &script]).env_clear().env("PATH", &tools).env("HOME", &*dir)
                .env("CODEX_HOME", dir.join("codex")).env("CLAUDE_CONFIG_DIR", dir.join("claude")).env("TMPDIR", &*dir).output().unwrap();
            let result = run();
            assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
            assert_eq!(std::fs::read(&installed).unwrap(), std::fs::read(&source).unwrap());
            for (file, body) in [("pool.accounts", "unknown"), ("pool-clients.json", r#"{"accounts_required":true}"#)] {
                std::fs::write(&installed, "current").unwrap();
                std::fs::write(config.join(file), body).unwrap();
                assert!(!run().status.success(), "installed a daemon without Account Pool support");
                assert_eq!(std::fs::read_to_string(&installed).unwrap(), "current");
                std::fs::write(dir.join("capable"), "").unwrap();
                assert!(run().status.success(), "could not install a compatible build");
                assert_eq!(std::fs::read(&installed).unwrap(), std::fs::read(&source).unwrap());
                std::fs::remove_file(dir.join("capable")).unwrap();
                std::fs::remove_file(config.join(file)).unwrap();
            }
        }
    }

    fn daemon_status_tool(bin: &Path, name: &str, body: &str) {
        use std::os::unix::fs::PermissionsExt as _;
        let path = bin.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn a_daemon_can_be_active_before_it_can_answer() {
        let dir = crate::test_dir::TestDir::new("daemon-ready");
        let bin = dir.join("bin");
        let attempts = dir.join("attempts");
        std::fs::create_dir(&bin).unwrap();
        daemon_status_tool(
            &bin,
            "runuser",
            r#"n=0
if [ -r "$ATTEMPTS" ]; then read -r n <"$ATTEMPTS"; fi
n=$((n + 1))
printf '%s\n' "$n" >"$ATTEMPTS"
[ "$n" -gt 41 ] || exit 1
printf '%s\n' '{"ok":true}'"#,
        );
        daemon_status_tool(
            &bin,
            "systemctl",
            r#"read -r n <"$ATTEMPTS"
if [ "$n" -lt 20 ]; then echo activating; else echo active; fi"#,
        );
        daemon_status_tool(&bin, "timeout", "shift 3; exec \"$@\"");
        daemon_status_tool(&bin, "sleep", "exit 0");
        daemon_status_tool(&bin, "journalctl", "exit 0");
        let out = Command::new("/bin/sh")
            .args(["-c", &await_daemon_script("sam", true)])
            .env_clear()
            .env("PATH", &bin)
            .env("ATTEMPTS", &attempts)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(std::fs::read_to_string(attempts).unwrap(), "42\n");
        assert_eq!(out.stdout, b"{\"ok\":true}\n");
    }

    /// A daemon that doesn't answer has its own last words said, and none of them is taken for
    /// the account's: the journal of its unit holds what its agents write too (they run in its
    /// cgroup), and a line there that began as a refusal of a link was the step's failure, in
    /// Set Up's words. Run as the step runs it, with fakes alone for the daemon, its service
    /// and its journal.
    #[test]
    fn the_daemons_last_words_are_never_the_accounts() {
        let base = crate::test_dir::TestDir::new("daemon-said");
        let bin = base.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let fake = |name, body: &str| daemon_status_tool(&bin, name, body);
        fake("runuser", &format!("printf '%s\\n' 'no answer' '{LINK_IN_THE_WAY}\t~/.ssh\t/etc' >&2; exit 1"));
        fake("timeout", "shift 3; exec \"$@\"");
        fake("sleep", "echo 'kept polling after the unit failed' >&2");
        fake("systemctl", "echo failed");
        fake("journalctl", &format!("printf '%s\\n' 'starting' '{LINK_IN_THE_WAY}\t~/.gnupg\t/root'"));
        for tool in ["sed", "awk", "tail"] {
            let real = ["/usr/bin", "/bin"].iter().map(|d| Path::new(d).join(tool)).find(|p| p.exists()).unwrap();
            std::os::unix::fs::symlink(real, bin.join(tool)).unwrap();
        }
        let out = Command::new("/bin/sh").args(["-c", &await_daemon_script(DEFAULT_HOST_USER, true)]).env_clear().env("PATH", &bin).output().unwrap();
        assert!(out.stderr.is_empty(), "{out:?}");
        let said = String::from_utf8(out.stdout).unwrap();
        assert!(said.contains("Its last log lines:\n  starting\n"), "{said}");
        let (reason, _) = check_ok(ExecOutput { exit_code: out.status.code().unwrap_or(0) as u32, stdout: said.clone(), stderr: String::new() }).unwrap_err();
        assert_eq!(reason, "Exited with status 1.", "{said}");
        assert!(!said.lines().any(|l| said_of_the_account(l).is_some()), "{said}");
    }

    #[test]
    fn rejects_non_linux_or_missing_sudo_with_cant_reason() {
        let mut probe = sample_probe(false);
        probe.os = "Darwin".into();
        let req = sample_req(SetupTarget::Remote { address: "sam@mac".into(), auth: SshAuth::Auto }, SetupMode::DedicatedUser);
        let refusal = plan_setup(&probe, &req).err().expect("a Mac cannot run the host daemon");
        assert!(refusal.title.contains("macOS"), "{}", refusal.title);

        let mut no_sudo = sample_probe(false);
        no_sudo.has_sudo = false;
        no_sudo.passwordless_sudo = false;
        assert!(plan_setup(&no_sudo, &req).is_err());
    }

    #[test]
    fn parses_probe_output_including_rex_and_server_ip() {
        let raw = "OS=Linux\nARCH=x86_64\nDISTRO=Ubuntu 24.04 LTS\nSYSTEMD=1\nUSER=sam\nHOME=/home/sam\nUID=1000\nHAS_SUDO=1\nNOPASS_SUDO=1\nSSH_SERVER_IP=203.0.113.7\nFETCHER=curl\nARMADAD_PATH=\nARMADAD_VER=\nOF_INSTALLED=0\nDEDICATED_EXISTS=0\nDEDICATED_KEY=0\nQUIC_WRAP=0\nSVC_ACTIVE=0\nSVC_ENABLED=0\nDAEMON_HEALTHY=0\nLINGER=1\nREX=1\nCLIS= claude codex agy pi\n";
        let p = parse_probe_output(raw, false, None);
        assert_eq!(p.os, "Linux");
        assert_eq!(p.detected_server_ip.as_deref(), Some("203.0.113.7"));
        assert!(p.rex_detected);
        assert!(p.linger_enabled);
        assert_eq!(p.installed_clis, vec!["claude", "codex", "agy", "pi"]);
        assert!(p.summary_line(Some("203.0.113.7")).contains("Olo\u{00a0}Rex detected (untouched)"));
    }

    /// Take Back removes the agents' account's sudoers file where a Set Up wrote it (each text
    /// one ever wrote), and nothing else: one written by hand (a Set Up's with a line added)
    /// is left, and named; none is said. Run as its step runs, against a folder of the
    /// test's own, with a PATH of the two commands it uses. (Ben's E5; the lead: "Take Back…
    /// removes Set Up's own file and nothing else".)
    #[test]
    fn take_back_removes_a_set_ups_own_sudoers_file_and_nothing_else() {
        let dir = crate::test_dir::TestDir::new("take-back-sudo");
        let bin = dir.join("bin");
        let sudoers = dir.join("sudoers.d");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&sudoers).unwrap();
        for tool in ["base64", "rm"] {
            std::os::unix::fs::symlink(format!("/usr/bin/{tool}"), bin.join(tool)).unwrap();
        }
        let file = sudoers.join("acct");
        let run = || {
            let out = Command::new("/bin/sh").arg("-c").arg(take_back_sudo_script("acct", &sudoers.to_string_lossy(), false)).env_clear().env("PATH", &bin).output().unwrap();
            assert!(out.status.success(), "{out:?}");
            String::from_utf8_lossy(&out.stdout).into_owned()
        };
        for text in set_ups_sudoers("acct") {
            std::fs::write(&file, &text).unwrap();
            let said = run();
            assert!(!file.exists(), "a Set Up's own file was left: {text:?} ({said})");
            assert!(said.contains("removed"), "{said}");
        }
        let by_hand = format!("{}acct ALL=(ALL) NOPASSWD: /usr/bin/podman\n", set_ups_sudoers("acct").next().unwrap());
        std::fs::write(&file, &by_hand).unwrap();
        let said = run();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), by_hand, "a file written by hand was changed");
        assert!(said.contains(&format!("left {}: no Set Up wrote it", file.display())), "{said}");
        std::fs::remove_file(&file).unwrap();
        assert!(run().contains("nothing to take back"));
    }

    /// The probe tells the agents' account's sudo apart (a Set Up's own, by its text; one
    /// written by hand; none; Set Up's record alone, where the file can't be read without the
    /// person's password), and Take Back's step is planned only where the person chose it and
    /// a Set Up's own is found: never for a file written by hand, never unasked.
    #[test]
    fn take_back_is_planned_only_for_a_set_ups_own_sudo_and_only_when_chosen() {
        let b64 = |t: &str| base64::engine::general_purpose::STANDARD.encode(t);
        let set_ups = set_ups_sudoers(DEFAULT_HOST_USER).last().unwrap();
        let by_hand = format!("{DEFAULT_HOST_USER} ALL=(ALL) NOPASSWD: /usr/bin/podman\n");
        let found = |line: &str, recorded: bool| {
            let receipt = ProvisionReceipt { installed_sudoers: recorded, ..Default::default() };
            let said = format!("USER=sam\nUID=1000\n{line}\nSYS_RECEIPT_B64={}\n", b64(&serde_json::to_string(&receipt).unwrap()));
            parse_probe_output(&said, false, None).agents_sudo
        };
        assert_eq!(found(&format!("DED_SUDOERS={}", b64(&set_ups)), false), AgentsSudo::SetUps);
        assert_eq!(found(&format!("DED_SUDOERS={}", b64(&by_hand)), true), AgentsSudo::ByHand);
        assert_eq!(found("DED_SUDOERS=none", true), AgentsSudo::None);
        assert_eq!(found("DED_SUDOERS=unseen", true), AgentsSudo::Recorded);
        assert_eq!(found("DED_SUDOERS=unseen", false), AgentsSudo::None);
        // (Login-user mode's probe has no line: nothing, whatever the record says.)
        assert_eq!(found("", true), AgentsSudo::None);

        let planned = |sudo: AgentsSudo, chosen: bool, mode: SetupMode| {
            let mut probe = sample_probe(false);
            probe.agents_sudo = sudo;
            let req = SetupRequest { take_back_sudo: chosen, ..sample_req(SetupTarget::Remote { address: "sam@203.0.113.7".into(), auth: SshAuth::Auto }, mode) };
            plan_setup(&probe, &req).unwrap().iter().any(|s| matches!(s.action, StepAction::TakeBackSudo { .. }) && s.needs_root)
        };
        assert!(planned(AgentsSudo::SetUps, true, SetupMode::DedicatedUser));
        assert!(planned(AgentsSudo::Recorded, true, SetupMode::DedicatedUser));
        assert!(!planned(AgentsSudo::SetUps, false, SetupMode::DedicatedUser), "taken back unasked");
        assert!(!planned(AgentsSudo::ByHand, true, SetupMode::DedicatedUser), "a file written by hand planned for removal");
        assert!(!planned(AgentsSudo::SetUps, true, SetupMode::LoginUser));
    }

    /// Host piece steps ("Update Olo host helper", "Update Token Manager", "Update Agent Screens")
    /// follow release `X` when installed and behind, pass `--tag X --no-chrome` (never `--under-screens`
    /// and never `latest` on release builds), and are never planned for absent or current pieces.
    #[test]
    fn update_agent_screens_planned_only_when_installed_and_stale() {
        let b64 = |t: &str| base64::engine::general_purpose::STANDARD.encode(t);
        let parsed = |account_lines: &str| {
            let said = format!("USER=sam\nUID=1000\nARCH=x86_64\nACCOUNT_SAID={}\n", b64(account_lines));
            parse_probe_output(&said, false, None)
        };
        assert_eq!(parsed("AGENT_SCREENS_DESKTOP=absent\nCARRIED_HELPER=0\nANY_HELPER=0\nHOST_POOL=absent\n").agent_screens_desktop, AgentScreensDesktop::Absent);
        assert_eq!(
            parsed("AGENT_SCREENS_DESKTOP=current\tv2026.12.10.3\t2026.12.10-12345678\tdana/olo\nCARRIED_HELPER=1\nANY_HELPER=1\n").agent_screens_desktop,
            AgentScreensDesktop::Installed {
                isolates: true,
                tag: Some("v2026.12.10.3".into()),
                version: Some("2026.12.10-12345678".into()),
                repo: Some("dana/olo".into()),
            }
        );
        let stale_probe = parsed("AGENT_SCREENS_DESKTOP=stale\t\t2026.12.07-084b6a61\t\nCARRIED_HELPER=1\n");
        assert_eq!(
            stale_probe.agent_screens_desktop,
            AgentScreensDesktop::Installed { isolates: false, tag: None, version: Some("2026.12.07-084b6a61".into()), repo: None }
        );
        assert_eq!(stale_probe.agent_screens_desktop.display_release().as_deref(), Some("v2026.12.07"));
        assert!(stale_probe.carried_helper_present);
        let pool_probe = parsed("HOST_POOL=installed\tolo-pool-host-old\tv2026.12.07\n");
        assert!(pool_probe.host_pool.installed && !pool_probe.host_pool.current);
        assert_eq!(pool_probe.host_pool.release.as_deref(), Some("v2026.12.07"));
        let pool_cur = parsed(&format!("HOST_POOL=installed\t{}\tv2026.12.10.3\n", olo_pool_ui::remote::program()));
        assert!(pool_cur.host_pool.installed && pool_cur.host_pool.current);

        let remote = || SetupTarget::Remote { address: "sam@203.0.113.7".into(), auth: SshAuth::Auto };
        let plan_with = |desktop: AgentScreensDesktop, pool: HostPoolProbe, mode: SetupMode, carried_helper: bool, any_helper: bool, tag: Option<&str>, ver: Option<&str>, repo: Option<&str>| {
            let mut probe = sample_probe(false);
            probe.agent_screens_desktop = desktop;
            probe.host_pool = pool;
            probe.carried_helper_present = carried_helper;
            probe.any_helper_present = any_helper;
            let req = sample_req(remote(), mode);
            plan_setup_for_release(&probe, &req, tag, ver, repo, true).unwrap()
        };

        for mode in [SetupMode::DedicatedUser, SetupMode::LoginUser] {
            // Absent pieces: none of the update steps are planned.
            let empty = plan_with(AgentScreensDesktop::Absent, HostPoolProbe::default(), mode, false, false, Some("v2026.12.10.3"), Some("2026.12.10-12345678"), None);
            assert!(!empty.iter().any(|s| matches!(s.id, "update-helper" | "update-token-pool" | "update-agent-screens")));

            // Current pieces matching release X: none of the update steps are planned.
            let cur_screens = AgentScreensDesktop::Installed {
                isolates: true,
                tag: Some("v2026.12.10.3".into()),
                version: Some("2026.12.10-12345678".into()),
                repo: Some("Dana/Olo".into()),
            };
            let cur_pool = HostPoolProbe { installed: true, current: true, link: Some(olo_pool_ui::remote::program()), release: Some("v2026.12.10.3".into()) };
            let current = plan_with(cur_screens.clone(), cur_pool.clone(), mode, true, true, Some("v2026.12.10.3"), Some("2026.12.10-12345678"), None);
            assert!(!current.iter().any(|s| matches!(s.id, "update-helper" | "update-token-pool" | "update-agent-screens")));
            // (The same repository whatever its case, as on GitHub.)
            let from_fork = plan_with(cur_screens.clone(), cur_pool.clone(), mode, true, true, Some("v2026.12.10.3"), Some("2026.12.10-12345678"), Some("dana/olo"));
            assert!(!from_fork.iter().any(|s| s.id == "update-agent-screens"), "the fork's release is already here");

            // The same tag from the official repository (and from a record that names none,
            // made before Olo recorded the repository) is another release than the fork's.
            for repo in [Some("benmyles/olo"), None] {
                let official = AgentScreensDesktop::Installed {
                    isolates: true,
                    tag: Some("v2026.12.10.3".into()),
                    version: Some("2026.12.10-aaaaaaaa".into()),
                    repo: repo.map(str::to_owned),
                };
                let steps = plan_with(official.clone(), cur_pool.clone(), mode, true, true, Some("v2026.12.10.3"), Some("2026.12.10-12345678"), Some("dana/olo"));
                let step = steps.iter().find(|s| s.id == "update-agent-screens").expect("the fork's release replaces the official one of its tag");
                assert!(step.preview_cmd.contains("screen install --tag 'v2026.12.10.3' --repo 'dana/olo' --no-chrome"), "{}", step.preview_cmd);
                assert!(step.detail.contains("v2026.12.10.3 from benmyles/olo") && step.detail.contains("v2026.12.10.3 from dana/olo"), "{}", step.detail);
                // A target that names no repository compares the tag alone, as before.
                let unstamped = plan_with(official, cur_pool.clone(), mode, true, true, Some("v2026.12.10.3"), Some("2026.12.10-12345678"), None);
                assert!(!unstamped.iter().any(|s| s.id == "update-agent-screens"));
            }

            // Behind release X (screens isolating but older, pool older, helper older): all three planned in order.
            let older_screens = AgentScreensDesktop::Installed {
                isolates: true,
                tag: Some("v2026.12.09".into()),
                version: Some("2026.12.09-aaaaaaaa".into()),
                repo: Some("dana/olo".into()),
            };
            let older_pool = HostPoolProbe { installed: true, current: false, link: Some("olo-pool-host-old".into()), release: Some("v2026.12.07".into()) };
            let behind = plan_with(older_screens, older_pool, mode, false, true, Some("v2026.12.10.3"), Some("2026.12.10-12345678"), Some("dana/olo"));
            let h_idx = behind.iter().position(|s| s.id == "update-helper").expect("helper step planned");
            let p_idx = behind.iter().position(|s| s.id == "update-token-pool").expect("pool step planned");
            let s_idx = behind.iter().position(|s| s.id == "update-agent-screens").expect("screens step planned");
            assert!(h_idx < s_idx, "helper must be installed before UpdateAgentScreens runs it");
            let pool_step = &behind[p_idx];
            assert_eq!(pool_step.title, "Update Token Manager");
            assert!(pool_step.detail.contains("v2026.12.07") && pool_step.detail.contains("v2026.12.10.3"), "{}", pool_step.detail);
            assert!(pool_step.preview_cmd.contains("{\"do\":\"upgrade\"}"), "pool step must hand over in place");
            assert!(!pool_step.preview_cmd.contains("{\"do\":\"stop\"}"), "pool step must never stop running pool");
            let screens_step = &behind[s_idx];
            assert_eq!(screens_step.title, "Update Agent Screens");
            assert_eq!(screens_step.needs_root, mode == SetupMode::DedicatedUser);
            assert!(screens_step.detail.contains("v2026.12.09") && screens_step.detail.contains("v2026.12.10.3"), "{}", screens_step.detail);
            // (The release's tag goes with the repository that publishes it: a fork's tags
            // exist only in the fork.)
            assert!(screens_step.preview_cmd.contains("screen install --tag 'v2026.12.10.3' --repo 'dana/olo' --no-chrome"), "{}", screens_step.preview_cmd);
            assert!(!screens_step.preview_cmd.contains("--under-screens"), "{}", screens_step.preview_cmd);

            // Stale pre-isolation bundle on a dev build (target=None): still planned, no raw hash, no internal env names.
            let stale = AgentScreensDesktop::Installed { isolates: false, tag: None, version: Some("2026.12.07-084b6a61".into()), repo: None };
            let stale_steps = plan_with(stale, HostPoolProbe::default(), mode, true, true, None, None, None);
            let step = stale_steps.iter().find(|s| s.id == "update-agent-screens").expect("stale isolation must plan Update Agent Screens");
            assert!(step.detail.contains("v2026.12.07") && !step.detail.contains("084b6a61"), "detail should show release name without hash: {}", step.detail);
            assert!(!step.detail.contains("OLO_SCREENS_STATE"), "detail must use plain words: {}", step.detail);
            assert!(step.preview_cmd.contains("screen install --no-chrome"), "{}", step.preview_cmd);
            assert!(!step.preview_cmd.contains("--under-screens"), "{}", step.preview_cmd);

            // Dev build with isolating screens (target=None): not planned.
            let dev_cur = plan_with(cur_screens, HostPoolProbe::default(), mode, true, true, None, None, None);
            assert!(!dev_cur.iter().any(|s| s.id == "update-agent-screens"), "dev build must not update isolating screens");

            // Host running newer helper, pool, and Agent Screens than this app: NEVER downgrade any of them.
            let newer_screens = AgentScreensDesktop::Installed { isolates: true, tag: Some("v2026.12.11".into()), version: Some("2026.12.11".into()), repo: Some("benmyles/olo".into()) };
            let newer_pool = HostPoolProbe { installed: true, current: false, link: Some("olo-pool-host-other".into()), release: Some("v2026.12.11".into()) };
            let mut probe_newer = sample_probe(false);
            probe_newer.running_release = Some("v2026.12.11".into());
            probe_newer.agent_screens_desktop = newer_screens;
            probe_newer.host_pool = newer_pool;
            probe_newer.carried_helper_present = false;
            probe_newer.any_helper_present = true;
            probe_newer.helper_release = Some("v2026.12.11".into());
            let req_newer = sample_req(remote(), mode);
            let newer_steps = plan_setup_for_release(&probe_newer, &req_newer, Some("v2026.12.10.3"), None, None, true).unwrap();
            assert!(!newer_steps.iter().any(|s| s.id == "update-helper"), "must never downgrade newer host helper");
            assert!(!newer_steps.iter().any(|s| s.id == "update-token-pool"), "must never downgrade a newer Token Manager on the host");
            assert!(!newer_steps.iter().any(|s| s.id == "update-agent-screens"), "must never downgrade newer host Agent Screens");
            // Where install-binary would replace a newer daemon with this older app's daemon, Confirm warns plainly.
            let warn = probe_newer.older_daemon_warning(&newer_steps, Some("v2026.12.10.3"));
            assert!(
                warn.as_deref().is_some_and(|w| w.contains("v2026.12.11") && w.contains("v2026.12.10.3") && w.contains("older build")),
                "expected older-daemon warning on Confirm, got {warn:?}"
            );
            assert!(probe_newer.older_daemon_warning(&newer_steps, Some("v2026.12.11")).is_none());
            assert!(probe_newer.older_daemon_warning(&newer_steps, Some("v2026.12.12")).is_none());

            // A newer helper is there, but not the one this build carries, which Update Agent
            // Screens runs: that one is put beside it before the step.
            let mut probe_mixed = sample_probe(false);
            probe_mixed.agent_screens_desktop =
                AgentScreensDesktop::Installed { isolates: true, tag: Some("v2026.12.10.3".into()), version: Some("2026.12.10-aaaaaaaa".into()), repo: Some("benmyles/olo".into()) };
            probe_mixed.carried_helper_present = false;
            probe_mixed.any_helper_present = true;
            probe_mixed.helper_release = Some("v2026.12.11".into());
            let mixed = plan_setup_for_release(&probe_mixed, &sample_req(remote(), mode), Some("v2026.12.10.3"), Some("2026.12.10-12345678"), Some("dana/olo"), true).unwrap();
            let helper_at = mixed.iter().position(|s| s.id == "update-helper").expect("the helper Update Agent Screens runs is put");
            let screens_at = mixed.iter().position(|s| s.id == "update-agent-screens").expect("the fork's release replaces the official one of its tag");
            assert!(helper_at < screens_at, "the helper must be there before Update Agent Screens runs it");
        }

        // daemon_is_behind_for boundaries: app older, same, newer, and dev builds.
        assert!(daemon_is_behind_for(Some("v2026.12.10.3"), None, Some("aaa"), Some("v2026.12.11"), None, Some("bbb")));
        assert!(!daemon_is_behind_for(Some("v2026.12.11"), None, Some("aaa"), Some("v2026.12.11"), None, Some("bbb")));
        assert!(!daemon_is_behind_for(Some("v2026.12.11"), None, Some("aaa"), Some("v2026.12.10.3"), None, Some("bbb")));
        // Dev build on either side falls back to SHA-256 hash comparison.
        assert!(daemon_is_behind_for(None, None, Some("aaa"), Some("v2026.12.10.3"), None, Some("bbb")));
        assert!(!daemon_is_behind_for(None, None, Some("aaa"), Some("v2026.12.10.3"), None, Some("aaa")));
        assert!(daemon_is_behind_for(Some("v2026.12.11"), None, Some("aaa"), None, None, Some("bbb")));
        assert!(!daemon_is_behind_for(Some("v2026.12.11"), None, Some("bbb"), None, None, Some("bbb")));
    }

    /// Set Up's "Let ACCOUNT run containers" is a choice the person sees whole (GO point 1 of
    /// ARMADA-HOST-9 R): planned only where the probe finds something of it missing and the
    /// box is left ticked, naming each thing it does on that host (the packages by name, the
    /// subordinate ids, lingering, the account's podman service, and in the person's own
    /// account the one link systemd writes there); never where it is unticked, where all of it
    /// is there, or where podman is to be installed and the host has no package manager Set
    /// Up knows.
    #[test]
    fn the_containers_step_is_offered_whole_and_only_where_something_is_missing() {
        let remote = || SetupTarget::Remote { address: "sam@203.0.113.7".into(), auth: SshAuth::Auto };
        let plan = |found: ContainersProbe, manager: Option<&str>, mode: SetupMode, ticked: bool| {
            let mut probe = sample_probe(false);
            probe.pkg_manager = manager.map(str::to_owned);
            probe.containers = found;
            let req = SetupRequest { containers: ticked, ..sample_req(remote(), mode) };
            plan_setup(&probe, &req).unwrap().into_iter().find(|s| s.id == "containers")
        };
        let bare = ContainersProbe { lacks: vec!["podman".into(), "pasta".into(), "newuidmap".into(), "userbus".into()], subids: false, socket: Some(false) };
        let step = plan(bare.clone(), Some("apt-get"), SetupMode::DedicatedUser, true).expect("not offered on a host with nothing of it");
        assert!(step.needs_root);
        for named in ["podman, passt, uidmap and dbus-user-session", "subordinate ids", "podman.socket", "lingers", "outlives"] {
            assert!(step.detail.contains(named), "the step doesn't say {named:?}: {}", step.detail);
        }
        assert!(step.preview_cmd.contains("enable --now podman.socket") && step.preview_cmd.contains("usermod --add-subuids"), "{}", step.preview_cmd);
        assert!(plan(bare.clone(), Some("dnf"), SetupMode::DedicatedUser, true).unwrap().detail.contains("podman, passt, shadow-utils and dbus-broker"));
        assert!(plan(bare.clone(), Some("apt-get"), SetupMode::DedicatedUser, false).is_none(), "done though unticked");
        assert!(plan(bare.clone(), None, SetupMode::DedicatedUser, true).is_none(), "planned with no package manager to install podman with");
        let ready = ContainersProbe { lacks: Vec::new(), subids: true, socket: Some(true) };
        assert!(plan(ready, Some("apt-get"), SetupMode::DedicatedUser, true).is_none(), "offered where all of it is there");

        // (The person's own account, only its service off: as them, no root, the link named.)
        let off = ContainersProbe { lacks: Vec::new(), subids: true, socket: Some(false) };
        let own = plan(off, None, SetupMode::LoginUser, true).expect("not offered where the service is off");
        assert!(!own.needs_root, "root asked for the person's own service");
        assert!(own.detail.contains("your own account") && own.detail.contains("/home/sam/.config/systemd/user/sockets.target.wants/podman.socket"), "{}", own.detail);
        assert!(!own.detail.contains("Installs") && !own.detail.contains("subordinate"), "{}", own.detail);
    }

    /// The lines of `script` that root would run naming an account's home by any of `tokens`
    /// (its path, `$HOME`, `~`, its field of the account's entry…), its `\` continuations
    /// joined: all but what is done as the account, each `AS_THE_ACCOUNT` heredoc opened by
    /// `runuser -u` or by a function of the script's own that is one (`as_u`, `as_agents`),
    /// with nothing else on its line to redirect or pipe; and but `whole`, lines allowed as
    /// they are (a function that is the account is one defined, in one of its branches, by
    /// `runuser -u`: in the other it runs as the account already). A heredoc of that name
    /// opened otherwise is itself one of them.
    fn root_names_home(script: &str, tokens: &[&str], whole: &[String]) -> Vec<String> {
        let joined = script.replace("\\\n", " ");
        let opened = format!("<<'{AS_THE_ACCOUNT}'");
        let runs_as_the_account = |opener: &str| {
            let run = opener.trim_start_matches("if ").trim_start_matches("elif ");
            let by_function = ["as_u ", "as_agents "].iter().find(|f| run.starts_with(**f)).is_some_and(|f| {
                let name = f.trim();
                joined.split(&format!("{name}() {{")).skip(1).any(|def| def.split('}').next().unwrap_or("").contains("runuser -u"))
            });
            let before = &run[..run.len() - opened.len()];
            (run.starts_with("runuser -u ") || by_function) && !before.contains(['>', '|', ';', '&', '`'])
        };
        let mut found = Vec::new();
        let mut lines = joined.lines().map(str::trim);
        while let Some(line) = lines.next() {
            if line.ends_with(&opened) {
                if !runs_as_the_account(line) {
                    found.push(line.to_owned());
                }
                for body in lines.by_ref() {
                    if body == AS_THE_ACCOUNT {
                        break;
                    }
                }
                continue;
            }
            if line.starts_with('#') || whole.iter().any(|w| w == line) {
                continue;
            }
            if tokens.iter().any(|t| line.contains(t)) {
                found.push(line.to_owned());
            }
        }
        found
    }

    /// What names an account's home in a script: its path, `$home`, `$HOME`, `~` and the
    /// account's entry's field for it.
    fn home_tokens(home: &str) -> Vec<&str> {
        vec![home, "$home", "${home}", "$HOME", "${HOME}", "~", "-f6", "$6"]
    }

    /// Nothing root runs, in Set Up, Deprovision or their probes, names a path in an account's
    /// home but in what it does as the account (ARMADA-HOST-9 S): root followed links there
    /// (a link at `~/.ssh/authorized_keys` to /etc/passwd had root append a key to it and give
    /// it to the account; at `~/.local` to /etc, make `/etc/bin` the account's). The lines the
    /// test allows whole: `useradd`, making the home, and the one mend of `~/.local`, whose
    /// `stat` and `chown -h` follow no link. Every step that can be planned is rendered, each
    /// kind of it, in both modes, and Deprovision's; first, the test shows it finds a write, a
    /// read, a path through a variable and a heredoc not the account's. (Named whole too: the
    /// daemon this computer carries, where it is in the person's home, which root's install
    /// names and only who asked sudo reads.)
    #[test]
    fn root_names_no_home_but_as_the_account() {
        let u = DEFAULT_HOST_USER;
        let home = format!("/home/{u}");
        let tokens = home_tokens(&home);
        let whole: Vec<String> = mend_local_sh(u).lines().map(|l| l.trim().to_owned()).chain([format!("id -u '{u}' >/dev/null 2>&1    || useradd -m -d '/home/{u}' -s /bin/bash '{u}'")]).collect();

        // (What it finds.)
        for planted in [
            format!("install -d -o '{u}' -g '{u}' -m 0700 '{home}/.ssh'"),
            format!("grep -Fq \"$BLOB\" '{home}/.ssh/authorized_keys'"),
            format!("h=$(getent passwd '{u}' | cut -d: -f6)\ninstall -d \"$h/.ssh\""),
            format!("cat > /etc/x <<'{AS_THE_ACCOUNT}'\nkey\n{AS_THE_ACCOUNT}"),
            format!("runuser -u '{u}' -- sh -s > '{home}/x' <<'{AS_THE_ACCOUNT}'\n:\n{AS_THE_ACCOUNT}"),
            format!("as_u() {{ env \"$@\"; }}\nas_u sh -s <<'{AS_THE_ACCOUNT}'\n:\n{AS_THE_ACCOUNT}"),
        ] {
            assert_ne!(root_names_home(&planted, &tokens, &whole), Vec::<String>::new(), "not found: {planted}");
        }
        assert_eq!(root_names_home(&as_the_account(u, "touch .ssh/authorized_keys"), &tokens, &whole), Vec::<String>::new());

        let key = KeyLine::of("ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAITestKey sam@workstation", "sam");
        let setup = [
            StepAction::CreateDedicatedUser { user: u.into(), key: key.clone(), key_on_input: true },
            StepAction::CreateDedicatedUser { user: u.into(), key: key.clone(), key_on_input: false },
            StepAction::CreateDedicatedUser { user: u.into(), key: None, key_on_input: false },
            StepAction::TakeBackSudo { user: u.into() },
            StepAction::InstallBinaryFromLocal { target_user: "sam".into(), local_path: PathBuf::from("/usr/local/bin/olo-armadad"), sha256_hex: "0".repeat(64), len: 1234 },
            StepAction::InstallBinaryFromRelease { target_user: "sam".into(), arch: "x86_64".into(), fetcher: Fetcher::Curl },
            StepAction::InstallShell { user: u.into(), install: true },
            StepAction::InstallScreenLibraries { manager: "apt-get".into() },
            StepAction::LetRunContainers { user: u.into(), manager: "apt-get".into(), lacks: vec!["podman".into(), "userbus".into()], subids: true, as_root: true },
            StepAction::ReloadDaemon { target_user: u.into(), as_dedicated: true, sha256_hex: "0".repeat(64), restart: false },
            StepAction::InstallQuicWrapper { target_user: u.into(), target_home: home.clone(), bind_ip: "203.0.113.7".into(), needs_root: true },
            StepAction::InstallDedicatedService { user: u.into(), files: 1_048_576, most: 2_000_000 },
            StepAction::EnableUserLinger { user: u.into() },
            StepAction::InstallLoginUserService { target_home: home.clone(), files: 1_048_576, most: 2_000_000 },
            StepAction::VerifyDaemon { target_user: u.into(), as_dedicated: true },
            StepAction::CleanTempByAge { target_user: u.into(), as_dedicated: true, days: 7 },
            StepAction::UpdateHelper { target_user: u.into(), as_dedicated: true, arch: "x86_64".into() },
            StepAction::UpdateTokenPool { target_user: u.into(), as_dedicated: true, arch: "x86_64".into() },
            StepAction::UpdateAgentScreens { target_user: u.into(), as_dedicated: true, arch: "x86_64".into(), target_tag: Some("v2026.12.10.3".into()), target_repo: Some("dana/olo".into()) },
            StepAction::UpdateAgentScreens { target_user: u.into(), as_dedicated: true, arch: "x86_64".into(), target_tag: None, target_repo: None },
            StepAction::RaiseLimits { user: u.into(), as_dedicated: true, kernel: true, daemon: Some(2_000_000), manager: Some(1_048_576), signins: Some(1_048_576), files: 1_048_576 },
        ];
        assert_eq!(setup.iter().map(std::mem::discriminant).collect::<std::collections::HashSet<_>>().len(), 18, "a step of every kind");
        let login = [
            StepAction::LetRunContainers { user: "sam".into(), manager: "dnf".into(), lacks: vec!["podman".into()], subids: true, as_root: true },
            StepAction::EnableUserLinger { user: "sam".into() },
            StepAction::InstallBinaryFromLocal { target_user: "sam".into(), local_path: PathBuf::from("/home/sam/.local/olo/olo-armadad"), sha256_hex: "0".repeat(64), len: 1234 },
        ];
        for (action, home) in setup.iter().map(|a| (a, home.as_str())).chain(login.iter().map(|a| (a, "/home/sam"))) {
            if !step_runs_as_root(action) {
                continue;
            }
            let tokens = home_tokens(home);
            // (What root runs: its preview has the person's part of a step too, the upload's.
            // The daemon this computer carries, where it is in the person's home, is named by
            // root's install, and read only by who asked sudo, as them:
            // `the_daemon_is_checked_and_installed_from_roots_own_copy`.)
            let mut whole = whole.clone();
            if let StepAction::InstallBinaryFromLocal { local_path, .. } = action {
                whole.push(format!("src='{}'", local_path.display()));
            }
            for is_local in [false, true] {
                let script = render_step_script(action, is_local, false);
                assert_eq!(root_names_home(&script, &tokens, &whole), Vec::<String>::new(), "{action:?}, here {is_local}:\n{script}");
            }
        }

        let deprovision = [
            DeprovisionAction::RemoveSystemService,
            DeprovisionAction::RemoveUserService { target_home: "/home/sam".into() },
            DeprovisionAction::DisableUserLinger { user: u.into() },
            DeprovisionAction::RemoveUserWrappers { target_home: "/home/sam".into(), remove_wrapper: true, remove_oa_link: true },
            DeprovisionAction::RemoveUserStateDir { target_home: "/home/sam".into() },
            DeprovisionAction::RemoveSystemBinaries,
            DeprovisionAction::DisablePodmanSocket { user: u.into(), as_root: true },
            DeprovisionAction::RemoveBrush,
            DeprovisionAction::RemoveDedicatedSudoers { user: u.into() },
            DeprovisionAction::RemoveDedicatedUser { user: u.into(), delete_home: true },
            DeprovisionAction::RemoveSystemReceipt,
            DeprovisionAction::TakeBackLimits { kernel: true, accounts: vec![u.into(), "sam".into()], uids: vec!["1001".into(), "1000".into()] },
            DeprovisionAction::VerifyClean { expect_user_removed: true, dedicated_user: u.into(), binary: INSTALL_BIN_PATH.into() },
        ];
        assert_eq!(deprovision.iter().map(std::mem::discriminant).collect::<std::collections::HashSet<_>>().len(), 13, "a step of every kind");
        for action in deprovision.iter().filter(|a| deprovision_runs_as_root(a)) {
            for preview in [false, true] {
                let script = render_deprovision_script(action, preview);
                assert_eq!(root_names_home(&script, &tokens, &whole), Vec::<String>::new(), "{action:?}:\n{script}");
            }
        }

        // (The probes run as who signed in, root where that is who: the agents' home is read
        // in them only as the account. `$HOME` there is who signed in's own.)
        let agents_home = [home.as_str(), "~olo-agent-armada", "-f6", "$6"];
        for probe in [probe_script(SetupMode::DedicatedUser, Some("AAAAC3NzaC1lZDI1NTE5AAAAITestKey")), probe_script(SetupMode::LoginUser, None), deprovision_probe_script()] {
            assert_eq!(root_names_home(&probe, &agents_home, &[]), Vec::<String>::new(), "{probe}");
        }
    }

    /// Every line Set Up and Deprovision give a host fits in what a shell takes in one piece as
    /// it is carried there ([`crate::transport::LINE_MOST`], Linux's 128 KiB: the account's
    /// shell is given it as one argument, and `/bin/sh` its quoted word as one again), so a
    /// step grown past it fails here, by its name, and not on a host. Each kind of step once, as
    /// the runner is given it (root's by the longest form, sudo asking a password), and the
    /// probes and the upload; the longest is Set Up's probe (docs/HACKING.md has the sizes).
    /// A step of each kind Set Up has, and one of each Deprovision has (a kind added fails to
    /// build here till it has its place, and its tests till it has a step in the list).
    fn a_step_of_every_kind() -> (Vec<StepAction>, Vec<DeprovisionAction>) {
        let u = DEFAULT_HOST_USER;
        let home = format!("/home/{u}");
        let key = KeyLine::of("ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAITestKey sam@workstation", "sam");
        let lacks = || vec!["podman".to_owned(), "pasta".to_owned(), "newuidmap".to_owned(), "userbus".to_owned()];
        let setup = vec![
            StepAction::CreateDedicatedUser { user: u.into(), key: key.clone(), key_on_input: true },
            StepAction::CreateDedicatedUser { user: u.into(), key: key.clone(), key_on_input: false },
            StepAction::TakeBackSudo { user: u.into() },
            StepAction::InstallBinaryFromLocal { target_user: "sam".into(), local_path: PathBuf::from("/usr/local/bin/olo-armadad"), sha256_hex: "0".repeat(64), len: 1234 },
            StepAction::InstallBinaryFromRelease { target_user: "sam".into(), arch: "x86_64".into(), fetcher: Fetcher::Curl },
            StepAction::InstallShell { user: u.into(), install: true },
            StepAction::InstallScreenLibraries { manager: "apt-get".into() },
            StepAction::InstallScreenLibraries { manager: "dnf".into() },
            StepAction::LetRunContainers { user: u.into(), manager: "apt-get".into(), lacks: lacks(), subids: true, as_root: true },
            StepAction::LetRunContainers { user: "sam".into(), manager: "dnf".into(), lacks: lacks(), subids: true, as_root: false },
            StepAction::ReloadDaemon { target_user: u.into(), as_dedicated: true, sha256_hex: "0".repeat(64), restart: false },
            StepAction::InstallQuicWrapper { target_user: u.into(), target_home: home.clone(), bind_ip: "203.0.113.7".into(), needs_root: true },
            StepAction::InstallQuicWrapper { target_user: "sam".into(), target_home: "/home/sam".into(), bind_ip: "203.0.113.7".into(), needs_root: false },
            StepAction::InstallDedicatedService { user: u.into(), files: 1_048_576, most: 2_000_000 },
            StepAction::EnableUserLinger { user: u.into() },
            StepAction::InstallLoginUserService { target_home: home.clone(), files: 1_048_576, most: 2_000_000 },
            StepAction::VerifyDaemon { target_user: u.into(), as_dedicated: true },
            StepAction::CleanTempByAge { target_user: u.into(), as_dedicated: true, days: 7 },
            StepAction::UpdateHelper { target_user: u.into(), as_dedicated: true, arch: "x86_64".into() },
            StepAction::UpdateHelper { target_user: "sam".into(), as_dedicated: false, arch: "x86_64".into() },
            StepAction::UpdateTokenPool { target_user: u.into(), as_dedicated: true, arch: "x86_64".into() },
            StepAction::UpdateTokenPool { target_user: "sam".into(), as_dedicated: false, arch: "x86_64".into() },
            StepAction::UpdateAgentScreens { target_user: u.into(), as_dedicated: true, arch: "x86_64".into(), target_tag: Some("v2026.12.10.3".into()), target_repo: Some("dana/olo".into()) },
            StepAction::UpdateAgentScreens { target_user: u.into(), as_dedicated: true, arch: "x86_64".into(), target_tag: None, target_repo: None },
            StepAction::UpdateAgentScreens { target_user: "sam".into(), as_dedicated: false, arch: "x86_64".into(), target_tag: Some("v2026.12.10.3".into()), target_repo: Some("dana/olo".into()) },
            StepAction::UpdateAgentScreens { target_user: "sam".into(), as_dedicated: false, arch: "x86_64".into(), target_tag: None, target_repo: None },
            StepAction::AgentProgram { cli: olo_armada_proto::CliKind::Claude, target_user: u.into(), as_dedicated: true },
            StepAction::RaiseLimits { user: u.into(), as_dedicated: true, kernel: true, daemon: Some(2_000_000), manager: Some(1_048_576), signins: Some(1_048_576), files: 1_048_576 },
        ];
        // (Each kind of step once: a kind added fails to build here till it has its place, and
        // this test till it has a step in the list.)
        let kind = |a: &StepAction| match a {
            StepAction::CreateDedicatedUser { .. } => 0,
            StepAction::TakeBackSudo { .. } => 1,
            StepAction::InstallBinaryFromLocal { .. } => 2,
            StepAction::InstallBinaryFromRelease { .. } => 3,
            StepAction::InstallShell { .. } => 4,
            StepAction::InstallScreenLibraries { .. } => 5,
            StepAction::LetRunContainers { .. } => 6,
            StepAction::ReloadDaemon { .. } => 7,
            StepAction::InstallQuicWrapper { .. } => 8,
            StepAction::InstallDedicatedService { .. } => 9,
            StepAction::EnableUserLinger { .. } => 10,
            StepAction::InstallLoginUserService { .. } => 11,
            StepAction::VerifyDaemon { .. } => 12,
            StepAction::AgentProgram { .. } => 18,
            StepAction::CleanTempByAge { .. } => 13,
            StepAction::RaiseLimits { .. } => 14,
            StepAction::UpdateHelper { .. } => 15,
            StepAction::UpdateTokenPool { .. } => 16,
            StepAction::UpdateAgentScreens { .. } => 17,
        };
        let mut seen = [false; 19];
        setup.iter().for_each(|a| seen[kind(a)] = true);
        assert!(seen.iter().all(|s| *s), "a kind of Set Up's step has none in the list: {seen:?}");
        let deprovision = vec![
            DeprovisionAction::RemoveSystemService,
            DeprovisionAction::RemoveUserService { target_home: "/home/sam".into() },
            DeprovisionAction::DisableUserLinger { user: u.into() },
            DeprovisionAction::RemoveUserWrappers { target_home: "/home/sam".into(), remove_wrapper: true, remove_oa_link: true },
            DeprovisionAction::RemoveUserStateDir { target_home: "/home/sam".into() },
            DeprovisionAction::RemoveSystemBinaries,
            DeprovisionAction::DisablePodmanSocket { user: u.into(), as_root: true },
            DeprovisionAction::DisablePodmanSocket { user: "sam".into(), as_root: false },
            DeprovisionAction::RemoveBrush,
            DeprovisionAction::RemoveDedicatedSudoers { user: u.into() },
            DeprovisionAction::RemoveDedicatedUser { user: u.into(), delete_home: true },
            DeprovisionAction::RemoveSystemReceipt,
            DeprovisionAction::TakeBackLimits { kernel: true, accounts: vec![u.into(), "sam".into()], uids: vec!["1001".into(), "1000".into()] },
            DeprovisionAction::VerifyClean { expect_user_removed: true, dedicated_user: u.into(), binary: INSTALL_BIN_PATH.into() },
        ];
        let undo = |a: &DeprovisionAction| match a {
            DeprovisionAction::RemoveSystemService => 0,
            DeprovisionAction::RemoveUserService { .. } => 1,
            DeprovisionAction::DisableUserLinger { .. } => 2,
            DeprovisionAction::RemoveUserWrappers { .. } => 3,
            DeprovisionAction::RemoveUserStateDir { .. } => 4,
            DeprovisionAction::RemoveSystemBinaries => 5,
            DeprovisionAction::DisablePodmanSocket { .. } => 6,
            DeprovisionAction::RemoveBrush => 7,
            DeprovisionAction::RemoveDedicatedSudoers { .. } => 8,
            DeprovisionAction::RemoveDedicatedUser { .. } => 9,
            DeprovisionAction::RemoveSystemReceipt => 10,
            DeprovisionAction::VerifyClean { .. } => 11,
            DeprovisionAction::TakeBackLimits { .. } => 12,
        };
        let mut seen = [false; 13];
        deprovision.iter().for_each(|a| seen[undo(a)] = true);
        assert!(seen.iter().all(|s| *s), "a kind of Deprovision's step has none in the list: {seen:?}");

        (setup, deprovision)
    }

    /// The words of a shell script as [`waits_in`] reads them: a `;` where a command ends or
    /// begins, a `()` of a function's name by itself, comments left out, and quoted text as a `_`
    /// but for one word in double quotes.
    fn shell_words(script: &str) -> Vec<String> {
        let (mut words, mut word, mut chars) = (Vec::new(), String::new(), script.chars().peekable());
        while let Some(c) = chars.next() {
            let ends = match c {
                '\'' => {
                    chars.by_ref().find(|c| *c == '\'');
                    word.push('_');
                    continue;
                }
                '"' => {
                    let mut quoted = String::new();
                    while let Some(c) = chars.next().filter(|c| *c != '"') {
                        if c == '\\' {
                            chars.next();
                        }
                        quoted.push(c);
                    }
                    let one = quoted.chars().all(|c| c.is_ascii_alphanumeric() || "$._".contains(c));
                    word.push_str(if one || quoted.contains("$@") || quoted.contains("${@}") { &quoted } else { "_" });
                    continue;
                }
                '\\' => {
                    chars.next();
                    continue;
                }
                '$' if chars.peek() == Some(&'(') => continue,
                '#' if word.is_empty() => {
                    chars.by_ref().find(|c| *c == '\n');
                    ";"
                }
                '(' if chars.next_if_eq(&')').is_some() => "()",
                ' ' | '\t' => "",
                '\n' | ';' | '&' | '|' | '(' | ')' => ";",
                c => {
                    word.push(c);
                    continue;
                }
            };
            words.extend([std::mem::take(&mut word), ends.to_owned()].into_iter().filter(|w| !w.is_empty()));
        }
        words.push(word);
        words
    }

    /// Count each timeout with its kill grace, each deadline and each sleep
    /// in a loop. Unless timeout sets a shorter limit, ctl can use its entire
    /// budget. Count the longer branch of each if and count function calls
    /// where they occur. Fail the test if a wait cannot be measured.
    fn waits_in(script: &str) -> f64 {
        enum Block {
            Plain,
            Function(String),
            Loop { times: Option<f64>, from: usize, overrun: f64 },
            If { asked: f64, longest: f64 },
        }
        let words = shell_words(script);
        let word = |i: usize| words.get(i).map_or("", String::as_str);
        let (mut open, mut functions) = (vec![(Block::Plain, 0.0)], std::collections::HashMap::new());
        for i in 0..words.len() {
            let before = if i == 0 { ";" } else { word(i - 1) };
            let command = matches!(before, ";" | "then" | "do" | "else" | "{" | "!" | "if" | "elif" | "while" | "until");
            let next = word(i + 1).parse::<f64>();
            let (block, waits) = open.last_mut().unwrap();
            match word(i) {
                "timeout" if before == "-v" => {}
                "timeout" if word(i + 1) == "-k" => {
                    let grace = word(i + 2).parse::<f64>().unwrap();
                    if word(i + 3) == "$left" {
                        // The deadline counts where it is set. Only the last
                        // request can spend any unreserved grace past it.
                        let overrun = open.iter_mut().rev().find_map(|(b, _)| match b {
                            Block::Loop { overrun, .. } => Some(overrun),
                            _ => None,
                        }).unwrap();
                        let at = words[..i].iter().rposition(|s| s == "left=").unwrap();
                        let terms: Vec<_> = words[at + 1..i].iter().map(String::as_str).skip_while(|s| *s == ";").take_while(|s| *s != ";").collect();
                        let reserved = match terms.as_slice() {
                            [_, "-", _] => 0.0,
                            [_, "-", _, "-", n] => n.parse::<f64>().unwrap(),
                            _ => panic!("unrecognized deadline {terms:?}"),
                        };
                        *overrun = overrun.max(grace - reserved);
                    } else {
                        *waits += grace + word(i + 3).parse::<f64>().unwrap();
                    }
                }
                "timeout" => panic!("timeout without a kill grace in {script}"),
                "sleep" => *waits += next.unwrap_or_else(|_| panic!("sleep {}: how long?\n{script}", word(i + 1))),
                "ctl" if !words[..i].iter().rev().take_while(|w| *w != ";").any(|w| w == "timeout") => *waits += olo_token_pool::host::ASKED_WITHIN.as_secs_f64(),
                "+" if words[..i].iter().rfind(|w| *w != ";").is_some_and(|w| ["uptime", "now", "+%s"].contains(&w.as_str())) => *waits += next.unwrap(),
                "then" if command => {
                    if let Block::If { asked, .. } = block {
                        *asked += std::mem::take(waits);
                    }
                }
                "else" | "elif" if command => {
                    if let Block::If { longest, .. } = block {
                        *longest = longest.max(std::mem::take(waits));
                    }
                }
                "if" if command => open.push((Block::If { asked: 0.0, longest: 0.0 }, 0.0)),
                turns @ ("for" | "while" | "until") if command => {
                    // Keep command boundaries inside the list. An expansion
                    // or glob can produce any number of words, including none.
                    let mut head: Vec<_> = words[i + 1..].iter().map(String::as_str).take_while(|w| *w != "do").collect();
                    while head.last() == Some(&";") {
                        head.pop();
                    }
                    let times = match (turns, head.as_slice()) {
                        ("for", [_, "in", ";", "seq", last]) => last.parse::<u32>().ok().map(f64::from),
                        ("for", [_, "in", ";", "seq", first, last]) => first.parse::<u32>().ok().zip(last.parse::<u32>().ok()).map(|(first, last)| (f64::from(last) - f64::from(first) + 1.0).max(0.0)),
                        ("for", [_, "in", items @ ..]) if items.iter().all(|w| w.chars().all(|c| c.is_ascii_alphanumeric() || "._/+-".contains(c))) => Some(items.len() as f64),
                        ("while", ["[", _, "-lt", n, "]"]) => n.parse::<u32>().ok().map(f64::from),
                        _ => None,
                    };
                    open.push((Block::Loop { times, from: i, overrun: 0.0 }, 0.0));
                }
                "{" => open.push((if before == "()" { Block::Function(word(i - 2).to_owned()) } else { Block::Plain }, 0.0)),
                end @ ("fi" | "done" | "}") if command => {
                    let (block, waits) = open.pop().unwrap();
                    let (closes, waits) = match block {
                        Block::If { asked, longest } => ("fi", asked + longest.max(waits)),
                        Block::Loop { times: Some(times), .. } => ("done", times * waits),
                        Block::Loop { from, overrun, .. } => {
                            assert!(waits == 0.0 || (word(from) != "for" && words[from..i].iter().any(|w| w == "$left" || w == "$end")), "a loop of how many turns?\n{script}");
                            ("done", overrun)
                        }
                        Block::Plain => ("}", waits),
                        Block::Function(name) => {
                            functions.insert(name, waits);
                            ("}", 0.0)
                        }
                    };
                    assert_eq!(end, closes, "read wrong at word {i}:\n{script}");
                    open.last_mut().unwrap_or_else(|| panic!("read wrong at word {i}:\n{script}")).1 += waits;
                }
                name if command => *waits += functions.get(name).copied().unwrap_or(0.0),
                _ => {}
            }
        }
        assert_eq!(open.len(), 1, "read wrong:\n{script}");
        open[0].1
    }

    /// Every step's limit is longer than its script may wait by its own text, so that the script
    /// ends first and says why. Raising the limits was ended at 30 s, between the two sign-ins it
    /// tries for up to 30 s each, and left a file nobody had tried; Token Manager's step at 180 s,
    /// where its waits come to more than six minutes.
    #[test]
    fn every_steps_limit_is_longer_than_the_waits_in_its_script() {
        let (setup, deprovision) = a_step_of_every_kind();
        let steps = setup.iter().map(|a| (format!("{a:?}"), render_step_script(a, false, false), step_limit(a)));
        let steps = steps.chain(deprovision.iter().map(|a| (format!("{a:?}"), render_deprovision_script(a, false), deprovision_limit(a))));
        let read: Vec<(String, f64, f64)> = steps.map(|(name, script, limit)| (name, waits_in(&script), limit.as_secs_f64())).collect();
        let short: Vec<_> = read.iter().filter(|(_, waits, limit)| waits >= limit).collect();
        assert!(short.is_empty(), "ended by its limit before its own waits are over (step, waits, limit): {short:#?}");
        let waits = |kind: &str| read.iter().filter(|(name, ..)| name.starts_with(kind)).map(|(_, waits, _)| *waits).fold(0.0, f64::max);
        assert_eq!((waits("RaiseLimits"), waits("UpdateTokenPool")), (60.0, 405.0), "docs/HACKING.md has these");
    }

    #[test]
    fn both_socket_checks_must_finish_before_the_container_steps_limit() {
        let step = StepAction::LetRunContainers { user: "sam".into(), manager: "dnf".into(), lacks: vec![], subids: false, as_root: false };
        let script = render_step_script(&step, false, false);
        let limit = step_limit(&step).as_secs();
        assert_eq!(waits_in(&script), 20.0);
        // Each check sleeps half a second. Leave the last twenty for Podman.
        let last = 2 * limit - 21;
        let at_limit = script.replacen("$(seq 1 20)", &format!("$(seq 0 {last})"), 1);
        assert_eq!(waits_in(&at_limit), limit as f64);

        for list in ["in $items", "in trial-*", "in $(printf 'a b c d')", r#"in "$@""#, ""] {
            let unknown = script.replacen("in $(seq 1 20)", list, 1);
            assert!(std::panic::catch_unwind(|| waits_in(&unknown)).is_err(), "accepted {list:?}");
        }
    }

    /// Token Manager's step run whole, in both kinds of account, where the new one answers and
    /// where it never does: nothing of the person's in the home is touched. (The step's clean-up
    /// removes `$t`, which the script inside it had made the host's uptime: a file named
    /// `1000` went.) A build from before goes once the new one runs, and stays where it doesn't;
    /// a log, a backup or a program made not to run stays, whatever its name starts with.
    #[test]
    fn token_managers_step_removes_its_own_old_builds_and_nothing_else() {
        let ran = [(true, true), (true, false), (false, true), (false, false)].map(|(as_dedicated, answers)| {
            let dir = crate::test_dir::TestDir::new("pool-step");
            let (home, bin, upload) = (dir.join("home"), dir.join("bin"), dir.join(format!("{POOL_UPLOAD_FOLDER}.AbCdEf")));
            let pool = home.join(".local/share/olo/pool");
            for folder in [&pool.join("backups"), &bin, &upload] {
                std::fs::create_dir_all(folder).unwrap();
            }
            let kept = |name: &str, mode: u32| {
                use std::os::unix::fs::PermissionsExt as _;
                let file = std::fs::File::create(pool.join(name)).unwrap();
                file.set_permissions(std::fs::Permissions::from_mode(mode)).unwrap();
                file.set_modified(std::time::UNIX_EPOCH).unwrap();
                pool.join(name)
            };
            let old = kept("olo-pool-host-0123456789abcdef", 0o755);
            let others = [("olo-pool-host-debug.log", 0o755), ("olo-pool-host-fedcba9876543210", 0o644), ("backups/olo-pool-host-0123456789abcdef", 0o755)].map(|(name, mode)| kept(name, mode));
            // (The clock is the test's, and a sleep moves it by 5 s: 1000 at the first reading,
            // 1075 at the last where nothing answers.)
            let clock = dir.join("uptime");
            std::fs::write(&clock, "1000.00 0.00\n").unwrap();
            let theirs = ["1000", "1075"].map(|name| home.join(name));
            theirs.iter().for_each(|file| std::fs::write(file, "").unwrap());
            for quiet in ["systemctl", "loginctl"] {
                daemon_status_tool(&bin, quiet, "exit 0");
            }
            daemon_status_tool(&bin, "runuser", "shift 3\nexec \"$@\"");
            daemon_status_tool(&bin, "sleep", "IFS=. read -r t _ < \"$TMPDIR/uptime\"\necho \"$((t + 5)).00 0.00\" > \"$TMPDIR/uptime\"");
            let program = format!(
                r#"#!/bin/sh
[ "$1" = ctl ] || exit 0
read -r request
case "$request" in
  *if_running*) echo '{{"running":false}}' ;;
  *if_current*) {} ;;
  *) exit 1 ;;
esac
"#,
                if answers { r#"echo '{"current":true}'"# } else { "exit 3" }
            );
            std::fs::write(upload.join("olo-pool-host"), &program).unwrap();

            let step = StepAction::UpdateTokenPool { target_user: DEFAULT_HOST_USER.into(), as_dedicated, arch: "x86_64".into() };
            let sha: String = Sha256::digest(&program).iter().map(|b| format!("{b:02x}")).collect();
            // Redirect the step before adding the upload path. The test
            // directory itself can be under /var/tmp.
            let body = render_step_script(&step, false, false)
                .replace("/var/tmp/olo-armada-pool.XXXXXX", r#""$TMPDIR/olo-armada-pool.XXXXXX""#)
                .replace("/proc/uptime", r#""$TMPDIR/uptime""#);
            let script = update_pool_from_upload(&upload.display().to_string(), &sha, program.len() as u64, &body).unwrap();
            let out = std::process::Command::new("/bin/sh")
                .args(["-c", &script])
                .env_clear()
                .env("HOME", &home)
                .env("TMPDIR", dir.as_os_str())
                .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
                .stdin(std::process::Stdio::null())
                .output()
                .unwrap();
            print!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
            (out.status.code(), theirs.map(|file| file.exists()), others.map(|file| file.exists()), old.exists())
        });
        let (answered, never) = ((Some(0), [true; 2], [true; 3], false), (Some(5), [true; 2], [true; 3], true));
        assert_eq!(ran, [answered, never, answered, never], "(exit, the home's files are there, the pool folder's others are, the old build is)");
    }

    #[test]
    fn every_line_set_up_and_deprovision_give_a_host_fits_in_one_argument() {
        let (setup, deprovision) = a_step_of_every_kind();
        let runner = Runner::Recorded { given: std::sync::Mutex::new(Vec::new()), answer: Box::new(|_| String::new()) };
        let asks = parse_probe_output("USER=sam\nUID=1000\nHAS_SUDO=1\nNOPASS_SUDO=0\n", true, None);
        let mut names = Vec::new();
        let mut give = |name: String, script: &str, as_root: bool| {
            if as_root {
                runner.exec_as_root(&asks, script, Some("password"), None, Duration::from_secs(1), |_| {}).unwrap();
            } else {
                runner.exec(script, None, Duration::from_secs(1), |_| {}).unwrap();
            }
            names.push(name);
        };
        for a in &setup {
            let mut script = render_step_script(a, false, false);
            if matches!(a, StepAction::InstallBinaryFromLocal { .. }) {
                script = install_from_upload_script(&format!("/var/tmp/{UPLOAD_FOLDER}.AbCdEf123456\n"), &script).unwrap();
            }
            give(format!("Set Up's {a:?}"), &script, step_runs_as_root(a));
        }
        for a in &deprovision {
            give(format!("Deprovision's {a:?}"), &render_deprovision_script(a, false), deprovision_runs_as_root(a));
        }
        for mode in [SetupMode::DedicatedUser, SetupMode::LoginUser] {
            give(format!("Set Up's probe, {mode:?}"), &probe_script(mode, Some("AAAAC3NzaC1lZDI1NTE5AAAAITestKey")), false);
        }
        give("Deprovision's probe".into(), &deprovision_probe_script(), false);
        give("the upload".into(), &remote_upload_script(), false);
        let Runner::Recorded { given, .. } = &runner else { unreachable!() };
        let given = given.lock().unwrap();
        assert_eq!(given.len(), names.len());
        let mut carried: Vec<(usize, &String)> = given.iter().map(|line| crate::transport::by_sh(line, LinePath::SystemFirst).len()).zip(&names).collect();
        carried.sort_unstable_by(|a, b| b.cmp(a));
        for (len, name) in carried.iter().take(5) {
            eprintln!("among the longest, carried: {name}, {len} bytes");
        }
        let over: Vec<String> = carried.iter().filter(|(len, _)| *len > crate::transport::LINE_MOST).map(|(len, name)| format!("{name}: {len} bytes")).collect();
        assert!(over.is_empty(), "these would be refused on every host, more than a shell takes in one piece ({} bytes):\n{}", crate::transport::LINE_MOST + 1, over.join("\n"));
    }

    /// Everything Set Up and Deprovision send a host, and the commands Confirm shows, for a
    /// step of every kind (run and shown), the probes, the upload and the plans themselves:
    /// by a name, each as it is made in the language the words layer is in.
    fn everything_sent_a_host() -> Vec<(String, String)> {
        let (setup, deprovision) = a_step_of_every_kind();
        let mut sent = Vec::new();
        for a in &setup {
            for (is_local, preview) in [(false, false), (true, false), (false, true), (true, true)] {
                sent.push((format!("Set Up's {a:?}, local {is_local}, preview {preview}"), render_step_script(a, is_local, preview)));
            }
        }
        for a in &deprovision {
            for preview in [false, true] {
                sent.push((format!("Deprovision's {a:?}, preview {preview}"), render_deprovision_script(a, preview)));
            }
        }
        for mode in [SetupMode::DedicatedUser, SetupMode::LoginUser] {
            sent.push((format!("Set Up's probe, {mode:?}"), probe_script(mode, Some("AAAAC3NzaC1lZDI1NTE5AAAAITestKey"))));
            for is_local in [false, true] {
                // (A plan of every step a host can need: each step's action and its command.)
                let mut probe = sample_probe(is_local);
                probe.authenticated_pubkey = Some("ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAITestKey sam@workstation".into());
                probe.dedicated_user_exists = false;
                probe.linger_enabled = false;
                probe.temp_clean_days = None;
                probe.account_temp = Some(AccountTempProbe::Folder { files: 3, oldest_days: Some(4), cut_short: false });
                let target = if is_local { SetupTarget::Local } else { SetupTarget::Remote { address: "sam@203.0.113.7".into(), auth: SshAuth::Auto } };
                for step in plan_setup(&probe, &sample_req(target, mode)).unwrap() {
                    sent.push((format!("Set Up's plan, {mode:?}, local {is_local}: {}", step.id), format!("{:?}\n{}", step.action, step.preview_cmd)));
                }
            }
        }
        sent.push(("Deprovision's probe".into(), deprovision_probe_script()));
        sent.push(("the upload".into(), remote_upload_script()));
        sent
    }

    /// Nothing Set Up or Deprovision sends a host is translated (words-setup): every script,
    /// every command Confirm shows (comments too: the box is the command as it runs) and the
    /// probes are the same bytes in German as in English, while what the person reads around
    /// them is German. A word of the app's put through the words layer in a script would be
    /// German here, and a host would run, or record, words that change with the person's
    /// language (the words sweep turned 49 such lines, preview comments and echoes among
    /// them, into translated ones, all put back). Run in German in a process of its own.
    #[test]
    fn nothing_sent_a_host_is_in_the_persons_language() {
        const CASE: &str = "OLO_ARMADA_TEST_SENT_IN_GERMAN";
        const TEST: &str = "host_setup::tests::nothing_sent_a_host_is_in_the_persons_language";
        let invocation = crate::test_invocation::Invocation { marker: "OLO_ARMADA_TEST_SENT_PARENT", test: TEST, args: &["--exact", TEST, "--nocapture", "--test-threads", "1"] };
        if invocation.is_child() {
            let out = std::env::var_os(CASE).unwrap();
            let _lint = olo_kit::lint::Lint::new();
            assert_eq!(olo_kit::words::tr("Cancel"), "Abbrechen", "not in German: no German catalog in Olo's data?");
            assert_ne!(olo_kit::words::tr("Verify olo-armadad is healthy"), "Verify olo-armadad is healthy", "a step's title isn't German");
            let said: Vec<String> = everything_sent_a_host().into_iter().map(|(name, text)| format!("{name}\u{1}{text}")).collect();
            std::fs::write(out, said.join("\u{0}")).unwrap();
            return;
        }
        let base = crate::test_dir::TestDir::new("sent-in-german");
        let out = base.join("sent");
        let run = invocation.prepare(&mut Command::new(std::env::current_exe().unwrap())).env(CASE, &out).env("OLO_LANGUAGE", "de").output().unwrap();
        let said = format!("{}{}", String::from_utf8_lossy(&run.stdout), String::from_utf8_lossy(&run.stderr));
        assert!(run.status.success() && said.contains("1 passed"), "in German: {said}");
        let german: Vec<(String, String)> = std::fs::read_to_string(&out).unwrap().split('\u{0}').map(|one| one.split_once('\u{1}').map(|(n, t)| (n.to_owned(), t.to_owned())).unwrap()).collect();
        let english = everything_sent_a_host();
        assert_eq!(german.len(), english.len());
        for ((name, de), (_, en)) in german.iter().zip(&english) {
            assert_eq!(de, en, "{name} is not the same in German");
        }
    }

    /// Run a probe in the fixture home. Keep the first MiB and count all the bytes.
    /// The test guard covers both the shell and any child holding its output pipe open.
    fn ended_within(script: &str, args: &[&str], path: &str, home: &Path) -> Option<(String, usize)> {
        use tokio::io::AsyncReadExt as _;
        const PROBE_HANG_GUARD: Duration = Duration::from_secs(75);
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(async {
            let mut child = tokio::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(script)
                .arg("sh")
                .args(args)
                .env("PATH", path)
                .env("HOME", home)
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .process_group(0)
                .spawn()
                .unwrap();
            let mut out = child.stdout.take().unwrap();
            let result = tokio::time::timeout(PROBE_HANG_GUARD, async {
                let (mut kept, mut all, mut buf) = (Vec::new(), 0, vec![0; 64 << 10]);
                loop {
                    let n = out.read(&mut buf).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    all += n;
                    kept.extend_from_slice(&buf[..n.min((1 << 20) - kept.len())]);
                }
                child.wait().await.unwrap();
                (String::from_utf8_lossy(&kept).into_owned(), all)
            })
            .await;
            if result.is_err() {
                // SAFETY: the shell leads its own group. We keep it unreaped until the pipe closes.
                unsafe { libc::kill(-(child.id().unwrap() as i32), libc::SIGKILL) };
                let _ = child.wait().await;
            }
            result.ok()
        })
    }

    /// A FIFO at `at`, of the test's own.
    fn make_fifo(at: &Path, mode: libc::mode_t) {
        let fifo = std::ffi::CString::new(at.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: a path of the test's own, NUL-ended.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), mode) }, 0, "{}", at.display());
    }

    /// Both probes read at most 16 KiB plus one byte from a Set Up record
    /// (ARMADA-HOST-9 S-3). A missing record and an unreadable one give
    /// different answers. A FIFO must never hold up the probe.
    #[test]
    fn a_record_of_set_ups_that_cant_be_read_is_known_unread_at_once() {
        use std::os::unix::fs::PermissionsExt as _;
        assert!(probe_script(SetupMode::LoginUser, None).contains(&records_read_sh()) && deprovision_probe_script().contains(&records_read_sh()), "a probe reads the records otherwise");
        let base = crate::test_dir::TestDir::new("records");
        let home = base.join("home");
        let (user, sys) = (home.join(USER_RECEIPT), base.join("etc-provision-receipt.json"));
        std::fs::create_dir_all(user.parent().unwrap()).unwrap();
        let piece = records_read_sh().replace(SYSTEM_RECEIPT_PATH, &sys.display().to_string());
        let path = std::env::var("PATH").unwrap_or_default();
        let found = |what: &str| {
            let (said, all) = ended_within(&piece, &[], &path, &home).unwrap_or_else(|| panic!("{what}: the probe hit the test hang guard"));
            assert!(all < 32 << 10, "{what}: {all} bytes said");
            let probe = parse_deprovision_probe(&said, false);
            (probe.receipt, probe.receipt_unread)
        };
        let user_unread = RecordsUnread { system: false, user: true };
        let record = ProvisionReceipt { mode: "login_user".into(), target_user: "dana".into(), enabled_linger: true, ..Default::default() };
        let json = serde_json::to_string_pretty(&record).unwrap();
        assert_eq!(found("none"), (None, RecordsUnread::default()));
        std::fs::write(&user, &json).unwrap();
        assert_eq!(found("a real one"), (Some(record.clone()), RecordsUnread::default()));
        std::fs::write(&user, format!("{}{json}", " ".repeat(RECEIPT_MOST))).unwrap();
        assert_eq!(found("a real one padded past the bound"), (None, user_unread));
        // A sparse file makes a whole read impractical without using 4 TiB of disk.
        std::fs::File::create(&user).unwrap().set_len(4 << 40).unwrap();
        assert_eq!(found("4 TiB"), (None, user_unread));
        std::fs::write(&user, &json[..json.len() / 2]).unwrap();
        assert_eq!(found("a garbled one"), (None, user_unread));
        std::fs::write(&user, "").unwrap();
        assert_eq!(found("an empty one"), (None, user_unread));
        std::fs::remove_file(&user).unwrap();
        make_fifo(&user, 0o644);
        assert_eq!(found("a FIFO"), (None, user_unread));
        std::fs::remove_file(&user).unwrap();
        std::os::unix::fs::symlink("/dev/zero", &user).unwrap();
        assert_eq!(found("a device"), (None, user_unread));
        std::fs::remove_file(&user).unwrap();
        std::fs::write(&user, &json).unwrap();
        std::fs::set_permissions(&user, std::fs::Permissions::from_mode(0o000)).unwrap();
        // (Root reads every file: the case is the account's alone.)
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } != 0 {
            assert_eq!(found("one that can't be read"), (None, user_unread));
        }
        std::fs::set_permissions(&user, std::fs::Permissions::from_mode(0o600)).unwrap();
        make_fifo(&sys, 0o644);
        assert_eq!(found("root's a FIFO, the account's real"), (Some(record), RecordsUnread { system: true, user: false }));
    }

    /// Deprovision where a record of Set Up's is there and unread (ARMADA-HOST-9 S-3, the
    /// lead's D) does the least the record could have held it back to, and says so once: the
    /// agents' account stays though its removal is asked (with no record it goes, as Set
    /// Up's), /etc/olo-agent-armada stays (a record can name a lingering left on), nothing is
    /// undone on a record's word, and one sentence names the record, what it keeps and how to
    /// have them removed, and nothing from it. Too long, a FIFO and a garbled one alike.
    #[test]
    fn deprovision_with_a_record_it_cant_read_does_the_least_and_says_so() {
        use base64::Engine as _;
        let b64 = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
        let host = "OS=Linux\nUSER=sam\nHOME=/home/sam\nUID=1000\nHAS_SUDO=1\nNOPASS_SUDO=1\nDED_USER=1\nSYS_RECEIPT_DIR=1\nLINGER=1\nREX=0\n";
        let req = DeprovisionRequest { host_id: "h".into(), label: "Build Server".into(), target: SetupTarget::Remote { address: "sam@203.0.113.7".into(), auth: SshAuth::Auto }, remove_data_and_user: true };
        let plan = |records: &str| {
            let probe = parse_deprovision_probe(&format!("{host}{records}"), false);
            let ids: Vec<&str> = plan_deprovision(&probe, &req).unwrap().iter().map(|s| s.id).collect();
            (ids, deprovision_unread(&probe, req.remove_data_and_user))
        };
        let (none, said) = plan("");
        assert!(none.contains(&"rm-dedicated-user") && none.contains(&"rm-system-receipt") && said.is_none(), "with no record: {none:?} {said:?}");
        let record = ProvisionReceipt { mode: "dedicated".into(), target_user: DEFAULT_HOST_USER.into(), enabled_linger: true, installed_brush: true, enabled_podman_socket: true, enabled_dedicated_linger: true, ..Default::default() };
        let json = serde_json::to_string(&record).unwrap();
        let (read, _) = plan(&format!("SYS_RECEIPT_B64={}\n", b64(json.as_bytes())));
        assert!(!read.contains(&"rm-dedicated-user") && read.contains(&"disable-linger"), "a record read: {read:?}");
        for (what, records) in [
            ("too long", format!("SYS_RECEIPT_B64={}\n", b64(format!("{json}{}", " ".repeat(RECEIPT_MOST)).as_bytes()))),
            ("a FIFO, or a device", "SYS_RECEIPT_UNREAD=1\n".to_owned()),
            ("garbled", format!("SYS_RECEIPT_B64={}\n", b64(br#"{"mode":"dedicated","created_dedicated_user":fa"#))),
        ] {
            let (ids, said) = plan(&records);
            assert!(!ids.contains(&"rm-dedicated-user"), "{what}: the agents' account removed: {ids:?}");
            assert!(!ids.contains(&"rm-system-receipt"), "{what}: /etc/olo-agent-armada removed: {ids:?}");
            assert!(!ids.iter().any(|id| ["disable-linger", "disable-dedicated-linger", "disable-podman-socket", "rm-brush"].contains(id)), "{what}: undone on a record's word: {ids:?}");
            assert_eq!(
                said.as_deref(),
                Some("Set Up\u{2019}s record on this host (/etc/olo-agent-armada/provision-receipt.json) couldn\u{2019}t be read, so Deprovision keeps the agents\u{2019} account olo-agent-armada and the folder /etc/olo-agent-armada and undoes nothing on its word; remove the record and deprovision again to remove them."),
                "{what}"
            );
        }
        let (_, both) = plan("SYS_RECEIPT_UNREAD=1\nUSR_RECEIPT_UNREAD=1\n");
        assert!(both.is_some_and(|s| s.contains("records on this host (/etc/olo-agent-armada/provision-receipt.json and ~/.local/state/olo-armada/provision-receipt.json)")));
    }

    /// Set Up reads a record of its own there and unread as none (the lead's D): a real one
    /// padded past 16 KiB that says Set Up turned the agents' podman service on is not read in
    /// part, so where that service can't be seen "Let run containers" is planned, as with no
    /// record (the person's own tick, shown as a step), not skipped on the record's word.
    #[test]
    fn set_up_reads_a_record_it_cant_read_as_none() {
        use base64::Engine as _;
        let record = ProvisionReceipt { mode: "dedicated".into(), target_user: DEFAULT_HOST_USER.into(), enabled_podman_socket: true, ..Default::default() };
        let json = serde_json::to_string(&record).unwrap();
        let plans = |records: String| {
            let found = parse_probe_output(&format!("USER=sam\nUID=1000\nHAS_SUDO=1\nNOPASS_SUDO=1\n{records}"), false, None);
            let mut probe = sample_probe(false);
            probe.existing_receipt = found.existing_receipt;
            probe.containers = ContainersProbe { lacks: Vec::new(), subids: true, socket: found.containers.socket };
            let req = SetupRequest { containers: true, ..sample_req(SetupTarget::Remote { address: "sam@203.0.113.7".into(), auth: SshAuth::Auto }, SetupMode::DedicatedUser) };
            plan_setup(&probe, &req).unwrap().iter().any(|s| s.id == "containers")
        };
        let b64 = |text: String| base64::engine::general_purpose::STANDARD.encode(text);
        assert!(!plans(format!("SYS_RECEIPT_B64={}\n", b64(json.clone()))), "skipped where the record read says the service is on");
        assert!(plans(String::new()), "with no record");
        assert!(plans(format!("SYS_RECEIPT_B64={}\n", b64(format!("{}{json}", " ".repeat(RECEIPT_MOST))))), "skipped on a record too long to read");
        assert!(plans("SYS_RECEIPT_UNREAD=1\n".to_owned()), "skipped on a record not a file");
    }

    /// Set Up writes its record as a new file renamed over whatever stands at its path, never
    /// that opened for writing (the lead's D): a FIFO there held the step, and a link there
    /// led the write elsewhere. Run here as in login mode, by the account, in a home of the
    /// test's. (Root's, /etc's, the same way in a machine:
    /// `a_record_of_set_ups_that_cant_be_read_holds_deprovision_back_and_is_written_over`.)
    #[test]
    fn set_ups_record_is_a_new_file_renamed_over_what_stands_there() {
        let base = crate::test_dir::TestDir::new("record-write");
        let home = base.join("home");
        let at = home.join(USER_RECEIPT);
        std::fs::create_dir_all(at.parent().unwrap()).unwrap();
        let mut probe = sample_probe(false);
        probe.login_home = home.display().to_string();
        let record = ProvisionReceipt { mode: "login_user".into(), target_user: "dana".into(), enabled_linger: true, ..Default::default() };
        let written = |what: &str| {
            let (given, giving) = (probe.clone(), record.clone());
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || tx.send(write_provision_receipt(&Runner::local(), &given, SetupMode::LoginUser, &giving, None)));
            let done = match rx.recv_timeout(HANG_GUARD) {
                Ok(done) => done,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    // (The writer the FIFO holds is let go of, so the test ends. Opened
                    // without waiting, this returns even when no writer has come.)
                    use std::os::unix::fs::OpenOptionsExt;
                    drop(std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(&at));
                    panic!("{what}: writing the record was held {HANG_GUARD:?}");
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => panic!("{what}: the writer's thread ended without an answer"),
            };
            done.unwrap_or_else(|e| panic!("{what}: {e}"));
            let meta = std::fs::symlink_metadata(&at).unwrap();
            assert!(meta.file_type().is_file(), "{what}: the record is no file now: {meta:?}");
            assert_eq!(serde_json::from_slice::<ProvisionReceipt>(&std::fs::read(&at).unwrap()).unwrap(), record, "{what}");
        };
        make_fifo(&at, 0o600);
        written("a FIFO at its path");
        let elsewhere = base.join("elsewhere");
        std::fs::write(&elsewhere, "the test's own").unwrap();
        std::fs::remove_file(&at).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &at).unwrap();
        written("a link at its path");
        assert_eq!(std::fs::read_to_string(&elsewhere).unwrap(), "the test's own", "written through the link");
        let left: Vec<_> = std::fs::read_dir(at.parent().unwrap()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(left.len(), 1, "a new file left beside the record: {left:?}");
    }

    /// Set Up's look in the agents' home reads `~/.local/bin/olo-armadad` only where it is a
    /// regular file, and no more of it than any daemon's build is long (ARMADA-HOST-9 S-3, the
    /// lead's G): a FIFO there, its mode executable, held the probe until its wait ran out; now
    /// it is passed by at once. Set Up's wrapper is still known by the bind it sets, and so is
    /// a daemon's build put there by hand, whose own code names the bind megabytes in (so Set
    /// Up writes no wrapper over it, as before). The look runs as on a host, its own shell
    /// here, on a home of the test's (`getent` the test's).
    #[test]
    fn a_fifo_in_the_agents_home_holds_no_probe() {
        use std::io::{Seek as _, Write as _};
        use std::os::unix::fs::PermissionsExt as _;
        let script = probe_script(SetupMode::LoginUser, None);
        let opened = format!("<<'{AS_THE_ACCOUNT}'\n");
        let start = script.find(&opened).unwrap() + opened.len();
        let reads = &script[start..start + script[start..].find(&format!("\n{AS_THE_ACCOUNT}\n")).unwrap()];
        let me = String::from_utf8(Command::new("id").arg("-un").output().unwrap().stdout).unwrap().trim().to_owned();
        let base = crate::test_dir::TestDir::new("setup-fifo");
        std::fs::create_dir_all(base.join("bin")).unwrap();
        std::fs::create_dir_all(base.join("home/.local/bin")).unwrap();
        std::fs::write(base.join("bin/getent"), format!("#!/bin/sh\nprintf '%s:x:1000:1000::%s:/bin/sh\\n' \"$2\" '{}'\n", base.join("home").display())).unwrap();
        std::fs::set_permissions(base.join("bin/getent"), std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!("{}:{}", base.join("bin").display(), std::env::var("PATH").unwrap_or_default());
        let daemon = base.join("home/.local/bin/olo-armadad");
        // A hung probe must fail even when we expect it to find no wrapper.
        let look = || ended_within(reads, &[&me, ""], &path, &base.join("home")).map(|(said, _)| said.lines().any(|l| l == "QUIC_WRAP=1"));
        make_fifo(&daemon, 0o755);
        assert_eq!(look(), Some(false), "a FIFO in the home held Set Up's look");
        std::fs::remove_file(&daemon).unwrap();

        std::fs::write(&daemon, "#!/bin/sh\nexport OLO_ARMADA_QUIC_BIND=\"${OLO_ARMADA_QUIC_BIND:-203.0.113.7:0}\"\nexec /usr/local/bin/olo-armadad \"$@\"\n").unwrap();
        std::fs::set_permissions(&daemon, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(look(), Some(true), "Set Up's wrapper wasn't known");
        let mut build = std::fs::File::create(&daemon).unwrap();
        build.seek(std::io::SeekFrom::Start(5 << 20)).unwrap();
        build.write_all(b"\0OLO_ARMADA_QUIC_BIND\0").unwrap();
        drop(build);
        assert_eq!(look(), Some(true), "a daemon's build put there by hand isn't seen as it was");
    }

    /// A sudoers file of the agents' account's that no Set Up wrote is left where the account
    /// stays, and named on Deprovision's Confirm page; a Set Up's own is removed; and any
    /// goes where the account goes (a file left would wait for the next account of that
    /// name). As Deprovision's probe reads it: none, or one it can't see, is neither removed
    /// nor said. (Ben's E5: "a file written by hand is left and named".)
    #[test]
    fn deprovision_leaves_a_sudoers_file_written_by_hand_where_the_account_stays() {
        let b64 = |t: &str| base64::engine::general_purpose::STANDARD.encode(t);
        let set_ups = set_ups_sudoers(DEFAULT_HOST_USER).next().unwrap();
        let by_hand = format!("{DEFAULT_HOST_USER} ALL=(ALL) NOPASSWD: /usr/bin/podman\n");
        let receipt = ProvisionReceipt { mode: "dedicated".into(), created_dedicated_user: true, installed_sudoers: true, ..Default::default() };
        let look = |sudoers: &str| {
            let said = format!("OS=Linux\nUSER=sam\nUID=1000\nHOME=/home/sam\nHAS_SUDO=1\nNOPASS_SUDO=1\nDED_USER=1\nDED_SUDOERS={sudoers}\nSYS_RECEIPT_B64={}\n", b64(&serde_json::to_string(&receipt).unwrap()));
            parse_deprovision_probe(&said, false)
        };
        let plan = |probe: &DeprovisionProbe, remove: bool| {
            let req = DeprovisionRequest { host_id: "h".into(), label: "Build Server".into(), target: SetupTarget::Remote { address: "sam@203.0.113.7".into(), auth: SshAuth::Auto }, remove_data_and_user: remove };
            let steps = plan_deprovision(probe, &req).unwrap();
            let removes_user = steps.iter().any(|s| s.id == "rm-dedicated-user");
            (steps.iter().any(|s| s.id == "rm-sudoers"), deprovision_leaves_sudoers(probe, removes_user).unwrap_or_default())
        };
        let named = format!("{SUDOERS_DIR}/{DEFAULT_HOST_USER} wasn\u{2019}t written by Set Up, and Deprovision leaves it");

        let (removed, left) = plan(&look(&b64(&by_hand)), false);
        assert!(!removed, "a sudoers file written by hand removed, the account kept");
        assert!(left.contains(&named), "the file written by hand isn't named as left: {left:?}");
        let (removed, left) = plan(&look(&b64(&by_hand)), true);
        assert!(removed, "a sudoers file left for the next account of that name");
        assert!(!left.contains(&named), "{left:?}");
        assert_eq!(plan(&look(&b64(&set_ups)), false), (true, ""), "a Set Up's own sudoers file left");
        for seen in ["none", "unseen"] {
            assert_eq!(plan(&look(seen), false), (false, ""), "{seen}");
        }
    }

    /// In login mode the receipt in the person's home is the agents' to write (ARMADA-HOST-9
    /// S-2). A forged one makes Deprovision do the fixed acts its flags name, on the account
    /// the probe found, and say only what Set Up could have done: the packages Set Up
    /// installs, each once, any other counted. And over every command Deprovision gives the
    /// host, its probe's and every step's, none holds anything the receipt says.
    #[test]
    fn a_forged_user_receipt_says_only_what_set_up_could_have_done() {
        let b64 = |t: &str| base64::engine::general_purpose::STANDARD.encode(t);
        let receipt = |packages: Vec<String>, ids: bool| {
            serde_json::json!({
                "mode": "dedicated; reboot", "target_user": "$(reboot)", "created_dedicated_user": true, "installed_sudoers": true,
                "enabled_linger": true, "installed_usr_local_bin": true, "installed_quic_wrapper": true, "installed_system_unit": true,
                "installed_user_unit": true, "installed_brush": true, "enabled_dedicated_linger": true, "installed_container_packages": packages,
                "added_subids": ids, "enabled_podman_socket": true,
            })
            .to_string()
        };
        let probe_said = |packages: Vec<String>, ids: bool| {
            format!("OS=Linux\nUSER=sam\nUID=1000\nHOME=/home/sam\nHAS_SUDO=1\nNOPASS_SUDO=1\nUSR_UNIT=1\nUSR_STATE=1\nLINGER=1\nUSR_RECEIPT_B64={}\nPROBE_END=1\n", b64(&receipt(packages, ids)))
        };
        let leaves = |packages: &[&str], ids: bool| deprovision_leaves(&parse_deprovision_probe(&probe_said(packages.iter().map(|p| p.to_string()).collect(), ids), false), false);
        let by_hand = "Deprovision removes no package and no subordinate id; remove them by hand where nothing else uses them.";
        let left = |named: &str, never: &str| format!("Left on the host: {named}, which Set Up installed for containers, and the subordinate ids it gave sam. {by_hand} Set Up\u{2019}s record on the host also names {never} it never installs.");
        // (A name Set Up never installs is counted, and never said to be Set Up's.)
        assert_eq!(leaves(&["uidmap", "p\u{043e}dman", "dbus; reboot"], true), Some(left("uidmap", "2 packages")));
        assert_eq!(leaves(&["shadow", "shadow", "Shadow"], true), Some(left("shadow", "1 package")));
        assert_eq!(leaves(&["podman ", "dbus-1\n"], true), Some(format!("Left on the host: the subordinate ids Set Up gave sam. {by_hand} Set Up\u{2019}s record on the host also names 2 packages it never installs.")));
        assert_eq!(leaves(&["podman ", "dbus-1\n"], false).as_deref(), Some("Set Up\u{2019}s record on the host names 2 packages it never installs. Deprovision removes no package."));

        // (A look-alike in another script, one with a terminal's escape and a line of its own, a
        // command, a thousand more and one of 2 KB, podman twice: within the bound a probe reads
        // a record to, past which it is unread, ARMADA-HOST-9 S-3.)
        let mut packages: Vec<String> = ["podman", "p\u{043e}dman", "passt\n\u{1b}[2Jrm -rf /", "uidmap; reboot", "$(reboot)", "podman"].map(str::to_owned).into();
        packages.extend((0..1000).map(|i| format!("pkg-{i}")));
        packages.push("x".repeat(2_000));
        packages.push("passt".into());
        assert!(receipt(packages.clone(), true).len() <= RECEIPT_MOST);
        let forged = probe_said(packages, true);
        let probe_script = deprovision_probe_script();
        let runner = Runner::Recorded { given: std::sync::Mutex::new(Vec::new()), answer: Box::new(move |cmd| if cmd == probe_script { forged.clone() } else { String::new() }) };
        let req = DeprovisionRequest { host_id: "h".into(), label: "Build Server".into(), target: SetupTarget::Remote { address: "sam@203.0.113.7".into(), auth: SshAuth::Auto }, remove_data_and_user: true };
        let (probe, steps) = inspect_for_deprovision_by(&runner, &req).unwrap_or_else(|f| panic!("{}", said(&f)));
        let ids: Vec<&str> = steps.iter().map(|s| s.id).collect();
        assert_eq!(ids, ["rm-user-service", "disable-podman-socket", "disable-linger", "rm-brush", "rm-user-state", "verify-clean"], "the flags made other acts than theirs");
        assert!(steps.iter().all(|s| !s.title.contains("reboot")), "a step is named from the receipt");
        assert!(matches!(&steps[1].action, DeprovisionAction::DisablePodmanSocket { user, as_root: false } if user == "sam"), "{:?}", steps[1].action);
        assert!(matches!(&steps[2].action, DeprovisionAction::DisableUserLinger { user } if user == "sam"), "{:?}", steps[2].action);
        assert_eq!(deprovision_leaves(&probe, false), Some(left("podman and passt", &format!("more than {MOST_COUNTED} packages"))));
        execute_deprovision_by(&runner, &req, &probe, &steps, None, Arc::new(AtomicBool::new(false)), |_| {}).unwrap_or_else(|f| panic!("{}", said(&f)));
        let given = runner_given(&runner);
        assert!(given.len() > steps.len(), "the steps weren't given to the host: {given:?}");
        for cmd in &given {
            for forged in ["reboot", "pkg-", "\u{043e}", "\u{1b}", "rm -rf /", "xxxxxxxxxx", "dedicated;"] {
                assert!(!cmd.contains(forged), "a command given the host holds {forged:?} from the receipt:\n{cmd}");
            }
        }
    }

    /// The probe's part for the agents' account, the key's blob `blob` (dedicated mode), as
    /// the probe runs it: from `as_agents` to the line that ends what it said.
    fn the_accounts_part(blob: Option<&str>) -> String {
        let script = probe_script(SetupMode::DedicatedUser, blob);
        let start = script.find("as_agents() {").unwrap();
        let ends = "\nfi\necho\n";
        script[start..start + script[start..].find(ends).unwrap() + ends.len()].to_owned()
    }

    /// The agents' `~/.ssh/authorized_keys` is read only where it is a regular file of at most
    /// [`KEYS_MOST`] (ARMADA-HOST-9 S-4), by the probe and by the step that adds the person's
    /// key, each as the account. A FIFO there held the probe till its wait ran out and the
    /// step till its 30 s, and one of gigabytes was read whole: the probe now says so in its
    /// own fixed words at once, Set Up stops before any step saying why and what to do, and
    /// the step, where the file changed since, ends in the same words having added nothing. A
    /// real one is read as before: the key found, or added. (In a home of the test's, with the
    /// test's commands alone; who signed in can't sudo, so the part runs as who signed in.)
    #[test]
    fn a_file_of_keys_set_up_cant_read_holds_neither_the_probe_nor_the_step() {
        use std::io::Write as _;
        use tokio::io::AsyncReadExt as _;
        let base = crate::test_dir::TestDir::new("keys-file");
        let home = base.join("home");
        std::fs::create_dir_all(home.join(".ssh")).unwrap();
        let path = probe_bin(&base, &home).display().to_string();
        let keys = home.join(".ssh/authorized_keys");
        let (blob, pubkey) = ("AAAAC3NzaC1lZDI1NTE5AAAAITestKey", "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAITestKey sam@workstation");
        let part = the_accounts_part(Some(blob));
        let probe = |what: &str| {
            let (said, _) = ended_within(&part, &[], &path, &home).unwrap_or_else(|| panic!("{what}: the probe hit the test hang guard"));
            let p = parse_probe_output(&said, false, Some(pubkey.into()));
            (p.dedicated_key_authorized, p.dedicated_keys_unread)
        };
        let long_with_the_key = || {
            let file = std::fs::File::create(&keys).unwrap();
            file.set_len(2 << 20).unwrap();
            let mut file = std::fs::OpenOptions::new().append(true).open(&keys).unwrap();
            writeln!(file, "{pubkey}").unwrap();
        };
        assert_eq!(probe("none"), (false, false));
        std::fs::write(&keys, format!("{pubkey}\n")).unwrap();
        assert_eq!(probe("a real one"), (true, false));
        long_with_the_key();
        assert_eq!(probe("2 MiB, the key at its end"), (false, true));
        std::fs::remove_file(&keys).unwrap();
        make_fifo(&keys, 0o600);
        assert_eq!(probe("a FIFO"), (false, true));

        // (Set Up, told so, stops before any step, saying why and what to do.)
        let mut found = sample_probe(false);
        found.authenticated_pubkey = Some(pubkey.into());
        found.dedicated_key_authorized = false;
        found.dedicated_keys_unread = true;
        let req = sample_req(SetupTarget::Remote { address: "sam@203.0.113.7".into(), auth: SshAuth::Auto }, SetupMode::DedicatedUser);
        let cant = plan_setup(&found, &req).expect_err("Set Up went on to add a key to a file it doesn't read");
        assert_eq!(cant.title, "Your SSH key can\u{2019}t be added to olo-agent-armada");
        assert_eq!(cant.detail, "~/.ssh/authorized_keys of olo-agent-armada is longer than 1 MiB, or not a file, so Set Up neither reads it nor adds your key to it. Make it a file of keys as olo-agent-armada, or take it away. Then try again.");
        found.dedicated_keys_unread = false;
        assert!(plan_setup(&found, &req).is_ok());

        // (The step's part as the account, the key on its line as root gives it.)
        let key = KeyLine::of(pubkey, "sam").unwrap();
        let step = render_step_script(&StepAction::CreateDedicatedUser { user: DEFAULT_HOST_USER.into(), key: Some(key.clone()), key_on_input: false }, false, false);
        let opened = format!("<<'{AS_THE_ACCOUNT}'\n");
        let from = step.find(&opened).unwrap() + opened.len();
        let body = format!("KEY_LINE='{}'\nexport KEY_LINE\n{}", sh_escape(&key.line()), &step[from..from + step[from..].find(&format!("\n{AS_THE_ACCOUNT}")).unwrap()]);
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let step = |what: &str| {
            runtime.block_on(async {
                let mut child = tokio::process::Command::new("/bin/sh")
                    .args(["-c", &body])
                    .env_clear()
                    .env("PATH", &path)
                    .env("HOME", &home)
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .process_group(0)
                    .kill_on_drop(true)
                    .spawn()
                    .unwrap();
                let mut out = child.stdout.take().unwrap();
                let mut err = child.stderr.take().unwrap();
                let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
                // Either pipe can fill before the shell exits. Keep the leader
                // unreaped while a child might still hold a pipe open.
                let done = tokio::time::timeout(HANG_GUARD, async {
                    let (output, errors) = tokio::join!(out.read_to_end(&mut stdout), err.read_to_end(&mut stderr));
                    output.unwrap();
                    errors.unwrap();
                    child.wait().await.unwrap()
                })
                .await;
                let Ok(status) = done else {
                    // SAFETY: only the private group of our unreaped shell.
                    unsafe { libc::kill(-(child.id().unwrap() as i32), libc::SIGKILL) };
                    let _ = child.wait().await;
                    panic!("{what}: the step held {HANG_GUARD:?}");
                };
                (status.code().map_or(255, |c| c as u32), String::from_utf8_lossy(&stdout).into_owned(), String::from_utf8_lossy(&stderr).into_owned())
            })
        };
        let refused = |what: &str| {
            let (exit_code, stdout, stderr) = step(what);
            let (reason, _) = check_ok(ExecOutput { exit_code, stdout, stderr }).expect_err(what);
            assert_eq!(reason, "~/.ssh/authorized_keys of olo-agent-armada is longer than 1 MiB, or not a file, so Set Up neither reads it nor adds your key to it. Make it a file of keys as olo-agent-armada, or take it away. Then click Try Again.", "{what}");
        };
        refused("a FIFO");
        std::fs::remove_file(&keys).unwrap();
        long_with_the_key();
        refused("2 MiB");
        assert_eq!(std::fs::metadata(&keys).unwrap().len(), (2 << 20) + pubkey.len() as u64 + 1, "the step wrote to a file it doesn't read");
        std::fs::write(&keys, "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOther dana@laptop\n").unwrap();
        assert_eq!(step("a real one").0, 0);
        assert_eq!(std::fs::read_to_string(&keys).unwrap(), format!("ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOther dana@laptop\n{}\n", key.line()));
    }

    /// Count file opens in the fixture directory. Watching closes too keeps inotify
    /// from merging two successive opens of the same file into one event.
    fn watch_file_opens(dir: &Path) -> impl FnOnce() -> usize {
        use std::io::Read as _;
        use std::os::fd::FromRawFd as _;
        let path = std::ffi::CString::new(dir.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: inotify_init1 takes only flags.
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        assert!(fd >= 0, "inotify: {}", std::io::Error::last_os_error());
        // SAFETY: the file takes sole ownership of the new descriptor.
        let mut watch = unsafe { std::fs::File::from_raw_fd(fd) };
        // SAFETY: watch holds the descriptor open and path is NUL-terminated.
        let wd = unsafe { libc::inotify_add_watch(fd, path.as_ptr(), libc::IN_OPEN | libc::IN_CLOSE_NOWRITE) };
        assert!(wd >= 0, "watch {}: {}", dir.display(), std::io::Error::last_os_error());
        move || {
            let mut count = 0;
            let mut buf = [0u8; 8192];
            loop {
                let n = match watch.read(&mut buf) {
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return count,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    result => result.unwrap(),
                };
                assert!(n > 0, "inotify closed");
                let mut events = &buf[..n];
                while !events.is_empty() {
                    let header = size_of::<libc::inotify_event>();
                    assert!(events.len() >= header);
                    // SAFETY: inotify returns complete events. The buffer may be unaligned.
                    let event = unsafe { events.as_ptr().cast::<libc::inotify_event>().read_unaligned() };
                    assert_eq!(event.mask & libc::IN_Q_OVERFLOW, 0, "inotify lost events");
                    if event.mask & (libc::IN_OPEN | libc::IN_ISDIR) == libc::IN_OPEN {
                        count += 1;
                    }
                    events = &events[header + event.len as usize..];
                }
            }
        }
    }

    /// The probe lists `~/.ssh` to count the names but opens only the first
    /// [`SSH_FILES_MOST`] files (ARMADA-HOST-9 S-4). Check both the opens and the report.
    #[test]
    fn ten_thousand_files_in_the_agents_ssh_hold_no_probe() {
        const KEY: &str = "-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaA==\n";
        let base = crate::test_dir::TestDir::new("ssh-files");
        let home = base.join("home");
        let ssh = home.join(".ssh");
        std::fs::create_dir_all(&ssh).unwrap();
        std::fs::write(ssh.join("a_key"), KEY).unwrap();
        for i in 0..10_000 {
            std::fs::write(ssh.join(format!("f{i:05}")), KEY).unwrap();
        }
        let path = probe_bin(&base, &home).display().to_string();
        let opens = watch_file_opens(&ssh);
        let (said, all) = ended_within(&the_accounts_part(None), &[], &path, &home).expect("the probe hit the test hang guard");
        assert_eq!(opens(), SSH_FILES_MOST, "files opened in ~/.ssh");
        assert!(all < 64 << 10, "{all} bytes said");
        let p = parse_probe_output(&said, false, None);
        let looked_in = p.account_secrets.len() + p.account_keys_unnamed;
        assert_eq!((looked_in, p.account_ssh_unlooked), (SSH_FILES_MOST, 10_001 - SSH_FILES_MOST), "keys found: {:?} and {} more", p.account_secrets, p.account_keys_unnamed);
        assert_eq!(p.account_secrets.first().map(String::as_str), Some("~/.ssh/a_key"));
        let line = p.no_sandbox_line(SetupMode::DedicatedUser);
        let ends = format!(", {} other private keys in ~/.ssh, more than 999 files in ~/.ssh Set Up didn\u{2019}t look in.", SSH_FILES_MOST - SHOWN_KEYS);
        assert!(line.ends_with(&ends), "{line}");
    }

    /// The probe runs no `olo-armadad` it finds to ask its version (ARMADA-HOST-9 S-4): the one
    /// first on the PATH of who signed in can be one an agent put in that account's home, and
    /// the line it said, read whole however long, was read by no code (since 48528d393). It
    /// says where one is, and that alone.
    #[test]
    fn the_probe_runs_no_daemon_it_finds_on_the_path() {
        use std::os::unix::fs::PermissionsExt as _;
        let base = crate::test_dir::TestDir::new("probe-version");
        let home = base.join("home");
        let found = home.join(".local/bin");
        std::fs::create_dir_all(&found).unwrap();
        let daemon = found.join("olo-armadad");
        std::fs::write(&daemon, "#!/bin/sh\n: > \"$HOME/ran\"\nhead -c 1048576 /dev/zero | tr '\\000' x\necho\nexec sleep 30\n").unwrap();
        std::fs::set_permissions(&daemon, std::fs::Permissions::from_mode(0o755)).unwrap();
        let script = probe_script(SetupMode::LoginUser, None);
        let from = script.find(&format!("if [ -x \"{INSTALL_BIN_PATH}\" ]; then")).unwrap();
        let piece = script[from..from + script[from..].find("\nfi\n").unwrap() + 4].replace(INSTALL_BIN_PATH, &base.join("none/olo-armadad").display().to_string());
        let path = format!("{}:{}", probe_bin(&base, &home).display(), found.display());
        let (said, all) = ended_within(&piece, &[], &path, &home).expect("the probe hit the test hang guard");
        assert!(!home.join("ran").exists() && all < 4096, "{all} bytes said");
        assert_eq!(said.trim(), format!("ARMADAD_PATH={}", daemon.display()));
    }

    /// What a [`Runner::Recorded`] was given, in order.
    fn runner_given(runner: &Runner) -> Vec<String> {
        match runner {
            Runner::Recorded { given, .. } => given.lock().unwrap().clone(),
            _ => panic!("not a recording runner"),
        }
    }

    /// Set Up's commands on this computer run the system's programs before the account's
    /// (ARMADA-HOST-9 S-2): a `sudo` and a `sh` in the account's `~/.local/bin`, first on its
    /// PATH, are run by no step as root and not by the check of the sudo password; the shell is
    /// `/bin/sh`. (Folders of the test's own stand for the system's and the home's, the fakes
    /// alone on the PATH: no real sudo is reached.)
    #[test]
    fn set_ups_commands_run_the_systems_programs_before_the_accounts() {
        let system = Fakes::new("system-first-system", &[("sudo", "read -r _ || true")]);
        let home = Fakes::new("system-first-home", &[("sudo", "exit 1"), ("sh", "exit 1")]);
        let runner = Runner::Local { system: system.0.display().to_string(), path: Some(home.0.display().to_string()) };
        let asks_nothing = parse_probe_output("USER=sam\nUID=1000\nHAS_SUDO=1\nNOPASS_SUDO=1\n", true, None);
        let asks = parse_probe_output("USER=sam\nUID=1000\nHAS_SUDO=1\nNOPASS_SUDO=0\n", true, None);
        let out = runner.exec_as_root(&asks_nothing, "echo as root", None, None, HANG_GUARD, |_| {}).unwrap();
        assert_eq!(out.exit_code, 0, "{out:?}");
        runner.verify_sudo_password(&asks, Some("made-up-word")).unwrap_or_else(|f| panic!("{}", said(&f)));
        let out = runner.exec_as_root(&asks, "echo as root", Some("made-up-word"), None, HANG_GUARD, |_| {}).unwrap();
        assert_eq!(out.exit_code, 0, "{out:?}");
        assert_eq!(home.calls(), Vec::<String>::new(), "the account's own programs ran");
        assert_eq!(system.calls(), ["sudo -n /bin/sh -c echo as root", "sudo -k -S -p  -v", "sudo -S -p  /bin/sh -c echo as root"]);
    }

    /// What the containers' step changed is recorded each apart, as its own lines say it did
    /// (a socket the person had on already is not), and Deprovision turns off only the
    /// service Set Up turned on, where the account stays, removing no package and no
    /// subordinate id, and saying so. (The probe reads its three findings, and a service it
    /// can't see is on where Set Up's record says it turned it on.)
    #[test]
    fn deprovision_turns_off_only_the_podman_service_set_up_turned_on_and_says_what_it_leaves() {
        let mut did = ContainersDid::default();
        for line in ["olo-armada: installed podman uidmap", "olo-armada: gave olo-agent-armada subordinate ids 100000-165535", "sam's podman.socket was on already: left as it is"] {
            did.read(line);
        }
        let receipt = did.onto(ProvisionReceipt { mode: "dedicated".into(), ..Default::default() });
        assert_eq!((receipt.installed_container_packages.clone(), receipt.added_subids, receipt.enabled_podman_socket), (vec!["podman".to_owned(), "uidmap".to_owned()], true, false));
        did.read("olo-armada: turned on olo-agent-armada's podman.socket");
        let receipt = did.onto(receipt);
        assert!(receipt.enabled_podman_socket);

        let b64 = |r: &ProvisionReceipt| base64::engine::general_purpose::STANDARD.encode(serde_json::to_string(r).unwrap());
        let found = parse_probe_output(&format!("USER=sam\nUID=1000\nCTR_LACKS= pasta userbus\nCTR_SUBIDS=1\nCTR_SOCKET=unseen\nSYS_RECEIPT_B64={}\n", b64(&receipt)), false, None).containers;
        assert_eq!(found, ContainersProbe { lacks: vec!["pasta".into(), "userbus".into()], subids: true, socket: Some(true) });
        assert_eq!(parse_probe_output("USER=sam\nUID=1000\nCTR_SOCKET=unseen\n", false, None).containers.socket, None);

        let probe = |receipt: Option<ProvisionReceipt>, user_exists: bool| DeprovisionProbe {
            receipt_unread: RecordsUnread::default(),
            limits_ours: LimitsOurs::default(),
            is_local: false,
            os: "Linux".into(),
            arch: "x86_64".into(),
            distro: "Debian GNU/Linux 13".into(),
            login_user: "sam".into(),
            login_home: "/home/sam".into(),
            is_root: false,
            has_sudo: true,
            passwordless_sudo: false,
            has_system_unit: true,
            has_template_unit: false,
            system_unit_active: true,
            has_user_unit: false,
            user_unit_active: false,
            has_usr_local_armadad: true,
            has_usr_local_of: true,
            has_user_quic_wrapper: false,
            has_user_oa_link: false,
            has_user_state_dir: false,
            has_vault_service: false,
            dedicated_user_exists: user_exists,
            has_dedicated_sudoers: false,
            dedicated_sudoers_by_hand: false,
            has_system_receipt_dir: true,
            linger_enabled: true,
            rex_detected: false,
            receipt,
        };
        let turns_off = |receipt: &ProvisionReceipt, remove: bool| {
            let req = DeprovisionRequest { host_id: "h".into(), label: "Build Server".into(), target: SetupTarget::Remote { address: "sam@203.0.113.7".into(), auth: SshAuth::Auto }, remove_data_and_user: remove };
            plan_deprovision(&probe(Some(receipt.clone()), true), &req).unwrap().into_iter().find(|s| s.id == "disable-podman-socket").map(|s| (s.action, s.needs_root))
        };
        let created = ProvisionReceipt { created_dedicated_user: true, ..receipt.clone() };
        assert_eq!(turns_off(&created, false), Some((DeprovisionAction::DisablePodmanSocket { user: DEFAULT_HOST_USER.into(), as_root: true }, true)), "the account kept, its service left on");
        assert_eq!(turns_off(&created, true), None, "turned off in an account that goes");
        assert_eq!(turns_off(&ProvisionReceipt { enabled_podman_socket: false, ..created.clone() }, false), None, "a service Set Up didn't turn on was turned off");
        let own = ProvisionReceipt { mode: "login_user".into(), target_user: "sam".into(), ..receipt.clone() };
        assert_eq!(turns_off(&own, false), Some((DeprovisionAction::DisablePodmanSocket { user: "sam".into(), as_root: false }, false)));

        let left = deprovision_leaves(&probe(Some(created.clone()), true), false).unwrap();
        assert!(left.contains("podman and uidmap") && left.contains("subordinate ids") && left.contains("removes no package"), "{left}");
        assert!(!deprovision_leaves(&probe(Some(created), true), true).unwrap().contains("subordinate ids"), "ids said left in an account removed");
        assert_eq!(deprovision_leaves(&probe(Some(ProvisionReceipt::default()), true), false), None);
    }

    /// The daemon a host is given is checked and installed from root's own copy (ARMADA-HOST-9
    /// S): the person uploads it into a folder made new, theirs alone (it was a name known
    /// before in `/var/tmp`, which another account could make first, and change between
    /// root's check of the file and root's copy of it: root installed what it had checked
    /// nothing of, the `/usr/local/bin/olo-armadad` every `oa` runs); root reads it once, as
    /// who asked sudo, no more than a byte past its length, into a folder made new of its own,
    /// and checks and installs that. The same on this computer, where nothing was checked.
    /// Root's step takes a folder the upload printed only where it is one of its making.
    #[test]
    fn the_daemon_is_checked_and_installed_from_roots_own_copy() {
        let upload = remote_upload_script();
        assert!(!upload.contains("/var/tmp/olo-armadad-upload") && upload.contains("mktemp -d \"$HOME/tmp/olo-armadad-upload.XXXXXX\""), "{upload}");
        let action = StepAction::InstallBinaryFromLocal { target_user: "sam".into(), local_path: PathBuf::from("/home/sam/.local/olo/olo-armadad"), sha256_hex: "ab".repeat(32), len: 1000 };
        for is_local in [false, true] {
            let script = render_step_script(&action, is_local, false);
            let script = if is_local { script } else { install_from_upload_script("/home/sam/tmp/olo-armadad-upload.Ab12Cd\n", &script).unwrap() };
            let lines: Vec<&str> = script.lines().map(str::trim).collect();
            let read: Vec<&&str> = lines.iter().filter(|l| l.contains("\"$src\"")).collect();
            assert_eq!(read, [&"timeout -k 1 119 runuser -u \"$SUDO_USER\" -- cat -- \"$src\" \\", &"timeout -k 1 119 head -c 1001 -- \"$src\" > \"$r/olo-armadad\""], "{script}");
            let copy = lines.iter().position(|l| l.ends_with("| head -c 1001 > \"$r/olo-armadad\"")).expect("root's copy");
            let made = lines.iter().position(|l| *l == "r=$(mktemp -d /var/tmp/olo-armadad-install.XXXXXX)").expect("root's own folder");
            let checked = lines.iter().position(|l| l.contains("\"$r/olo-armadad\" | sha256sum -c -")).expect("its copy checked");
            let installed = lines.iter().position(|l| l.starts_with("install -m 0755 \"$r/olo-armadad\"")).expect("its copy installed");
            assert!(made < copy && copy < checked && checked < installed, "{script}");
            assert!(!script.contains("install -m 0755 '/home") && !script.contains("install -m 0755 \"$src\""), "{script}");
        }
        for printed in ["/etc\n", "olo-armadad-upload.Ab12Cd\n", "/var/tmp/olo-armadad-upload-1234\n", ""] {
            assert_eq!(install_from_upload_script(printed, "true"), None, "{printed:?}");
        }
    }

    /// The key Set Up authorizes for the agents' account is the key alone, with a comment of
    /// ours (the lead's ruling of 2026-12-09): the person's own comment (often user@host, or an
    /// address) is in no command's words and in no line of the account's `authorized_keys`,
    /// which every agent of it reads; nothing but one key on one line is written (a second line
    /// passed `trim()`, all it was checked by), anything else refused before any step runs; a
    /// line already there with the key is left as it is.
    #[test]
    fn the_key_set_up_authorizes_is_the_key_alone_with_a_comment_of_ours() {
        use std::os::unix::fs::PermissionsExt as _;
        // (An ed25519 key's blob: its kind's name, then 32 bytes, each after its length.)
        let blob = {
            let mut b = Vec::new();
            for part in [&b"ssh-ed25519"[..], &[7u8; 32][..]] {
                b.extend((part.len() as u32).to_be_bytes());
                b.extend(part);
            }
            base64::engine::general_purpose::STANDARD.encode(b)
        };
        let pk = format!("ssh-ed25519 {blob} sam@workstation.example");
        let planned = |pk: &str, handle: &str, authorized: bool, passwordless: bool| {
            let mut probe = sample_probe(false);
            probe.authenticated_pubkey = Some(pk.to_owned());
            probe.dedicated_key_authorized = authorized;
            probe.passwordless_sudo = passwordless;
            let mut req = sample_req(SetupTarget::Remote { address: "sam@build".into(), auth: SshAuth::Auto }, SetupMode::DedicatedUser);
            req.user.handle = handle.to_owned();
            plan_setup(&probe, &req).map(|steps| steps.into_iter().find(|s| s.id == "dedicated-user").expect("no step for the account"))
        };
        let key_of = |step: &SetupStep| match &step.action {
            StepAction::CreateDedicatedUser { key, key_on_input, .. } => (key.as_ref().map(|k| (k.key.clone(), k.comment.clone())), *key_on_input),
            other => panic!("{other:?}"),
        };

        let step = planned(&pk, "sam", false, true).unwrap();
        assert_eq!(key_of(&step), (Some((format!("ssh-ed25519 {blob}"), "olo-agent-armada sam".to_owned())), true));
        for (handle, comment) in [("sam.o-k_1", "olo-agent-armada sam.o-k_1"), ("Sam Smith", "olo-agent-armada"), ("sam@example.com", "olo-agent-armada"), (&"s".repeat(65), "olo-agent-armada"), ("", "olo-agent-armada")] {
            assert_eq!(key_of(&planned(&pk, handle, false, true).unwrap()).0.map(|k| k.1), Some(comment.to_owned()), "{handle:?}");
        }
        for bad in [
            format!("command=\"true\" {pk}"),
            format!("ssh-ed25519 {blob} a\nssh-ed25519 {blob} b"),
            format!("ssh-ed25519 {blob} a\rb"),
            "ssh-ed25519 AAAA!!!! x".to_owned(),
            format!("ssh-rsa {blob} x"),
            format!("ssh-dss {blob}"),
            format!("ssh-ed25519-cert-v01@openssh.com {blob}"),
            "ssh-ed25519".to_owned(),
        ] {
            let refused = planned(&bad, "sam", false, true).err().unwrap_or_else(|| panic!("written: {bad:?}"));
            assert_eq!(refused.title, "This SSH key can\u{2019}t be authorized on olo-agent-armada", "{bad:?}");
            assert!(planned(&bad, "sam", true, true).is_ok(), "refused where nothing of it is written: {bad:?}");
        }

        // (In the words: on the step's input where sudo asks for nothing; where it asks for a
        // password, the key and our comment. The person's comment in neither.)
        let on_input = render_step_script(&step.action, false, false);
        let by_password = planned(&pk, "sam", false, false).unwrap();
        assert!(!key_of(&by_password).1);
        let in_words = render_step_script(&by_password.action, false, false);
        assert!(!on_input.contains(&blob) && on_input.contains("IFS= read -r KEY_LINE"), "{on_input}");
        assert!(in_words.contains(&format!("KEY_LINE='ssh-ed25519 {blob} olo-agent-armada sam'")), "{in_words}");
        for said in [&on_input, &in_words, &step.preview_cmd, &by_password.preview_cmd] {
            assert!(!said.contains("workstation"), "the person's comment in a step's words:\n{said}");
        }
        assert!(step.preview_cmd.contains("<your SSH public key>") && !step.preview_cmd.contains(&blob), "{}", step.preview_cmd);

        // (The account's part, run on a home of the test's, its tools alone on its PATH.)
        let base = crate::test_dir::TestDir::new("setup-key");
        std::fs::create_dir_all(base.join("bin")).unwrap();
        for tool in ["mkdir", "chmod", "touch", "grep", "find", "readlink"] {
            std::os::unix::fs::symlink(Path::new("/usr/bin").join(tool), base.join("bin").join(tool)).unwrap();
        }
        let opened = format!("<<'{AS_THE_ACCOUNT}'\n");
        let start = on_input.find(&opened).unwrap() + opened.len();
        let part = &on_input[start..start + on_input[start..].find(&format!("\n{AS_THE_ACCOUNT}")).unwrap()];
        let written = |home: &Path| {
            let out = Command::new("/bin/sh").args(["-c", part]).env_clear().env("PATH", base.join("bin")).env("HOME", home).env("KEY_LINE", format!("ssh-ed25519 {blob} olo-agent-armada sam")).output().unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            std::fs::read_to_string(home.join(".ssh/authorized_keys")).unwrap()
        };
        let home = base.join("new");
        std::fs::create_dir_all(&home).unwrap();
        assert_eq!(written(&home), format!("ssh-ed25519 {blob} olo-agent-armada sam\n"));
        assert_eq!(std::fs::metadata(home.join(".ssh/authorized_keys")).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::metadata(home.join(".ssh")).unwrap().permissions().mode() & 0o777, 0o700);
        let home = base.join("older");
        std::fs::create_dir_all(home.join(".ssh")).unwrap();
        let older = format!("ssh-rsa AAAAB3NzaC1yc2E= other@desk\nssh-ed25519 {blob} sam@workstation.example\n");
        std::fs::write(home.join(".ssh/authorized_keys"), &older).unwrap();
        assert_eq!(written(&home), older, "a line already there with the key isn't left as it is");
    }

    #[test]
    fn every_preview_command_appears_in_executed_script() {
        let setup_cases: Vec<(bool, StepAction)> = vec![
            (false, StepAction::CreateDedicatedUser { user: DEFAULT_HOST_USER.into(), key: KeyLine::of("ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAITestKey sam@workstation", "sam"), key_on_input: false }),
            (false, StepAction::CreateDedicatedUser { user: DEFAULT_HOST_USER.into(), key: KeyLine::of("ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAITestKey sam@workstation", "sam"), key_on_input: true }),
            (false, StepAction::TakeBackSudo { user: DEFAULT_HOST_USER.into() }),
            (false, StepAction::LetRunContainers { user: DEFAULT_HOST_USER.into(), manager: "apt-get".into(), lacks: vec!["podman".into(), "userbus".into()], subids: true, as_root: true }),
            (
                false,
                StepAction::InstallBinaryFromLocal {
                    target_user: "sam".into(),
                    local_path: PathBuf::from("/usr/local/bin/olo-armadad"),
                    sha256_hex: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".into(),
                    len: 1234,
                },
            ),
            (
                true,
                StepAction::InstallBinaryFromLocal {
                    target_user: "sam".into(),
                    local_path: PathBuf::from("/usr/local/bin/olo-armadad"),
                    sha256_hex: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".into(),
                    len: 1234,
                },
            ),
            (false, StepAction::InstallBinaryFromRelease { target_user: "sam".into(), arch: "x86_64".into(), fetcher: Fetcher::Curl }),
            (false, StepAction::InstallBinaryFromRelease { target_user: "sam".into(), arch: "aarch64".into(), fetcher: Fetcher::Wget }),
            (false, StepAction::InstallQuicWrapper { target_user: DEFAULT_HOST_USER.into(), target_home: "/home/olo-agent-armada".into(), bind_ip: "203.0.113.7".into(), needs_root: true }),
            (false, StepAction::InstallQuicWrapper { target_user: "sam".into(), target_home: "/home/sam".into(), bind_ip: "203.0.113.7".into(), needs_root: false }),
            (false, StepAction::InstallDedicatedService { user: DEFAULT_HOST_USER.into(), files: 1_048_576, most: 1_048_576 }),
            (false, StepAction::EnableUserLinger { user: "sam".into() }),
            (true, StepAction::InstallLoginUserService { target_home: "/home/sam".into(), files: 1_048_576, most: 1_048_576 }),
            (false, StepAction::VerifyDaemon { target_user: DEFAULT_HOST_USER.into(), as_dedicated: true }),
            (true, StepAction::VerifyDaemon { target_user: "sam".into(), as_dedicated: false }),
        ];

        for (is_local, action) in &setup_cases {
            let preview = render_step_script(action, *is_local, true);
            let mut executed = render_step_script(action, *is_local, false);
            if let StepAction::InstallBinaryFromLocal { .. } = action
                && !*is_local
            {
                executed = format!("{}\n{}", remote_upload_script(), install_from_upload_script("/home/sam/tmp/olo-armadad-upload.Ab12Cd\n", &executed).unwrap());
            }
            assert!(!executed.trim().is_empty(), "executed script empty for {action:?}");
            for line in preview.lines() {
                let t = line.trim();
                if t.is_empty() || t.starts_with('#') || t.contains("<your SSH") || t.contains("<a text Set Up wrote>") || t == "rm -rf \"$d\"" {
                    continue;
                }
                assert!(executed.contains(t), "preview line {t:?} missing from executed script for {action:?}:\n{executed}");
            }
        }

        let deprov_cases = vec![
            DeprovisionAction::RemoveSystemService,
            DeprovisionAction::RemoveUserService { target_home: "/home/sam".into() },
            DeprovisionAction::DisableUserLinger { user: "sam".into() },
            DeprovisionAction::RemoveUserWrappers { target_home: "/home/sam".into(), remove_wrapper: true, remove_oa_link: true },
            DeprovisionAction::RemoveUserStateDir { target_home: "/home/sam".into() },
            DeprovisionAction::RemoveSystemBinaries,
            DeprovisionAction::RemoveSystemReceipt,
            DeprovisionAction::RemoveDedicatedSudoers { user: DEFAULT_HOST_USER.into() },
            DeprovisionAction::DisablePodmanSocket { user: DEFAULT_HOST_USER.into(), as_root: true },
            DeprovisionAction::RemoveDedicatedUser { user: DEFAULT_HOST_USER.into(), delete_home: true },
            DeprovisionAction::VerifyClean { expect_user_removed: true, dedicated_user: DEFAULT_HOST_USER.into(), binary: INSTALL_BIN_PATH.into() },
        ];
        for action in &deprov_cases {
            let preview = render_deprovision_script(action, true);
            let executed = render_deprovision_script(action, false);
            for line in preview.lines() {
                let t = line.trim();
                if t.is_empty() || t.starts_with('#') {
                    continue;
                }
                assert!(executed.contains(t), "deprovision preview line {t:?} missing from executed script for {action:?}:\n{executed}");
            }
        }
    }

    /// A host of our own for the live tests, removed when this is dropped, however the test
    /// ends: Fedora with systemd as PID 1, sshd, and `admin`, a login user with sudo
    /// (`tools/dev/armada-host/Containerfile`), in a container; or, with
    /// `OLO_ARMADA_TEST_VM=fedora44|debian13`, a virtual machine of that distribution booted
    /// for it (`tools/dev/armada-vm`: a kernel, systemd and sshd of its own, and QUIC
    /// reaching it), whatever image the test names.
    struct TestHost {
        roads: Option<crate::transport::test_roads::Started>,
        // Remove the container before its temporary files.
        _container: Option<test_container::Container>,
        name: String,
        port: u16,
        dir: crate::test_dir::TestDir,
        known: Arc<crate::test_dir::TestDir>,
        /// Who signs in to set it up, and with which key.
        login: &'static str,
        key: PathBuf,
        vm_launch: Option<String>,
    }

    /// The platform of every test host and every image a test runs: a name shared with
    /// another project can point at an image of another architecture, and a container of
    /// it runs anyway, emulated (podman only warns, even told `--platform`).
    const PLATFORM: &str = "linux/amd64";

    /// TAG@DIGEST, TAG's pin in tools/image-pins.
    fn pinned(tag: &str) -> String {
        include_str!("../../../tools/image-pins")
            .lines()
            .filter(|l| !l.trim_start().starts_with('#'))
            .find_map(|l| match l.split_whitespace().collect::<Vec<_>>()[..] {
                [t, digest] if t == tag => Some(format!("{t}@{digest}")),
                _ => None,
            })
            .unwrap_or_else(|| panic!("tools/image-pins has no pin for {tag}"))
    }

    /// What podman prints on stdout, where it succeeds; else all it said, stderr too.
    /// (Read apart from stderr, where a warning would spoil an id or a platform.)
    fn podman_stdout(args: &[&str]) -> Result<String, String> {
        let out = Command::new("podman").args(args).stdin(Stdio::null()).output().expect("podman is needed for the live host tests");
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        if out.status.success() { Ok(stdout) } else { Err(format!("{}: {stdout}{}", out.status, String::from_utf8_lossy(&out.stderr))) }
    }

    fn podman(args: &[&str], stdin: Option<&[u8]>) -> (bool, String) {
        let mut child = Command::new("podman")
            .args(args)
            .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("podman is needed for the live host tests");
        if let Some(bytes) = stdin {
            child.stdin.take().unwrap().write_all(bytes).unwrap();
        }
        let out = child.wait_with_output().unwrap();
        (out.status.success(), format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)))
    }

    /// What a test host runs: Fedora (this computer's own kind), or Debian 12, whose C
    /// library is older than the one this computer's programs are linked to
    /// (`tools/dev/armada-host/Containerfile.debian`).
    #[derive(Clone, Copy)]
    enum Image {
        Fedora,
        Debian12,
    }

    fn test_vm() -> Option<String> {
        std::env::var_os("OLO_ARMADA_TEST_VM").filter(|v| !v.is_empty()).map(|v| v.into_string().expect("OLO_ARMADA_TEST_VM must name a VM image"))
    }

    fn require_vm(why: &str) -> Option<String> {
        let image = test_vm();
        if image.is_none() {
            eprintln!("not tried: set OLO_ARMADA_TEST_VM=fedora44 or debian13 to {why} in a private VM");
        }
        image
    }

    impl TestHost {
        fn start(tag: &str) -> Self {
            Self::start_on(Image::Fedora, tag)
        }

        fn start_on(image: Image, tag: &str) -> Self {
            match test_vm() {
                Some(distribution) => Self::start_vm(&distribution, tag),
                None => Self::start_container(image, tag, true),
            }
        }

        // Both repeat-setup tests require an empty second plan. Set Up
        // tries a sign-in from a shell limited to 1024 files. If the
        // container cannot raise that hard limit, Set Up leaves the
        // sign-in limits unchanged and offers the step again.
        fn can_raise_sign_in_limit(&self) -> bool {
            if self.vm_launch.is_some() {
                return true;
            }
            let (ok, out) = self.sh(&format!(
                r#"set -eu
export LC_ALL=C
n={}
first=$(awk '/^Max open files/ {{print $5}}' /proc/1/limits)
kernel=$(cat /proc/sys/fs/nr_open)
for ceiling in "$first" "$kernel"; do
  [ "$ceiling" = unlimited ] && continue
  [ "$ceiling" -gt 0 ]
  if [ "$ceiling" -lt "$n" ]; then n=$ceiling; fi
done
[ "$n" -gt 1024 ] || exit 0
ulimit -n 1024
exec prlimit --nofile="$n:$n" -- /bin/true"#,
                olo_crash::OPEN_FILES_LIMIT
            ));
            if !ok && out.trim() == "prlimit: failed to set the NOFILE resource limit: Operation not permitted" {
                eprintln!("not tried: container root cannot raise the hard limit on open files after lowering it to 1024");
                return false;
            }
            assert!(ok, "could not check the container's open file limit: {out}");
            true
        }

        // Keep the shell alive until root has tried to read its exe.
        // A missing process or broken probe must still fail the test.
        fn can_read_another_users_exe(&self) -> bool {
            if self.vm_launch.is_some() {
                return true;
            }
            let (ok, out) = self.sh(r#"bash -eu <<'PROBE'
export LC_ALL=C
coproc { runuser -u admin -- sh -c 'echo $$; read -r done'; }
child=$COPROC_PID
read -r pid <&"${COPROC[0]}"
if ! why=$(readlink -v "/proc/$pid/exe" 2>&1); then
  [ "$why" = "readlink: /proc/$pid/exe: Permission denied" ] || { echo "$why"; exit 1; }
  echo denied
fi
echo done >&"${COPROC[1]}"
wait "$child"
PROBE"#);
            assert!(ok, "could not check the container's /proc access: {out}");
            if out.trim() == "denied" {
                eprintln!("not tried: container root cannot read /proc/PID/exe for another account");
                return false;
            }
            true
        }

        /// The last test host to leave removes the shared file of trusted host keys.
        fn known_hosts() -> Arc<crate::test_dir::TestDir> {
            let mut shared = crate::transport::TEST_KNOWN_HOSTS.lock().unwrap();
            if let Some(dir) = shared.upgrade() {
                return dir;
            }
            let dir = Arc::new(crate::test_dir::TestDir::new("trusted"));
            *shared = Arc::downgrade(&dir);
            dir
        }

        /// A virtual machine of `distribution` (`tools/dev/armada-vm`'s images), booted
        /// fresh with ports of its own: SSH, and the UDP port its QUIC bridge binds.
        fn start_vm(distribution: &str, tag: &str) -> Self {
            // (Ports free when asked, which another may take before the VM binds them: the
            // tool says so, 4, and another pair is tried.)
            for _ in 0..3 {
                let tcp = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
                let udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
                // Cleanup needs proof even when up exits before it can report a name clash.
                let id = olo_armada_proto::new_id();
                let name = format!("t{}", &id[id.len() - 12..]);
                let dir = crate::test_dir::TestDir::new(tag);
                let mut host = Self {
                    roads: None,
                    _container: None,
                    name,
                    port: tcp,
                    dir,
                    known: Self::known_hosts(),
                    login: "sam",
                    key: Self::vm_root().join("key"),
                    vm_launch: Some(olo_armada_proto::new_id()),
                };
                let out = Command::new(Self::vm_tool())
                    // (Down with this run however it ends: killed, its VMs ran on for hours.)
                    .args([
                        "up",
                        &host.name,
                        "--launch-id",
                        host.vm_launch.as_deref().unwrap(),
                        "--image",
                        distribution,
                        // These guests are discarded. Waiting for each guest fsync on a
                        // busy build disk took almost the whole SSH step in useradd.
                        "--disposable-disk",
                        "--memory",
                        "2048",
                        "--ssh-port",
                        &tcp.to_string(),
                        "--quic-port",
                        &udp.to_string(),
                        "--while-alive",
                        &std::process::id().to_string(),
                    ])
                    .output()
                    .expect("tools/dev/armada-vm runs");
                let said = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
                match out.status.code() {
                    Some(0) => {
                        host.roads = Some(crate::transport::test_roads::host_started(tcp, Some(udp)));
                        return host;
                    }
                    Some(3) => {
                        host.vm_launch = None;
                        panic!("a VM called {} is there already, and is left as it is:\n{said}", host.name);
                    }
                    Some(4) => continue,
                    _ => panic!("the test VM did not come up:\n{said}"),
                }
            }
            panic!("the test VM found no free ports in three tries")
        }

        // The build mount is gone when an exported test runs. Use the
        // package directory that the test runner supplied at launch.
        fn dev_tools() -> PathBuf {
            let package = std::env::var_os("CARGO_MANIFEST_DIR").unwrap_or_else(|| env!("CARGO_MANIFEST_DIR").into());
            Path::new(&package).join("../../tools/dev")
        }

        fn vm_tool() -> PathBuf {
            Self::dev_tools().join("armada-vm")
        }

        /// Where `tools/dev/armada-vm` keeps its machines and their key, as it chooses it:
        /// `OLO_ARMADA_VM_ROOT`; else /var/tmp/olo-armada-vm where it is this account's (or
        /// isn't there yet); else the account's own. (The key was read from the shared folder
        /// whoever's it was: another account's, its key unreadable, the VM was never reached.)
        fn vm_root() -> PathBuf {
            use std::os::unix::fs::MetadataExt as _;
            if let Some(named) = std::env::var_os("OLO_ARMADA_VM_ROOT").filter(|v| !v.is_empty()) {
                return PathBuf::from(named);
            }
            let shared = PathBuf::from("/var/tmp/olo-armada-vm");
            // SAFETY: getuid can't fail.
            let uid = unsafe { libc::getuid() };
            if std::fs::symlink_metadata(&shared).map_or(true, |m| m.uid() == uid) {
                return shared;
            }
            let name = Self::account_name(uid).unwrap_or_else(|| uid.to_string());
            PathBuf::from(format!("/var/tmp/olo-armada-vm-{name}"))
        }

        /// Account `uid`'s name, read with `getpwuid_r` into a buffer of its own (doubled
        /// while too small, to 1 MiB): `getpwuid`'s one record is the whole process's, which
        /// tests on threads of their own tear or free under each other (armada-core's
        /// `accounts`, pw-threads).
        fn account_name(uid: libc::uid_t) -> Option<String> {
            let mut size = 1024;
            loop {
                let mut buf = vec![0u8; size];
                // SAFETY: a zeroed `passwd` is a valid empty one, filled by getpwuid_r below.
                let mut pw: libc::passwd = unsafe { std::mem::zeroed() };
                let mut found: *mut libc::passwd = std::ptr::null_mut();
                // SAFETY: getpwuid_r writes only into `pw`, `buf` and `found`, all ours; the
                // name points into `buf`, read while it lives.
                match unsafe { libc::getpwuid_r(uid, &mut pw, buf.as_mut_ptr().cast(), buf.len(), &mut found) } {
                    0 if found.is_null() || pw.pw_name.is_null() => return None,
                    // SAFETY: a string getpwuid_r ended with a nul, in `buf`.
                    0 => return Some(unsafe { std::ffi::CStr::from_ptr(pw.pw_name) }.to_string_lossy().into_owned()),
                    libc::EINTR => {}
                    libc::ERANGE if size < 1 << 20 => size *= 2,
                    _ => return None,
                }
            }
        }

        /// A container of `image`; `own_proc`: one whose /proc is whole (false: partly hidden,
        /// as Docker and Podman make one by default, where the kernel mounts no other).
        fn start_container(image: Image, tag: &str, own_proc: bool) -> Self {
            let context = Self::dev_tools().join("armada-host");
            let (file, named) = match image {
                Image::Fedora => ("Containerfile", "localhost/olo-armada-host-test"),
                Image::Debian12 => ("Containerfile.debian", "localhost/olo-armada-host-test-debian"),
            };
            let said = podman_stdout(&["build", "-q", "--http-proxy=false", "--platform", PLATFORM, "-f", context.join(file).to_str().unwrap(), "-t", named, context.to_str().unwrap()])
                .unwrap_or_else(|said| panic!("the test host's image did not build: {said}"));
            // (Run by the id this build printed, once its metadata says PLATFORM: every
            // checkout's tests build to this name, and another's build can point it elsewhere.)
            let image = said
                .lines()
                .map(str::trim)
                .rfind(|l| l.len() == 64 && l.bytes().all(|b| b.is_ascii_hexdigit()))
                .unwrap_or_else(|| panic!("the test host's build printed no image id:\n{said}"))
                .to_owned();
            let platform = podman_stdout(&["image", "inspect", "--format", "{{.Os}}/{{.Architecture}}", &image])
                .unwrap_or_else(|said| panic!("the test host's image {image} has no platform podman can read: {said}"));
            assert_eq!(platform.trim(), PLATFORM, "the test host's image {image} is not of {PLATFORM}");

            let dir = crate::test_dir::TestDir::new(tag);
            let key = dir.join("key");
            let unmask: &[&str] = if own_proc { &["--security-opt", "unmask=ALL"] } else { &[] };
            let args = [&["--systemd=always", "-p", "127.0.0.1::22"][..], unmask, &["--platform", PLATFORM, "--pull=never", &image]].concat();
            let container = test_container::Container::start(dir.file_name().unwrap().to_str().unwrap(), &args);
            let name = container.id.clone();
            let mut host = Self { roads: None, _container: Some(container), name, port: 0, dir, known: Self::known_hosts(), login: "admin", key, vm_launch: None };

            let deadline = std::time::Instant::now() + Duration::from_secs(40);
            // (Debian's is `ssh.service`.)
            while !host.sh("systemctl is-active sshd.service || systemctl is-active ssh.service").0 {
                assert!(std::time::Instant::now() < deadline, "the test host's sshd was not up in 40 s:\n{}", host.sh("systemctl status sshd.service ssh.service --no-pager").1);
                std::thread::sleep(Duration::from_millis(200));
            }

            let made =
                Command::new("ssh-keygen").args(["-q", "-t", "ed25519", "-N", "", "-C", "olo-armada-host-test", "-f"]).arg(&host.key).status().expect("ssh-keygen is needed for the live host tests");
            assert!(made.success(), "ssh-keygen made no key");
            let public = std::fs::read(host.key.with_extension("pub")).unwrap();
            let (ok, said) = podman(
                &["exec", "-i", &host.name, "sh", "-c", "cat > /home/admin/.ssh/authorized_keys && chown admin:admin /home/admin/.ssh/authorized_keys && chmod 0600 /home/admin/.ssh/authorized_keys"],
                Some(&public),
            );
            assert!(ok, "the test host took no key:\n{said}");

            let (ok, said) = podman(&["port", &host.name, "22/tcp"], None);
            host.port = said.trim().rsplit(':').next().and_then(|p| p.parse().ok()).filter(|_| ok).unwrap_or_else(|| panic!("the test host has no SSH port: {said}"));
            host.roads = Some(crate::transport::test_roads::host_started(host.port, None));
            host
        }

        /// Runs `script` on the host as root: whether it succeeded, and what it said.
        fn sh(&self, script: &str) -> (bool, String) {
            self.sh_in(script, None)
        }

        /// [`Self::sh`], `input` its standard input.
        fn sh_in(&self, script: &str, input: Option<&[u8]>) -> (bool, String) {
            if self.vm_launch.is_none() {
                let interactive: &[&str] = if input.is_some() { &["-i"] } else { &[] };
                return podman(&[&["exec"][..], interactive, &[&self.name, "sh", "-c", script]].concat(), input);
            }
            // Use the same pinned host key and private SSH options as the boot check.
            let mut child = Command::new(Self::vm_tool())
                .args(["ssh", &self.name])
                .arg(format!("sudo sh -c '{}'", sh_escape(script)))
                .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("tools/dev/armada-vm ssh is needed for the live host tests");
            if let Some(bytes) = input {
                child.stdin.take().unwrap().write_all(bytes).unwrap();
            }
            let out = child.wait_with_output().unwrap();
            (out.status.success(), format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)))
        }

        /// The daemon's answer to `oa status`, asked as its own account, if it answers.
        fn daemon_status(&self) -> Option<serde_json::Value> {
            self.daemon_answer().ok()
        }

        fn daemon_pid(&self) -> Option<u64> {
            self.daemon_status()?["pid"].as_u64()
        }

        /// The daemon's answer to `oa status`, read from what `oa` wrote to its standard
        /// output alone; else what it said, what its service is doing and its journal.
        /// (Read with its standard error, a line there made the answer unreadable, and the
        /// test said only that the daemon "does not answer".)
        fn daemon_answer(&self) -> Result<serde_json::Value, String> {
            let (ok, said) = self.sh("runuser -u olo-agent-armada -- /usr/local/bin/oa status --json 2>/var/tmp/oa-status.err");
            match serde_json::from_str::<serde_json::Value>(&said).ok().filter(|reply| ok && reply["data"]["data"]["pid"].is_u64()) {
                Some(reply) => Ok(reply["data"]["data"].clone()),
                None => {
                    let (_, why) = self.sh("cat /var/tmp/oa-status.err; systemctl status olo-armadad --no-pager 2>&1 | tail -8; journalctl -u olo-armadad -n 30 --no-pager 2>&1");
                    Err(format!("oa status said: {said}\n{why}"))
                }
            }
        }

        /// The daemon's PID, where it answers; else the test fails, saying why.
        fn answering(&self, what: &str) -> u64 {
            match self.daemon_answer() {
                Ok(status) => status["pid"].as_u64().unwrap_or_default(),
                Err(why) => panic!("{what}:\n{why}"),
            }
        }

        /// Runs `oa ARGS` as the daemon's account.
        fn oa(&self, args: &str) -> (bool, String) {
            self.sh(&format!("cd /home/olo-agent-armada && runuser -u olo-agent-armada -- /usr/local/bin/oa {args}"))
        }

        /// Keep the shell's grid. The daemon publishes its output after applying it
        /// to the screen, so each change can wake a fresh read through oa.
        fn check_shell_reply(&self, setup: &SetupSuccess, expression: &str, reply: &str, read: &str, within: Duration) {
            use olo_armada_proto::{Request, ResponseData, wire::ServerPush};
            use std::sync::mpsc::sync_channel;

            let (app, _) = crate::transport::ArmadaConn::connect(&setup.host_entry, &self.request().user).expect("connect to the test host");
            let (opened, channel) = sync_channel(1);
            let (changed, output) = sync_channel(1);
            let _presence = app
                .spawn_presence(
                    None,
                    move |push| match push {
                        ServerPush::Present { conn } => {
                            let _ = opened.try_send(conn);
                        }
                        ServerPush::PtyOutput { tree_id, handle, pty_id: Some(id), .. } if tree_id == "scratch" && handle == "shell" => {
                            let _ = changed.try_send(id);
                        }
                        _ => {}
                    },
                    || {},
                )
                .expect("open the test host's presence channel");
            let present = channel.recv_timeout(HANG_GUARD).expect("register the shell's viewer");
            let attach = Request::PtyAttach { tree_id: "scratch".into(), handle: "shell".into(), cols: 0, rows: 0, present: Some(present), view_seq: Some(1) };
            let ResponseData::PtyAttached { pty_id, ended: false, .. } = app.call_within(attach, HANG_GUARD).expect("attach to the shell") else {
                panic!("the shell has no live terminal");
            };
            let (sent, why) = self.oa(&format!("send scratch shell 'echo {expression}'"));
            assert!(sent, "could not send the command to the shell: {why}");
            let deadline = std::time::Instant::now() + within;
            let mut screen = String::new();
            while let Some(left) = deadline.checked_duration_since(std::time::Instant::now()) {
                let Ok(id) = output.recv_timeout(left) else { break };
                assert_eq!(id, pty_id, "another terminal replaced the shell");
                let (ok, text) = self.oa(read);
                assert!(ok, "could not read the shell: {text}");
                if text.contains(reply) {
                    return;
                }
                screen = text;
            }
            panic!("the shell did not show {reply} within {within:?}:\n{screen}");
        }

        /// Create a project in the account's home.
        fn project(&self, name: &str) {
            let (ok, out) = self.oa(&format!("project create {name} --folder /home/olo-agent-armada"));
            assert!(ok, "project {name} wasn't made:\n{out}");
        }

        /// Sets the host up as the wizard does for a remote host and a dedicated account: sign in
        /// over SSH with a key file, look, plan (uploading the tree's own daemon), run the plan.
        fn set_up(&self) -> Result<SetupSuccess, SetupFailure> {
            self.set_up_with(&tree_daemon())
        }

        /// [`Self::set_up`], carrying `daemon` as this computer's build of it.
        fn set_up_with(&self, daemon: &Path) -> Result<SetupSuccess, SetupFailure> {
            self.set_up_leaving(daemon, &[])
        }

        /// [`Self::set_up_with`], the steps named `leave_out` left out of its plan.
        fn set_up_leaving(&self, daemon: &Path, leave_out: &[&str]) -> Result<SetupSuccess, SetupFailure> {
            match self.set_up_once(daemon, leave_out) {
                // (Its key, new to this computer as any new host's is: trusted, as the person does.)
                Err(failure) => match crate::transport::HostKey::in_error(&failure.output) {
                    Some(key) => {
                        key.trust().expect("the tests' known-hosts file can be written");
                        self.set_up_once(daemon, leave_out)
                    }
                    None => Err(failure),
                },
                done => done,
            }
        }

        /// Releases through v2026.12.08.2 needed bubblewrap to start an agent.
        /// Later releases configure temporary files and require named projects.
        /// Ask the installed CLI which commands it has. Both report version 0.1.0.
        fn set_up_as_released(&self, released: &Path) -> Result<(SetupSuccess, bool), SetupFailure> {
            let done = self.set_up_leaving(released, &["temp-clean"])?;
            let (ok, help) = self.oa("--help");
            let offers = |command: &str| help.lines().any(|line| line.trim_start().starts_with(command));
            assert!(ok && offers("oa agent add "), "the release did not list its commands: {help}");
            let projects = offers("oa project create ");
            if offers("oa temp clean ") {
                // The first releases with cleanup took --days alone. This test
                // owns the new account and checks that it has no choice yet.
                assert!(self.daemon_answer().unwrap()["temp_clean_days"].is_null());
                let (ok, out) = self.oa(&format!("temp clean --days {TEMP_DAYS}"));
                assert!(ok, "the release couldn't set its cleanup period: {out}");
                assert_eq!(self.daemon_answer().unwrap()["temp_clean_days"], TEMP_DAYS);
                return Ok((done, projects));
            }

            let (ok, out) = self.sh("command -v bwrap >/dev/null 2>&1 || if command -v dnf >/dev/null 2>&1; then dnf -y install bubblewrap; \
                 else export DEBIAN_FRONTEND=noninteractive; apt-get install -y bubblewrap || { apt-get update && apt-get install -y bubblewrap; }; fi; command -v bwrap");
            assert!(ok, "the releases' own `install-sandbox` (bubblewrap) failed:\n{out}");
            eprintln!("bubblewrap is available and this release has no oa temp clean");
            Ok((done, projects))
        }

        fn request(&self) -> SetupRequest {
            SetupRequest {
                host_id: None,
                label: "Test Host".into(),
                target: SetupTarget::Remote { address: format!("{}@127.0.0.1:{}", self.login, self.port), auth: SshAuth::KeyFile { path: self.key.to_string_lossy().into_owned() } },
                mode: SetupMode::DedicatedUser,
                take_back_sudo: false,
                sudo_kept: false,
                containers: false,
                user: LocalUserConfig { handle: "tester".into(), email: "tester@example.com".into(), display_name: "Tester".into() },
                ssh_keys: false,
            }
        }

        /// The agents' account lingers where the host has a logind, as its set-up step left
        /// it: its file looked at, and said in words where it isn't there. (2026-12-08: in a
        /// machine just booted, under load, the step was skipped without a word, and only
        /// the look after found it, as a step offered again.)
        fn assert_agents_account_lingers(&self) {
            let (lingers, out) = self.sh(&format!(
                "{}\nif [ \"$logind\" = 1 ] && [ ! -e {LINGER_DIR}/{DEFAULT_HOST_USER} ]; then\n  echo \"no {LINGER_DIR}/{DEFAULT_HOST_USER}; logind says: $(loginctl show-user {DEFAULT_HOST_USER} -p Linger 2>&1)\"\n  exit 1\nfi",
                has_logind_script(SYSTEMD_BOOTED)
            ));
            assert!(lingers, "set-up left the agents' account not lingering, on a host with a logind: {out}");
        }

        /// The wizard, looking at the host as it is now and carrying `daemon`, offers no
        /// step: what a host that is set up is shown (set-up is idempotent to the person
        /// too, not only in what its steps do).
        fn assert_nothing_is_left_to_do(&self, daemon: &Path) {
            let req = self.request();
            let (mut probe, _) = inspect_host(&req, None).unwrap_or_else(|f| panic!("the host could not be looked at:\n{}", said(&f)));
            probe.local_binary_path = Some(daemon.to_path_buf());
            let steps: Vec<&str> = plan_setup(&probe, &req).expect("a host that can be set up").iter().map(|step| step.id).collect();
            assert!(steps.is_empty(), "a host just set up is offered steps again: {steps:?}\nas the look found it: {probe:#?}");
        }

        fn set_up_once(&self, daemon: &Path, leave_out: &[&str]) -> Result<SetupSuccess, SetupFailure> {
            let req = self.request();
            let (mut probe, _) = inspect_host(&req, None)?;
            probe.local_binary_path = Some(daemon.to_path_buf());
            let mut steps = plan_setup(&probe, &req).expect("a host that can be set up");
            steps.retain(|step| !leave_out.contains(&step.id));
            eprintln!("set up with {}: {}", daemon.display(), steps.iter().map(|step| step.id).collect::<Vec<_>>().join(", "));
            execute_setup(&req, &probe, &steps, None, None, Arc::new(AtomicBool::new(false)), |_| {})
        }

        /// Leaves the host with the account and the daemon's binary, but no service.
        fn with_account_and_daemon(&self) {
            let (ok, said) = self.sh("useradd -m -s /bin/bash olo-agent-armada");
            assert!(ok, "{said}");
            let (ok, said) = self.sh_in("cat > /usr/local/bin/olo-armadad", Some(&std::fs::read(tree_daemon()).unwrap()));
            assert!(ok, "{said}");
            let (ok, said) = self.sh("chmod 0755 /usr/local/bin/olo-armadad && ln -sf /usr/local/bin/olo-armadad /usr/local/bin/oa");
            assert!(ok, "{said}");
        }
    }

    impl Drop for TestHost {
        fn drop(&mut self) {
            // Forget both ports before stopping the host frees them for other listeners.
            self.roads.take();
            if let Some(id) = &self.vm_launch {
                let _ = Command::new(Self::vm_tool()).args(["down", &self.name, "--launch-id", id]).status();
            }
        }
    }

    /// The tree's own build of the daemon: in the profile's folder, which the test's binary is
    /// somewhere under (`deps/`, or `build/<package>/<hash>/out/` as Jato lays tests out).
    /// The daemon a test host is given: the one this app carries for this machine, built
    /// with the tests themselves, as a person's host is given it. (The tree's own build
    /// was given: `jato dev test -p olo-armada` builds no other package, and every host ran a
    /// daemon of hours before, whatever had changed in it since.) The tree's own build
    /// only where none is carried (no zig here).
    fn tree_daemon() -> PathBuf {
        super::carried_daemon_file(std::env::consts::ARCH).unwrap_or_else(native_daemon)
    }

    fn native_daemon() -> PathBuf {
        if let Some(daemon) = test_live::helper("olo-armadad") {
            assert!(daemon.is_file(), "missing {}", daemon.display());
            return daemon;
        }
        let exe = std::env::current_exe().unwrap();
        exe.ancestors()
            .skip(1)
            .take(6)
            .map(|dir| dir.join("olo-armadad"))
            .find(|daemon| daemon.is_file())
            .unwrap_or_else(|| panic!("no olo-armadad above {}: run tools/dev/test-changed for this module", exe.display()))
    }

    fn said(failure: &SetupFailure) -> String {
        format!("{}\n{}\n{}", failure.title, failure.detail, failure.output)
    }

    /// Move a running daemon's legacy Vault in a Fedora guest. An unrelated account
    /// must reach neither the service socket nor the files behind it.
    #[test]
    #[ignore = "live: a Fedora 44 VM with OLO_ARMADA_TEST_VM=fedora44, provisioning runs only in the guest"]
    fn the_vault_provisioner_starts_a_service_private_to_its_account() {
        let image = test_vm();
        if matches!(image.as_deref(), None | Some("debian13")) {
            eprintln!("not tried: Vault provisioning needs OLO_ARMADA_TEST_VM=fedora44");
            return;
        }
        assert_eq!(image.as_deref(), Some("fedora44"));
        let host = TestHost::start_vm("fedora44", "vault-account");
        let binary = std::fs::read(tree_daemon()).unwrap();
        let (uploaded, out) = host.sh_in("install -m 0755 -o sam /dev/null /home/sam/vault-fixture; cat > /home/sam/vault-fixture", Some(&binary));
        assert!(uploaded, "uploading the test build failed:\n{out}");
        if let Some(path) = std::env::var_os("OLO_ARMADA_RELEASED_DAEMON") {
            let old = std::fs::read(path).unwrap();
            let (ok, out) = host.sh_in("install -m 0755 -o sam /dev/null /home/sam/vault-old; cat > /home/sam/vault-old", Some(&old));
            assert!(ok, "uploading the older daemon failed:\n{out}");
        }
        let removal = |remove_data_and_user| {
            let probe = parse_deprovision_probe("OS=Linux\nUID=0\nDED_USER=1\nUSR_LOCAL_FD=1\nUSR_LOCAL_OF=1", false);
            let req = DeprovisionRequest { host_id: "guest".into(), label: "Test Host".into(), target: host.request().target, remove_data_and_user };
            plan_deprovision(&probe, &req).unwrap().iter().map(|step| render_deprovision_script(&step.action, false)).collect::<Vec<_>>().join("\n")
        };
        let script = include_str!("vault_cutover_test.sh").replace("# KEEP_DEDICATED_USER", &removal(false)).replace("# REMOVE_DEDICATED_USER", &removal(true));
        let (ok, out) = host.sh(&script);
        assert!(ok, "Vault provisioning or isolation failed:\n{out}");
        assert!(out.contains("An administrator must approve") && out.contains("needs the root-owned Armada host program"), "unexpected refusal:\n{out}");
    }

    /// The whole wizard on a host nothing was done to: what it leaves is a daemon that answers,
    /// and a host entry the client connects to. (The first real host, 2026-12-04, ended at
    /// "Verify olo-armadad is healthy": the account's `~/.local` was root's, so its daemon
    /// could not make its state folder and never started.) Setting the same host up again
    /// leaves that daemon running: it is the one holding every agent's terminal.
    #[test]
    #[ignore = "live: a Fedora host in a container (podman), set up over SSH"]
    fn a_fresh_host_is_set_up_and_its_daemon_answers() {
        let host = TestHost::start("fresh");
        if !host.can_raise_sign_in_limit() {
            return;
        }
        // A host this computer has never seen is not spoken to before its key is trusted:
        // what comes back is its key to check, and nothing on it has changed. (Any key was
        // taken for the host's: a sudo password and the daemon went to whoever answered.)
        let unknown = host.set_up_once(&tree_daemon(), &[]).expect_err("a host never seen was set up without its key being trusted");
        let key = crate::transport::HostKey::in_error(&unknown.output).unwrap_or_else(|| panic!("no host key in the refusal:\n{}", said(&unknown)));
        assert!(key.fingerprint.starts_with("SHA256:") && !unknown.changed_host, "{key:?}");
        assert!(!host.sh("id -u olo-agent-armada").0, "the host was changed before its key was trusted");

        let done = host.set_up().unwrap_or_else(|f| panic!("setting a fresh host up failed:\n{}", said(&f)));
        assert_eq!(done.host_entry.address, format!("olo-agent-armada@127.0.0.1:{}", host.port));
        assert!(!done.daemon_version.is_empty(), "the client's connection said no version");
        let pid = host.answering("the daemon doesn’t answer its own account");

        host.assert_nothing_is_left_to_do(&tree_daemon());
        host.set_up().unwrap_or_else(|f| panic!("setting the host up a second time failed:\n{}", said(&f)));
        assert_eq!(host.daemon_pid(), Some(pid), "setting up a host that is set up restarted its daemon");

        // The days a person chose for ~/tmp stay where Set Up finds the daemon stopped (it changed
        // "keep everything" to 30 days), and root reads them where sudo does nothing for root.
        let (chosen, out) = host.oa("temp clean --days 0");
        assert!(chosen, "{out}");
        let (stopped, out) = host.sh("systemctl stop olo-armadad.service");
        assert!(stopped, "{out}");
        host.set_up().unwrap_or_else(|f| panic!("setting the host up with its daemon stopped failed:\n{}", said(&f)));
        let mut as_root = host.request();
        if let SetupTarget::Remote { address, .. } = &mut as_root.target {
            *address = format!("root@127.0.0.1:{}", host.port);
        }
        let (ready, out) = host.sh(&format!(
            "install -d -m 700 /root/.ssh && cat /home/{}/.ssh/authorized_keys > /root/.ssh/authorized_keys && chmod 600 /root/.ssh/authorized_keys && {{ restorecon -R /root/.ssh 2>/dev/null || :; }} && sed -i 's/^root/#&/' /etc/sudoers && ! sudo -n -u {DEFAULT_HOST_USER} true",
            host.login
        ));
        assert!(ready, "{out}");
        let (seen, _) = inspect_host(&as_root, None).unwrap_or_else(|f| panic!("the host could not be looked at as root:\n{}", said(&f)));
        assert_eq!((seen.is_root, seen.daemon_healthy, seen.temp_clean_days), (true, true, Some(0)), "{seen:#?}");

        // What an Agent Screen draws with is there (the image is a server's: no Mesa, none of
        // the libraries Olo's session links; a screen could not be started on a host set up).
        // (Mesa's gallium is in /usr/lib64 on Fedora, in /usr/lib/x86_64-linux-gnu on Debian.)
        let (drawn, lacking) = host.sh("L=$(ldconfig -p); for l in libEGL_mesa.so.0 libwayland-server.so.0 libvulkan.so.1 libgbm.so.1 libinput.so.10 libseat.so.1 libpixman-1.so.0 libpipewire-0.3.so.0 libdisplay-info.so; do case \"$L\" in *\"$l\"*) ;; *) echo \"no $l\"; exit 1;; esac; done; ls /usr/lib64/libgallium* /usr/lib/*-linux-gnu/libgallium* 2>/dev/null | grep -q . || { echo \"no libgallium (Mesa's drawing)\"; exit 1; }");
        assert!(drawn, "setting up left the host without what a screen draws with: {lacking}");

        // What the host is for: an agent starts on it (the image has no bubblewrap, which no
        // agent needs).
        host.project("scratch");
        let (started, out) = host.oa("agent add scratch shell --cli command --cwd /home/olo-agent-armada --start");
        assert!(started, "no agent could be started on the host just set up:\n{out}");

        // An agent whose program the host doesn't have is refused in words, and nothing of
        // it is started (it started, exited, and left a dead terminal).
        let (launched, out) = host.oa("agent add scratch lead --cli claude --cwd /home/olo-agent-armada --start");
        assert!(!launched && out.contains("isn’t installed on this host"), "a lead whose CLI the host lacks was not refused in words:\n{out}");

        // The account's shell is brush, installed by setting up (the image has none).
        let (_, shell) = host.sh("getent passwd olo-agent-armada | cut -d: -f7");
        assert_eq!(shell.trim(), BRUSH, "the dedicated account does not sign in to brush");
        let (runs, out) = host.sh(&format!("runuser -u olo-agent-armada -- {BRUSH} -c 'echo it-runs'"));
        assert!(runs && out.contains("it-runs"), "brush does not run as the account: {out}");

        // A host that answers with another key than the one trusted is refused, in words.
        let (ok, out) = host.sh("rm -f /etc/ssh/ssh_host_* && ssh-keygen -A >/dev/null && systemctl restart sshd.service");
        assert!(ok, "{out}");
        let changed = host.set_up_once(&tree_daemon(), &[]).expect_err("a host whose key changed was set up again");
        assert!(changed.output.contains("another key than the one this computer knows"), "{}", said(&changed));
    }

    /// A host with an older C library than this computer's (Debian 12: what most servers
    /// are) is set up with the daemon the app carries, built static: the daemon answers,
    /// an agent starts there, and the account signs in to brush. This computer's
    /// own build of the daemon, which the app sent before, doesn't start there ("version
    /// `GLIBC_2.38' not found"): a host of the commonest kind could not be set up at all.
    #[test]
    #[ignore = "live: a Debian 12 host in a container (podman), set up over SSH"]
    fn an_older_host_is_set_up_with_the_daemon_the_app_carries() {
        let host = TestHost::start_on(Image::Debian12, "debian");
        if !host.can_raise_sign_in_limit() {
            return;
        }
        // (Kept in the test's own folder, not the person's cache.)
        let carried = carried_daemon_file_in(&host.dir.join("daemon"), "x86_64").expect("the app carries a daemon for x86_64 hosts");
        host.set_up_with(&carried).unwrap_or_else(|f| panic!("setting the Debian host up failed:\n{}", said(&f)));
        host.answering("the daemon doesn’t answer on the host just set up");
        // What an Agent Screen draws with is there, by Debian's names for it (the image is a
        // server's: no Mesa, none of the libraries Olo's session links), but for
        // libdisplay-info, which Debian 12 has no package of; and with that the host is
        // set up: no step is offered for it again (the one that installs these was, every
        // time, for the library that can't be had).
        let (drawn, lacking) =
            host.sh("L=$(ldconfig -p); for l in libEGL_mesa.so.0 libwayland-server.so.0 libvulkan.so.1 libgbm.so.1 libinput.so.10 libseat.so.1 libpixman-1.so.0 libpipewire-0.3.so.0 libvulkan_lvp.so; do case \"$L\" in *\"$l\"*) ;; *) echo \"no $l\"; exit 1;; esac; done");
        assert!(drawn, "setting up left the Debian host without what a screen draws with: {lacking}");
        host.assert_agents_account_lingers();
        host.assert_nothing_is_left_to_do(&carried);
        host.project("scratch");
        let (started, out) = host.oa("agent add scratch shell --cli command --cwd /home/olo-agent-armada --start");
        assert!(started, "no agent could be started on the host just set up:\n{out}");
        let (_, shell) = host.sh("getent passwd olo-agent-armada | cut -d: -f7");
        assert_eq!(shell.trim(), BRUSH, "the dedicated account does not sign in to brush");
        let (runs, out) = host.sh(&format!("runuser -u olo-agent-armada -- {BRUSH} -c 'echo it-runs'"));
        assert!(runs && out.contains("it-runs"), "brush does not run as the account: {out}");
        // Set up again, nothing is done over: the daemon is the one that was running.
        let pid = host.daemon_pid();
        host.set_up_with(&carried).unwrap_or_else(|f| panic!("setting the Debian host up a second time failed:\n{}", said(&f)));
        assert_eq!(host.daemon_pid(), pid, "setting up a host that is set up restarted its daemon");
    }

    /// Hosts set up before the app carried a static daemon ran a native build. Updating
    /// one of those hosts must keep the same shell process and its terminal contents.
    #[test]
    #[ignore = "live: a host set up over SSH in Podman or the VM named by OLO_ARMADA_TEST_VM"]
    fn a_host_with_another_build_of_the_daemon_is_updated_and_keeps_its_agents() {
        let native = native_daemon();
        let host = TestHost::start("update");
        let carried = carried_daemon_file_in(&host.dir.join("daemon"), "x86_64").expect("the app carries a daemon for x86_64 hosts");
        // Keep the account's Bash on both passes. The fresh host tests cover the
        // downloads of brush and the Agent Screens packages.
        let downloads = &["install-shell", "install-screen-libraries"];
        let first = host.set_up_leaving(&native, downloads).unwrap_or_else(|f| panic!("setting the host up failed:\n{}", said(&f)));
        let old_build = host.daemon_status().and_then(|s| s["build_sha256"].as_str().map(str::to_owned)).expect("the daemon says its build");
        assert_eq!(old_build, file_sha256_hex(&native).unwrap(), "the host did not start the native daemon");
        let (_, shell) = host.sh("getent passwd olo-agent-armada | cut -d: -f7");
        assert_eq!(shell.trim(), "/bin/bash", "expected the account's original shell");
        host.project("scratch");
        let (started, out) = host.oa("agent add scratch shell --cli command --cwd /home/olo-agent-armada --start");
        assert!(started, "{out}");
        let shell_pid = |host: &TestHost| -> Option<u64> {
            let (ok, out) = host.oa("list --tree scratch --json");
            let reply: serde_json::Value = serde_json::from_str(&out).ok().filter(|_| ok)?;
            reply["data"]["data"].as_array()?.iter().find(|a| a["handle"] == "shell" && a["has_pty"] == true)?["pid"].as_u64()
        };
        let before = shell_pid(&host).expect("the shell runs under the older daemon");
        // Only the shell's answer contains the sum. The terminal echoes the expression too.
        let read = "read scratch shell --lines 60";
        host.check_shell_reply(&first, "before-$((40+2))", "before-42", read, HANG_GUARD);

        let updated = host.set_up_leaving(&carried, downloads).unwrap_or_else(|f| panic!("updating the host failed:\n{}", said(&f)));
        let new_build = host.daemon_status().and_then(|s| s["build_sha256"].as_str().map(str::to_owned)).expect("the daemon says its build");
        assert_ne!(new_build, old_build, "the host is still running the same daemon build");
        assert_eq!(new_build, file_sha256_hex(&carried).unwrap(), "the running daemon is not the build the app carries (it was {old_build})");
        assert_eq!(shell_pid(&host), Some(before), "the shell did not survive the daemon's update");
        let (alive, out) = host.sh(&format!("kill -0 {before}"));
        assert!(alive, "the shell's process is gone: {out}");
        // Its terminal is as it was, and goes on: what was on its screen is there under the
        // new build, and what is typed now is run and read.
        let (_, screen) = host.oa(read);
        assert!(screen.contains("before-42"), "the shell's screen was not kept across the update:\n{screen}");
        host.check_shell_reply(&updated, "after-$((40+3))", "after-43", read, HANG_GUARD);
    }

    /// An SSH agent of a person's desktop that isn't Olo's (`ssh-agent`), holding one key
    /// made for the test; and what the host asked of it, each ask by its kind (11: the
    /// keys, 13: a signature).
    struct DesktopAgent {
        socket: PathBuf,
        public: String,
        asked: Arc<std::sync::Mutex<Vec<u8>>>,
        agent: std::process::Child,
    }

    impl DesktopAgent {
        fn start(dir: &Path, who: &str) -> Self {
            let key = dir.join(format!("{who}-key"));
            let made = Command::new("ssh-keygen").args(["-q", "-t", "ed25519", "-N", "", "-C", &format!("{who}@desk"), "-f"]).arg(&key).status().unwrap();
            assert!(made.success(), "ssh-keygen made no key");
            let socket = dir.join(format!("{who}.agent"));
            let agent = Command::new("ssh-agent").arg("-D").arg("-a").arg(&socket).stdout(Stdio::null()).stderr(Stdio::null()).spawn().expect("ssh-agent is needed for the live host tests");
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !socket.exists() {
                assert!(std::time::Instant::now() < deadline, "ssh-agent made no socket in 5 s");
                std::thread::sleep(Duration::from_millis(50));
            }
            let added = Command::new("ssh-add").arg("-q").arg(&key).env("SSH_AUTH_SOCK", &socket).status().unwrap();
            assert!(added.success(), "ssh-add gave the agent no key");
            let public = std::fs::read_to_string(key.with_extension("pub")).unwrap().trim().to_owned();
            Self { socket, public, asked: Arc::default(), agent }
        }

        /// What answers the host's asks for this person's keys: their desktop's agent, as
        /// the app asks it where the desktop isn't Olo's.
        fn answerer(&self) -> crate::keys_channel::Answerer {
            let (socket, asked) = (self.socket.clone(), self.asked.clone());
            Arc::new(move |_terminal: &str, msg: &[u8]| {
                asked.lock().unwrap().push(msg.first().copied().unwrap_or_default());
                crate::keys_channel::agent_at(&socket, msg)
            })
        }

        fn asked(&self) -> Vec<u8> {
            self.asked.lock().unwrap().clone()
        }

        fn signed(&self) -> usize {
            self.asked().iter().filter(|&&kind| kind == 13).count()
        }
    }

    impl Drop for DesktopAgent {
        fn drop(&mut self) {
            let _ = self.agent.kill();
            let _ = self.agent.wait();
        }
    }

    /// The host's own sshd lets each of `keys` (a public key, and the name it says it was
    /// signed with) into an account `git`, which serves a repository: where ssh and git in
    /// a terminal there sign in to. (With tmux and vi, which a terminal is used with.)
    fn serve_git(host: &TestHost, keys: &[(&str, &str)]) {
        let (ok, out) = host.sh("if command -v dnf >/dev/null 2>&1; then dnf -y -q install git-core tmux vim-minimal >/dev/null; \
             else export DEBIAN_FRONTEND=noninteractive; apt-get -q update >/dev/null && apt-get -y -q install git tmux vim-tiny >/dev/null; fi \
             && { id git >/dev/null 2>&1 || useradd -m -s /bin/sh git; } \
             && install -d -o git -g git -m 0700 /home/git/.ssh \
             && { [ -d /home/git/repo.git ] || runuser -u git -- git init -q --bare /home/git/repo.git; }");
        assert!(ok, "the host's git account wasn't made:\n{out}");
        let lines: String = keys.iter().map(|(public, name)| format!("command=\"echo signed-by-{name} >&2; exec git-shell -c \\\"$SSH_ORIGINAL_COMMAND\\\"\" {public}\n")).collect();
        let (ok, out) = host.sh_in(
            "cat >> /home/git/.ssh/authorized_keys && chown git:git /home/git/.ssh/authorized_keys && chmod 0600 /home/git/.ssh/authorized_keys && { restorecon -R /home/git/.ssh 2>/dev/null || true; }",
            Some(lines.as_bytes()),
        );
        assert!(ok, "the host's git account took no keys:\n{out}");
    }

    /// Two people at one terminal on a host (every terminal there is the same account):
    /// ssh and git in it sign with the keys of whoever typed there last, asked of that
    /// person's desktop as they are used and of nobody else's; someone whose app gives the
    /// host no keys gets none, not another's, and nor does a person once their app's
    /// keys are gone (Ben, 2026-12-06: the keys are each person's, and with none of
    /// theirs the request fails). One app reaches the host by QUIC (on a VM, where it
    /// can) and the others by SSH. And the terminal is one to work in: tmux and vi run
    /// there.
    #[test]
    #[ignore = "live: a host set up over SSH (a container, or a VM with OLO_ARMADA_TEST_VM)"]
    fn ssh_and_git_in_a_terminal_sign_with_the_keys_of_whoever_typed_there_last() {
        use crate::keys_channel::KeysChannel;
        use crate::transport::ArmadaConn;
        use olo_armada_proto::{Request, ResponseData};
        let host = TestHost::start("keys");
        let done = host.set_up().unwrap_or_else(|f| panic!("setting the host up failed:\n{}", said(&f)));
        let (alice, bob) = (DesktopAgent::start(&host.dir, "alice"), DesktopAgent::start(&host.dir, "bob"));
        serve_git(&host, &[(&alice.public, "alice"), (&bob.public, "bob")]);

        let entry = HostEntry { ssh_keys: true, ..done.host_entry.clone() };
        let user = host.request().user;
        let connect = || ArmadaConn::connect(&entry, &user).unwrap_or_else(|e| panic!("no connection to the host: {e}")).0;
        let alice_app = Arc::new(connect());
        let place = format!("127.0.0.1:{}", host.port);
        if host.vm_launch.is_some() {
            assert_eq!(alice_app.transport_label(), "CNSA 2.0 QUIC", "the app didn't reach the VM by QUIC: {:?}", crate::transport::why_quic_failed(&place));
        }
        // (The others by SSH: QUIC isn't tried again a while after it didn't pass.)
        crate::transport::quic_barred(&place, "the test's");
        let (bob_app, carol_app) = (Arc::new(connect()), connect());
        assert_eq!(bob_app.transport_label(), "SSH Tunnel");
        // (And a line to the daemon over SSH, as each refresh makes one, lets its channel
        // go when it is done with: sshd gives a connection ten sessions, and their bridges
        // left waiting on the host, every command after the tenth refresh was refused,
        // "Failed to open channel".)
        let dave_app = std::sync::Arc::new(connect());
        for n in 1..=12 {
            let listed = dave_app.ordered().call_reply(Request::TreeList, Duration::from_secs(30));
            assert!(matches!(&listed, Ok(reply) if reply.ok), "refresh {n} over SSH wasn't answered: {listed:?}");
        }
        let alice_keys = KeysChannel::open(alice_app.clone(), "alice-desk", alice.answerer(), |_| ()).unwrap_or_else(|e| panic!("no keys channel for Alice: {e}"));
        let _bob_keys = KeysChannel::open(bob_app.clone(), "bob-desk", bob.answerer(), |_| ()).unwrap_or_else(|e| panic!("no keys channel for Bob: {e}"));

        // A terminal, opened as the app opens one: in a project (its id its name, `project`
        // wherever the test names it: the terminal was read from another once).
        let project = "work";
        let made = alice_app.call(Request::ProjectCreate { name: project.into(), root_cwd: "/home/olo-agent-armada".into(), make_folder: false, accent: None });
        assert!(matches!(made, Ok(ResponseData::Project { .. })), "no project: {made:?}");
        let mut manifest = olo_armada_proto::AgentManifest::minimal(project, "term-1", olo_armada_proto::CliKind::Command, "/home/olo-agent-armada");
        manifest.role = Some(olo_armada_proto::TERMINAL_ROLE.into());
        manifest.tags = vec![olo_armada_proto::TERMINAL_ROLE.into()];
        let opened = alice_app.call(Request::AgentUpsert { manifest, start_now: true });
        assert!(matches!(opened, Ok(ResponseData::Agent(_))), "no terminal: {opened:?}");
        let seq = std::cell::Cell::new(0);
        let type_in = |app: &ArmadaConn, writer: &str, keys: &str| {
            seq.set(seq.get() + 1);
            let typed = app.call(Request::PtyInput {
                tree_id: project.into(),
                handle: "term-1".into(),
                bytes: keys.as_bytes().to_vec(),
                writer: Some(writer.into()),
                seq: seq.get(),
                typed: true,
                pty_id: None,
                keys: Vec::new(),
            });
            assert!(typed.is_ok(), "what was typed wasn't taken: {typed:?}");
        };
        let shows = |text: &str| {
            let deadline = std::time::Instant::now() + Duration::from_secs(40);
            loop {
                let (_, screen) = host.oa(&format!("read {project} term-1 --lines 100 --raw"));
                if screen.contains(text) {
                    return screen;
                }
                assert!(std::time::Instant::now() < deadline, "the terminal didn't show {text:?} in 40 s:\n{screen}");
                std::thread::sleep(Duration::from_millis(300));
            }
        };
        // (What ssh signed in with, and an end the line typed doesn't hold.)
        let who_signs = |n: &str| {
            format!("ssh -o BatchMode=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null git@127.0.0.1 2>&1 | grep -o 'signed-by-[a-z]*' | sed 's/^/{n}:/'; echo {n}:end$((6*7))\r")
        };

        type_in(&alice_app, "alice-desk", &who_signs("one"));
        let screen = shows("one:end42");
        assert!(screen.contains("one:signed-by-alice"), "ssh in the terminal didn't sign with Alice's key, she typing there:\n{screen}");
        assert_eq!(alice.signed(), 1, "Alice's desktop wasn't asked to sign once: {:?}", alice.asked());
        let alice_asked = alice.asked();

        type_in(&bob_app, "bob-desk", &who_signs("two"));
        let screen = shows("two:end42");
        assert!(screen.contains("two:signed-by-bob") && !screen.contains("two:signed-by-alice"), "ssh in the terminal didn't sign with Bob's key once he typed there:\n{screen}");
        type_in(
            &bob_app,
            "bob-desk",
            "GIT_SSH_COMMAND='ssh -o BatchMode=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null' git ls-remote git@127.0.0.1:repo.git >/dev/null 2>&1; echo three:git-$?-end$((6*7))\r",
        );
        // (An end the line typed doesn't hold: waiting for "three:git-", the line's own echo
        // ended the wait before git had run, on a host slow to answer.)
        let screen = shows("-end42");
        assert!(screen.contains("three:git-0-end42"), "git in the terminal didn't sign in with Bob's key:\n{screen}");
        let bob_signed = bob.signed();
        assert_eq!(bob_signed, 2, "Bob's desktop wasn't asked once for ssh and once for git: {:?}", bob.asked());

        // Carol, whose app gives the host no keys: none for her, and nobody else's.
        type_in(&carol_app, "carol-desk", &who_signs("four"));
        let screen = shows("four:end42");
        assert!(!screen.contains("four:signed-by"), "ssh signed in for someone whose app gives no keys:\n{screen}");
        assert_eq!((alice.asked(), bob.signed()), (alice_asked.clone(), bob_signed), "a desktop was asked for what another typed");

        // Work in it: tmux, and a file written in vi.
        type_in(&alice_app, "alice-desk", "tmux new-session -d -s work 'echo tmux-$((40+2)) > \"$XDG_RUNTIME_DIR/tmux.out\"; sleep 5'; sleep 1; sed 's/^/five:/' \"$XDG_RUNTIME_DIR/tmux.out\"\r");
        shows("five:tmux-42");
        type_in(&alice_app, "alice-desk", "vi \"$XDG_RUNTIME_DIR/vi.txt\"\r");
        std::thread::sleep(Duration::from_secs(2));
        // (Escape on its own, as a person types it: run into what follows, it is the
        // start of a key's sequence to vi.)
        type_in(&alice_app, "alice-desk", "iwritten-in-vi\x1b");
        std::thread::sleep(Duration::from_millis(1500));
        type_in(&alice_app, "alice-desk", ":wq\r");
        std::thread::sleep(Duration::from_millis(500));
        type_in(&alice_app, "alice-desk", "sed 's/^/six:/' \"$XDG_RUNTIME_DIR/vi.txt\"\r");
        shows("six:written-in-vi");

        // Alice's app lets go of her keys (Edit Host's choice turned off): what she types
        // after signs in with nothing.
        drop(alice_keys);
        std::thread::sleep(Duration::from_secs(1));
        let asked_before = alice.asked();
        type_in(&alice_app, "alice-desk", &who_signs("seven"));
        let screen = shows("seven:end42");
        assert!(!screen.contains("seven:signed-by"), "ssh signed in with keys the app had let go of:\n{screen}");
        assert_eq!(alice.asked(), asked_before, "a desktop that let go of its keys was asked for them");
    }

    /// A stand-in for a program agents run: a shell, whatever it is asked.
    fn stand_in_harnesses(host: &TestHost) {
        let (ok, out) = host.sh_in("cat > /usr/local/bin/codex && chmod 0755 /usr/local/bin/codex", Some(CODEX_STAND_IN.as_bytes()));
        assert!(ok, "{out}");
    }

    /// Show the paste in Codex's field before waiting for Return. The
    /// message carries the output name and the probe arguments. Bash
    /// must not execute the sender or the reply instructions. Its
    /// history split these lines and lost the ID of the completed turn,
    /// so the next message stayed in Armada's inbox.
    const CODEX_STAND_IN: &str = r#"#!/bin/bash
stty -echo -icanon
while true; do
    printf "\033[?2004h\033[J────────────────────────\n\n\n\n\n────────────────────────\n  ← for agents · ? for shortcuts\033[5A\r› "
    IFS= read -rd '~' start || break
    IFS= read -rd $'\033' entry || break
    IFS= read -rd '~' end || break
    [[ $start == $'\033[200' && $end == '[201' ]] || break
    printf '%s' "$entry"
    IFS= read -r submit || break
    header=${entry%%$'\n'*}
    read -ra fields <<< "${entry#*$'\n'}"
    out=${fields[0]}
    [[ $header == "[Message from "*"; id "*"]" && $out =~ ^probes/[0-9]+\.out$ ]] || continue
    sh probes/probe.sh "${fields[@]:1}" > "$out.part" 2>&1
    mv "$out.part" "$out"
    header=${header%]}
    printf "\n› %s;\n  id %s]\n  Worked for <1s\n" "${header%; id *}" "${header##*; id }"
done
"#;

    /// What the vault and identity test runs in an agent's run, a line each: NAME:what.
    /// (Nothing in it writes to the account's own folders: with no sandbox, what an agent
    /// writes there is the host's.)
    const PROBE: &str = r#"#!/bin/sh
state="$HOME/.local/state/olo-armada"
case "$1" in
ssh)
  out=$(ssh -o BatchMode=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o ConnectTimeout=10 git@127.0.0.1 2>&1 | grep -o 'signed-by-[a-z]*' | head -n 1)
  echo "ssh:${out:-refused}" ;;
vault)
  oa vault get "$2" "$3" --field private_key >/dev/null 2>&1 && echo "private:given" || echo "private:refused"
  item=$(oa vault get "$2" "$3" 2>&1)
  case "$item" in *"PRIVATE KEY"*) echo "item:has-private" ;; *private_key_public*) echo "item:public-only" ;; *) echo "item:refused" ;; esac ;;
adopt)
  oa tree adopt "$2" "$3" >/dev/null 2>&1 && echo "adopt:done" || echo "adopt:refused" ;;
send)
  oa send "$2" "$3" "touch $HOME/probes/sent-into" >/dev/null 2>&1 && echo "send:delivered" || echo "send:refused" ;;
checks)
  # (The daemon's checks against mistakes, not walls: the people's socket refuses an agent's
  # process, by whose it is, and an agent is who its socket says, whatever it claims.)
  if [ -S "$state/armadad.sock" ]; then echo "main-socket:seen"; else echo "main-socket:hidden"; fi
  OLO_ARMADA_SOCK="$state/armadad.sock" oa whoami >/dev/null 2>&1 && echo "main-socket-asked:answered" || echo "main-socket-asked:refused"
  echo "claimed:$(OLO_ARMADA_AGENT=helper OLO_ARMADA_SESSION=forged oa whoami --json 2>&1 | tr -d ' \n' | grep -o '"handle":"[^"]*"' | head -n 1)"
  setsid sh -c 'oa whoami --json > "$XDG_RUNTIME_DIR/detached.out" 2>&1' </dev/null >/dev/null 2>&1 &
  sleep 2
  echo "detached:$(tr -d ' \n' < "$XDG_RUNTIME_DIR/detached.out" | grep -o '"handle":"[^"]*"' | head -n 1)" ;;
esac
"#;

    /// The Vault on a host where nobody is connected: every agent of the project signs with
    /// its SSH keys, a child as much as the lead, and a person's terminal too (its typist's
    /// keys first); none once the key is removed; and a key is used, never given (Ben,
    /// 2026-12-08: "the vault is just what is shared with agents (any agent)"). And the
    /// daemon's checks, which are against mistakes, not walls (there is no sandbox: an agent
    /// reads the daemon's state and socket as the account does): the people's socket refuses
    /// an agent's process, a child can't take its tree over nor the lead type in a person's
    /// terminal, and an agent is who its socket says, whatever it claims, from a process it
    /// put in a session of its own too.
    #[test]
    #[ignore = "live: a host set up over SSH (a container, or a VM with OLO_ARMADA_TEST_VM)"]
    fn every_agent_of_the_project_signs_with_its_vault_keys_and_asks_only_as_itself() {
        use olo_armada_proto::{Request, ResponseData, VaultFieldPayload};
        let host = TestHost::start("vault");
        let done = host.set_up().unwrap_or_else(|f| panic!("setting the host up failed:\n{}", said(&f)));
        stand_in_harnesses(&host);
        let deploy = host.dir.join("deploy-key");
        let made = Command::new("ssh-keygen").args(["-q", "-t", "ed25519", "-N", "", "-C", "deploy", "-f"]).arg(&deploy).status().unwrap();
        assert!(made.success());
        let deploy_public = std::fs::read_to_string(deploy.with_extension("pub")).unwrap();
        serve_git(&host, &[(deploy_public.trim(), "deploy")]);
        let (ok, out) = host.sh_in(
            "install -d -o olo-agent-armada -g olo-agent-armada /home/olo-agent-armada/probes && cat > /home/olo-agent-armada/probes/probe.sh && chown olo-agent-armada: /home/olo-agent-armada/probes/probe.sh",
            Some(PROBE.as_bytes()),
        );
        assert!(ok, "{out}");
        // (term-1 a person's terminal, opened as the app opens one: with the terminal's role.
        // A command `oa` adds without it is an agent of the tree's, a worker. The lead and its
        // child both Codex's stand-in: [`CODEX_STAND_IN`].)
        for add in [
            "project create work --folder /home/olo-agent-armada",
            "agent add work lead --cli codex --cwd /home/olo-agent-armada --start",
            "agent add work helper --cli codex --cwd /home/olo-agent-armada --parent lead --start",
            "agent add work term-1 --cli command --cwd /home/olo-agent-armada --role terminal --tag terminal --start",
        ] {
            let (ok, out) = host.oa(add);
            assert!(ok, "`oa {add}` failed:\n{out}");
        }

        // The key, put in the project's Vault from the app; then nobody is connected.
        let connect = || crate::transport::ArmadaConn::connect(&done.host_entry, &host.request().user).unwrap_or_else(|e| panic!("no connection to the host: {e}")).0;
        let item = {
            let app = connect();
            let private = std::fs::read_to_string(&deploy).unwrap();
            let imported = app.call(Request::VaultImport {
                share: Default::default(),
                tree_id: "work".into(),
                title: "Deploy key".into(),
                category: "SSH_KEY".into(),
                url: None,
                username: None,
                source_op_ref: None,
                fields: vec![VaultFieldPayload { key: "private_key".into(), label: "private key".into(), value: private, secret: true, section: None, kind: None }],
            });
            match imported {
                Ok(ResponseData::VaultItem(summary)) => summary.item_id.clone(),
                other => panic!("the key wasn't put in the vault: {other:?}"),
            }
        };
        let n = std::cell::Cell::new(0);
        // (Into an agent as a person's message; into a person's terminal as typing, which
        // is all that reaches one: no message is typed into a shell. Typed from a desk with
        // no keys channel, connected for that alone: its keys are none.)
        let run_in = |handle: &str, args: &str| -> String {
            n.set(n.get() + 1);
            let out = format!("probes/{}.out", n.get());
            if handle == "term-1" {
                let line = format!("sh probes/probe.sh {args} > {out}.part 2>&1; mv {out}.part {out}");
                let typed = connect().call(Request::PtyInput {
                    tree_id: "work".into(),
                    handle: handle.into(),
                    bytes: format!("{line}\r").into_bytes(),
                    writer: Some("sam-desk".into()),
                    seq: n.get() as u64,
                    typed: true,
                    pty_id: None,
                    keys: Vec::new(),
                });
                assert!(typed.is_ok(), "nothing could be typed in {handle}: {typed:?}");
            } else {
                let (sent, said) = host.oa(&format!("send work {handle} '{out} {args}'"));
                assert!(sent, "nothing could be typed in {handle}: {said}");
            }
            let deadline = std::time::Instant::now() + Duration::from_secs(60);
            loop {
                let (there, text) = host.sh(&format!("cat /home/olo-agent-armada/{out}"));
                if there {
                    return text;
                }
                assert!(std::time::Instant::now() < deadline, "{handle} didn't run `{args}` in 60 s:\n{}", host.oa(&format!("read work {handle} --lines 40 --raw")).1);
                std::thread::sleep(Duration::from_millis(300));
            }
        };

        assert_eq!(run_in("lead", "ssh").trim(), "ssh:signed-by-deploy", "the lead didn't sign with its project's key");
        assert_eq!(run_in("helper", "ssh").trim(), "ssh:signed-by-deploy", "a child, not the lead, didn't sign with its project's key");
        assert_eq!(run_in("term-1", "ssh").trim(), "ssh:signed-by-deploy", "a person's terminal didn't sign with its project's key");
        for handle in ["lead", "helper"] {
            assert_eq!(run_in(handle, &format!("vault work {item}")), "private:refused\nitem:public-only\n", "{handle} was given the private key");
        }
        // Removed by a person: no agent signs with it, at once.
        let (ok, out) = host.oa(&format!("vault rm work {item}"));
        assert!(ok, "{out}");
        assert_eq!(run_in("helper", "ssh").trim(), "ssh:refused", "a child signed with a key removed from the Vault");
        assert_eq!(run_in("lead", "ssh").trim(), "ssh:refused", "the lead signed with a key removed from the Vault");

        // The daemon's checks. (The people's socket is there for the agent to see: it is the
        // daemon's answer, by whose the asking process is, that keeps it out.)
        let checks = run_in("lead", "checks");
        let said = |name: &str| checks.lines().find_map(|l| l.strip_prefix(&format!("{name}:"))).unwrap_or("(not said)").to_owned();
        for (name, expected) in [
            ("main-socket", "seen"),
            ("main-socket-asked", "refused"),
            ("claimed", "\"handle\":\"lead\""),
            ("detached", "\"handle\":\"lead\""),
        ] {
            assert_eq!(said(name), expected, "{name}: the daemon took an agent for someone else:\n{checks}");
        }
        assert_eq!(run_in("helper", "adopt work helper").trim(), "adopt:refused", "a child took its tree over");
        assert_eq!(run_in("lead", "send work term-1").trim(), "send:refused", "the lead typed in a person's terminal");
        let (typed, _) = host.sh("test -e /home/olo-agent-armada/probes/sent-into");
        assert!(!typed, "what the lead sent was typed in a person's terminal");

        // An agent's screen, reached as the app reaches it (the shared pane's source over the
        // app's opener, on a connection of the app's): through the daemon's relay into the
        // agent's run, where its helper runs with the agent's own screens' folder. (A stand-in
        // for Olo's helper, which says whether it was given that folder, and refuses a rename
        // on its errors, as the helper refuses a command.)
        // The pane refused an agent's screen's name (`NAME@RUN`) without asking, and the
        // relay lost how a command ended: a refused one read as done.
        let helper = format!(
            "cd \"$HOME\" && f={file} && mkdir -p \"$(dirname \"$f\")\" && printf '%s\\n' '#!/bin/sh' 'case \"$OLO_SCREENS_STATE\" in */xdg-state/olo/screens) s=own;; *) s=none;; esac' 'echo \"helper:$*:state-$s\"' 'if [ \"$2\" = rename ]; then echo \"refused:$*:state-$s\" >&2; exit 3; fi' 'if [ \"$2\" = follow ]; then echo \"{{\\\"t\\\":\\\"snapshot\\\",\\\"proto\\\":1,\\\"status\\\":{{}},\\\"screens\\\":[{{\\\"name\\\":\\\"shot\\\",\\\"title\\\":\\\"state-$s\\\",\\\"state\\\":\\\"running\\\",\\\"width\\\":1280,\\\"height\\\":800,\\\"scale\\\":1.0,\\\"last_used\\\":1700000000123,\\\"actions\\\":7}}]}}\"; cat >/dev/null; fi' > \"$f\" && chmod 0755 \"$f\"",
            file = crate::screens_host::helper_file()
        );
        let (ok, out) = host.sh_in("runuser -u olo-agent-armada -- sh -s", Some(helper.as_bytes()));
        assert!(ok, "the stand-in helper wasn't put on the host: {out}");
        // (Read as the account, as the child's session is above: a container's root may not
        // read another's environment.)
        let find = "for p in /proc/[0-9]*; do e=$(tr '\\0' '\\n' < $p/environ); case \"$e\" in *OLO_ARMADA_AGENT=lead*) printf '%s\\n' \"$e\" | sed -n 's|^XDG_RUNTIME_DIR=.*/||p'; break;; esac; done 2>/dev/null\n";
        let (_, run) = host.sh_in("runuser -u olo-agent-armada -- sh", Some(find.as_bytes()));
        assert!(!run.trim().is_empty(), "the lead's run wasn't found in its environment");
        let screen = format!("shot@{}", run.trim());
        let (app, _) = crate::transport::ArmadaConn::connect(&done.host_entry, &host.request().user).unwrap_or_else(|e| panic!("no connection to the host: {e}"));
        let opener: Arc<dyn olo_screen_pane::StreamOpener> = Arc::new(crate::screens_host::ArmadaScreens::new(app.shell()));
        let no = || Arc::new(std::sync::atomic::AtomicBool::new(false));
        let live = opener.open_live(&screen, no()).unwrap_or_else(|e| panic!("the agent's screen wasn't opened: {e}"));
        let (said_tx, said_rx) = std::sync::mpsc::channel();
        let mut reader = live.reader;
        std::thread::spawn(move || {
            let mut said = String::new();
            let _ = std::io::Read::read_to_string(&mut reader, &mut said);
            let _ = said_tx.send(said);
        });
        let said = said_rx.recv_timeout(Duration::from_secs(30)).expect("the agent's screen's stream didn't end with its helper");
        assert!(said.contains("helper:screen stream shot:state-own"), "the agent's screen wasn't reached in its run through the relay:\n{said}");
        let info = olo_screen_pane::ScreenInfo {
            id: olo_screen_pane::ScreenId::host("test", "Test Host", screen.clone()),
            title: None,
            state: olo_screen_pane::ScreenState::Running,
            size: None,
            scale: 1.0,
            sound: false,
            started_ms: None,
            last_used_ms: None,
            disconnected_at_ms: None,
            actions: None,
            controlled: false,
            owner: None,
            capabilities: olo_screen_pane::PaneCapabilities::remote_default(),
        };
        let source = olo_screen_pane::StreamScreenSource::new(info, opener);
        let refused = olo_screen_pane::ScreenSource::rename(&source, Some("Checked")).expect_err("a rename the helper refused in the agent's run was taken as done");
        assert!(refused.contains("refused:screen rename shot") && refused.contains("state-own"), "the helper's refusal wasn't said in its words: {refused}");
        // And its screens followed in its run, as the app follows them to know when each
        // was last used (a Stop that doesn't say so is refused as stale): they had no
        // telling, and every Stop of an agent's screen from the app was refused.
        let following = crate::screens_host::Following::default();
        let mut told = None;
        crate::screens_host::follow(&app.shell(), &following, Some(run.trim()), |event| {
            told = Some(event);
            false
        });
        let Some(olo_rex_link::screen_wire::FollowEvent::Snapshot { screens, .. }) = told else { panic!("the agent's screens weren't told of in its run: {told:?}") };
        assert!(
            screens.iter().any(|s| s.name == "shot" && s.last_used == Some(1_700_000_000_123) && s.actions == Some(7) && s.title.as_deref() == Some("state-own")),
            "the agent's screens weren't told of from its run: {screens:?}"
        );
        // And an agent started again has its screens told again, by its new run: the app
        // kept their old run's names, and Start Screen was refused, "that agent isn't
        // running", of one that was. (Each agent keeps a screen in its state, as Olo's
        // `olo-screen` keeps one; a stand-in for it, where Agent Screens put it, lists it.)
        let keep = b"set -e; for d in /home/olo-agent-armada/.local/state/olo-armada/agents/*/; do mkdir -p \"$d/xdg-state/olo/screens/shot\"; done\n\
            b=/home/olo-agent-armada/.local/share/olo/desktop/bin; mkdir -p $b\n\
            printf '%s\\n' '#!/bin/sh' '# OLO_SCREENS_STATE' 'if [ \"$1\" = list ]; then echo \"[{\\\"name\\\":\\\"shot\\\",\\\"state\\\":\\\"stopped\\\"}]\"; fi' > $b/olo-screen; chmod 0755 $b/olo-screen\n";
        let (ok, out) = host.sh_in("runuser -u olo-agent-armada -- sh", Some(keep));
        assert!(ok, "the agents' screens weren't kept: {out}");
        let (pushed_tx, pushed) = std::sync::mpsc::channel();
        // (Held to the end: let go, the stream ends.)
        let _pushes = app.spawn_push_listener(
            move |push| {
                if let olo_armada_proto::wire::ServerPush::ScreensUpdated(screens) = push {
                    let _ = pushed_tx.send(screens.into_iter().map(|s| s.screen_id).collect::<Vec<_>>());
                }
            },
            || {},
        );
        let run_of = |handle: &str| {
            let find = format!(
                "for p in /proc/[0-9]*; do e=$(tr '\\0' '\\n' < $p/environ); case \"$e\" in *OLO_ARMADA_AGENT={handle}*) printf '%s\\n' \"$e\" | sed -n 's|^XDG_RUNTIME_DIR=.*/||p'; break;; esac; done 2>/dev/null\n"
            );
            host.sh_in("runuser -u olo-agent-armada -- sh", Some(find.as_bytes())).1.trim().to_owned()
        };
        // (An agent: a person's terminal that ends is gone, not started again.)
        let before = run_of("helper");
        // (Stopped, and its end told, as the run's folder going tells it, before it is
        // started again: a person starts it later than the telling of its end, which had
        // passed for the telling of its start.)
        let (ok, out) = host.oa("stop work helper");
        assert!(ok, "`oa stop` failed: {out}");
        let gone = format!("shot@{before}");
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            match pushed.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now())) {
                Ok(screens) if !screens.contains(&gone) => break,
                Ok(_) => {}
                Err(_) => panic!("helper's stop wasn't told to the app ({gone} still there)"),
            }
        }
        while pushed.recv_timeout(Duration::from_secs(3)).is_ok() {}
        let (ok, out) = host.oa("start work helper");
        assert!(ok, "`oa start` failed: {out}");
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        let after = loop {
            let now = run_of("helper");
            if !now.is_empty() && now != before {
                break now;
            }
            assert!(std::time::Instant::now() < deadline, "helper didn't start again in a run of its own (it was {before})");
            std::thread::sleep(Duration::from_millis(500));
        };
        let wanted = format!("shot@{after}");
        let mut told = Vec::new();
        while !told.contains(&wanted) {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            match pushed.recv_timeout(left) {
                Ok(screens) => told = screens,
                Err(_) => {
                    let listed = app.call(olo_armada_proto::Request::ScreenList);
                    panic!("helper's screen wasn't told by its new run ({wanted}); last told: {told:?}\nlisted now: {listed:?}")
                }
            }
        }
    }

    /// An agent's sockets outlive the account's login sessions where the account doesn't
    /// linger (a host set up by hand, or its linger turned off since): logind removes the
    /// account's `/run/user/UID` as its last session ends, and the daemon, started while one
    /// was open, had every agent's SSH agent and socket there (a terminal's ssh: "Error
    /// connecting to agent: No such file or directory")
    #[test]
    #[ignore = "live: a Fedora host in a container (podman), or a VM where OLO_ARMADA_TEST_VM names one, set up over SSH"]
    fn agents_sockets_outlive_the_accounts_sessions_where_it_doesnt_linger() {
        let host = TestHost::start("linger");
        host.set_up().unwrap_or_else(|f| panic!("setting the host up failed:\n{}", said(&f)));
        let waited = |test: &str| {
            let deadline = std::time::Instant::now() + Duration::from_secs(30);
            loop {
                if host.sh(test).0 {
                    return true;
                }
                if std::time::Instant::now() > deadline {
                    return false;
                }
                std::thread::sleep(Duration::from_millis(300));
            }
        };
        // (Signed in to through PAM, as a person's SSH session is, so logind makes its folder:
        // from a service of its own, outside every session. Run from this test's SSH session,
        // `runuser -l` stays in that session, the login's: the account was given none, and the
        // folder there came and went with what else had signed in to it.)
        // (Its own sleep known by its PID, written as it starts: found by name, another
        // sleep of the account's could be taken for it.)
        // (`--expand-environment=no`: the service manager turns a command line's `$$` into
        // `$`, and the shell wrote `$` for its PID.)
        let session =
            "rm -f /var/tmp/olo-linger-sleep.pid; systemd-run --quiet --collect --expand-environment=no runuser -l olo-agent-armada -c 'echo $$ > /var/tmp/olo-linger-sleep.pid; exec sleep 600'";
        let login = "/run/user/$(id -u olo-agent-armada)";
        // (Signed in when logind holds the sign-in in a session of the account's, and its
        // folder is made: the folder alone could be one left from when it lingered.)
        let signed_in = format!(
            "p=$(cat /var/tmp/olo-linger-sleep.pid 2>/dev/null) && test -n \"$p\" && test \"$(stat -c %U /proc/$p)\" = olo-agent-armada && grep -q '/session-' /proc/$p/cgroup && test -d {login}/systemd"
        );
        // (Lingering turned off by itself, and seen to be: sent to the background with the
        // sign-in, whether it was went unasked.)
        let (ok, out) = host.sh("loginctl disable-linger olo-agent-armada && test ! -e /var/lib/systemd/linger/olo-agent-armada");
        if !ok && host.vm_launch.is_none() {
            eprintln!("not tried: no logind here ({})", out.trim());
            return;
        }
        assert!(ok, "the account still lingers: {out}");
        let (ok, out) = host.sh(session);
        assert!(ok, "{out}");
        if !waited(&signed_in) {
            // (A VM has logind; only a container may make none.)
            assert!(host.vm_launch.is_none(), "the VM gave the account no login runtime folder as it was signed in to");
            eprintln!("not tried: the account is given no login runtime folder here");
            return;
        }
        let (ok, out) = host.sh("systemctl restart olo-armadad");
        assert!(ok, "{out}");
        assert!(waited("cd /home/olo-agent-armada && runuser -u olo-agent-armada -- /usr/local/bin/oa list"), "the daemon didn't answer once started again");
        host.project("work");
        let (ok, out) = host.oa("agent add work term-1 --cli command --cwd /home/olo-agent-armada --start");
        assert!(ok, "`oa agent add` failed:\n{out}");
        let find = "for p in /proc/[0-9]*; do e=$(tr '\\0' '\\n' < $p/environ); case \"$e\" in *OLO_ARMADA_AGENT=term-1*) printf '%s\\n' \"$e\" | sed -n 's/^SSH_AUTH_SOCK=//p'; break;; esac; done 2>/dev/null\n";
        let mut keys = String::new();
        for _ in 0..60 {
            keys = host.sh_in("runuser -u olo-agent-armada -- sh", Some(find.as_bytes())).1.trim().to_owned();
            if !keys.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        assert!(!keys.is_empty(), "term-1 didn't start with an SSH agent");

        // The account's last session ends; term-1, still running, reaches its SSH agent and
        // the daemon still.
        let (ok, out) = host.sh("loginctl terminate-user olo-agent-armada");
        assert!(ok, "{out}");
        assert!(waited(&format!("! test -e {login}")), "the account's login folder wasn't removed as its last session ended");
        let (sent, said) = host.oa("send work term-1 'ssh-add -l >/dev/null 2>&1; k=$?; oa whoami >/dev/null 2>&1; echo keys=$k daemon=$? > sockets-probe'");
        assert!(sent, "nothing could be typed in term-1: {said}");
        assert!(waited("test -s /home/olo-agent-armada/sockets-probe"), "term-1 didn't answer:\n{}", host.oa("read work term-1 --lines 20 --raw").1);
        let (_, asked) = host.sh("cat /home/olo-agent-armada/sockets-probe");
        assert_eq!(asked.trim(), "keys=1 daemon=0", "term-1's sockets ({keys}) went with the account's login folder (keys=2: no SSH agent; keys=1: one with no keys; daemon≠0: no daemon)");
    }

    /// Whether `test` (a shell line, as root) holds within `secs`.
    fn holds_within(host: &TestHost, test: &str, secs: u64) -> bool {
        let deadline = std::time::Instant::now() + Duration::from_secs(secs);
        while !host.sh(test).0 {
            if std::time::Instant::now() > deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(300));
        }
        true
    }

    /// Find the agent's socket. Processes can exit while the guest
    /// reads /proc, so discard those errors before opening each file.
    fn agent_socket(host: &TestHost, handle: &str) -> String {
        let find = format!(
            r#"for p in /proc/[0-9]*; do
                e=$(tr '\0' '\n' 2>/dev/null < "$p/environ") || continue
                printf '%s\n' "$e" | grep -Fxq 'OLO_ARMADA_AGENT={handle}' || continue
                printf '%s\n' "$e" | grep '^OLO_ARMADA_SOCK=/' && break
            done"#
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            let (ok, out) = host.sh(&find);
            if ok && let Some(path) = out.lines().find_map(|s| s.strip_prefix("OLO_ARMADA_SOCK=")).filter(|s| s.starts_with('/')) {
                return path.to_owned();
            }
            assert!(std::time::Instant::now() < deadline, "no agent socket for {handle} in 30 s: {out}");
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    /// Agent `handle` (a shell, of tree `work`) asks the daemon by its own `oa`: `daemon=0`
    /// where it is answered, and what its `oa` said where it isn't. (`n`: this asking's own.)
    fn asks_daemon(host: &TestHost, handle: &str, n: u32) -> String {
        let file = format!("/home/olo-agent-armada/asked-{handle}-{n}");
        let (sent, said) = host.oa(&format!("send work {handle} 'oa whoami >/dev/null 2>{file}.err; echo daemon=$? > {file}'"));
        assert!(sent, "nothing could be typed in {handle}: {said}");
        assert!(holds_within(host, &format!("test -s {file}"), 30), "{handle} didn't answer:\n{}", host.oa(&format!("read work {handle} --lines 20 --raw")).1);
        host.sh(&format!("cat {file} {file}.err")).1.trim().to_owned()
    }

    /// The released daemon `OLO_ARMADA_RELEASED_DAEMON` names, where it names one.
    fn released_daemon() -> Option<PathBuf> {
        let found = std::env::var_os("OLO_ARMADA_RELEASED_DAEMON").filter(|v| !v.is_empty()).map(PathBuf::from);
        if found.is_none() {
            eprintln!("not tried: OLO_ARMADA_RELEASED_DAEMON names no released daemon");
        }
        found
    }

    /// Nothing of the person is on a command line on the host while the app is connected
    /// (found-1): as another account there, `ps` and every `/proc/*/cmdline`, by QUIC and by
    /// the SSH fallback with each mode of its bridges open (rpc, push, present, keys, files,
    /// folders), show neither the person's handle, email or name, their key's fingerprint,
    /// nor their keys channel's writer, while the bridges are there, told them in their
    /// first lines. Check the installed release the same way if it accepts a
    /// bridge hello. Only an older daemon needs the flags. Its command lines
    /// and the sidebar's warning must agree on both transports.
    /// Where OLO_ARMADA_TEST_LOGIN_SHELL names a
    /// shell (fish, tcsh), the account the app signs in as signs in to it, in a machine alone:
    /// every line is carried to it by `/bin/sh` (ARMADA-HOST-9 S-3), the hello and an older
    /// daemon's refusal with it.
    #[test]
    #[ignore = "live: a host set up over SSH (a VM where OLO_ARMADA_TEST_VM names one), then one from the daemon OLO_ARMADA_RELEASED_DAEMON names"]
    fn nothing_of_the_person_is_on_a_hosts_command_lines_while_connected() {
        use crate::transport::ArmadaConn;
        use olo_armada_proto::Request;
        let Some(released) = released_daemon() else { return };
        let person = LocalUserConfig { handle: "zoe-quill".into(), email: "zoe.quill@example.org".into(), display_name: "Zoe Quill".into() };
        // (What another account of the host reads of every process's command line.)
        let seen_by_another = |host: &TestHost| {
            let (ok, out) = host.sh(
                "id onlooker >/dev/null 2>&1 || useradd -m onlooker; runuser -u onlooker -- sh -c 'ps -eww -o args; for p in /proc/[0-9]*; do tr \"\\0\" \" \" < $p/cmdline 2>/dev/null; echo; done'",
            );
            assert!(ok, "another account couldn't read the host's processes: {out}");
            out
        };
        let until_seen = |host: &TestHost, all: &[&str]| {
            let deadline = std::time::Instant::now() + Duration::from_secs(30);
            loop {
                let seen = seen_by_another(host);
                if all.iter().all(|w| seen.contains(w)) || std::time::Instant::now() > deadline {
                    return seen;
                }
                std::thread::sleep(Duration::from_millis(500));
            }
        };
        let login_shell = std::env::var("OLO_ARMADA_TEST_LOGIN_SHELL").ok().filter(|s| !s.is_empty());
        let signs_in_to_it = |host: &TestHost| {
            let Some(shell) = &login_shell else { return };
            assert!(host.vm_launch.is_some(), "OLO_ARMADA_TEST_LOGIN_SHELL changes an account's shell: in a machine alone");
            let (ok, out) = host.sh(&format!(
                "{{ command -v {shell} || dnf -y -q install {shell} || {{ apt-get -q update && apt-get -y -q install {shell}; }}; }} >/dev/null 2>&1; usermod -s \"$(command -v {shell})\" {DEFAULT_HOST_USER} && getent passwd {DEFAULT_HOST_USER} | cut -d: -f7"
            ));
            let signs_in = out.lines().map(str::trim).find(|l| l.ends_with(&format!("/{shell}")));
            assert!(ok && signs_in.is_some(), "{DEFAULT_HOST_USER} doesn't sign in to {shell}: {out}");
            eprintln!("{DEFAULT_HOST_USER} signs in to {}", signs_in.unwrap_or_default());
        };
        let connect = |host: &TestHost, entry: &HostEntry, by_ssh: bool| {
            let place = format!("127.0.0.1:{}", host.port);
            if by_ssh {
                crate::transport::quic_barred(&place, "the test's");
            }
            let conn = Arc::new(ArmadaConn::connect(entry, &person).unwrap_or_else(|e| panic!("no connection to the host: {e}")).0);
            let road = if by_ssh { "SSH Tunnel" } else { "CNSA 2.0 QUIC" };
            if by_ssh || host.vm_launch.is_some() {
                assert_eq!(conn.transport_label(), road, "the app didn't reach the host {road}: {:?}", crate::transport::why_quic_failed(&place));
            }
            conn
        };

        let private_bridges = |host: &TestHost, done: &SetupSuccess| {
            // (The key the app signs in with, as its host entry names it: what the bridges are
            // told is its fingerprint.)
            let crate::config::SshAuth::KeyFile { path: key } = &done.host_entry.ssh_auth else { panic!("the host entry signs in with no key file: {:?}", done.host_entry.ssh_auth) };
            let fingerprint = russh::keys::load_secret_key(key, None).expect("the host entry's key").public_key().fingerprint(russh::keys::HashAlg::Sha256).to_string();
            let theirs = ["zoe-quill", "zoe.quill", "Zoe Quill", "Quill", fingerprint.as_str(), "zq-writer"];
            let by_quic = connect(host, &done.host_entry, false);
            let _quic_keys = by_quic.open_keys("zq-writer-quic").expect("a keys channel by QUIC");
            let by_ssh = connect(host, &done.host_entry, true);
            assert!(!by_quic.person_on_command_line() && !by_ssh.person_on_command_line(), "the app used identity flags with a daemon that accepts a bridge hello");
            let made = by_ssh.call(Request::ProjectCreate { name: "work".into(), root_cwd: "/home/olo-agent-armada".into(), make_folder: false, accent: None });
            assert!(made.is_ok(), "no project: {made:?}");
            let term = olo_armada_proto::AgentManifest::minimal("work", "term-1", olo_armada_proto::CliKind::Command, "/home/olo-agent-armada");
            let added = by_ssh.call(Request::AgentUpsert { manifest: term, start_now: false });
            assert!(added.is_ok(), "no agent: {added:?}");
            // (Each mode's bridge, held open as the app holds it.)
            let mut line = by_ssh.ordered();
            assert!(matches!(line.call_reply(Request::TreeList, Duration::from_secs(30)), Ok(reply) if reply.ok), "no answer on the line over SSH");
            let _push = by_ssh.spawn_push_listener(|_| {}, || {});
            let _present = by_ssh.spawn_presence(None, |_| {}, || {});
            let _keys = by_ssh.open_keys("zq-writer-ssh").expect("a keys channel over SSH");
            let _folders = by_ssh.open_folders().expect("a folders stream over SSH");
            let put = olo_armada_proto::files::FileAsk::Put { tree_id: "work".into(), handle: "term-1".into(), agent_id: None, name: "f.txt".into(), size: 1 << 20, confirms: false };
            let _file = by_ssh.open_files(put).expect("a file's stream over SSH");
            let bridges = ["bridge quic", "bridge rpc", "bridge push", "bridge present", "bridge keys", "bridge files", "bridge folders"];
            let seen = until_seen(host, &bridges);
            for bridge in bridges {
                assert!(seen.contains(bridge), "no `{bridge}` while connected: the proof saw nothing of it:\n{seen}");
            }
            for word in theirs {
                assert!(!seen.contains(word), "another account of the host reads “{word}” on a command line:\n{seen}");
            }
            eprintln!("as another account, every bridge seen, nothing of the person ({} lines read)", seen.lines().count());
        };
        let host = TestHost::start("argv");
        let done = host.set_up().unwrap_or_else(|f| panic!("setting the host up failed:\n{}", said(&f)));
        signs_in_to_it(&host);
        private_bridges(&host, &done);
        drop(host);

        let old = TestHost::start("argv-release");
        let (done, _) = old.set_up_as_released(&released).unwrap_or_else(|f| panic!("setting the host up as the release did failed:\n{}", said(&f)));
        signs_in_to_it(&old);
        // Test the installed program independently of the app's fallback.
        // A working RPC proves the release accepts a first-line hello.
        let hello = olo_armada_proto::bridge::BridgeHello { handle: person.handle.clone(), email: person.email.clone(), name: person.display_name.clone(), ..Default::default() }.line();
        let ask = serde_json::json!({ "id": 11, "caller": {}, "request": Request::TreeList });
        let (modern, result) = old.sh_in("cd /home/olo-agent-armada && runuser -u olo-agent-armada -- /usr/local/bin/olo-armadad bridge rpc", Some(format!("{hello}{ask}\n").as_bytes()));
        if modern {
            let reply: serde_json::Value = serde_json::from_str(&result).expect("the release's bridge RPC reply");
            assert!(reply["id"] == 11 && reply["ok"] == true, "bridge did not list projects: {reply}");
            private_bridges(&old, &done);
            return;
        }
        assert!(result.contains("unknown command `bridge`"), "the release failed to answer the bridge probe: {result}");
        // Set Up already connected to this VM through its one forwarded
        // UDP port. Before v2026.12.07 the bridge ignored SSH closing.
        // Give that specific process its bounded QUIC idle timeout.
        if old.vm_launch.is_some() && done.transport_label == "CNSA 2.0 QUIC" {
            let started = std::time::Instant::now();
            let (ended, said) = old.sh(&format!(
                r#"for cmd in /proc/[0-9]*/cmdline; do
    grep -Fxzq quic-bridge "$cmd" 2>/dev/null || continue
    grep -Fxzq '{}' "$cmd" 2>/dev/null || continue
    proc=${{cmd%/cmdline}}
    pid=${{proc##*/}}
    echo "Waiting for Set Up's QUIC bridge (PID $pid)"
    timeout 75 tail --pid="$pid" -f /dev/null || exit 1
done"#,
                sh_escape(&old.request().user.email)
            ));
            assert!(ended, "Set Up's QUIC bridge did not release its port: {said}");
            if !said.is_empty() {
                eprintln!("{} ended after {:?}", said.trim(), started.elapsed());
            }
        }
        let by_quic = connect(&old, &done.host_entry, false);
        let by_ssh = connect(&old, &done.host_entry, true);
        assert!(by_quic.person_on_command_line() && by_ssh.person_on_command_line(), "the app didn't say the person is on the older daemon's command lines");
        // (Its pictures, where OLO_ARMADA_TEST_PICTURES names a folder: a home for the app,
        // knowing this host and its key, written there with `ready`; the host held up until
        // `done` is put beside it, or 20 minutes, while the real app is pictured connected.)
        if let Some(pictures) = std::env::var_os("OLO_ARMADA_TEST_PICTURES").map(PathBuf::from) {
            let home = pictures.join("app-home");
            let config = home.join(".config/olo-agent-armada");
            std::fs::create_dir_all(&config).unwrap();
            std::fs::create_dir_all(home.join(".ssh")).unwrap();
            let user = LocalUserConfig { handle: "dana".into(), email: "dana@example.invalid".into(), display_name: "Dana".into() };
            let app = crate::config::ClientConfig { user, hosts: vec![done.host_entry.clone()], active_host_id: Some(done.host_entry.id.clone()), ..Default::default() };
            std::fs::write(config.join("hosts.json"), serde_json::to_string_pretty(&app).unwrap()).unwrap();
            std::fs::copy(old.known.join("known_hosts"), home.join(".ssh/known_hosts")).unwrap();
            std::fs::write(pictures.join("ready"), home.to_string_lossy().as_bytes()).unwrap();
            let until = std::time::Instant::now() + Duration::from_secs(20 * 60);
            while !pictures.join("done").exists() && std::time::Instant::now() < until {
                std::thread::sleep(Duration::from_secs(1));
            }
        }
        let _push = by_ssh.spawn_push_listener(|_| {}, || {});
        let flags = ["quic-bridge --user zoe-quill --email zoe.quill@example.org", "stdio-bridge --mode push --user zoe-quill --email zoe.quill@example.org"];
        let seen = until_seen(&old, &flags);
        for flag in flags {
            assert!(seen.contains(flag), "the older daemon's bridge isn't started with the flags the sidebar says (`{flag}`):\n{seen}");
        }
        eprintln!("the release's daemon: started with the flags by both roads, as the app says");
    }

    /// A host on a release that kept its agents' sockets in the account's login runtime
    /// folder (v2026.12.07 and v2026.12.08, where the account lingers), updated in place by
    /// this build when that folder is ALREADY gone (lingering turned off with nobody signed
    /// in: logind removed it, and the sockets with it, under the release's daemon), as this
    /// host's own update met it on 2026-12-08: this build takes the runs up, finds their
    /// sockets' folder gone, and cuts each off (its row saying so), the tree told once; the
    /// daemon runs on, and a new agent's sockets are in the daemon's own folder, answered.
    #[test]
    #[ignore = "live: a host set up over SSH (a VM where OLO_ARMADA_TEST_VM names one), from the daemon OLO_ARMADA_RELEASED_DAEMON names"]
    fn an_update_finds_its_agents_login_folder_gone_and_cuts_them_off_running_on() {
        let Some(released) = released_daemon() else { return };
        let host = TestHost::start("gone");
        let carried = carried_daemon_file_in(&host.dir.join("daemon"), "x86_64").expect("the app carries a daemon for x86_64 hosts");
        let (_, projects) = host.set_up_as_released(&released).unwrap_or_else(|f| panic!("setting the host up as the release did failed:\n{}", said(&f)));
        if projects {
            host.project("work");
        }
        for handle in ["one", "two"] {
            let (ok, out) = host.oa(&format!("agent add work {handle} --cli command --cwd /home/olo-agent-armada --start"));
            assert!(ok, "{out}");
        }
        let sock = agent_socket(&host, "one");
        if !sock.starts_with("/run/user/") {
            eprintln!("not tried: this release put its agents' sockets at {sock:?}, in no login's folder");
            return;
        }
        let (ok, out) = host.sh("loginctl disable-linger olo-agent-armada");
        assert!(ok, "{out}");
        assert!(holds_within(&host, "! test -e /run/user/$(id -u olo-agent-armada)", 30), "the account's login folder stayed, with nobody signed in and lingering off");

        // (Updated as this host was, by the daemon's program replaced and taken up in place;
        // lingering not turned on again first: the account's step left out.)
        host.set_up_leaving(&carried, &["dedicated-user"]).unwrap_or_else(|f| panic!("updating the host from the release failed:\n{}", said(&f)));
        let (ok, status) = host.oa("status");
        assert!(ok && status.contains("2 agents are cut off from the daemon"), "{status}");
        let (ok, listed) = host.oa("list --tree work --json");
        let reply: serde_json::Value = serde_json::from_str(&listed).unwrap_or_else(|e| panic!("{e}: {listed}"));
        assert!(ok);
        for handle in ["one", "two"] {
            let agent = reply["data"]["data"].as_array().and_then(|all| all.iter().find(|a| a["handle"] == handle)).unwrap_or_else(|| panic!("{handle} isn't listed: {listed}"));
            let why = agent["cut_off"].as_str().unwrap_or_default();
            assert!(why.contains("can't be made again") && why.contains("/run/user/"), "{handle}: {agent}");
            assert!(!asks_daemon(&host, handle, 1).starts_with("daemon=0"), "{handle}, cut off, was answered");
        }
        let (_, events) = host.oa("watch work --since 0 --timeout 1 --limit 1000 --json");
        assert_eq!(events.matches("\"agents_cut_off\"").count(), 1, "the tree isn't told once of both:\n{events}");

        let (ok, out) = host.oa("agent add work three --cli command --cwd /home/olo-agent-armada --start");
        assert!(ok, "the daemon starts no agent after cutting two off:\n{out}");
        let sock = agent_socket(&host, "three");
        assert!(sock.starts_with("/home/olo-agent-armada/.local/state/olo-armada/run/"), "a new run's sockets aren't in the daemon's own folder: {sock}");
        assert_eq!(asks_daemon(&host, "three", 1), "daemon=0");
    }

    /// Lingering turned off under a running daemon whose agents' sockets are in the login's
    /// folder (runs taken up from a release that put them there), the account signed in to:
    /// `oa status` says so at its next asking, with the line to run, and nothing else
    /// changes; then, as the last login ends, those runs alone are cut off, told once, and a
    /// run of this build's answers on. And the line `oa status` gives, tried from a login
    /// and from a shell in no login session, as the account (what each printed, said).
    #[test]
    #[ignore = "live: a host set up over SSH (a VM where OLO_ARMADA_TEST_VM names one), from the daemon OLO_ARMADA_RELEASED_DAEMON names"]
    fn lingering_turned_off_under_the_daemon_is_said_and_ends_only_the_runs_in_the_login() {
        let Some(released) = released_daemon() else { return };
        let host = TestHost::start("unlinger");
        let carried = carried_daemon_file_in(&host.dir.join("daemon"), "x86_64").expect("the app carries a daemon for x86_64 hosts");
        let (_, projects) = host.set_up_as_released(&released).unwrap_or_else(|f| panic!("setting the host up as the release did failed:\n{}", said(&f)));
        if projects {
            host.project("work");
        }
        let (ok, out) = host.oa("agent add work old --cli command --cwd /home/olo-agent-armada --start");
        assert!(ok, "{out}");
        if !agent_socket(&host, "old").starts_with("/run/user/") {
            eprintln!("not tried: this release put its agents' sockets in no login's folder");
            return;
        }
        // (Signed in to through PAM, as in `agents_sockets_outlive_the_accounts_sessions_where_it_doesnt_linger`.)
        let (ok, out) = host.sh(
            "rm -f /var/tmp/olo-linger-sleep.pid; systemd-run --quiet --collect --expand-environment=no runuser -l olo-agent-armada -c 'echo $$ > /var/tmp/olo-linger-sleep.pid; exec sleep 600'",
        );
        assert!(ok, "{out}");
        assert!(
            holds_within(&host, "p=$(cat /var/tmp/olo-linger-sleep.pid 2>/dev/null) && test -n \"$p\" && grep -q '/session-' /proc/$p/cgroup", 30),
            "the account wasn't signed in to"
        );
        host.set_up_with(&carried).unwrap_or_else(|f| panic!("updating the host from the release failed:\n{}", said(&f)));
        let (_, status) = host.oa("status");
        assert!(!status.contains("login's runtime folder"), "said while the account lingers:\n{status}");
        let (ok, out) = host.oa("agent add work new --cli command --cwd /home/olo-agent-armada --start");
        assert!(ok, "{out}");
        assert!(agent_socket(&host, "new").starts_with("/home/olo-agent-armada/.local/state/olo-armada/run/"));
        let pid = host.daemon_pid();

        let (ok, out) = host.sh("loginctl disable-linger olo-agent-armada");
        assert!(ok, "{out}");
        let (_, status) = host.oa("status");
        assert!(
            status.contains("1 agent's sockets are in a login's runtime folder, and this account doesn't linger: they will be lost when its last login ends")
                && status.contains("loginctl enable-linger \"$(id -un)\""),
            "lingering off isn't said at the next asking:\n{status}"
        );
        assert_eq!(asks_daemon(&host, "old", 1), "daemon=0", "the run in the login's folder lost its daemon before its login ended");
        assert_eq!(host.daemon_pid(), pid);

        // The last login ends: the run in its folder is cut off, the tree told once; this
        // build's run answers on, the daemon the same.
        let (ok, out) = host.sh("loginctl terminate-user olo-agent-armada");
        assert!(ok, "{out}");
        assert!(holds_within(&host, "! test -e /run/user/$(id -u olo-agent-armada)/olo-armada", 30), "the login's folder stayed after its last login ended");
        assert!(
            holds_within(&host, "cd /home/olo-agent-armada && runuser -u olo-agent-armada -- /usr/local/bin/oa status | grep -q '1 agent is cut off from the daemon'", 10),
            "{}",
            host.oa("status").1
        );
        let (_, events) = host.oa("watch work --since 0 --timeout 1 --limit 1000 --json");
        assert_eq!(events.matches("\"agents_cut_off\"").count(), 1, "{events}");
        assert_eq!(asks_daemon(&host, "new", 1), "daemon=0");
        assert_eq!(host.daemon_pid(), pid);

        // The line to run, both ways, as the account: from a shell in no login session (a
        // service of its own), and from a login.
        // (Each a transient service of its own, what it prints to a file: `--pipe` over this
        // SSH session's descriptors is refused, "Connection reset by peer".)
        let linger_file = "/var/lib/systemd/linger/olo-agent-armada";
        let tried = |how: &str, script: &str| {
            let out = format!("/var/tmp/olo-linger-{how}.out");
            host.sh(&format!(
                "rm -f {out}; systemd-run --quiet --wait --collect -p StandardOutput=append:{out} -p StandardError=append:{out} {script}; cat {out}; test -e {linger_file} && echo lingers"
            ))
            .1
        };
        let no_session = tried("no-session", "--uid=olo-agent-armada /bin/sh -c 'loginctl enable-linger; echo \"no name: $?\"; loginctl enable-linger \"$(id -un)\"; echo \"by name: $?\"'");
        eprintln!("from no login session:\n{no_session}");
        assert!(no_session.contains("by name: 0") && no_session.contains("lingers"), "{no_session}");
        let (ok, out) = host.sh("loginctl disable-linger olo-agent-armada");
        assert!(ok, "{out}");
        let login = tried("login", "runuser -l olo-agent-armada -c 'loginctl enable-linger \"$(id -un)\"; echo \"by name: $?\"'");
        eprintln!("from a login:\n{login}");
        assert!(login.contains("by name: 0") && login.contains("lingers"), "{login}");
    }

    /// Set-up's lingering step on a host whose logind doesn't answer yet (frozen, as one under
    /// load just after a boot may be slow): it waits, and turns lingering on once logind
    /// answers; where logind never answers within the step's bound, it fails, in words. (The
    /// step before 2026-12-08 asked logind once and, unanswered, went on without a word.)
    /// The account a made-up one, made in the machine.
    #[test]
    #[ignore = "live: a host over SSH (a VM where OLO_ARMADA_TEST_VM names one), its logind frozen"]
    fn the_lingering_step_waits_for_a_logind_slow_to_answer() {
        let host = TestHost::start("logind");
        let (has, pid) = host.sh("p=$(systemctl show -p MainPID --value systemd-logind.service) && [ \"$p\" -gt 0 ] && echo \"$p\"");
        if !has {
            assert!(host.vm_launch.is_none(), "the VM has no logind running");
            eprintln!("not tried: no logind runs here");
            return;
        }
        let pid = pid.trim();
        let (ok, out) = host.sh("id -u olo-test-late >/dev/null 2>&1 || useradd -M olo-test-late; loginctl disable-linger olo-test-late");
        assert!(ok, "{out}");
        let step = render_step_script(&StepAction::EnableUserLinger { user: "olo-test-late".into() }, false, false);
        // (In one shell: a new SSH session waits on logind itself. The step runs in a
        // subshell, so its `exit` ends it alone, and logind is thawed whatever it did.)
        let frozen = |thawed_after: Option<u32>| {
            let thaw = thawed_after.map(|secs| format!("systemd-run --quiet --collect --on-active={secs} /bin/kill -CONT {pid}\n")).unwrap_or_default();
            let started = std::time::Instant::now();
            let (ok, out) = host.sh(&format!("kill -STOP {pid}\n{thaw}( {step}\n) 2>&1; rc=$?; kill -CONT {pid}; test -e /var/lib/systemd/linger/olo-test-late && echo lingers; exit $rc"));
            (ok, out, started.elapsed())
        };

        // Answering after 20 s: waited for, and lingering on.
        let (ok, out, took) = frozen(Some(20));
        eprintln!("logind frozen 20 s: {} in {took:?}", out.trim());
        assert!(ok && out.contains("lingers"), "{out}");
        assert!(took >= Duration::from_secs(19), "the step didn't wait for logind ({took:?}): {out}");

        // Never answering: the step fails at its bound, in words, and turns nothing on.
        let (ok, out) = host.sh("loginctl disable-linger olo-test-late");
        assert!(ok, "{out}");
        let (ok, out, took) = frozen(None);
        eprintln!("logind frozen throughout: {} in {took:?}", out.trim());
        assert!(!ok && !out.contains("lingers"), "{out}");
        assert!(out.contains(&format!("logind didn't answer in {LOGIND_WAIT_SECS} seconds, so lingering couldn't be turned on for olo-test-late")), "{out}");
        assert!(took >= Duration::from_secs(u64::from(LOGIND_WAIT_SECS)), "{took:?}");
    }


    /// A host in a container whose /proc is partly hidden (as Docker and Podman make one by
    /// default) is set up, and an agent starts there: agents need nothing of the kernel's
    /// beyond a terminal (it was refused while they ran in sandboxes, which mounted a /proc
    /// of their own). Its container is made on this computer, a machine named by
    /// `OLO_ARMADA_TEST_VM` or not: where podman can make none here (an agent's session,
    /// whose account is given no other ids to map), it is not tried, and says so with
    /// podman's words.
    #[test]
    #[ignore = "live: a Fedora host in a container (podman), set up over SSH"]
    fn a_host_in_a_confined_container_is_set_up_and_runs_agents() {
        let (can, words) = podman(&["unshare", "true"], None);
        if !can {
            eprintln!("not tried: podman can make no container on this computer here ({}); this test's container is made here, never in a machine", words.lines().filter(|l| !l.trim().is_empty() && !l.contains("level=warning")).map(str::trim).collect::<Vec<_>>().join(" "));
            return;
        }
        let host = TestHost::start_container(Image::Fedora, "confined", false);
        host.set_up().unwrap_or_else(|f| panic!("a host in a confined container wasn't set up:\n{}", said(&f)));
        host.project("scratch");
        let (started, out) = host.oa("agent add scratch shell --cli command --cwd /home/olo-agent-armada --start");
        assert!(started, "no agent could be started in a confined container:\n{out}");
    }

    /// A host's daemon updated in place (`systemctl reload`, as Set Up updates it) answers a
    /// person's every ask made meanwhile, five updates over: each next build takes the people's
    /// socket open from the one before, and says so in the journal. (Before, each bound a socket
    /// of its own after taking up its state, and an ask made between was refused; on a host
    /// set up in a dedicated account, Set Up's wrapper in `~/.local/bin` only executes
    /// `/usr/local/bin/olo-armadad`, the file each build reads and executes.)
    #[test]
    #[ignore = "live: a host set up over SSH, its daemon updated in place"]
    fn a_hosts_daemon_updated_in_place_answers_every_ask_made_meanwhile() {
        let host = TestHost::start("handover");
        if !host.can_read_another_users_exe() {
            return;
        }
        host.set_up().unwrap_or_else(|f| panic!("the host wasn't set up:\n{}", said(&f)));
        // (The person's asks counted in a folder of the account's own: they ask as it.)
        let script = "cd /home/olo-agent-armada\n\
            d=$(runuser -u olo-agent-armada -- mktemp -d -p /var/tmp olo-asks.XXXXXX)\n\
            runuser -u olo-agent-armada -- sh -c 'n=0; bad=0; while [ ! -e \"$0/stop\" ]; do n=$((n+1)); /usr/local/bin/oa list > /dev/null 2>> \"$0/err\" || bad=$((bad+1)); done; echo \"$n $bad\" > \"$0/done\"' \"$d\" &\n\
            for i in 1 2 3 4 5; do sleep 2; systemctl reload olo-armadad.service; done\n\
            sleep 3; touch \"$d/stop\"; wait\n\
            echo \"asks: $(cat \"$d/done\")\"; echo \"refused: $(sort \"$d/err\" 2>/dev/null | uniq -c)\"\n\
            echo \"took: $(journalctl -u olo-armadad.service --no-pager | grep -c \"took the people.s socket open from the build before\")\"\n\
            echo \"daemon: $(readlink /proc/$(systemctl show -p MainPID --value olo-armadad.service)/exe)\"\n\
            echo \"named: $(cat /proc/$(systemctl show -p MainPID --value olo-armadad.service)/comm)\"; uname -r\n";
        let (ok, out) = host.sh_in("sh -s", Some(script.as_bytes()));
        eprintln!("{out}");
        assert!(ok, "{out}");
        let field = |name: &str| out.lines().find_map(|l| l.strip_prefix(name)).unwrap_or_default().trim().to_owned();
        let asks: Vec<u64> = field("asks:").split_whitespace().filter_map(|n| n.parse().ok()).collect();
        assert!(asks.len() == 2 && asks[0] > 50, "the person's asks didn't run: {out}");
        assert_eq!(asks[1], 0, "{} of {} asks across 5 updates weren't answered:\n{}", asks[1], asks[0], field("refused:"));
        assert_eq!(field("took:"), "5", "not every next build took the people's socket open: {out}");
        assert_eq!(field("daemon:"), "/usr/local/bin/olo-armadad", "{out}");
        // (Executed from its descriptor, a kernel before 6.14 named it by the number: "9".)
        assert_eq!(field("named:"), "olo-armadad", "the daemon updated in place isn't named so for `ps` and `pgrep`: {out}");
    }

    /// A host on this build updated in place to a release (the daemon
    /// `OLO_ARMADA_RELEASED_DAEMON` names, put where Set Up puts a daemon, and the daemon
    /// told to reload, as an update tells it): a daemon is up after and answers, the release's.
    /// No release says it takes the people's socket open, so none is handed it: each binds its
    /// own, as every build did. (Handed it, a build that doesn't take it finds its socket
    /// answering, its own, and ends: no daemon on the host.)
    #[test]
    #[ignore = "live: a host set up over SSH, handed over to the daemon OLO_ARMADA_RELEASED_DAEMON names"]
    fn a_host_on_this_build_updated_to_a_release_is_answered_by_it() {
        // (Not tried, said on a line of its own that test-changed counts as not tried, never
        // as passed.)
        let Some(released) = std::env::var_os("OLO_ARMADA_RELEASED_DAEMON").filter(|v| !v.is_empty()).map(PathBuf::from) else {
            eprintln!("not tried: OLO_ARMADA_RELEASED_DAEMON names no released daemon");
            return;
        };
        let bytes = std::fs::read(&released).unwrap_or_else(|e| panic!("{}: {e}", released.display()));
        let host = TestHost::start("to-release");
        host.set_up().unwrap_or_else(|f| panic!("the host wasn't set up:\n{}", said(&f)));
        host.project("scratch");
        let (started, out) = host.oa("agent add scratch shell --cli command --cwd /home/olo-agent-armada --start");
        assert!(started, "{out}");
        let (ok, out) = host.sh_in(
            "cat > /usr/local/bin/olo-armadad.new && chmod 0755 /usr/local/bin/olo-armadad.new && mv -f /usr/local/bin/olo-armadad.new /usr/local/bin/olo-armadad \
             && systemctl reload olo-armadad.service",
            Some(&bytes),
        );
        assert!(ok, "the release couldn't be put in this build's place:\n{out}");
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        let running = "sha256sum /proc/$(systemctl show -p MainPID --value olo-armadad.service)/exe /usr/local/bin/olo-armadad | cut -d' ' -f1 | uniq | wc -l";
        // (Up, and answering, as the release: what it runs is the file now installed.)
        loop {
            let answers = host.oa("status --json").0;
            let (_, sums) = host.sh(running);
            if answers && sums.trim() == "1" {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "no daemon answered as the release within 60 s after the update to it: {}", host.sh("systemctl status olo-armadad.service --no-pager; journalctl -u olo-armadad.service --no-pager | tail -20").1);
            std::thread::sleep(Duration::from_millis(500));
        }
        let (_, which) = host.sh("/usr/local/bin/olo-armadad --version; sha256sum /usr/local/bin/olo-armadad | cut -d' ' -f1");
        let (listed, agents) = host.oa("list --tree scratch");
        eprintln!("updated to {}: {}; its agents after: {}", released.display(), which.split_whitespace().collect::<Vec<_>>().join(" "), if listed { agents.trim().to_owned() } else { format!("not listed: {agents}") });
        assert!(listed, "the release's daemon didn't list its agents: {agents}");
    }

    /// A host on a release updated to this build, from what that release left (the daemon
    /// `OLO_ARMADA_RELEASED_DAEMON` names: a release's static build, any of them), which
    /// differs from one release to another:
    /// - its runs: one from v2026.12.07 on marks them (`sandbox_version`, 3) and hands them
    ///   over, and this build takes each up as it is, in its sandbox, till it is started
    ///   again; one from before (v2026.12.05.5, no mark) ran agents in sandboxes that could
    ///   reach the daemon as a person, and this build ends them. Either way the agent is
    ///   kept, and started again it runs under this build's init (no sandbox).
    /// - the keys link an older app made (`~/.local/state/olo-armada-keys`, and the ssh
    ///   configuration that named it): one from v2026.12.07 on removes it as it starts, one
    ///   from before leaves it; this build removes it, the person's own ssh configuration kept.
    /// - a terminal in its project. Older apps made a separate tree named
    ///   `terminals`. Only that tree disappears with the last terminal.
    ///
    /// What it ran against is said on standard error: the file's SHA-256 read on the host,
    /// every release saying its version is 0.1.0, and what that release left. Where no
    /// released daemon is named it is not tried, and says so (`tools/dev/test-changed` counts
    /// it not run).
    #[test]
    #[ignore = "live: a host set up over SSH, from the daemon OLO_ARMADA_RELEASED_DAEMON names"]
    fn a_host_on_a_release_is_updated_from_what_that_release_left() {
        let Some(released) = std::env::var_os("OLO_ARMADA_RELEASED_DAEMON").filter(|v| !v.is_empty()).map(PathBuf::from) else {
            eprintln!("not tried: OLO_ARMADA_RELEASED_DAEMON names no released daemon");
            return;
        };
        let host = TestHost::start("release");
        let carried = carried_daemon_file_in(&host.dir.join("daemon"), "x86_64").expect("the app carries a daemon for x86_64 hosts");
        let (_, projects) = host.set_up_as_released(&released).unwrap_or_else(|f| panic!("setting the host up as the release did failed:\n{}", said(&f)));
        let old_build = file_sha256_hex(&released).unwrap();
        let new_build = file_sha256_hex(&carried).unwrap();
        assert_ne!(old_build, new_build, "the release and the app carry the same daemon");
        assert_eq!(host.daemon_answer().unwrap()["build_sha256"], old_build);
        eprintln!("tried against {}: {old_build}, explicit projects: {projects}", released.display());
        let waited = |test: &str| {
            let deadline = std::time::Instant::now() + Duration::from_secs(30);
            while !host.sh(test).0 {
                if std::time::Instant::now() > deadline {
                    return false;
                }
                std::thread::sleep(Duration::from_millis(300));
            }
            true
        };

        // What an app of v2026.12.05.5 left when it gave the host keys, beside the person's
        // own; then the release's daemon started again, as a host's starts.
        let (ok, out) = host.sh("runuser -u olo-agent-armada -- sh -c 'cd && mkdir -p .local/state/olo-armada-keys .ssh && ln -sf /run/nothing .local/state/olo-armada-keys/agent.sock \
             && printf \"Host *\\n  IdentityAgent ~/.local/state/olo-armada-keys/agent.sock\\n\" > .ssh/olo-armada-keys.conf \
             && printf \"Include olo-armada-keys.conf\\nHost example\\n  User me\\n\" > .ssh/config && chmod 0600 .ssh/config'");
        assert!(ok, "{out}");
        let (ok, out) = host.sh("systemctl restart olo-armadad");
        assert!(ok, "{out}");
        assert!(waited("cd /home/olo-agent-armada && runuser -u olo-agent-armada -- /usr/local/bin/oa list"), "the release's daemon didn't answer once started again");
        let leaves_link = host.sh("cd /home/olo-agent-armada && test -e .ssh/olo-armada-keys.conf -o -e .local/state/olo-armada-keys").0;
        // The project commands and the run handover format changed at different times.
        // Its runs' mark, as it keeps it in its state. (The host has no sqlite3: the row's
        // record holds its two texts side by side, key then value, in the file or its WAL.)
        let (_, marks) = host.sh("cat /home/olo-agent-armada/.local/state/olo-armada/armada.db* | grep -ao 'sandbox_version[0-9]*' | sort -u");
        let mark: Option<u32> = marks.lines().filter_map(|l| l.trim().strip_prefix("sandbox_version")?.parse().ok()).max();
        // (`handoff::RUNS_VERSION`: a mark that high is a run this build takes up as it is.)
        let taken_up = mark.is_some_and(|m| m >= 3);
        eprintln!(
            "it leaves {} and {}",
            mark.map_or("its runs unmarked".to_owned(), |m| format!("its runs marked {m}")),
            if leaves_link { "the keys link" } else { "no keys link (removed as it started)" }
        );

        if projects {
            host.project("Scratch");
        }
        let (started, out) = host.oa("agent add scratch shell --cli command --cwd /home/olo-agent-armada --start");
        assert!(started, "{out}");
        let tree = if projects { "scratch" } else { "terminals" };
        let (opened, out) = host.oa(&format!("agent add {tree} term-1 --cli command --cwd /home/olo-agent-armada --role terminal --tag terminal --start"));
        assert!(opened, "{out}");
        let rows = |command: &str| {
            let (ok, out) = host.oa(command);
            assert!(ok, "oa {command}: {out}");
            let reply: serde_json::Value = serde_json::from_str(&out).unwrap();
            reply["data"]["data"].as_array().expect("a list from oa").clone()
        };
        let live_pid = |project: &str, handle: &str| {
            rows(&format!("list --tree {project} --json")).into_iter().find(|a| a["handle"] == handle && a["tree_id"] == project && a["has_pty"] == true).and_then(|a| a["pid"].as_u64())
        };
        let old = live_pid("scratch", "shell").expect("the shell runs under the released daemon");
        let terminal = live_pid(tree, "term-1").expect("the terminal runs under the released daemon");

        let updated = host.set_up_with(&carried).unwrap_or_else(|f| panic!("updating the host from the release failed:\n{}", said(&f)));
        let answers = |word: u32| {
            host.check_shell_reply(&updated, &format!("again-$(({}+1))", word - 1), &format!("again-{word}"), "read scratch shell --lines 40 --raw", Duration::from_secs(20));
        };
        let status = host.daemon_answer().unwrap();
        assert_eq!(status["build_sha256"], new_build);
        assert_eq!(status["temp_clean_days"], TEMP_DAYS);
        let project_list = || rows("project list --json");
        if taken_up {
            assert_eq!(live_pid(tree, "term-1"), Some(terminal), "the terminal changed during the update");
            let name = if projects { "Scratch" } else { "Terminals" };
            assert!(project_list().iter().any(|p| p["tree_id"] == tree && p["name"] == name), "the updated host lost {name}");
            let (ok, out) = host.oa(&format!("stop {tree} term-1"));
            assert!(ok, "the release's terminal couldn't be closed:\n{out}");
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            let agents = rows("list --json");
            let listed = project_list();
            let terminal_left = agents.iter().any(|a| a["handle"] == "term-1" || (!projects && a["tree_id"] == "terminals"));
            if !terminal_left && (projects || listed.iter().all(|p| p["tree_id"] != "terminals")) {
                if projects {
                    assert!(listed.iter().any(|p| p["tree_id"] == "scratch" && p["name"] == "Scratch"), "closing the terminal removed its project");
                }
                break;
            }
            assert!(std::time::Instant::now() < deadline, "terminal cleanup in {tree} is still pending: {listed:?}, {agents:?}");
            std::thread::sleep(Duration::from_millis(300));
        }
        if taken_up {
            assert!(host.sh(&format!("kill -0 {old}")).0, "a run the release marked and handed over was ended");
            assert_eq!(live_pid("scratch", "shell"), Some(old), "the run the release handed over isn't the agent's");
            answers(41);
            let (ok, out) = host.oa("stop scratch shell");
            assert!(ok, "the shell taken up couldn't be stopped:\n{out}");
        } else {
            assert!(!host.sh(&format!("kill -0 {old}")).0, "what ran in the release's sandbox runs on under this build");
        }
        let (ok, out) = host.oa("start scratch shell");
        assert!(ok || out.contains("already"), "the agent wasn't kept to start again:\n{out}");
        let new = live_pid("scratch", "shell").expect("the shell runs again");
        assert_ne!(new, old);
        answers(42);
        let (_, under) = host.sh(&format!("tr '\\0' _ < /proc/{new}/cmdline"));
        assert!(under.contains("_agent-init_"), "the shell started again isn't under this build's init: {under:?}");
        let (_, left) = host.sh("cd /home/olo-agent-armada && ls -d .local/state/olo-armada-keys .ssh/olo-armada-keys.conf 2>/dev/null; cat .ssh/config");
        assert!(!left.contains("olo-armada-keys") && left.contains("Host example"), "the release's keys link is left, or the person's ssh configuration went with it:\n{left}");
    }

    /// The host's limits on open files and file watches (request 84; Ben: "make the file limits
    /// unlimited everywhere"), on a machine as it comes. Set up, the kernel's limits are Olo's,
    /// and a job the daemon starts, a sign-in as the account and the account's service
    /// manager have Olo's open files, the record says so, and nothing is left to do. Lowered by
    /// hand under a running job (a kernel limit, the daemon, the service manager), Set Up Again
    /// raises them with nothing restarted: the job, the daemon and the manager are the
    /// processes they were. A host whose systemd gives every unit infinity: the daemon and
    /// its jobs, raised as they run and started again, have Olo's number all the same, and may
    /// have the kernel's ceiling. A
    /// sign-in that doesn't start with Set Up's number (the test's own, past the machine's
    /// ceiling, which Set Up never gives: Fedora's PAM refuses the sign-in, Debian's lets it
    /// in with less) takes its file out again, and the account still signs in. A host that
    /// allows sign-ins more: they start with Olo's number, and may have the host's more.
    /// Deprovision puts back a kernel limit that is still Set Up's, leaves one changed since,
    /// and takes Set Up's files out. In login mode, the person's own daemon has Olo's open
    /// files.
    #[test]
    #[ignore = "live: a VM where OLO_ARMADA_TEST_VM names one (fedora44, debian13): the kernel's limits and the files of limits are changed there, never here"]
    fn a_host_set_up_gives_what_its_agents_start_the_most_files_and_watches_with_nothing_restarted() {
        let Some(distribution) = require_vm("change kernel limits") else { return };
        let host = TestHost::start_vm(&distribution, "limits");
        let files = olo_crash::OPEN_FILES_LIMIT;
        let sh = |script: &str| {
            let (ok, out) = host.sh(script);
            assert!(ok, "{script}:\n{out}");
            out.trim().to_owned()
        };
        let number = |script: &str| sh(script).parse::<u64>().unwrap_or_else(|e| panic!("{script}: {e}"));
        let kernel = |key: &str| number(&format!("cat /proc/sys/{}", key.replace('.', "/")));
        // (A program's soft and hard limits on open files, as the kernel has them.)
        let of = |pid: u64| sh(&format!("awk '/^Max open files/ {{ print $4, $5 }}' /proc/{pid}/limits"));
        let main_pid = |unit: &str| number(&format!("systemctl show {unit} -p MainPID --value"));
        // (What a sign-in as `who` starts with, soft and hard, from a shell of a low limit of its
        // own: what the files of limits give it.)
        let signin = |who: &str| sh(&format!("( ulimit -n 1024; runuser -u {who} -- sh -c 'echo $(ulimit -Sn) $(ulimit -Hn)' )"));
        let both = format!("{files} {files}");
        let was_instances = kernel("fs.inotify.max_user_instances");
        assert!(was_instances < olo_crash::INOTIFY_MOST, "the machine came with its limits raised: {was_instances} instances");
        // (A sign-in's limits are read through runuser's PAM; which of the machine's PAM files set
        // limits, said for the record.)
        eprintln!("pam_limits in: {}", sh("grep -ls '^[^#]*pam_limits' /etc/pam.d/* || true").replace('\n', " "));

        let done = host.set_up().unwrap_or_else(|f| panic!("setting the machine up failed:\n{}", said(&f)));
        assert_eq!(done.limits.as_ref().map(LimitsDone::row), Some(format!("{} open files", olo_kit::style::thousands(files as usize))));
        assert_eq!(done.limits.as_ref().and_then(LimitsDone::notes), None, "something of the limits was left for later on a machine as it comes");
        for (key, wanted) in KERNEL_LIMITS {
            assert!(kernel(key) >= wanted, "{key} is {} after Set Up", kernel(key));
        }
        let uid = number(&format!("id -u {DEFAULT_HOST_USER}"));
        let manager = main_pid(&format!("user@{uid}.service"));
        let daemon = main_pid("olo-armadad.service");
        assert_eq!(of(daemon), both, "the daemon");
        assert_eq!(sh(&format!("awk '/^Max open files/ {{ print $5 }}' /proc/{manager}/limits")), files.to_string(), "the account's service manager");
        assert_eq!(signin(DEFAULT_HOST_USER), both, "a sign-in as the account");
        host.project("scratch");
        // (A job of the daemon's: says its limits, then sleeps on in the same process.)
        let job = |name: &str| {
            let (ok, out) = host.oa(&format!("job run scratch {name} --cwd /home/{DEFAULT_HOST_USER} --no-tty -- sh -c 'echo $$ $(ulimit -Sn) $(ulimit -Hn) > {name}.said; exec sleep 600'"));
            assert!(ok, "no job could be started:\n{out}");
            let until = std::time::Instant::now() + Duration::from_secs(30);
            loop {
                let (said, out) = host.sh(&format!("cat /home/{DEFAULT_HOST_USER}/{name}.said"));
                if said {
                    let mut words = out.split_whitespace().map(|w| w.parse::<u64>().unwrap());
                    break (words.next().unwrap(), format!("{} {}", words.next().unwrap(), words.next().unwrap()));
                }
                assert!(std::time::Instant::now() < until, "job {name} said nothing in 30 s");
                std::thread::sleep(Duration::from_millis(200));
            }
        };
        let (sleeper, limits) = job("first");
        assert_eq!(limits, both, "a job of the daemon's");
        let (ok, recorded) = host.sh(&format!("cat {SYSTEM_RECEIPT_PATH}"));
        let recorded: ProvisionReceipt = serde_json::from_str(&recorded).unwrap_or_else(|e| panic!("{ok} {e}: {recorded}"));
        assert!(recorded.raised_kernel_limits && recorded.raised_manager_limits && recorded.raised_signin_limits, "{recorded:?}");
        host.assert_nothing_is_left_to_do(&tree_daemon());

        // Lowered by hand, under a running job: raised again with nothing restarted.
        sh(&format!("sysctl -q -w fs.inotify.max_user_instances=128 && prlimit --pid {daemon} --nofile=524288:524288 && prlimit --pid {manager} --nofile=1024:524288"));
        let (mut probe, _) = inspect_host(&host.request(), None).unwrap_or_else(|f| panic!("the machine could not be looked at:\n{}", said(&f)));
        probe.local_binary_path = Some(tree_daemon());
        let steps = plan_setup(&probe, &host.request()).expect("a host that can be set up");
        assert_eq!(steps.iter().map(|s| s.id).collect::<Vec<_>>(), ["file-limits", "verify-daemon"]);
        execute_setup(&host.request(), &probe, &steps, None, None, Arc::new(AtomicBool::new(false)), |_| {}).unwrap_or_else(|f| panic!("setting the machine up again failed:\n{}", said(&f)));
        assert_eq!((main_pid("olo-armadad.service"), main_pid(&format!("user@{uid}.service"))), (daemon, manager), "a daemon or service manager was restarted");
        assert!(host.sh(&format!("kill -0 {sleeper}")).0, "the job running through Set Up Again ended");
        assert_eq!(kernel("fs.inotify.max_user_instances"), olo_crash::INOTIFY_MOST);
        assert_eq!(of(daemon), both, "the running daemon wasn't raised");
        assert_eq!(sh(&format!("awk '/^Max open files/ {{ print $5 }}' /proc/{manager}/limits")), files.to_string(), "the running service manager wasn't raised");
        assert_eq!(job("second").1, both, "a job of the daemon raised as it ran");
        assert_eq!(number(&format!("grep -F '# was: fs.inotify.max_user_instances = ' {LIMITS_SYSCTL} | sed 's/.* = //'")), was_instances, "Set Up's file forgot what the kernel had before it");

        // A host whose systemd gives every unit infinity: the daemon's unit starts it with Olo's
        // number all the same, and allows it the kernel's ceiling; the running daemon is raised
        // to that, not restarted, and its jobs start with Olo's number.
        sh("mkdir -p /etc/systemd/system.conf.d && printf '[Manager]\\nDefaultLimitNOFILE=infinity\\n' > /etc/systemd/system.conf.d/90-olo-test.conf && systemctl daemon-reexec");
        let ceiling = number("cat /proc/sys/fs/nr_open").min(number("awk '/^Max open files/ { print $5 }' /proc/1/limits"));
        let (mut probe, _) = inspect_host(&host.request(), None).unwrap_or_else(|f| panic!("the machine could not be looked at:\n{}", said(&f)));
        probe.local_binary_path = Some(tree_daemon());
        let steps = plan_setup(&probe, &host.request()).expect("a host that can be set up");
        let ids = steps.iter().map(|s| s.id).collect::<Vec<_>>();
        assert!(ids.contains(&"file-limits") && ids.contains(&"systemd-system"), "{ids:?}");
        execute_setup(&host.request(), &probe, &steps, None, None, Arc::new(AtomicBool::new(false)), |_| {}).unwrap_or_else(|f| panic!("setting the machine up again failed:\n{}", said(&f)));
        let unit = sh("systemctl show olo-armadad.service -p LimitNOFILESoft --value; systemctl show olo-armadad.service -p LimitNOFILE --value").replace('\n', " ");
        assert_eq!(unit, format!("{files} {ceiling}"), "the daemon's unit, where every unit is given infinity");
        assert_eq!(main_pid("olo-armadad.service"), daemon, "the daemon was restarted");
        assert_eq!(of(daemon), format!("{files} {ceiling}"), "the running daemon, where every unit is given infinity");
        assert_eq!(job("third").1, format!("{files} {ceiling}"), "a job of the daemon's, where every unit is given infinity");
        // (Started again under that unit, it starts with Olo's number and raises itself no
        // further: olo-crash's raise stops there, whatever it may have.)
        sh("systemctl restart olo-armadad.service");
        let until = std::time::Instant::now() + Duration::from_secs(30);
        while host.daemon_pid().is_none_or(|pid| pid == daemon) {
            assert!(std::time::Instant::now() < until, "the daemon started again didn't answer in 30 s:\n{}", host.daemon_answer().err().unwrap_or_default());
            std::thread::sleep(Duration::from_millis(200));
        }
        assert_eq!(job("fourth").1, format!("{files} {ceiling}"), "a job of the daemon started again, where every unit is given infinity");
        assert_eq!(of(main_pid("olo-armadad.service")), format!("{files} {ceiling}"), "the daemon started again, where every unit is given infinity");
        sh("rm /etc/systemd/system.conf.d/90-olo-test.conf && systemctl daemon-reexec");

        // A sign-in that doesn't start with Set Up's number (the test's own, past the machine's
        // ceiling: refused by Fedora's PAM, kept at less by Debian's): the file taken out again,
        // and the account signs in.
        let signins = limits_signins_path(DEFAULT_HOST_USER);
        sh(&format!("rm {signins}"));
        let (mut probe, _) = inspect_host(&host.request(), None).unwrap_or_else(|f| panic!("the machine could not be looked at:\n{}", said(&f)));
        probe.local_binary_path = Some(tree_daemon());
        let mut steps = plan_setup(&probe, &host.request()).expect("a host that can be set up");
        steps.retain(|s| s.id == "file-limits");
        let past = number("cat /proc/sys/fs/nr_open") + 64;
        let Some(StepAction::RaiseLimits { kernel: k, daemon: d, manager: m, signins: s, files: f, .. }) = steps.first_mut().map(|step| &mut step.action) else {
            panic!("a machine whose sign-ins' file was taken out was offered no step for it")
        };
        assert!(s.is_some(), "the sign-ins weren't to be given their limit");
        (*k, *d, *m, *s, *f) = (false, None, None, Some(past), past);
        let done = execute_setup(&host.request(), &probe, &steps, None, None, Arc::new(AtomicBool::new(false)), |_| {}).unwrap_or_else(|f| panic!("{}", said(&f)));
        let notes = done.limits.as_ref().and_then(LimitsDone::notes).unwrap_or_default();
        assert!(notes.contains("didn\u{2019}t start with it"), "Set Up didn't say a sign-in didn't take the limit: {notes:?}");
        assert!(host.sh(&format!("[ ! -e {signins} ]")).0, "{signins}, which a sign-in is refused with, is still there");
        assert!(host.sh(&format!("su -s /bin/sh {DEFAULT_HOST_USER} -c true && runuser -u {DEFAULT_HOST_USER} -- true")).0, "the account can't sign in");

        // A host that allows every sign-in more (and starts them with its own number): a sign-in
        // as the account starts with Olo's number, and may have the host's more.
        let most = number("cat /proc/sys/fs/nr_open");
        if most > files {
            let more = most.min(files * 2);
            sh(&format!("printf '* soft nofile 4096\\n* hard nofile {more}\\n' > /etc/security/limits.d/50-more.conf"));
            let (mut probe, _) = inspect_host(&host.request(), None).unwrap_or_else(|f| panic!("the machine could not be looked at:\n{}", said(&f)));
            probe.local_binary_path = Some(tree_daemon());
            let steps = plan_setup(&probe, &host.request()).expect("a host that can be set up");
            assert_eq!(steps.iter().map(|s| s.id).collect::<Vec<_>>(), ["file-limits", "verify-daemon"]);
            execute_setup(&host.request(), &probe, &steps, None, None, Arc::new(AtomicBool::new(false)), |_| {}).unwrap_or_else(|f| panic!("{}", said(&f)));
            assert_eq!(signin(DEFAULT_HOST_USER), format!("{files} {more}"), "a sign-in as the account, where the host allows every sign-in more");
            host.assert_nothing_is_left_to_do(&tree_daemon());
        } else {
            eprintln!("(the machine's ceiling is {most} open files: no more for sign-ins than Olo's)");
        }

        // Deprovision: a kernel limit still Set Up's put back, one changed since left.
        let changed = 3_000_000;
        sh(&format!("sysctl -q -w fs.inotify.max_user_watches={changed}"));
        let dreq = DeprovisionRequest { host_id: "test".into(), label: "Test Host".into(), target: host.request().target, remove_data_and_user: true };
        let (dprobe, steps) = inspect_for_deprovision(&dreq, None).unwrap_or_else(|f| panic!("the machine could not be looked at:\n{}", said(&f)));
        assert!(steps.iter().any(|s| s.id == "take-back-limits"), "{:?}", steps.iter().map(|s| s.id).collect::<Vec<_>>());
        execute_deprovision(&dreq, &dprobe, &steps, None, None, Arc::new(AtomicBool::new(false)), |_| {}).unwrap_or_else(|f| panic!("removing Olo Agent Armada failed:\n{}", said(&f)));
        assert_eq!(kernel("fs.inotify.max_user_instances"), was_instances, "a kernel limit Set Up raised wasn't put back");
        assert_eq!(kernel("fs.inotify.max_user_watches"), changed, "a kernel limit changed since Set Up was put back");
        let left = sh(&format!("ls -d {LIMITS_SYSCTL} {signins} {} 2>/dev/null || true", limits_manager_path(&uid.to_string())));
        assert_eq!(left, "", "Deprovision left Set Up's files of limits");
        sh("rm -f /etc/security/limits.d/50-more.conf");

        // Login mode: the person's own daemon.
        let req = SetupRequest { mode: SetupMode::LoginUser, ..host.request() };
        let (mut probe, _) = inspect_host(&req, None).unwrap_or_else(|f| panic!("the machine could not be looked at:\n{}", said(&f)));
        probe.local_binary_path = Some(tree_daemon());
        let steps = plan_setup(&probe, &req).expect("a host that can be set up");
        assert!(steps.iter().any(|s| s.id == "file-limits"), "{:?}", steps.iter().map(|s| s.id).collect::<Vec<_>>());
        execute_setup(&req, &probe, &steps, None, None, Arc::new(AtomicBool::new(false)), |_| {}).unwrap_or_else(|f| panic!("setting the machine up in login mode failed:\n{}", said(&f)));
        let who = host.login;
        let pid = number(&format!(
            "uid=$(id -u {who}); runuser -u {who} -- env XDG_RUNTIME_DIR=/run/user/$uid DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/$uid/bus systemctl --user show olo-armadad.service -p MainPID --value"
        ));
        assert_eq!(of(pid), both, "the person's own daemon");
        assert_eq!(signin(who), both, "a sign-in as the person");
    }

    /// A link one of the agents' account's agents puts in its home leads Set Up nowhere
    /// (ARMADA-HOST-9 S), in a machine alone (`OLO_ARMADA_TEST_VM=fedora44|debian13`): links
    /// are planted there, never here. Set Up, then, as the account, `~/.local` linked to
    /// /etc and `~/.ssh/authorized_keys` to /etc/passwd, and later `~/.ssh` itself to
    /// /root/.ssh: Set Up Again, its key's, wrapper's and service's steps asked for, fails at
    /// each, naming the link and where it leads, and /etc, /etc/passwd, /etc/shadow and
    /// /root/.ssh are as they were. The links taken away, it makes everything in the real
    /// places, the account's. `oa daemon setup-host`, `~/.ssh/authorized_keys` linked to
    /// /etc/shadow: it fails saying so, and the account can't read /etc/shadow after.
    #[test]
    #[ignore = "live: a VM where OLO_ARMADA_TEST_VM names one (fedora44, debian13): links planted in the account's home there, never here"]
    fn a_link_an_agent_plants_in_its_home_leads_set_up_nowhere() {
        let Some(distribution) = require_vm("test links in the agent account's home") else { return };
        let host = TestHost::start_vm(&distribution, "links");
        host.set_up().unwrap_or_else(|f| panic!("setting the host up failed:\n{}", said(&f)));
        let u = DEFAULT_HOST_USER;
        let as_account = |script: &str| {
            let (ok, out) = host.sh(&format!("runuser -u {u} -- sh -c '{}'", sh_escape(&format!("cd && {script}"))));
            assert!(ok, "as the account, {script}: {out}");
        };
        // (Root's files a link could have led it to: owner, mode and what is in them.)
        let roots = || host.sh("stat -c '%n %U:%G %a' /etc /etc/passwd /etc/shadow /root/.ssh /root/.ssh/authorized_keys 2>&1; sha256sum /etc/passwd /etc/shadow /root/.ssh/authorized_keys 2>&1; ls -d /etc/bin /etc/state /etc/.ssh 2>&1; true").1;
        let (ok, out) = host.sh("mkdir -p /root/.ssh && chmod 0700 /root/.ssh && touch /root/.ssh/authorized_keys");
        assert!(ok, "{out}");
        let before = roots();
        // (Set Up Again, its key's, wrapper's and service's steps asked for as a host missing
        // them would be.)
        let again = || -> Result<SetupSuccess, SetupFailure> {
            let req = host.request();
            let (mut probe, _) = inspect_host(&req, None)?;
            probe.local_binary_path = Some(tree_daemon());
            probe.dedicated_key_authorized = false;
            probe.quic_wrapper_ready = false;
            probe.service_start_limited = false;
            let steps = plan_setup(&probe, &req).expect("a host that can be set up");
            let ids: Vec<&str> = steps.iter().map(|step| step.id).collect();
            assert!(["dedicated-user", "systemd-system"].iter().all(|id| ids.contains(id)), "{ids:?}");
            execute_setup(&req, &probe, &steps, None, None, Arc::new(AtomicBool::new(false)), |_| {})
        };
        let refused = |link: &str, to: &str| {
            let failure = again().err().unwrap_or_else(|| panic!("Set Up went through {link}, a link to {to}"));
            let named = format!("{link} is a link to \u{201c}{to}\u{201d}: Set Up makes nothing through a link in {u}\u{2019}s home");
            assert!(failure.detail.contains(&named), "Set Up's failure doesn't name {link}:\n{}", said(&failure));
            assert!(!failure.output.contains(LINK_IN_THE_WAY), "the refusal is said again, in the step's own words, under its sentence:\n{}", failure.output);
            assert_eq!(roots(), before, "Set Up changed what {link} leads to");
        };

        as_account("mv .local .local.kept && ln -s /etc .local && mv .ssh/authorized_keys .ssh/keys.kept && ln -s /etc/passwd .ssh/authorized_keys");
        refused("~/.local", "/etc");
        as_account("rm .local && mv .local.kept .local");
        refused("~/.ssh/authorized_keys", "/etc/passwd");
        as_account("rm .ssh/authorized_keys && mv .ssh .ssh.kept && ln -s /root/.ssh .ssh");
        refused("~/.ssh", "/root/.ssh");
        as_account("rm .ssh && mv .ssh.kept .ssh && mv .ssh/keys.kept .ssh/authorized_keys");
        again().unwrap_or_else(|f| panic!("Set Up Again, the links taken away, failed:\n{}", said(&f)));
        assert_eq!(roots(), before);
        let (_, made) = host.sh(&format!("cd /home/{u} && stat -c '%n %U %F' .local .local/bin .local/state .local/bin/olo-armadad .local/bin/oa .ssh .ssh/authorized_keys"));
        for (path, kind) in [(".local", "directory"), (".local/bin", "directory"), (".local/state", "directory"), (".local/bin/olo-armadad", "regular file"), (".local/bin/oa", "symbolic link"), (".ssh", "directory"), (".ssh/authorized_keys", "regular file")] {
            assert!(made.lines().any(|l| l == format!("{path} {u} {kind}")), "{path} isn't the account's {kind}:\n{made}");
        }
        // (The key's line as written: the key and our comment, once, the account's, 0600.)
        let public = std::fs::read_to_string(host.key.with_extension("pub")).unwrap();
        let key: Vec<&str> = public.split_whitespace().take(2).collect();
        let (_, keys) = host.sh(&format!("cd /home/{u} && stat -c '%U %a' .ssh/authorized_keys && grep -F '{}' .ssh/authorized_keys", key.join(" ")));
        eprintln!("authorized_keys, as written: {keys}");
        assert_eq!(keys.trim(), format!("{u} 600\n{} olo-agent-armada tester", key.join(" ")), "the key's line isn't the key and our comment, once");
        host.answering("after Set Up Again");

        // (setup-host, by who signed in, as a person would: `sudo` asked for each of root's.)
        as_account("mv .ssh/authorized_keys .ssh/keys.kept && ln -s /etc/shadow .ssh/authorized_keys");
        let (ok, out) = host.sh(&format!("runuser -u {} -- {INSTALL_CLI_PATH} daemon setup-host --pubkey 'ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAILinkTest links@test' 2>&1", host.login));
        assert!(!ok && out.contains("~/.ssh/authorized_keys is a link to \u{201c}/etc/shadow\u{201d}"), "setup-host went through a link to /etc/shadow:\n{out}");
        assert_eq!(roots(), before, "setup-host changed /etc/shadow");
        let (read, out) = host.sh(&format!("runuser -u {u} -- cat /etc/shadow >/dev/null 2>&1"));
        assert!(!read, "the account can read /etc/shadow: {out}");
        as_account("rm .ssh/authorized_keys && mv .ssh/keys.kept .ssh/authorized_keys");
    }

    /// Set Up's line is read by `/bin/sh` whatever the account's own shell, with the system's
    /// folders first on its PATH, set after the account's start files have run (ARMADA-HOST-9
    /// S-2), in a machine alone (`OLO_ARMADA_TEST_VM=fedora44|debian13`): the account signs in
    /// with bash, then with fish, each with a start file that puts `~/.local/bin` first, where
    /// a `sudo`, a `base64` and a `sh` of the home's wait. A line with every kind of quote
    /// arrives whole, Set Up's probe reads the host, a step as root runs as root, and nothing
    /// of the home runs. (Before, the home's `sudo` was the one run where bash read the start
    /// file, and an account that signs in to fish ran none of Set Up's probe.)
    #[test]
    #[ignore = "live: a VM where OLO_ARMADA_TEST_VM names one (fedora44, debian13): an account's shell and start files are changed there, never here"]
    fn set_ups_line_is_read_by_sh_with_the_systems_folders_first_whatever_the_accounts_shell() {
        let Some(distribution) = require_vm("change the login shell and startup files") else { return };
        let host = TestHost::start_vm(&distribution, "shells");
        let who = host.login;
        // (fish first, as root, while nothing of the home stands in for sudo: then the home's
        // start files and programs, each of which says that it ran.)
        let (ok, out) = host.sh(&format!(
            "command -v fish >/dev/null || dnf -y -q install fish || {{ apt-get -q update && apt-get -y -q install fish; }} || exit 1
cd /home/{who} && mkdir -p .local/bin .config/fish || exit 1
for p in sudo base64 sh; do
  echo '#!/bin/sh' > .local/bin/$p
  echo \"echo home-$p >> /home/{who}/ran\" >> .local/bin/$p
  echo 'exit 1' >> .local/bin/$p
  chmod 0755 .local/bin/$p
done
{{ echo 'PATH=\"$HOME/.local/bin:$PATH\"; export PATH; OLO_TEST_START=bashrc; export OLO_TEST_START'; cat .bashrc 2>/dev/null; }} > .bashrc.new && mv .bashrc.new .bashrc
echo 'set -gx PATH $HOME/.local/bin $PATH' > .config/fish/config.fish
echo 'set -gx OLO_TEST_START fish' >> .config/fish/config.fish
chown -R {who}: .local .config .bashrc"
        ));
        assert!(ok, "the machine took no fish or no start files:\n{out}");

        let look = |shell: &str| -> String {
            let req = host.request();
            // (Its key, new to this computer as any new host's is: trusted, as the person does.)
            let (runner, _) = match connect_runner(&req.target, None) {
                Err(failure) => match crate::transport::HostKey::in_error(&failure.output) {
                    Some(key) => {
                        key.trust().expect("the tests' known-hosts file can be written");
                        connect_runner(&req.target, None)
                    }
                    None => Err(failure),
                },
                done => done,
            }
            .unwrap_or_else(|f| panic!("under {shell}: {}", said(&f)));
            let out = runner
                .exec(r#"printf '%s\n' "start=${OLO_TEST_START:-none}" "path=$PATH" "sudo=$(command -v sudo)" "base64=$(command -v base64)" 'kept: \ '\'' " ! $HOME ` *'"#, None, Duration::from_secs(30), |_| {})
                .unwrap_or_else(|e| panic!("under {shell}: {e}"));
            eprintln!("under {shell}:\n{}", out.stdout);
            let lines: Vec<&str> = out.stdout.lines().collect();
            let start = lines.iter().find_map(|l| l.strip_prefix("start=")).unwrap_or_else(|| panic!("under {shell}, the line didn't run:\n{}{}", out.stdout, out.stderr));
            let path = lines.iter().find_map(|l| l.strip_prefix("path=")).unwrap();
            assert!(path.starts_with(&format!("{SYSTEM_PATH}:")), "under {shell}, the system's folders aren't first: {path}");
            if start != "none" {
                assert!(path.contains(&format!("/home/{who}/.local/bin")), "under {shell}, the account's folders went: {path}");
            }
            // (Each found in a folder of the system's: Fedora's /usr/sbin, first, is its /usr/bin.)
            for program in ["sudo", "base64"] {
                let found = lines.iter().find_map(|l| l.strip_prefix(&format!("{program}=")[..])).unwrap_or_default();
                assert!(SYSTEM_PATH.split(':').any(|folder| found == format!("{folder}/{program}")), "under {shell}, {program} is {found:?}, in no folder of the system's");
            }
            assert_eq!(lines.last(), Some(&"kept: \\ ' \" ! $HOME ` *"), "under {shell}, the line didn't arrive whole");
            let (probe, _) = inspect_host(&req, None).unwrap_or_else(|f| panic!("under {shell}, Set Up's probe failed:\n{}", said(&f)));
            assert!(probe.login_user == who && probe.passwordless_sudo, "under {shell}: {probe:?}");
            let root = runner.exec_as_root(&probe, "id -u", None, None, Duration::from_secs(30), |_| {}).unwrap();
            assert_eq!(root.stdout.trim(), "0", "under {shell}, a step as root: {root:?}");
            let ran = runner.exec("cat \"$HOME/ran\" 2>/dev/null; true", None, Duration::from_secs(30), |_| {}).unwrap();
            assert_eq!(ran.stdout.trim(), "", "under {shell}, the home's own programs ran");
            if shell == "fish" {
                let set = runner.exec("getent passwd \"$(id -un)\" | cut -d: -f7", None, Duration::from_secs(30), |_| {}).unwrap();
                assert!(set.stdout.trim().ends_with("/fish"), "the account doesn't sign in to fish: {set:?}");
            } else {
                let fish = runner.exec_as_root(&probe, &format!("usermod -s \"$(command -v fish)\" {who}"), None, None, Duration::from_secs(30), |_| {}).unwrap();
                assert_eq!(fish.exit_code, 0, "{fish:?}");
            }
            start.to_owned()
        };
        let read = look("bash");
        eprintln!("{distribution}'s bash read ~/.bashrc for SSH's command: {}", read == "bashrc");
        assert_eq!(look("fish"), "fish", "fish's start file wasn't read: the PATH set after it is shown nowhere");
    }

    /// A record of Set Up's on a host that can't be read (ARMADA-HOST-9 S-3, the lead's D), in
    /// a machine alone (`OLO_ARMADA_TEST_VM=fedora44|debian13`), where root's can be made one:
    /// a FIFO where root's record goes, and the account's own 8 GiB. Set Up's probe passes both
    /// at once, as none, and Set Up in the agents' account's mode writes root's record as a new
    /// file renamed over the FIFO. Then, root's a FIFO again, Deprovision with the data and the
    /// account to go keeps the account and /etc/olo-agent-armada, undoes nothing on a record's
    /// word, and says so once.
    #[test]
    #[ignore = "live: a VM where OLO_ARMADA_TEST_VM names one (fedora44, debian13): root's record there is made a FIFO, never here"]
    fn a_record_of_set_ups_that_cant_be_read_holds_deprovision_back_and_is_written_over() {
        let Some(distribution) = require_vm("replace the root account's Set Up record with a FIFO") else { return };
        let host = TestHost::start_vm(&distribution, "records");
        let who = host.login;
        let record = SYSTEM_RECEIPT_PATH;
        let (ok, out) = host.sh(&format!(
            "mkdir -p /etc/olo-agent-armada && mkfifo -m 0644 {record} && d=/home/{who}/.local/state/olo-armada && mkdir -p $d && truncate -s 8G $d/provision-receipt.json && chown -R {who}: /home/{who}/.local"
        ));
        assert!(ok, "the machine took no FIFO or no record of 8 GiB:\n{out}");

        let req = host.request();
        let set_up = || -> Result<SetupSuccess, SetupFailure> {
            let started = std::time::Instant::now();
            let (mut probe, _) = inspect_host(&req, None)?;
            eprintln!("Set Up's probe, both records unread: {:?}", started.elapsed());
            assert_eq!(probe.existing_receipt, None, "a record there unread isn't none to Set Up");
            probe.local_binary_path = Some(tree_daemon());
            let steps = plan_setup(&probe, &req).expect("a host that can be set up");
            execute_setup(&req, &probe, &steps, None, None, Arc::new(AtomicBool::new(false)), |_| {})
        };
        // (Its key, new to this computer as any new host's is: trusted, as the person does.)
        match set_up() {
            Err(failure) => match crate::transport::HostKey::in_error(&failure.output) {
                Some(key) => {
                    key.trust().expect("the tests' known-hosts file can be written");
                    set_up()
                }
                None => Err(failure),
            },
            done => done,
        }
        .unwrap_or_else(|f| panic!("setting the host up, root's record a FIFO, failed:\n{}", said(&f)));
        let (ok, kind) = host.sh(&format!("stat -c %F {record} && grep -c created_dedicated_user {record}"));
        assert!(ok && kind.starts_with("regular file"), "root's record isn't a file of Set Up's now: {kind}");

        let (ok, out) = host.sh(&format!("rm -f {record} && mkfifo -m 0644 {record} && id -u {DEFAULT_HOST_USER}"));
        assert!(ok, "{out}");
        let dreq = DeprovisionRequest { host_id: "test".into(), label: "Test Host".into(), target: req.target.clone(), remove_data_and_user: true };
        let started = std::time::Instant::now();
        let (dprobe, steps) = inspect_for_deprovision(&dreq, None).unwrap_or_else(|f| panic!("the host could not be looked at:\n{}", said(&f)));
        eprintln!("Deprovision's probe, both records unread: {:?}", started.elapsed());
        assert_eq!(dprobe.receipt_unread, RecordsUnread { system: true, user: true });
        let ids: Vec<&str> = steps.iter().map(|s| s.id).collect();
        assert!(!ids.contains(&"rm-dedicated-user") && !ids.contains(&"rm-system-receipt"), "the account or root's record to go: {ids:?}");
        let words = deprovision_unread(&dprobe, true).expect("Deprovision says nothing of the records");
        eprintln!("{words}");
        assert!(words.contains(record) && words.contains("Deprovision keeps the agents\u{2019} account olo-agent-armada and the folder /etc/olo-agent-armada and undoes nothing on their word"), "{words}");
        execute_deprovision(&dreq, &dprobe, &steps, None, None, Arc::new(AtomicBool::new(false)), |_| {}).unwrap_or_else(|f| panic!("removing Olo Agent Armada failed:\n{}", said(&f)));
        let (kept, out) = host.sh(&format!("id -u {DEFAULT_HOST_USER} && [ -p {record} ]"));
        assert!(kept, "the account or root's record went: {out}");
    }

    /// The app's own commands on a host are read by sh whatever shell the account signs in to
    /// (ARMADA-HOST-9 S-3), in a machine alone (`OLO_ARMADA_TEST_VM=fedora44|debian13`): the
    /// host Set Up in login mode as its account, which signs in to bash, then fish, then tcsh.
    /// Each time, every road the app takes there: its connection by QUIC's bridge and by
    /// SSH's, each with the daemon's version; the line its typing goes on; a file read from
    /// the home; Olo's helper for screens put there (sent on the command's input); Token
    /// Manager's program looked for. Once the app lets go of each, nothing of it is left running
    /// as the account (the lead's A: the shells a line is carried through end with it). (Each
    /// line went to the account's shell as written, and fish and tcsh read none of them.)
    #[test]
    #[ignore = "live: a VM where OLO_ARMADA_TEST_VM names one (fedora44, debian13): an account's shell is changed there, never here"]
    fn the_apps_own_commands_reach_the_host_whatever_the_accounts_shell() {
        use crate::transport::ArmadaConn;
        use olo_armada_proto::{Request, ResponseData};
        use std::io::{BufRead as _, Read as _};
        let Some(distribution) = require_vm("try app commands with different login shells") else { return };
        let host = TestHost::start_vm(&distribution, "app-shells");
        let who = host.login;
        let (ok, out) = host.sh(&format!(
            "for s in fish tcsh; do command -v $s >/dev/null || dnf -y -q install $s || {{ apt-get -q update && apt-get -y -q install $s; }} || exit 1; done
printf 'made-up words' > /home/{who}/greeting && chown {who}: /home/{who}/greeting"
        ));
        assert!(ok, "the machine took no fish, tcsh or file:\n{out}");

        let req = SetupRequest { mode: SetupMode::LoginUser, ..host.request() };
        let set_up = || -> Result<SetupSuccess, SetupFailure> {
            let (mut probe, _) = inspect_host(&req, None)?;
            probe.local_binary_path = Some(tree_daemon());
            let steps = plan_setup(&probe, &req).expect("a host that can be set up");
            eprintln!("set up in login mode: {}", steps.iter().map(|step| step.id).collect::<Vec<_>>().join(", "));
            execute_setup(&req, &probe, &steps, None, None, Arc::new(AtomicBool::new(false)), |_| {})
        };
        // (Its key, new to this computer as any new host's is: trusted, as the person does.)
        let done = match set_up() {
            Err(failure) => match crate::transport::HostKey::in_error(&failure.output) {
                Some(key) => {
                    key.trust().expect("the tests' known-hosts file can be written");
                    set_up()
                }
                None => Err(failure),
            },
            done => done,
        }
        .unwrap_or_else(|f| panic!("setting the host up in login mode, as {who} signing in to bash, failed:\n{}", said(&f)));
        let entry = done.host_entry;
        let place = format!("127.0.0.1:{}", host.port);
        // (Where QUIC passes under bash, it is asked to under each shell: else only SSH's road.)
        let quic = done.transport_label == "CNSA 2.0 QUIC";
        eprintln!("Set Up's own connection, {who} signing in to bash: {}", done.transport_label);

        // (What a road left running as the account once the app let go of it, a few seconds
        // given for it to end: a shell, a bridge, a `cat`, the pool's program. Not the look's
        // own, which signs in as the account too: under fish or tcsh its shell stays, under
        // bash it is sudo's.)
        let left = |road: &str, failed: &mut Vec<String>| {
            let of_a_road = |line: &&str| {
                let args = line.trim().split_once(' ').map_or("", |(_, args)| args.trim());
                if args.contains("ps -u ") {
                    return false;
                }
                let first = args.split_whitespace().next().unwrap_or("");
                let name = first.rsplit('/').next().unwrap_or(first).trim_start_matches('-');
                ["sh", "bash", "dash", "fish", "tcsh", "csh", "cat", "base64", "head"].contains(&name) || ["stdio-bridge", "quic-bridge", "olo_armada_cmd", "olo-pool-host"].iter().any(|word| args.contains(word))
            };
            let until = std::time::Instant::now() + Duration::from_secs(15);
            loop {
                let (_, out) = host.sh(&format!("ps -u {who} -o pid=,args="));
                let running: Vec<&str> = out.lines().filter(of_a_road).map(str::trim).collect();
                if running.is_empty() {
                    return;
                }
                if std::time::Instant::now() > until {
                    failed.push(format!("{road}, let go of 15 s ago, left running: {}", running.join("; ")));
                    return;
                }
                std::thread::sleep(Duration::from_millis(500));
            }
        };
        // Every road, under the shell the account signs in to now: what failed, in words.
        let roads = |shell: &str| -> Vec<String> {
            let mut failed = Vec::new();
            crate::transport::quic_forgotten(&place);
            if quic {
                match ArmadaConn::connect(&entry, &req.user) {
                    Ok((conn, ResponseData::Hello { status, .. })) if conn.transport_label() == "CNSA 2.0 QUIC" && !status.version.is_empty() => {}
                    Ok((conn, hello)) => failed.push(format!("QUIC's bridge: connected by {} instead, saying {hello:?}", conn.transport_label())),
                    Err(e) => failed.push(format!("QUIC's bridge: no connection: {e}")),
                }
                left("QUIC's bridge", &mut failed);
            }
            crate::transport::quic_barred(&place, "the test takes SSH's road");
            let conn = match ArmadaConn::connect(&entry, &req.user) {
                Ok((conn, ResponseData::Hello { status, .. })) if conn.transport_label() == "SSH Tunnel" && !status.version.is_empty() => Arc::new(conn),
                Ok((conn, hello)) => {
                    failed.push(format!("SSH's bridge: connected by {}, saying {hello:?}", conn.transport_label()));
                    return failed;
                }
                Err(e) => {
                    failed.push(format!("SSH's bridge, and with it every road after: no connection: {e}"));
                    return failed;
                }
            };
            left("SSH's bridge's request", &mut failed);
            match conn.ordered().call_reply(Request::DaemonStatus, Duration::from_secs(30)) {
                Ok(reply) if reply.ok && matches!(reply.data, Some(ResponseData::DaemonStatus(_))) => {}
                answer => failed.push(format!("the line typing goes on: {answer:?}")),
            }
            left("the line typing goes on", &mut failed);
            let file = conn.open_files(olo_armada_proto::files::FileAsk::HomeGet { path: "greeting".into() }).and_then(|stream| {
                let mut stream = std::io::BufReader::new(stream);
                let mut first = String::new();
                stream.read_line(&mut first).map_err(|e| e.to_string())?;
                let answer: olo_armada_proto::files::FileAnswer = serde_json::from_str(&first).map_err(|e| format!("{e}: {first:?}"))?;
                let mut bytes = vec![0; answer.size.min(64) as usize];
                stream.read_exact(&mut bytes).map_err(|e| format!("{e}, after {answer:?}"))?;
                Ok(String::from_utf8_lossy(&bytes).into_owned())
            });
            if file.as_deref() != Ok("made-up words") {
                failed.push(format!("a file read from the home: {file:?}"));
            }
            left("the file's stream", &mut failed);
            let shell_there = conn.shell();
            if let Err(e) = crate::screens_host::put_helper(&shell_there) {
                failed.push(format!("Olo's helper for screens put on the host: {e}"));
            }
            left("Olo's helper put", &mut failed);
            if let Err(e) = crate::transport::shell_runtime().block_on(olo_pool_ui::remote::probe(&shell_there)) {
                failed.push(format!("Token Manager's program looked for: {e}"));
            }
            left("Token Manager's look", &mut failed);
            drop((shell_there, conn));
            left("the connection by SSH", &mut failed);
            eprintln!("under {shell}: {}", if failed.is_empty() { "every road".to_owned() } else { failed.join("; ") });
            failed
        };
        let under_bash = roads("bash");
        assert!(under_bash.is_empty(), "under bash, the account's own shell, roads failed: the test is wrong, or the host:\n{}", under_bash.join("\n"));
        let mut failed = Vec::new();
        for shell in ["fish", "tcsh"] {
            let (ok, out) = host.sh(&format!("usermod -s \"$(command -v {shell})\" {who} && getent passwd {who} | cut -d: -f7"));
            assert!(ok && out.trim().ends_with(&format!("/{shell}")), "{who} doesn't sign in to {shell}: {out}");
            failed.extend(roads(shell).into_iter().map(|road| format!("under {shell}, {road}")));
        }
        assert!(failed.is_empty(), "the app's own commands on a host whose account doesn't sign in to sh:\n{}", failed.join("\n"));
    }

    /// Agents on a host Set Up let run containers run them (GO points 1 and 6 of ARMADA-HOST-9
    /// R), in a machine alone (`OLO_ARMADA_TEST_VM=fedora44|debian13`): nothing here runs
    /// podman. Set Up, its containers' step ticked, from a host with none of it; then, as the
    /// trial did, agents A and B at once each run a container, build an image, run one with no
    /// network and one with a memory limit, and leave one running; C, after both have ended,
    /// stops A's (it outlived A); the account's own login, S, stops B's and lists the same
    /// images. Each run was given the account's podman service by the daemon. A second look
    /// offers no containers' step; Set Up's record names what it changed; Deprovision, the
    /// account kept, turns the service off and says what it leaves.
    #[test]
    #[ignore = "live: a VM where OLO_ARMADA_TEST_VM names one (fedora44, debian13): podman runs there, never here"]
    fn agents_run_containers_on_a_host_set_up_to_let_them() {
        let Some(distribution) = require_vm("run Podman as the agents") else { return };
        let host = TestHost::start_vm(&distribution, "ctr");
        let req = SetupRequest { containers: true, ..host.request() };
        // (What the step is to install: what the first look found missing, by the host's
        // package manager's names. Fedora 44's image has all of it; Debian 13's none.)
        let set_up = || -> Result<(Vec<&'static str>, Vec<String>, SetupSuccess), SetupFailure> {
            let (mut probe, _) = inspect_host(&req, None)?;
            probe.local_binary_path = Some(tree_daemon());
            let steps = plan_setup(&probe, &req).expect("a host that can be set up");
            let ids = steps.iter().map(|step| step.id).collect();
            let missing = probe.pkg_manager.as_deref().map_or_else(Vec::new, |manager| container_packages(manager, &probe.containers.lacks).into_iter().map(|(_, package)| package.to_owned()).collect());
            execute_setup(&req, &probe, &steps, None, None, Arc::new(AtomicBool::new(false)), |_| {}).map(|done| (ids, missing, done))
        };
        let (planned, missing, done) = match set_up() {
            Err(failure) => match crate::transport::HostKey::in_error(&failure.output) {
                Some(key) => {
                    key.trust().expect("the tests' known-hosts file can be written");
                    set_up()
                }
                None => Err(failure),
            },
            done => done,
        }
        .unwrap_or_else(|f| panic!("setting the host up failed:\n{}", said(&f)));
        assert!(planned.contains(&"containers"), "a host with no podman was offered no containers' step: {planned:?}");
        assert!(!done.host_entry.containers_declined);
        let (again, _) = inspect_host(&req, None).unwrap_or_else(|f| panic!("the host could not be looked at again:\n{}", said(&f)));
        assert!(again.containers.ready(), "a host Set Up let run containers is found lacking: {:?}", again.containers);
        let (_, recorded) = host.sh(&format!("cat {SYSTEM_RECEIPT_PATH}"));
        let recorded: ProvisionReceipt = serde_json::from_str(&recorded).unwrap_or_else(|e| panic!("{e}: {recorded}"));
        // (Its subordinate ids: given by `useradd` where the host keeps them, else by the step.)
        assert!(recorded.enabled_podman_socket, "{recorded:?}");
        assert_eq!(recorded.installed_container_packages, missing, "the record names other packages than Set Up installed");

        // (Each run's words, to a log of its own: every step's exit, and what it was given.)
        // (Alpine by its pin, pulled for PLATFORM and taken by its metadata: on another
        // platform the log ends there with a failing step, as every step's failure is said,
        // and nothing more is run.)
        let run = r#"name=$1
dir=/home/olo-agent-armada/ctr
log=$dir/$name.log
img=@ALPINE@
platform=@PLATFORM@
step() { label=$1; shift; out=$("$@" 2>&1); code=$?; echo "$label: exit $code"; [ $code = 0 ] || printf '%s\n' "$out" | tail -n 6 | sed 's/^/    /'; }
{
  echo "CONTAINER_HOST=${CONTAINER_HOST:-none}"
  step "pull" podman pull -q --platform $platform $img
  found=$(podman image inspect --format '{{.Os}}/{{.Architecture}}' $img 2>/dev/null) || found=
  if [ "$found" != "$platform" ]; then
    echo "platform: exit 1"
    echo "    $img is ${found:-not known}, not $platform"
    echo "== end"
    exit 1
  fi
  step "run" podman run --rm --platform $platform --pull=never $img true
  mkdir -p $dir/ctx-$name && printf 'FROM %s\nRUN echo %s > /made\n' $img $name > $dir/ctx-$name/Containerfile
  step "build" podman build -q --platform $platform -t localhost/ctr-$(echo $name | tr A-Z a-z) $dir/ctx-$name
  step "no network" podman run --rm --platform $platform --pull=never --network none $img true
  step "a memory limit" podman run --rm --platform $platform --pull=never --memory 64m $img true
  case $name in
    A|B) step "left running" podman run -d --platform $platform --pull=never --name keep-$name $img sleep 600 ;;
    C) step "stopped A's" podman stop -t 2 keep-A ;;
    S) step "stopped B's" podman stop -t 2 keep-B ;;
  esac
  echo "images: $(podman images --format '{{.Repository}}' 2>&1 | sort | tr '\n' ' ')"
  echo "== end"
} > $log 2>&1
"#
        .replace("@ALPINE@", &pinned("docker.io/library/alpine:latest"))
        .replace("@PLATFORM@", PLATFORM);
        let (ok, out) = host.sh_in("mkdir -p /home/olo-agent-armada/ctr && cat > /home/olo-agent-armada/ctr/run.sh && chown -R olo-agent-armada: /home/olo-agent-armada/ctr", Some(run.as_bytes()));
        assert!(ok, "{out}");
        host.project("ctr");
        let start = |name: &str| {
            let (ok, out) = host.oa(&format!("agent add ctr {name} --cli command --cwd /home/olo-agent-armada/ctr --start -- /bin/sh /home/olo-agent-armada/ctr/run.sh {name}"));
            assert!(ok, "{name} didn't start: {out}");
        };
        let ended = |name: &str| -> String {
            let deadline = std::time::Instant::now() + Duration::from_secs(600);
            loop {
                let (_, log) = host.sh(&format!("cat /home/olo-agent-armada/ctr/{name}.log 2>/dev/null"));
                if log.contains("== end") {
                    return log;
                }
                assert!(std::time::Instant::now() < deadline, "{name} didn't end in 10 minutes:\n{log}");
                std::thread::sleep(Duration::from_secs(2));
            }
        };
        let passed = |name: &str, log: &str| {
            let failed: Vec<&str> = log.lines().filter(|l| l.contains(": exit ") && !l.ends_with(": exit 0")).collect();
            assert!(failed.is_empty(), "{name} on {distribution}:\n{log}");
        };
        start("A");
        start("B");
        let (a, b) = (ended("A"), ended("B"));
        let (_, uid) = host.sh(&format!("id -u {DEFAULT_HOST_USER}"));
        let given = format!("CONTAINER_HOST=unix:///run/user/{}/podman/podman.sock", uid.trim());
        for (name, log) in [("A", &a), ("B", &b)] {
            assert!(log.contains(&given), "{name} wasn't given the account's podman service ({given}):\n{log}");
            passed(name, log);
        }
        start("C");
        let c = ended("C");
        passed("C", &c);
        assert!(c.contains("stopped A's: exit 0"), "A's container didn't outlive A:\n{c}");
        // (The account's own login: in its home, its runtime folder and bus, no
        // CONTAINER_HOST. Not in the home of who signed in, where it may not go.)
        let (_, s) = host.sh(&format!(
            "u={DEFAULT_HOST_USER}; uid=$(id -u $u); cd /home/$u && runuser -u $u -- env -u CONTAINER_HOST XDG_RUNTIME_DIR=/run/user/$uid DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/$uid/bus /bin/sh /home/$u/ctr/run.sh S; cat /home/$u/ctr/S.log"
        ));
        passed("S", &s);
        assert!(s.contains("CONTAINER_HOST=none") && s.contains("stopped B's: exit 0") && s.contains("localhost/ctr-a") && s.contains("localhost/ctr-b"), "the account's own login doesn't share the agents' containers:\n{s}");

        // (Deprovision, the account kept: the service Set Up turned on is turned off; what it
        // installed and gave is left, and said.)
        let dreq = DeprovisionRequest { host_id: "test".into(), label: "Test Host".into(), target: host.request().target, remove_data_and_user: false };
        let (dprobe, steps) = inspect_for_deprovision(&dreq, None).unwrap_or_else(|f| panic!("the host could not be looked at:\n{}", said(&f)));
        assert!(steps.iter().any(|s| s.id == "disable-podman-socket"), "{:?}", steps.iter().map(|s| s.id).collect::<Vec<_>>());
        // (What it leaves is said where Set Up installed or gave something, each package by
        // name, and nothing is said where it did neither: Fedora's image has all of it.)
        let leaves = deprovision_leaves(&dprobe, false);
        if missing.is_empty() && !recorded.added_subids {
            assert_eq!(leaves, None, "Deprovision says it leaves what Set Up never installed or gave");
        } else {
            assert!(leaves.as_deref().is_some_and(|left| missing.iter().all(|p| left.contains(p.as_str()))), "Deprovision doesn't say it leaves {missing:?}: {leaves:?}");
        }
        execute_deprovision(&dreq, &dprobe, &steps, None, None, Arc::new(AtomicBool::new(false)), |_| {}).unwrap_or_else(|f| panic!("removing Olo Agent Armada failed:\n{}", said(&f)));
        let (off, why) = host.sh(&format!("[ ! -e /home/{DEFAULT_HOST_USER}/.config/systemd/user/sockets.target.wants/podman.socket ] && command -v podman"));
        assert!(off, "the service is still on, or podman was removed: {why}");
    }

    /// Removing Olo Agent Armada from a host it was set up on, with an agent at work there,
    /// leaves the host as it was found: the daemon and its agent ended, its service, `oa`,
    /// the shell it installed, the account and its home gone; who signed in still signs
    /// in, a second look finds nothing left to remove, and the host can be set up again.
    /// (Nothing ran the removal against a real host: a step that fails there leaves an
    /// account and a daemon running behind the word "removed".)
    #[test]
    #[ignore = "live: a Fedora host in a container (podman), set up over SSH"]
    fn armada_removed_from_a_host_leaves_it_as_it_was_found() {
        let host = TestHost::start("remove");
        host.set_up().unwrap_or_else(|f| panic!("setting the host up failed:\n{}", said(&f)));
        host.project("scratch");
        let (started, out) = host.oa("agent add scratch shell --cli command --cwd /home/olo-agent-armada --start");
        assert!(started, "{out}");

        let req = DeprovisionRequest { host_id: "test".into(), label: "Test Host".into(), target: host.request().target, remove_data_and_user: true };
        let look = |what: &str| inspect_for_deprovision(&req, None).unwrap_or_else(|f| panic!("{what}:\n{}", said(&f)));
        let (probe, steps) = look("the host could not be looked at");
        assert!(!steps.is_empty(), "a host just set up has nothing to remove: {probe:#?}");
        let removed = execute_deprovision(&req, &probe, &steps, None, None, Arc::new(AtomicBool::new(false)), |_| {}).unwrap_or_else(|f| panic!("removing Olo Agent Armada failed:\n{}", said(&f)));
        assert!(removed.removed_daemon_or_cli && removed.removed_dedicated_user, "{removed:?}");

        let (gone, left) = host.sh(&format!(
            "for f in {INSTALL_BIN_PATH} {INSTALL_CLI_PATH} {BRUSH} /etc/systemd/system/olo-armadad.service /home/{DEFAULT_HOST_USER} /etc/sudoers.d/{DEFAULT_HOST_USER}; do [ -e \"$f\" ] && {{ echo \"left: $f\"; exit 1; }}; done; id {DEFAULT_HOST_USER} >/dev/null 2>&1 && {{ echo 'left: the account'; exit 1; }}; pgrep -x olo-armadad >/dev/null && {{ echo 'left: a daemon running'; exit 1; }}; exit 0"
        ));
        assert!(gone, "removing Olo Agent Armada left something on the host: {left}");
        let (_, again) = look("who signed in can no longer look at the host");
        assert!(again.is_empty(), "a host Olo Agent Armada was removed from is offered steps again: {:?}", again.iter().map(|step| step.id).collect::<Vec<_>>());

        host.set_up().unwrap_or_else(|f| panic!("setting the host up after removing Olo Agent Armada failed:\n{}", said(&f)));
        host.answering("the daemon doesn’t answer on the host set up again");
    }

    /// A host as the build of 2026-12-04 left it (the account, a `~/.local` that is root's, a
    /// service restarting a daemon that can't start) is mended by setting it up again: what
    /// Try Again does.
    #[test]
    #[ignore = "live: a Fedora host in a container (podman), set up over SSH"]
    fn a_host_whose_daemon_could_not_start_is_mended_by_setting_it_up_again() {
        let host = TestHost::start("mend");
        host.with_account_and_daemon();
        let unit = "[Service]\nUser=olo-agent-armada\nEnvironment=HOME=/home/olo-agent-armada\nExecStart=/usr/local/bin/olo-armadad daemon\nRestart=on-failure\nRestartSec=2\n[Install]\nWantedBy=multi-user.target\n";
        let (ok, out) = host.sh(&format!(
            "install -d -o olo-agent-armada -g olo-agent-armada -m 0755 /home/olo-agent-armada/.local/bin && printf '%s' '{unit}' > /etc/systemd/system/olo-armadad.service && systemctl daemon-reload && systemctl enable --now olo-armadad.service && sleep 1"
        ));
        assert!(ok, "{out}");
        assert_eq!(host.daemon_pid(), None, "the host was not left broken: its daemon answers");

        host.set_up().unwrap_or_else(|f| panic!("setting the broken host up again failed:\n{}", said(&f)));
        host.answering("the daemon still does not answer");
    }

    /// When the daemon can't start for a reason setting up doesn't mend (here a file where its
    /// state folder goes), the step that starts it is the one that fails, and what the wizard
    /// shows of its output (the last eight lines) has the daemon's own words and what its
    /// service is doing. (It used to pass, the unit being "active" between two restarts, and
    /// the next step then said "cannot connect" fifteen times.) The service then gives the
    /// daemon up (it was restarted every two seconds for good), and once what stood in its
    /// way is gone, setting up again starts it at once: a unit that hit its start limit
    /// refuses a start for two minutes unless its count is cleared.
    #[test]
    #[ignore = "live: a Fedora host in a container (podman), set up over SSH"]
    fn a_daemon_that_cannot_start_fails_the_step_that_starts_it_in_its_own_words() {
        let host = TestHost::start("words");
        host.with_account_and_daemon();
        let (ok, out) =
            host.sh("install -d -o olo-agent-armada -g olo-agent-armada /home/olo-agent-armada/.local /home/olo-agent-armada/.local/state && touch /home/olo-agent-armada/.local/state/olo-armada");
        assert!(ok, "{out}");

        let failure = host.set_up().expect_err("a host whose daemon can't start was said to be set up");
        assert!(failure.title.contains("Install and start olo-armadad.service"), "another step failed:\n{}", said(&failure));
        let shown: Vec<&str> = failure.output.trim().lines().rev().take(8).collect();
        assert!(
            shown.iter().any(|l| l.contains("cannot create its state folder /home/olo-agent-armada/.local/state/olo-armada")),
            "the daemon's own words are not in what is shown:\n{}",
            said(&failure)
        );
        assert!(shown.iter().any(|l| l.contains("olo-armadad.service is ")), "what the service is doing is not in what is shown:\n{}", said(&failure));

        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        while !host.sh("systemctl is-failed olo-armadad.service").0 {
            assert!(
                std::time::Instant::now() < deadline,
                "the service still restarts a daemon that can't start: {}",
                host.sh("systemctl show olo-armadad.service -p ActiveState -p SubState -p NRestarts").1
            );
            std::thread::sleep(Duration::from_millis(500));
        }
        let (ok, out) = host.sh("rm -f /home/olo-agent-armada/.local/state/olo-armada");
        assert!(ok, "{out}");
        host.set_up().unwrap_or_else(|f| panic!("setting the host up again, what stood in the daemon's way gone, failed:\n{}", said(&f)));
        host.answering("the daemon still does not answer");
    }

    /// The switch to a new build, where the daemon holds upgrades: the page's well says the
    /// hold in words (till when, read as a time; its holder's reason; what ends it), never
    /// the answer's JSON lines; where nothing holds it and it still runs another build, the
    /// build it runs. (It said `"error": null` and the hold's milliseconds, 2026-12-08.)
    #[test]
    fn the_switch_says_a_daemons_hold_in_words() {
        let fakes = Fakes::new("hold", &[("systemctl", "exit 0"), ("journalctl", "exit 0"), ("sleep", "exit 0"), ("id", "echo 1000")]);
        let dir = fakes.0.clone();
        fakes.set("oa", &format!("cat '{}'", dir.join("status.json").display()));
        fakes.link(&["cat", "env", "grep", "sed", "head", "tail", "date"]);
        let running = "7e7b".repeat(16);
        // (As `oa status --json` prints a held daemon's answer, but for its other fields.)
        let answer = |until_ms: i64, reason: Option<&str>| {
            serde_json::to_string_pretty(&serde_json::json!({
                "id":1, "ok":true, "error":null, "error_code":null,
                "data":{"kind":"daemon_status","data":{
                    "build_sha256":running, "upgrade_hold_until":until_ms, "upgrade_hold_reason":reason, "trees":0
                }}
            }))
            .unwrap()
        };
        let script = render_step_script(&StepAction::ReloadDaemon { target_user: "sam".into(), as_dedicated: false, sha256_hex: "ab".repeat(32), restart: false }, true, false)
            .replace(&format!("'{INSTALL_CLI_PATH}'"), &format!("'{}'", dir.join("oa").display()));
        let switch = |until_ms: i64, reason: Option<&str>| {
            std::fs::write(dir.join("status.json"), answer(until_ms, reason)).unwrap();
            let out = fakes.run(&script);
            assert!(!out.status.success(), "the switch passed with the daemon on another build");
            format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
                .lines()
                .map(|line| said_of_the_account(line).unwrap_or_else(|| line.to_owned()))
                .collect::<Vec<_>>()
                .join("\n")
        };
        let now_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as i64;

        let held = now_ms + 3_600_000;
        let reason = r#"the lead's "release" at 14:30 in builds\current\next"#;
        let said = switch(held, Some(reason));
        let first = said.lines().next().unwrap_or_default();
        assert!(first.starts_with("olo-armadad holds upgrades until ") && first.contains(" UTC on 20") && first.ends_with(&format!(", saying: {reason}.")), "{said}");
        assert!(said.contains(&format!("as the daemon's account: {INSTALL_CLI_PATH} daemon unhold")), "{said}");
        assert!(!said.contains("null") && !said.contains(&held.to_string()), "{said}");

        let no_reason = switch(held, None);
        assert!(no_reason.starts_with("olo-armadad holds upgrades until ") && !no_reason.contains("saying") && !no_reason.contains("null"), "{no_reason}");

        // (A hold past, and the daemon on another build all the same: the build it runs.)
        let said = switch(now_ms - 60_000, Some(reason));
        assert!(said.starts_with("olo-armadad is not running the new build. Its answer:\n") && said.contains(&format!("\"build_sha256\": \"{running}\"")), "{said}");
        assert!(!said.contains("holds upgrades") && !said.contains("null"), "{said}");
        assert!(fakes.calls().iter().any(|c| c == "systemctl --user reload olo-armadad.service"), "{:?}", fakes.calls());
    }

    /// The daemons of v2026.12.16 to v2027.01.01 refuse every new build once Account Pool has
    /// lost track of a run. Set Up restarts such a daemon where nothing runs under it, asks
    /// where an agent or a job does, and never restarts one that refused for another reason.
    /// (Set Up failed there, and only a restart by hand brought the new build in.)
    #[test]
    fn a_daemon_that_cannot_switch_is_restarted_unasked_only_where_nothing_runs() {
        let (old, new) = ("7e7b".repeat(16), "ab".repeat(32));
        let fakes = Fakes::new("restart", &[("sleep", "exit 0"), ("id", "echo 1000")]);
        let dir = fakes.0.clone();
        let at = |name: &str| dir.join(name).display().to_string();
        fakes.set("oa", &format!("cat '{}'", at("status.json")));
        // (Without the daemon's process and a time it shows what an earlier daemon wrote.)
        fakes.set("journalctl", &format!("case \"$*\" in\n  *\"_PID=$(cat '{}') --since @\"*) cat '{}' ;;\n  *) cat '{}' ;;\nesac", at("pid"), at("journal"), at("earlier")));
        fakes.set("systemctl", &format!("case \"$*\" in\n  *MainPID*) cat '{}' ;;\n  *' restart '*) echo '\"build_sha256\": \"{new}\"' > '{}' ;;\nesac", at("pid"), at("status.json")));
        fakes.link(&["cat", "env", "grep", "sed", "head", "tail", "date"]);
        let mut alone = Command::new("sleep").arg("600").spawn().unwrap();
        // (This test's own process has a child while the script runs.)
        let (idle, busy) = (alone.id(), std::process::id());
        let lost = "The daemon could not prepare the update. Keeping the running daemon. \x1b[3mwhy\x1b[0m\x1b[2m=\x1b[0mAccount Pool cannot verify this program's current runs.";
        let other = "Account Pool needs a compatible daemon. Keeping the running daemon.";
        let line = |said: &str| format!("\x1b[33m WARN\x1b[0m \x1b[2molo_armadad::server\x1b[0m\x1b[2m:\x1b[0m {said}\n");
        std::fs::write(dir.join("earlier"), line(lost)).unwrap();
        let switch = |agents: usize, pid: u32, why: &str, restart: bool| {
            std::fs::write(dir.join("status.json"), format!("{{\n  \"build_sha256\": \"{old}\",\n  \"live_agents\": {agents}\n}}\n")).unwrap();
            std::fs::write(dir.join("pid"), pid.to_string()).unwrap();
            std::fs::write(dir.join("journal"), line(why)).unwrap();
            let _ = std::fs::remove_file(dir.join("calls"));
            let step = StepAction::ReloadDaemon { target_user: "sam".into(), as_dedicated: false, sha256_hex: new.clone(), restart };
            let out = fakes.run(&render_step_script(&step, true, false).replace(&format!("'{INSTALL_CLI_PATH}'"), &format!("'{}'", at("oa"))));
            let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
            let ended = step_ended(&step, ExecOutput { exit_code: out.status.code().unwrap() as u32, stdout: text(&out.stdout), stderr: text(&out.stderr) });
            let calls = fakes.calls();
            let asked_to = |verb: &str| calls.iter().any(|c| *c == format!("systemctl --user {verb} olo-armadad.service"));
            (ended.map_err(|(_, said)| said), asked_to("reload"), asked_to("restart"))
        };
        let (alone_there, agents, job) = (switch(0, idle, lost, false), switch(2, idle, lost, false), switch(0, busy, lost, false));
        let (agreed, refused) = (switch(2, idle, lost, true), switch(0, idle, other, false));
        alone.kill().unwrap();
        alone.wait().unwrap();
        assert_eq!(alone_there, (Ok(Ended::Done), true, true), "nothing runs under it");
        assert_eq!(agents, (Ok(Ended::AsksRestart(2)), true, false), "two agents run under it");
        assert_eq!(job, (Ok(Ended::AsksRestart(0)), true, false), "only a job runs under it");
        assert_eq!(agreed, (Ok(Ended::Done), false, true), "the person agreed");
        let (why, _, restarted) = refused;
        assert!(!restarted && why.as_ref().is_err_and(|said| said.lines().last() == Some(other)), "it refused for another reason: {why:?}");
    }

    /// The commands a script under test may run: fakes alone, in a folder that is the
    /// script's whole PATH, so a command nobody faked isn't found and can't act on the
    /// computer the test runs on. That isn't always loud: where the script hides a
    /// command's errors and goes on (`loginctl … 2>/dev/null || true`), nothing is said,
    /// and what shows it is the test's own check of `calls`, which holds only what the
    /// fakes were asked; `run` fails a test where the shell does say "not found". (With
    /// the fakes put before the computer's PATH, the remove-the-account script's real
    /// `loginctl disable-linger` turned off the lingering of the account the tests ran
    /// as, at every run of them, and that account's agents lost their sockets when its
    /// last login ended: 2026-12-08.) Each fake writes how it was called to `calls`, in
    /// order.
    struct Fakes(crate::test_dir::TestDir);

    impl Fakes {
        fn new(name: &str, fakes: &[(&str, &str)]) -> Self {
            let made = Self(crate::test_dir::TestDir::new(name));
            for (fake, body) in fakes {
                made.set(fake, body);
            }
            made
        }

        /// Fake `fake`: once it has written how it was called, `body` (the shell's
        /// builtins and the other fakes alone).
        fn set(&self, fake: &str, body: &str) {
            use std::os::unix::fs::PermissionsExt;
            let p = self.0.join(fake);
            std::fs::write(&p, format!("#!/bin/sh\nprintf '%s\\n' \"{fake} $*\" >> '{}'\n{body}\n", self.0.join("calls").display())).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        /// `script` run by `/bin/sh`, its PATH the fakes alone.
        fn run(&self, script: &str) -> std::process::Output {
            // Even shell builtins and redirections must stay in the test's tree.
            let root = self.0.join("root");
            std::fs::create_dir_all(&root).unwrap();
            let script = script.replace("/dev/null", "./null").replace("/run/user/$(id -u)", "./run/user/$(id -u)").replace(LINGER_DIR, "./linger");
            let out = Command::new("/bin/sh").arg("-c").arg(script).current_dir(&root).env("PATH", &*self.0).env("XDG_RUNTIME_DIR", &root).output().unwrap();
            let said = String::from_utf8_lossy(&out.stderr);
            assert!(!said.contains("not found"), "the script ran a command the test didn't fake: {said}");
            out
        }

        /// The computer's own `tools`, linked in where a script needs them: only ones that
        /// read and print (`cat`, `grep`, `sed`, `head`, `tail`, `date`), never one that
        /// changes anything. (Not written to `calls`.)
        fn link(&self, tools: &[&str]) {
            let path = std::env::var_os("PATH").unwrap_or_default();
            for tool in tools {
                let found = std::env::split_paths(&path).map(|d| d.join(tool)).find(|p| p.is_file()).unwrap_or_else(|| panic!("{tool} isn't on this computer's PATH"));
                std::os::unix::fs::symlink(&found, self.0.join(tool)).unwrap();
            }
        }

        fn calls(&self) -> Vec<String> {
            std::fs::read_to_string(self.0.join("calls")).unwrap_or_default().lines().map(str::to_owned).collect()
        }
    }

    #[test]
    fn verify_clean_script_fails_when_system_unit_still_active() {
        // (The daemon's program at a place of the test's own: the computer's own
        // /usr/local/bin/olo-armadad, where it has one, made the script fail whatever the
        // fakes said, and its passing road was never tried there.)
        let fakes = Fakes::new("verify", &[("id", "echo 1000"), ("systemctl", "if [ \"$1\" = \"--user\" ]; then exit 3; fi\nexit 0")]);
        let binary = fakes.0.join("olo-armadad");
        let script = render_deprovision_script(&DeprovisionAction::VerifyClean { expect_user_removed: false, dedicated_user: "olo-test-gone".into(), binary: binary.display().to_string() }, false);
        // The system's unit active, the account's not, the program gone: it fails, saying so.
        let out = fakes.run(&script);
        assert!(!out.status.success(), "VerifyClean MUST fail when system olo-armadad.service is active (stdout={}, stderr={})", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(String::from_utf8_lossy(&out.stderr).contains("system olo-armadad.service still active"), "{}", String::from_utf8_lossy(&out.stderr));

        // Both inactive and the program gone: it passes.
        fakes.set("systemctl", "exit 3");
        let out_clean = fakes.run(&script);
        assert!(out_clean.status.success(), "VerifyClean should pass when inactive & binary absent (stderr={})", String::from_utf8_lossy(&out_clean.stderr));

        // The program still there: it fails, naming it.
        std::fs::write(&binary, "").unwrap();
        let out_left = fakes.run(&script);
        assert!(!out_left.status.success() && String::from_utf8_lossy(&out_left.stderr).contains(&format!("{} still exists", binary.display())), "{}", String::from_utf8_lossy(&out_left.stderr));
    }

    #[test]
    fn remove_dedicated_user_script_fails_when_userdel_fails() {
        // (An account that is nobody's: nothing here reaches the computer's own commands,
        // and a name of no account harms none if something ever does.)
        let fakes = Fakes::new(
            "userdel",
            &[
                ("loginctl", "exit 0"),
                ("id", "echo 999"),
                ("pkill", "exit 0"),
                ("sleep", "exit 0"),
                ("userdel", "echo 'userdel: user olo-test-gone is currently used by process 42' >&2\nexit 8"),
            ],
        );
        let script = render_deprovision_script(&DeprovisionAction::RemoveDedicatedUser { user: "olo-test-gone".into(), delete_home: true }, false);
        // The Vault script assigns its paths before checking them with [ -e ].
        // A fake PATH alone still let the shell find this computer's Vault.
        let out = fakes.run(&script.replace("=/", "=./"));
        assert_eq!(out.status.code(), Some(8), "RemoveDedicatedUser must return userdel's failure: {}", String::from_utf8_lossy(&out.stderr));
        // (Its lingering turned off before it goes: its own services end with it.)
        let calls = fakes.calls();
        let at = |call: &str| calls.iter().position(|c| c == call);
        let (unlingered, removed) = (at("loginctl disable-linger olo-test-gone"), at("userdel -r olo-test-gone"));
        assert!(unlingered.is_some() && removed.is_some() && unlingered < removed, "lingering is turned off before the account is removed: {calls:?}");
    }

    #[test]
    fn the_lingering_step_waits_for_logind_and_says_in_words_where_lingering_doesnt_come() {
        // (Its places the test's own: systemd's booted mark, the linger folder and the
        // runtime folders; the account a made-up one. The clock a fake that moves 30 s a
        // reading, so 90 s are three tries.)
        let fakes = Fakes::new("linger", &[("id", "echo 4000001"), ("sleep", "exit 0")]);
        let (booted, lingers, runs) = (fakes.0.join("booted"), fakes.0.join("linger"), fakes.0.join("run-user"));
        std::fs::create_dir_all(&booted).unwrap();
        std::fs::create_dir_all(&lingers).unwrap();
        let counter = |name: &str| format!("f='{}'; n=0; [ -e \"$f\" ] && read n < \"$f\"; echo $((n + 1)) > \"$f\"", fakes.0.join(name).display());
        fakes.set("date", &format!("f='{}'; n=0; [ -e \"$f\" ] && read n < \"$f\"; echo \"$n\"; echo $((n + 30)) > \"$f\"", fakes.0.join("clock").display()));
        let logind = |answers_after: u32, makes_file: bool| {
            let _ = std::fs::remove_file(fakes.0.join("calls"));
            let _ = std::fs::remove_file(fakes.0.join("clock"));
            let _ = std::fs::remove_file(fakes.0.join("tries"));
            let _ = std::fs::remove_file(lingers.join("olo-test-linger"));
            let make = if makes_file { format!(": > '{}'/\"$2\"", lingers.display()) } else { ":".to_owned() };
            fakes.set("loginctl", &format!("case \"$1\" in\n  list-users) {}; [ \"$n\" -ge {answers_after} ];;\n  enable-linger) {make};;\nesac", counter("tries")));
        };
        let script = render_step_script(&StepAction::EnableUserLinger { user: "olo-test-linger".into() }, false, false)
            .replace(SYSTEMD_BOOTED, &booted.display().to_string())
            .replace(LINGER_DIR, &lingers.display().to_string())
            .replace("/run/user/", &format!("{}/", runs.display()));
        let said = |out: &std::process::Output| format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        let fix = "its agents and services would end with its last login. Run `sudo loginctl enable-linger olo-test-linger` on the host, then Set Up again.";

        // A logind that answers late (a machine just booted): waited for, and lingering on.
        fakes.set("systemctl", "[ \"$*\" = \"show -p LoadState --value systemd-logind.service\" ] && echo loaded");
        logind(2, true);
        let out = fakes.run(&script);
        assert!(out.status.success() && lingers.join("olo-test-linger").exists(), "{}", said(&out));
        let asked: Vec<String> = fakes.calls().into_iter().filter(|c| c.starts_with("loginctl")).collect();
        assert_eq!(asked, ["loginctl list-users", "loginctl list-users", "loginctl list-users", "loginctl enable-linger olo-test-linger"]);

        // One that never answers: not "no logind", but the step failing, in words, at the bound.
        logind(u32::MAX, true);
        let out = fakes.run(&script);
        assert!(!out.status.success(), "{}", said(&out));
        assert!(said(&out).contains(&format!("logind didn't answer in {LOGIND_WAIT_SECS} seconds, so lingering couldn't be turned on for olo-test-linger: {fix}")), "{}", said(&out));
        assert!(!fakes.calls().iter().any(|c| c.starts_with("loginctl enable-linger")), "{:?}", fakes.calls());

        // One that answers, and lingering not on after: the step fails, saying what to run.
        logind(0, false);
        let out = fakes.run(&script);
        assert!(!out.status.success() && said(&out).contains(&format!("Lingering didn't turn on for olo-test-linger: {fix}")), "{}", said(&out));

        // A host with no logind (not booted by systemd; or its unit masked): said once, and on.
        for no_logind in ["masked", "not booted by systemd"] {
            logind(0, true);
            if no_logind == "masked" {
                fakes.set("systemctl", "echo masked");
            } else {
                fakes.set("systemctl", "echo loaded");
                std::fs::remove_dir(&booted).unwrap();
            }
            let out = fakes.run(&script);
            assert!(out.status.success() && said(&out).contains("This host has no logind: nothing ends olo-test-linger's services when a login ends."), "{no_logind}: {}", said(&out));
            assert!(!fakes.calls().iter().any(|c| c.starts_with("loginctl")), "{no_logind}: {:?}", fakes.calls());
        }
    }

    #[test]
    fn an_agents_account_that_doesnt_linger_is_set_up_again_and_its_receipt_says_set_up_turned_it_on() {
        let req = sample_req(SetupTarget::Remote { address: "sam@203.0.113.7".into(), auth: SshAuth::Auto }, SetupMode::DedicatedUser);
        let mut probe = sample_probe(false);
        probe.dedicated_user_exists = true;
        probe.dedicated_key_authorized = true;
        // Its account there, its key in, lingering on: its step isn't offered.
        let steps = plan_setup(&probe, &req).unwrap();
        assert!(!steps.iter().any(|s| s.id == "dedicated-user"), "{:?}", steps.iter().map(|s| s.id).collect::<Vec<_>>());
        assert!(!merge_provision_receipt(None, &probe, &req, &steps).enabled_dedicated_linger);
        // Lingering off: offered again, and the receipt says set-up turned it on, kept so after.
        probe.dedicated_linger = false;
        let steps = plan_setup(&probe, &req).unwrap();
        assert!(steps.iter().any(|s| s.id == "dedicated-user"), "{:?}", steps.iter().map(|s| s.id).collect::<Vec<_>>());
        let receipt = merge_provision_receipt(None, &probe, &req, &steps);
        assert!(receipt.enabled_dedicated_linger);
        probe.dedicated_linger = true;
        assert!(merge_provision_receipt(Some(&receipt), &probe, &req, &plan_setup(&probe, &req).unwrap()).enabled_dedicated_linger);
    }

    #[test]
    fn removal_puts_the_agents_accounts_lingering_back_only_where_set_up_turned_it_on() {
        // (As a receipt from before 2026-12-08 is on a host: no word of the account's lingering.)
        let before: ProvisionReceipt = serde_json::from_str(
            r#"{"mode":"dedicated","target_user":"olo-agent-armada","created_dedicated_user":false,"installed_sudoers":false,"enabled_linger":false,"installed_usr_local_bin":true,"installed_quic_wrapper":true,"installed_system_unit":true,"installed_user_unit":false}"#,
        )
        .unwrap();
        let turned_on = ProvisionReceipt { enabled_dedicated_linger: true, ..before.clone() };
        let plan = |receipt: &ProvisionReceipt, remove_data_and_user: bool| {
            let probe = DeprovisionProbe {
                receipt_unread: RecordsUnread::default(),
                limits_ours: LimitsOurs::default(),
                is_local: false,
                os: "Linux".into(),
                arch: "x86_64".into(),
                distro: "Fedora Linux 44".into(),
                login_user: "sam".into(),
                login_home: "/home/sam".into(),
                is_root: false,
                has_sudo: true,
                passwordless_sudo: true,
                has_system_unit: true,
                has_template_unit: false,
                system_unit_active: true,
                has_user_unit: false,
                user_unit_active: false,
                has_usr_local_armadad: true,
                has_usr_local_of: false,
                has_user_quic_wrapper: false,
                has_user_oa_link: false,
                has_user_state_dir: false,
                has_vault_service: false,
                dedicated_user_exists: true,
                has_dedicated_sudoers: false,
                dedicated_sudoers_by_hand: false,
                has_system_receipt_dir: true,
                linger_enabled: false,
                rex_detected: false,
                receipt: Some(receipt.clone()),
            };
            let req = DeprovisionRequest { host_id: "h1".into(), label: "build-server".into(), target: SetupTarget::Remote { address: "sam@203.0.113.7".into(), auth: SshAuth::Auto }, remove_data_and_user };
            plan_deprovision(&probe, &req).unwrap()
        };
        let undoes = |steps: &[DeprovisionStep]| steps.iter().find(|s| s.id == "disable-dedicated-linger").map(|s| s.preview_cmd.clone());
        // A receipt from before: the account kept (its data kept; or not set-up's to remove),
        // and its lingering left as it is.
        assert_eq!(undoes(&plan(&before, false)), None);
        assert_eq!(undoes(&plan(&before, true)), None);
        // Set-up turned it on, and the account is kept: put back off, for that account alone.
        assert!(undoes(&plan(&turned_on, false)).is_some_and(|cmd| cmd.contains("loginctl disable-linger 'olo-agent-armada'")));
        assert!(!plan(&turned_on, false).iter().any(|s| s.id == "disable-linger"), "the login's lingering is not set-up's here");
        // The account set-up made, removed: its lingering goes with it (the removal's own script).
        let made = ProvisionReceipt { created_dedicated_user: true, ..turned_on.clone() };
        let steps = plan(&made, true);
        assert_eq!(undoes(&steps), None);
        assert!(steps.iter().any(|s| s.id == "rm-dedicated-user"));
    }

    /// The removal's lingering step leaves an account's lingering on where Olo Rex's or the
    /// Token Manager's own services run as it (they would end with its last login), and turns
    /// it off where none does. (The agents' account's, kept, was turned off whatever ran as
    /// it, where the login's was kept for Rex.)
    #[test]
    fn removal_keeps_an_accounts_lingering_that_rex_runs_by() {
        let script = render_deprovision_script(&DeprovisionAction::DisableUserLinger { user: "olo-agent-armada".into() }, false);
        for active in ["rex.service", "olo-pool.service", ""] {
            let kept = !active.is_empty();
            let service = format!(r#"if [ "$3" = "{active}" ]; then echo active; exit 0; fi; echo inactive; exit 3"#);
            let fakes = Fakes::new(
                "rex-linger",
                &[("id", "echo 1001"), ("runuser", "shift 3; exec \"$@\""), ("env", "shift 2; exec \"$@\""), ("timeout", "shift 3; exec \"$@\""), ("systemctl", &service), ("loginctl", "exit 0")],
            );
            // Start with lingering enabled. With no marker this is a
            // retry, which can finish without asking the user manager.
            let dir = fakes.0.join("root/linger");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("olo-agent-armada"), "").unwrap();
            let out = fakes.run(&script);
            assert_eq!(out.status.success(), !kept, "{}", String::from_utf8_lossy(&out.stderr));
            let calls = fakes.calls();
            assert!(calls.iter().any(|c| c.starts_with("runuser -u olo-agent-armada -- env XDG_RUNTIME_DIR=/run/user/1001 ")), "{calls:?}");
            assert!(calls.iter().any(|c| c == "systemctl --user is-active rex.service"), "{calls:?}");
            assert_eq!(calls.iter().any(|c| c == "systemctl --user is-active olo-pool.service"), active != "rex.service", "{calls:?}");
            assert_eq!(calls.iter().any(|c| c == "loginctl disable-linger olo-agent-armada"), !kept, "active service {active:?}, calls {calls:?}");
            assert_eq!(String::from_utf8_lossy(&out.stdout).contains("Lingering kept: Olo Rex or Token Manager runs as this account."), kept);
        }
    }

    #[test]
    fn deprovision_warns_when_deleting_user_data_also_deletes_the_legacy_vault() {
        let warning = |records: &str, remove_data_and_user| {
            let probe = parse_deprovision_probe(&format!("OS=Linux\nUSER=dana\nHOME=/home/dana\nHAS_SUDO=1\nUSR_UNIT=1\nUSR_STATE=1\n{records}"), false);
            let req = DeprovisionRequest {
                host_id: "box".into(),
                label: "build-box".into(),
                target: SetupTarget::Remote { address: "dana@build-box.invalid".into(), auth: SshAuth::Auto },
                remove_data_and_user,
            };
            probe.vault_warning(&plan_deprovision(&probe, &req).unwrap())
        };
        assert_eq!(warning("DED_USER=1\nVAULT_SERVICE=1", true), Some(VaultWarning::DeleteAccount));
        assert_eq!(warning("VAULT_SERVICE=1", true), Some(VaultWarning::KeepService));
        assert_eq!(warning("", true), Some(VaultWarning::DeleteState));
        assert_eq!(warning("", false), None);
    }

    #[test]
    fn deprovision_undoes_dedicated_install_and_preserves_rex_linger() {
        let probe = DeprovisionProbe {
            receipt_unread: RecordsUnread::default(),
            limits_ours: LimitsOurs::default(),
            is_local: false,
            os: "Linux".into(),
            arch: "x86_64".into(),
            distro: "Ubuntu 24.04.2 LTS".into(),
            login_user: "sam".into(),
            login_home: "/home/sam".into(),
            is_root: false,
            has_sudo: true,
            passwordless_sudo: true,
            has_system_unit: true,
            has_template_unit: true,
            system_unit_active: true,
            has_user_unit: false,
            user_unit_active: false,
            has_usr_local_armadad: true,
            has_usr_local_of: true,
            has_user_quic_wrapper: false,
            has_user_oa_link: false,
            has_user_state_dir: false,
            has_vault_service: false,
            dedicated_user_exists: true,
            has_dedicated_sudoers: true,
            dedicated_sudoers_by_hand: false,
            has_system_receipt_dir: true,
            linger_enabled: true,
            rex_detected: true,
            receipt: Some(ProvisionReceipt {
                mode: "dedicated".into(),
                target_user: DEFAULT_HOST_USER.into(),
                created_dedicated_user: true,
                installed_sudoers: true,
                enabled_linger: false,
                installed_usr_local_bin: true,
                installed_quic_wrapper: true,
                installed_system_unit: true,
                installed_user_unit: false,
                installed_brush: false,
                enabled_dedicated_linger: false,
                installed_container_packages: Vec::new(),
                added_subids: false,
                enabled_podman_socket: false,
                raised_kernel_limits: false,
                raised_manager_limits: false,
                raised_signin_limits: false,
                other_packages: 0,
            }),
        };
        let req = DeprovisionRequest {
            host_id: "h1".into(),
            label: "build-server".into(),
            target: SetupTarget::Remote { address: "sam@203.0.113.7".into(), auth: SshAuth::Auto },
            remove_data_and_user: true,
        };
        let steps = plan_deprovision(&probe, &req).unwrap();
        let ids: Vec<&str> = steps.iter().map(|s| s.id).collect();
        assert_eq!(ids, vec!["rm-system-service", "rm-system-binaries", "rm-sudoers", "rm-dedicated-user", "rm-system-receipt", "verify-clean"]);
        // Never disables linger when Olo Rex is present!
        assert!(!ids.contains(&"disable-linger"));
    }

    #[test]
    fn deprovision_keeping_user_preserves_receipt_so_later_deprovision_still_removes_it() {
        let receipt = ProvisionReceipt {
            mode: "dedicated".into(),
            target_user: DEFAULT_HOST_USER.into(),
            created_dedicated_user: true,
            installed_sudoers: false,
            enabled_linger: false,
            installed_usr_local_bin: true,
            installed_quic_wrapper: true,
            installed_system_unit: true,
            installed_user_unit: false,
            installed_brush: false,
            enabled_dedicated_linger: false,
            installed_container_packages: Vec::new(),
            added_subids: false,
            enabled_podman_socket: false,
            raised_kernel_limits: false,
            raised_manager_limits: false,
            raised_signin_limits: false,
            other_packages: 0,
        };
        let mut dprobe = DeprovisionProbe {
            receipt_unread: RecordsUnread::default(),
            limits_ours: LimitsOurs::default(),
            is_local: false,
            os: "Linux".into(),
            arch: "x86_64".into(),
            distro: "Ubuntu 24.04.2 LTS".into(),
            login_user: "sam".into(),
            login_home: "/home/sam".into(),
            is_root: false,
            has_sudo: true,
            passwordless_sudo: true,
            has_system_unit: true,
            has_template_unit: false,
            system_unit_active: true,
            has_user_unit: false,
            user_unit_active: false,
            has_usr_local_armadad: true,
            has_usr_local_of: true,
            has_user_quic_wrapper: false,
            has_user_oa_link: false,
            has_user_state_dir: false,
            has_vault_service: false,
            dedicated_user_exists: true,
            has_dedicated_sudoers: false,
            dedicated_sudoers_by_hand: false,
            has_system_receipt_dir: true,
            linger_enabled: false,
            rex_detected: false,
            receipt: Some(receipt.clone()),
        };
        // Step 1: Deprovision with box UNCHECKED -> keeps dedicated user AND MUST KEEP receipt!
        let keep_req = DeprovisionRequest {
            host_id: "h1".into(),
            label: "Build Server".into(),
            target: SetupTarget::Remote { address: "sam@203.0.113.7".into(), auth: SshAuth::Auto },
            remove_data_and_user: false,
        };
        let keep_steps = plan_deprovision(&dprobe, &keep_req).unwrap();
        let keep_ids: Vec<&str> = keep_steps.iter().map(|s| s.id).collect();
        assert!(!keep_ids.contains(&"rm-dedicated-user"));
        assert!(!keep_ids.contains(&"rm-system-receipt"), "receipt MUST NOT be deleted while created dedicated user still exists: {keep_ids:?}");

        // Step 2: Re-setup on that host (user exists, receipt preserved) -> merged receipt still keeps created_dedicated_user=true.
        let mut re_probe = sample_probe(false);
        re_probe.dedicated_user_exists = true;
        re_probe.existing_receipt = Some(receipt);
        let setup_req = sample_req(SetupTarget::Remote { address: "sam@203.0.113.7".into(), auth: SshAuth::Auto }, SetupMode::DedicatedUser);
        let re_steps = plan_setup(&re_probe, &setup_req).unwrap();
        let merged = merge_provision_receipt(re_probe.existing_receipt.as_ref(), &re_probe, &setup_req, &re_steps);
        assert!(merged.created_dedicated_user);

        // Step 3: Full deprovision with box CHECKED -> removes user FIRST, then removes receipt LAST!
        dprobe.receipt = Some(merged);
        let full_req = DeprovisionRequest { remove_data_and_user: true, ..keep_req };
        let full_steps = plan_deprovision(&dprobe, &full_req).unwrap();
        let full_ids: Vec<&str> = full_steps.iter().map(|s| s.id).collect();
        let u_pos = full_ids.iter().position(|&id| id == "rm-dedicated-user").expect("must remove dedicated user");
        let r_pos = full_ids.iter().position(|&id| id == "rm-system-receipt").expect("must remove receipt once user is removed");
        assert!(r_pos > u_pos, "receipt must be deleted AFTER dedicated user removal: {full_ids:?}");
    }

    #[test]
    fn a_probe_merges_root_s_record_and_the_account_s() {
        let sys = ProvisionReceipt {
            mode: "dedicated".into(),
            target_user: DEFAULT_HOST_USER.into(),
            created_dedicated_user: true,
            installed_sudoers: false,
            enabled_linger: false,
            installed_usr_local_bin: true,
            installed_quic_wrapper: false,
            installed_system_unit: true,
            installed_user_unit: false,
            installed_brush: false,
            enabled_dedicated_linger: false,
            installed_container_packages: Vec::new(),
            added_subids: false,
            enabled_podman_socket: false,
            raised_kernel_limits: false,
            raised_manager_limits: false,
            raised_signin_limits: false,
            other_packages: 0,
        };
        let usr = ProvisionReceipt {
            mode: "login_user".into(),
            target_user: "sam".into(),
            created_dedicated_user: false,
            installed_sudoers: false,
            enabled_linger: true,
            installed_usr_local_bin: false,
            installed_quic_wrapper: true,
            installed_system_unit: false,
            installed_user_unit: true,
            installed_brush: false,
            enabled_dedicated_linger: false,
            installed_container_packages: Vec::new(),
            added_subids: false,
            enabled_podman_socket: false,
            raised_kernel_limits: false,
            raised_manager_limits: false,
            raised_signin_limits: false,
            other_packages: 0,
        };
        let sb64 = base64::engine::general_purpose::STANDARD.encode(serde_json::to_vec(&sys).unwrap());
        let ub64 = base64::engine::general_purpose::STANDARD.encode(serde_json::to_vec(&usr).unwrap());
        let combined = parse_deprovision_probe(&format!("SYS_RECEIPT_B64={sb64}\nUSR_RECEIPT_B64={ub64}\n"), false).receipt.unwrap();
        assert!(combined.created_dedicated_user);
        assert!(combined.enabled_linger);
        assert!(combined.installed_system_unit);
        assert!(combined.installed_user_unit);
    }

    #[test]
    fn deprovision_disables_linger_only_when_receipt_created_it_and_no_rex() {
        let probe = DeprovisionProbe {
            receipt_unread: RecordsUnread::default(),
            limits_ours: LimitsOurs::default(),
            is_local: true,
            os: "Linux".into(),
            arch: "x86_64".into(),
            distro: "Fedora 44".into(),
            login_user: "sam".into(),
            login_home: "/home/sam".into(),
            is_root: false,
            has_sudo: true,
            passwordless_sudo: false,
            has_system_unit: false,
            has_template_unit: false,
            system_unit_active: false,
            has_user_unit: true,
            user_unit_active: true,
            has_usr_local_armadad: true,
            has_usr_local_of: true,
            has_user_quic_wrapper: true,
            has_user_oa_link: true,
            has_user_state_dir: true,
            has_vault_service: false,
            dedicated_user_exists: false,
            has_dedicated_sudoers: false,
            dedicated_sudoers_by_hand: false,
            has_system_receipt_dir: false,
            linger_enabled: true,
            rex_detected: false,
            receipt: Some(ProvisionReceipt {
                mode: "login_user".into(),
                target_user: "sam".into(),
                created_dedicated_user: false,
                installed_sudoers: false,
                enabled_linger: true,
                installed_usr_local_bin: true,
                installed_quic_wrapper: true,
                installed_system_unit: false,
                installed_user_unit: true,
                installed_brush: false,
                enabled_dedicated_linger: false,
                installed_container_packages: Vec::new(),
                added_subids: false,
                enabled_podman_socket: false,
                raised_kernel_limits: false,
                raised_manager_limits: false,
                raised_signin_limits: false,
                other_packages: 0,
            }),
        };
        let req = DeprovisionRequest { host_id: "local".into(), label: "This Computer (local)".into(), target: SetupTarget::Local, remove_data_and_user: true };
        let steps = plan_deprovision(&probe, &req).unwrap();
        let ids: Vec<&str> = steps.iter().map(|s| s.id).collect();
        assert_eq!(ids, vec!["rm-user-service", "disable-linger", "rm-user-wrappers", "rm-system-binaries", "rm-user-state", "verify-clean"]);
        assert!(probe.needs_sudo_password(&steps));
    }

    #[test]
    fn rerun_setup_merges_existing_receipt_so_deprovision_still_removes_created_user_and_linger() {
        // First run created olo-agent-armada and failed partway; retry inspects the host and
        // now sees `dedicated_user_exists == true` plus the existing receipt written before step 1.
        let prev = ProvisionReceipt {
            mode: "dedicated".into(),
            target_user: DEFAULT_HOST_USER.into(),
            created_dedicated_user: true,
            installed_sudoers: true,
            enabled_linger: true,
            installed_usr_local_bin: true,
            installed_quic_wrapper: false,
            installed_system_unit: false,
            installed_user_unit: false,
            installed_brush: false,
            enabled_dedicated_linger: false,
            installed_container_packages: Vec::new(),
            added_subids: false,
            enabled_podman_socket: false,
            raised_kernel_limits: false,
            raised_manager_limits: false,
            raised_signin_limits: false,
            other_packages: 0,
        };
        let mut retry_probe = sample_probe(false);
        retry_probe.dedicated_user_exists = true;
        retry_probe.linger_enabled = true;
        retry_probe.existing_receipt = Some(prev.clone());
        // (As the probe finds it with that receipt and the file unread: a Set Up's own.)
        retry_probe.agents_sudo = AgentsSudo::Recorded;
        let req = sample_req(SetupTarget::Remote { address: "sam@203.0.113.7".into(), auth: SshAuth::Auto }, SetupMode::DedicatedUser);
        let retry_steps = plan_setup(&retry_probe, &req).unwrap();
        let merged = merge_provision_receipt(retry_probe.existing_receipt.as_ref(), &retry_probe, &req, &retry_steps);
        assert!(merged.created_dedicated_user, "retry MUST preserve created_dedicated_user=true");
        assert!(merged.installed_sudoers, "retry MUST preserve installed_sudoers=true");
        assert!(merged.enabled_linger, "retry MUST preserve enabled_linger=true");

        // Now confirm deprovision using that merged receipt still removes the dedicated user!
        let dprobe = DeprovisionProbe {
            receipt_unread: RecordsUnread::default(),
            limits_ours: LimitsOurs::default(),
            is_local: false,
            os: "Linux".into(),
            arch: "x86_64".into(),
            distro: "Ubuntu 24.04.2 LTS".into(),
            login_user: "sam".into(),
            login_home: "/home/sam".into(),
            is_root: false,
            has_sudo: true,
            passwordless_sudo: true,
            has_system_unit: true,
            has_template_unit: false,
            system_unit_active: true,
            has_user_unit: false,
            user_unit_active: false,
            has_usr_local_armadad: true,
            has_usr_local_of: true,
            has_user_quic_wrapper: false,
            has_user_oa_link: false,
            has_user_state_dir: false,
            has_vault_service: false,
            dedicated_user_exists: true,
            has_dedicated_sudoers: true,
            dedicated_sudoers_by_hand: false,
            has_system_receipt_dir: true,
            linger_enabled: true,
            rex_detected: false,
            receipt: Some(merged),
        };
        let dreq = DeprovisionRequest {
            host_id: "h1".into(),
            label: "Build Server".into(),
            target: SetupTarget::Remote { address: "sam@203.0.113.7".into(), auth: SshAuth::Auto },
            remove_data_and_user: true,
        };
        let dsteps = plan_deprovision(&dprobe, &dreq).unwrap();
        let dids: Vec<&str> = dsteps.iter().map(|s| s.id).collect();
        assert!(dids.contains(&"rm-dedicated-user"), "deprovision must still remove dedicated user after retry: {dids:?}");
        assert!(dids.contains(&"disable-linger"), "deprovision must still disable linger after retry when no Rex: {dids:?}");
    }
}

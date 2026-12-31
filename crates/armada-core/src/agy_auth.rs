//! Direct host provider interactive sign-in / account-switch manager for
//! Antigravity (`agy`), Claude Code (`claude`), and Codex (`codex`).
//!
//! Used whenever a harness authenticates directly on the remote host rather than
//! routing through Token Manager (always for Antigravity; and for Claude Code / Codex
//! whenever "Use Token Manager" is toggled off on the Providers tab):
//!
//! 1. Spawns the official CLI inside a private `0700` staging `HOME` (so cancelling
//!    or failing NEVER clobbers an existing working account), stripping all Token Manager
//!    proxy/CA env vars and isolating `DBUS_SESSION_BUS_ADDRESS`.
//! 2. Captures the exact sign-in URL via a staging `xdg-open` shim (with PTY fallback)
//!    and any one-time device verification code (for `codex login --device-auth`).
//! 3. Accepts pasted authorization codes (`agy` / `claude`) and writes them to the PTY.
//!    An `agy` whose help lists `login --no-browser` runs that way: it prints the link,
//!    reads the code on a line and exits when it is done.
//! 4. Once the CLI writes a valid credential file into staging, atomically installs it
//!    (`0600`) into the host user's real `$HOME` and removes the staging directory. An
//!    `agy` sign-in goes in the layout `agy` wrote it in (`install_agy`).

use std::collections::{BTreeMap, HashMap};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

use olo_armada_proto::{AgyAuthStatus, AgyLoginSession, AgyLoginState, CallerContext, CliKind, new_id};
use olo_armada_pty::{PtySession, PtySpawnConfig};
use olo_sync::Mutex;

/// agy's two sign-in files and the marker that chooses between them. agy 1.6 and later
/// read the unified file while `.gemini/antigravity-unified-session` exists and the legacy
/// file while it does not. Both files hold the same JSON.
const AGY_TOKEN_REL: &str = ".gemini/antigravity-cli/antigravity-oauth-token";
const AGY_UNIFIED_TOKEN_REL: &str = ".gemini/antigravity-cli/antigravity-oauth-token-unified";
const AGY_UNIFIED_MARKER_REL: &str = ".gemini/antigravity-unified-session";
/// The most of agy's marker that is copied. agy writes it empty.
const MAX_MARKER_FILE: u64 = 4096;
const CLAUDE_TOKEN_REL: &str = ".claude/.credentials.json";
const CODEX_TOKEN_REL: &str = ".codex/auth.json";

/// Environment variables stripped during direct sign-in so the CLI never routes through
/// Token Manager or short-circuits via an API key / keyring.
const STRIP_ENV: &[&str] = &[
    "HTTPS_PROXY",
    "HTTP_PROXY",
    "ALL_PROXY",
    "https_proxy",
    "http_proxy",
    "all_proxy",
    "SSL_CERT_FILE",
    "AGY_CA_CERT",
    "NODE_EXTRA_CA_CERTS",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "ANTHROPIC_API_KEY",
    "OPENAI_API_KEY",
    "AGY_ADC_AUTH",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "GNOME_KEYRING_CONTROL",
];

struct ActiveLogin {
    cli: CliKind,
    snapshot: Mutex<AgyLoginSession>,
    pty: Mutex<Option<Arc<PtySession>>>,
    staging_dir: PathBuf,
    cancelled: AtomicBool,
    code_submitted: AtomicBool,
    /// agy runs as `agy login --no-browser`, which prints the link, reads the code on a
    /// line and exits when it is done ([`AgyAuthManager::agy_line_mode`]).
    line_mode: bool,
    /// Who started it, for the restart its install sets off.
    caller: CallerContext,
}

/// How many finished sign-ins are kept for a client that has yet to ask how one ended.
const KEPT_FINISHED: usize = 8;

/// Whether a sign-in has ended: its state changes no more.
fn finished(state: AgyLoginState) -> bool {
    matches!(state, AgyLoginState::Completed | AgyLoginState::Failed | AgyLoginState::Cancelled)
}

/// A program file as it stood when it was asked something: its time and its size.
type Stamp = Option<(std::time::SystemTime, u64)>;

/// What each agy program, with its prefix, said of `login --no-browser`, and the program
/// file as it stood then.
type LineModes = HashMap<(PathBuf, Vec<String>), (Stamp, bool)>;

/// Manages host direct provider account status and interactive OAuth / device-code flows.
pub struct AgyAuthManager {
    pub(crate) engine: std::sync::OnceLock<std::sync::Weak<crate::ArmadaEngine>>,
    state_dir: PathBuf,
    home_dir: PathBuf,
    /// A program to run for a harness in place of the one found (a test's fake: never the
    /// real one on the account's PATH).
    cli_overrides: Mutex<HashMap<CliKind, PathBuf>>,
    sessions: Mutex<HashMap<String, Arc<ActiveLogin>>>,
    /// The newest sign-in, the only one that may still install its account. Its lock is held
    /// while a sign-in installs, and while one is cancelled or replaced, so that none of them
    /// can pass another.
    current: Mutex<Option<String>>,
    /// Kept while each program file stays the same.
    line_modes: Mutex<LineModes>,
    /// How long `agy login --help` may take ([`AGY_HELP_HANG_GUARD`]; another in a test).
    help_guard: Mutex<HelpTime>,
}

/// How long agy's help has to answer, and then, once it has been ended, to be reaped.
#[derive(Clone)]
struct HelpTime {
    answer: Duration,
    reap: Duration,
    // (What a test hears of the help's steps.)
    #[cfg(test)]
    steps: Option<Arc<dyn Fn(HelpStep) + Send + Sync>>,
}

impl HelpTime {
    #[cfg(test)]
    fn step(&self, step: HelpStep) {
        if let Some(steps) = &self.steps {
            steps(step);
        }
    }
}

/// A step of agy's help that a test can wait for.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum HelpStep {
    /// Its time to answer ran out, and it was ended.
    GuardRanOut,
    /// It has exited, and its reaper is about to reap it.
    BeforeReap,
    /// A halt came while it was being reaped, and changed nothing.
    HaltIgnored,
}

impl AgyAuthManager {
    fn admit(&self, cli: CliKind) -> Result<Option<std::fs::File>, String> {
        let Some(engine) = self.engine.get() else { return Ok(None) };
        engine.upgrade().ok_or("Canceled")?.admit_program(cli)
    }

    pub(crate) fn cancel_program(&self, cli: CliKind) {
        let sessions = self.sessions.lock().unwrap().iter().filter(|(_, s)| s.cli == cli).map(|(id, _)| id.clone()).collect::<Vec<_>>();
        for id in sessions {
            let _ = self.cancel_login(&id);
        }
    }

    pub fn new(state_dir: PathBuf, home_dir: PathBuf) -> Self {
        Self::with_overrides(state_dir, home_dir, HashMap::new())
    }

    fn with_overrides(state_dir: PathBuf, home_dir: PathBuf, overrides: HashMap<CliKind, PathBuf>) -> Self {
        Self {
            engine: Default::default(),
            state_dir,
            home_dir,
            cli_overrides: Mutex::new(overrides),
            sessions: Mutex::new(HashMap::new()),
            current: Mutex::new(None),
            line_modes: Mutex::new(HashMap::new()),
            help_guard: Mutex::new(HelpTime {
                answer: AGY_HELP_HANG_GUARD,
                reap: AGY_HELP_HANG_GUARD,
                #[cfg(test)]
                steps: None,
            }),
        }
    }

    /// Gives agy's help `answer` to answer in from now on, and `reap` to be reaped in once
    /// it has been ended.
    #[cfg(test)]
    pub fn set_help_guard(&self, answer: Duration, reap: Duration) {
        let mut time = self.help_guard.lock().unwrap();
        (time.answer, time.reap) = (answer, reap);
    }

    /// Tells `steps` of each step of agy's help from now on (none: no longer).
    #[cfg(test)]
    pub(crate) fn watch_help(&self, steps: Option<Arc<dyn Fn(HelpStep) + Send + Sync>>) {
        self.help_guard.lock().unwrap().steps = steps;
    }

    /// Runs `program` for harness `cli` from now on (a test's fake).
    #[cfg(test)]
    pub fn override_cli(&self, cli: CliKind, program: PathBuf) {
        self.cli_overrides.lock().unwrap_or_else(|e| e.into_inner()).insert(cli, program);
    }

    #[cfg(test)]
    pub fn with_agy_binary(state_dir: PathBuf, home_dir: PathBuf, agy_bin: PathBuf) -> Self {
        Self::with_overrides(state_dir, home_dir, HashMap::from([(CliKind::Antigravity, agy_bin)]))
    }

    /// Inspect current host Antigravity (`agy`) sign-in status.
    pub fn status(&self) -> AgyAuthStatus {
        self.status_for(CliKind::Antigravity)
    }

    /// Inspect direct host sign-in status for any supported harness (`agy`, `claude`, `codex`, `pi`).
    pub fn status_for(&self, cli: CliKind) -> AgyAuthStatus {
        let cli_available = self.find_cli_binary(cli).is_some();
        if cli == CliKind::Pi {
            use olo_armada_proto::programs::{PI_CHECK, PI_LOGIN};
            let configured = self.pi_configured();
            let detail = match configured {
                Some(true) => "Pi credentials configured",
                Some(false) => PI_LOGIN,
                None => PI_CHECK,
            };
            return AgyAuthStatus { cli_available, signed_in: configured == Some(true), detail: Some(detail.into()), ..Default::default() };
        }
        let Some(rel_path) = token_rel_path(cli, &self.home_dir) else {
            return AgyAuthStatus {
                cli_available,
                signed_in: cli_available,
                email: None,
                auth_method: Some("endpoint".into()),
                expires_at: None,
                detail: Some("Direct host endpoint configuration".into()),
            };
        };

        let token_path = self.home_dir.join(rel_path);
        // (As any file the provider's program writes: a pipe there held whoever asked.)
        let read = std::fs::symlink_metadata(&token_path).and_then(|_| read_regular_bounded(&token_path, MAX_TOKEN_FILE).ok_or_else(|| std::io::Error::other("it isn’t a file of at most 1 MiB")));
        match read {
            Ok(bytes) => match parse_token_metadata(cli, &bytes) {
                Ok(meta) => AgyAuthStatus {
                    cli_available,
                    signed_in: true,
                    email: meta.email,
                    auth_method: meta.auth_method,
                    expires_at: meta.expires_at,
                    detail: Some(format!("Direct host sign-in ({})", cli_display_name(cli))),
                },
                Err(why) => AgyAuthStatus { cli_available, signed_in: false, email: None, auth_method: None, expires_at: None, detail: Some(format!("Stored credentials invalid: {why}")) },
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => AgyAuthStatus {
                cli_available,
                signed_in: false,
                email: None,
                auth_method: None,
                expires_at: None,
                detail: Some(if cli_available {
                    format!("Not signed in directly — click Switch Account… to sign in to {}", cli_display_name(cli))
                } else {
                    format!("{} CLI (`{}`) is not installed on this host.", cli_display_name(cli), cli.as_str())
                }),
            },
            Err(e) => {
                AgyAuthStatus { cli_available, signed_in: false, email: None, auth_method: None, expires_at: None, detail: Some(format!("Unable to read {} sign-in: {e}", cli_display_name(cli))) }
            }
        }
    }

    /// Check the host defaults for a new Pi agent. A private override on an existing
    /// agent says nothing about the host. None means we cannot tell without asking Pi.
    fn pi_configured(&self) -> Option<bool> {
        let configured = match self.engine.get() {
            Some(engine) => engine.upgrade()?.program_settings(CliKind::Pi).ok()?.pi_folder,
            None => None,
        };
        let mut folder = configured
            .or_else(|| std::env::var_os("PI_CODING_AGENT_DIR").filter(|s| !s.is_empty()).map(PathBuf::from))
            .unwrap_or_else(|| self.home_dir.join(".pi/agent"));
        if let Ok(path) = folder.strip_prefix("~") {
            folder = self.home_dir.join(path);
        }
        if !folder.is_absolute() {
            return None;
        }

        let mut found = olo_armada_pty::pty::PROVIDER_KEYS.iter().any(|key| pi_env_key(key));
        for (name, record) in pi_file(&folder.join("auth.json"))? {
            if name.trim().is_empty() {
                return None;
            }
            found |= match record.get("type")?.as_str()? {
                "api_key" => pi_key(record.get("key")?.as_str()?)?,
                "oauth" => {
                    let access = record.get("access")?.as_str()?;
                    let refresh = record.get("refresh")?.as_str()?;
                    let expires = record.get("expires")?.as_f64()?;
                    !access.trim().is_empty() && (!refresh.trim().is_empty() || expires > olo_armada_proto::now_ms() as f64)
                }
                _ => return None,
            };
        }
        let models = pi_file(&folder.join("models.json"))?;
        if !models.is_empty() {
            if models.keys().any(|key| !matches!(key.as_str(), "providers" | "$schema")) {
                return None;
            }
            for (name, provider) in models.get("providers")?.as_object()? {
                if name.trim().is_empty() {
                    return None;
                }
                let provider = provider.as_object()?;
                match provider.get("apiKey") {
                    Some(key) => found |= pi_key(key.as_str()?)?,
                    // A URL alone supplies no credentials. Other settings, such as
                    // custom headers, can carry authentication we cannot check.
                    None if provider.len() == 1 && provider.get("baseUrl").is_some_and(|v| v.is_string()) => {}
                    None => return None,
                }
            }
        }
        Some(found)
    }

    /// Start an interactive Google OAuth sign-in / account-switch session for Antigravity (`agy`).
    pub fn start_login(self: &Arc<Self>) -> Result<AgyLoginSession, String> {
        self.start_login_for(CliKind::Antigravity)
    }

    /// Start an interactive direct sign-in / account-switch session for `agy`, `claude`, or `codex`.
    pub fn start_login_for(self: &Arc<Self>, cli: CliKind) -> Result<AgyLoginSession, String> {
        self.start_login_as(cli, CallerContext::operator())
    }

    /// As [`Self::start_login_for`], for `caller`, whom the restart after its install is put
    /// down to.
    pub fn start_login_as(self: &Arc<Self>, cli: CliKind, caller: CallerContext) -> Result<AgyLoginSession, String> {
        if !matches!(cli, CliKind::Antigravity | CliKind::Claude | CliKind::Codex) {
            return Err(format!("{} does not use interactive browser OAuth sign-in.", cli_display_name(cli)));
        }
        if let Some(engine) = self.engine.get().and_then(|e| e.upgrade()) {
            engine.watch_account_files();
        }
        let admitted = self.admit(cli)?;
        let (bin_path, prefix) = self.command(cli).ok_or_else(|| format!("{} CLI (`{}`) was not found on this host.", cli_display_name(cli), cli.as_str()))?;

        // This sign-in becomes the current one before the slow work below, and every other
        // still in progress ends: only one runs at a time, and one replaced while it starts
        // installs nothing. A finished one keeps its outcome, and only the newest few are kept.
        let login_id = new_id();
        let old_ids: Vec<String> = {
            let mut current = self.current.lock().unwrap();
            *current = Some(login_id.clone());
            let mut sessions = self.sessions.lock().unwrap();
            let (mut done, live): (Vec<_>, Vec<_>) =
                sessions.iter().map(|(id, active)| (id.clone(), finished(active.snapshot.lock().unwrap().state))).partition(|(_, over)| *over);
            // (Ids are UUIDv7s, which sort as they were made.)
            done.sort();
            for (id, _) in &done[..done.len().saturating_sub(KEPT_FINISHED)] {
                sessions.remove(id);
            }
            live.into_iter().map(|(id, _)| id).collect()
        };
        for oid in old_ids {
            let _ = self.cancel_login(&oid);
        }

        let staging_dir = self.state_dir.join(format!("provider-signin-{}-{login_id}", cli.as_str()));
        let (pty, line_mode, url_file) = self.spawn_login(cli, &login_id, bin_path, prefix, &staging_dir).inspect_err(|_| {
            let _ = std::fs::remove_dir_all(&staging_dir);
        })?;

        let initial = AgyLoginSession {
            login_id: login_id.clone(),
            cli: Some(cli),
            state: AgyLoginState::Starting,
            auth_url: None,
            device_code: None,
            email: None,
            detail: Some(format!("Starting {} sign-in…", cli_display_name(cli))),
            error: None,
            warning: None,
            restarting_agents: None,
        };
        let active = Arc::new(ActiveLogin {
            cli,
            snapshot: Mutex::new(initial),
            pty: Mutex::new(Some(pty)),
            staging_dir: staging_dir.clone(),
            cancelled: AtomicBool::new(false),
            code_submitted: AtomicBool::new(false),
            line_mode,
            caller,
        });
        {
            let current = self.current.lock().unwrap();
            if current.as_deref() != Some(login_id.as_str()) {
                // (A newer sign-in started while this one was set up.)
                drop(current);
                active.cancelled.store(true, Ordering::SeqCst);
                cleanup_session(&active);
                let mut snap = active.snapshot.lock().unwrap().clone();
                snap.state = AgyLoginState::Cancelled;
                snap.detail = Some(SIGN_IN_REPLACED.into());
                return Ok(snap);
            }
            self.sessions.lock().unwrap().insert(login_id.clone(), active.clone());
        }

        drop(admitted);
        let manager = self.clone();
        let active_bg = active.clone();
        let driver = std::thread::Builder::new().name(format!("prov-login-{}", &login_id[..8.min(login_id.len())])).spawn(move || {
            drive_login_session(active_bg, url_file, &manager);
        });
        if let Err(e) = driver {
            // (Nothing would follow the sign-in, nor end it after its ten minutes.)
            self.sessions.lock().unwrap().remove(&login_id);
            active.cancelled.store(true, Ordering::SeqCst);
            cleanup_session(&active);
            tracing::warn!(?e, "could not start the provider sign-in worker");
            return Err("The host couldn’t start sign-in. Try again in a moment.".into());
        }

        // Wait briefly so the initial RPC reply already includes the OAuth URL / device code when CLI responds fast.
        let deadline = Instant::now() + Duration::from_millis(3500);
        while Instant::now() < deadline {
            let snap = active.snapshot.lock().unwrap().clone();
            if snap.auth_url.is_some() || matches!(snap.state, AgyLoginState::Completed | AgyLoginState::Failed | AgyLoginState::Cancelled) {
                return Ok(snap);
            }
            std::thread::sleep(Duration::from_millis(60));
        }
        Ok(active.snapshot.lock().unwrap().clone())
    }

    fn login(&self, login_id: &str) -> Result<Arc<ActiveLogin>, String> {
        self.sessions.lock().unwrap().get(login_id).cloned().ok_or_else(|| "This sign-in is no longer available. Start a new sign-in.".into())
    }

    /// Return the current snapshot of a login session.
    pub fn poll_login(&self, login_id: &str) -> Result<AgyLoginSession, String> {
        let active = self.login(login_id)?;
        Ok(active.snapshot.lock().unwrap().clone())
    }

    /// Submit the OAuth authorization code pasted by the operator (`agy` / `claude`).
    pub fn submit_code(&self, login_id: &str, code: &str) -> Result<AgyLoginSession, String> {
        let active = self.login(login_id)?;
        // The browser can complete sign-in before the operator pastes a code.
        let outcome = || {
            let snap = active.snapshot.lock().unwrap();
            finished(snap.state).then(|| snap.clone())
        };
        if let Some(done) = outcome() {
            return Ok(done);
        }
        let trimmed = code.trim();
        if trimmed.is_empty() {
            return Err("Authorization code cannot be empty.".into());
        }
        if trimmed.chars().any(|c| c.is_control()) {
            return Err("Authorization code must be a single line without control characters.".into());
        }
        // Linux's canonical terminal line holds 4096 bytes including Return.
        if trimmed.len() > 4095 {
            return Err("The authorization code is too long. Copy only the code from the browser.".into());
        }

        let admitted = self.admit(active.cli)?;
        let pty = active.pty.lock().unwrap().clone();
        let Some(pty) = pty.filter(|p| p.is_alive()) else {
            return outcome().ok_or_else(|| format!("{} sign-in has ended. Start a new sign-in.", cli_display_name(active.cli)));
        };

        let mut payload = trimmed.as_bytes().to_vec();
        payload.push(b'\r');
        if pty.write_input(payload).is_err() {
            return outcome().ok_or_else(|| "The host couldn’t send the code to the sign-in program. Start a new sign-in.".into());
        }
        active.code_submitted.store(true, Ordering::SeqCst);
        drop(admitted);
        {
            let mut snap = active.snapshot.lock().unwrap();
            if !matches!(snap.state, AgyLoginState::Completed | AgyLoginState::Failed | AgyLoginState::Cancelled) {
                snap.state = AgyLoginState::Exchanging;
                snap.detail = Some(format!("Exchanging authorization code with {}…", cli_display_name(active.cli)));
                snap.error = None;
            }
        }

        let deadline = Instant::now() + Duration::from_millis(2500);
        while Instant::now() < deadline {
            let snap = active.snapshot.lock().unwrap().clone();
            if matches!(snap.state, AgyLoginState::Completed | AgyLoginState::Failed | AgyLoginState::Cancelled) {
                return Ok(snap);
            }
            std::thread::sleep(Duration::from_millis(75));
        }
        Ok(active.snapshot.lock().unwrap().clone())
    }

    /// Cancel an active sign-in session and delete its staging directory without touching existing credentials.
    pub fn cancel_login(&self, login_id: &str) -> Result<AgyLoginSession, String> {
        let active = self.login(login_id)?;
        let snap = {
            // (Under the lock an install holds: a cancel that comes first rules the install
            // out, and one that comes after leaves it Completed.)
            let current = self.current.lock().unwrap();
            active.cancelled.store(true, Ordering::SeqCst);
            let mut snap = active.snapshot.lock().unwrap();
            // (A finished sign-in keeps its outcome.)
            if !finished(snap.state) {
                snap.state = AgyLoginState::Cancelled;
                snap.detail = Some(if current.as_deref() == Some(login_id) { cancelled_detail(active.cli) } else { SIGN_IN_REPLACED.into() });
            }
            snap.clone()
        };
        cleanup_session(&active);
        Ok(snap)
    }

    /// Makes the sign-in's private staging home in `staging_dir` and starts `cli`'s sign-in
    /// program there. It gives the program's terminal, whether agy signs in on plain lines,
    /// and the file the browser shim writes the link to.
    fn spawn_login(&self, cli: CliKind, login_id: &str, bin_path: PathBuf, prefix: Vec<String>, staging_dir: &Path) -> Result<(Arc<PtySession>, bool, PathBuf), String> {
        let bin_dir = staging_dir.join("bin");
        let setup_error = "The host couldn’t create a private sign-in folder. Check the folder’s permissions and free space.";
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&bin_dir).map_err(|_| setup_error)?;

        let url_file = staging_dir.join("auth-url.txt");
        let shim_path = bin_dir.join("xdg-open");
        write_xdg_open_shim(&shim_path, &url_file).map_err(|_| setup_error)?;

        let mut env = BTreeMap::new();
        env.insert("HOME".into(), staging_dir.to_string_lossy().to_string());
        env.insert("XDG_CONFIG_HOME".into(), staging_dir.join(".config").to_string_lossy().to_string());
        env.insert("XDG_DATA_HOME".into(), staging_dir.join(".local/share").to_string_lossy().to_string());
        env.insert("XDG_CACHE_HOME".into(), staging_dir.join(".cache").to_string_lossy().to_string());
        env.insert("DBUS_SESSION_BUS_ADDRESS".into(), format!("unix:path={}/no-bus", staging_dir.display()));
        env.insert("BROWSER".into(), shim_path.to_string_lossy().to_string());
        env.insert("TERM".into(), "xterm-256color".into());
        env.insert("NO_COLOR".into(), "1".into());
        let path = crate::account_path::path(&self.home_dir, Some(&bin_path), None);
        env.insert("PATH".into(), format!("{}:{path}", bin_dir.display()));

        // (Asked on the sign-in's own PATH, its browser shim first. A link the help left is
        // not this sign-in's.)
        let line_mode = cli == CliKind::Antigravity && self.agy_line_mode(&bin_path, &prefix, staging_dir, &env["PATH"], &Halt::default());
        let _ = std::fs::remove_file(&url_file);
        let mut cfg = login_config(cli, bin_path, staging_dir.to_owned(), env, Default::default(), line_mode);
        cfg.argv.splice(1..1, prefix);

        let pty = PtySession::spawn("provider-auth".into(), login_id.to_owned(), &cfg, None)
            .map_err(|_| format!("The host couldn’t start {}. Check that the program is installed and can run.", cli_display_name(cli)))?;
        Ok((pty, line_mode, url_file))
    }

    /// Installs the sign-in `active` staged, unless it was cancelled or a newer sign-in
    /// replaced it, and records how it ended. It holds the current sign-in's lock throughout:
    /// a cancel or a newer start either comes first and rules the install out, or waits until
    /// the sign-in has Completed or Failed.
    fn install_signed_in(&self, active: &ActiveLogin, staged: Staged, deadline: Instant) {
        let engine = self.engine.get().and_then(|e| e.upgrade());
        let mut targets = Vec::new();
        let completed = loop {
            // Keep Poll and Cancel available while Token Manager answers.
            // Check the answer against the settings at admission.
            let before = engine.as_ref().map(|eng| eng.sign_in_revision());
            let pooled = engine.as_ref().is_some_and(|eng| eng.provider_pool_enabled(active.cli));
            if active.cancelled.load(Ordering::SeqCst) {
                return;
            }
            let mut admitted = self.admit(active.cli);
            let current = self.current.lock().unwrap();
            if Instant::now() >= deadline {
                admitted = Err(format!("{} sign-in timed out after 10 minutes.", cli_display_name(active.cli)));
            } else if admitted.is_ok() && before != engine.as_ref().map(|eng| eng.sign_in_revision()) {
                continue;
            }
            let mut snap = active.snapshot.lock().unwrap();
            let name = cli_display_name(active.cli);
            if active.cancelled.load(Ordering::SeqCst) {
                // Cancel recorded why this sign-in ended under the same lock.
                return;
            }
            if current.as_deref() != Some(snap.login_id.as_str()) {
                snap.state = AgyLoginState::Cancelled;
                snap.detail = Some(SIGN_IN_REPLACED.into());
                return;
            }
            // (The admission is held until what the program reads has been checked below.)
            let _admitted = match admitted {
                Ok(admitted) => admitted,
                // (The account hold refused the install, so nothing was installed, whatever
                // the program reads now.)
                Err(why) => {
                    snap.state = AgyLoginState::Failed;
                    snap.error = Some(why);
                    snap.detail = Some(format!("Existing {name} account was left untouched."));
                    return;
                }
            };
            let installed = if active.cli == CliKind::Antigravity { install_agy(&self.home_dir, &staged) } else { install_token_atomic(&self.home_dir, staged.rel, &staged.token) };
            // (What the program reads now decides. A step that failed once the new token was
            // in use, such as removing an old file, still leaves the new account signed in,
            // with a warning.)
            let in_use = installed.is_ok() || reads_now(&self.home_dir, active.cli).is_some_and(|bytes| bytes == staged.token);
            if in_use {
                if !pooled && let Some(eng) = &engine {
                    targets = eng.sign_in_restarts(active.cli);
                }
                snap.detail = Some(match staged.meta.email {
                    Some(ref em) => format!("Signed in to {name} as {em}."),
                    None => format!("Signed in to {name}."),
                });
                snap.state = AgyLoginState::Completed;
                snap.email = staged.meta.email;
                snap.error = None;
                snap.warning = installed.err().map(|missed| missed.warning());
                snap.restarting_agents = Some(targets.len());
                break true;
            } else {
                snap.state = AgyLoginState::Failed;
                snap.error = installed.err().map(|missed| missed.failure(active.cli));
                snap.detail = Some(format!("Existing {name} account was left untouched."));
                break false;
            }
        };
        // (The restart is this install's alone, so it runs once for each sign-in, for whoever
        // started it, whoever asks next or if nobody does. Every lock and the admission are
        // dropped by now.)
        if completed && let Some(engine) = engine {
            engine.restart_after_sign_in(targets, active.caller.clone());
        }
    }

    /// Use the configured program if present, otherwise search the account's PATH.
    pub fn find_cli_binary(&self, cli: CliKind) -> Option<PathBuf> {
        self.command(cli).map(|(path, _)| path)
    }

    fn command(&self, cli: CliKind) -> Option<(PathBuf, Vec<String>)> {
        if let Some(engine) = self.engine.get() {
            return engine.upgrade()?.program_command(cli);
        }
        self.detected(cli).map(|path| (path, Vec::new()))
    }

    pub(crate) fn detected(&self, cli: CliKind) -> Option<PathBuf> {
        if let Some(custom) = self.cli_overrides.lock().unwrap_or_else(|e| e.into_inner()).get(&cli) {
            return custom.is_file().then(|| custom.clone());
        }
        find_program(&self.home_dir, cli)
    }

    /// Whether this agy signs in on plain lines, `agy login --no-browser` (agy 1.6 and
    /// later). Its own help says so, asked once for each program and asked again when the
    /// program file changes. An older agy gets its full-screen sign-in, as before.
    pub(crate) fn agy_line_mode(&self, bin: &Path, prefix: &[String], staging: &Path, path: &str, halt: &Halt) -> bool {
        let stamp = std::fs::metadata(bin).ok().and_then(|m| Some((m.modified().ok()?, m.len())));
        let key = (bin.to_owned(), prefix.to_vec());
        if let Some(&(known, line_mode)) = self.line_modes.lock().unwrap().get(&key)
            && known == stamp
        {
            return line_mode;
        }
        // (Only a whole answer is kept: one read to its end from a help that exited 0. A help
        // that hung, failed or could not start is asked again at the next sign-in. Meanwhile
        // a flag it did print is used, and without one the sign-in uses the full-screen view.)
        let time = self.help_guard.lock().unwrap().clone();
        let help = agy_help(bin, prefix, staging, path, &time, halt);
        if help.whole {
            self.line_modes.lock().unwrap().insert(key, (stamp, help.lists_no_browser));
        }
        help.lists_no_browser
    }
}

/// How long `agy login --help` may take, its output and its exit together, before the
/// sign-in goes on without it. (It takes a quarter of a second; this ends only a program that
/// hangs.)
const AGY_HELP_HANG_GUARD: Duration = Duration::from_secs(20);

/// Ends a help still running, with whatever it started, once its sign-in has gone (a Cancel,
/// a stop). A help not yet started then never starts.
#[derive(Clone, Default)]
pub(crate) struct Halt(Arc<Mutex<Halted>>);

// Whether it was halted, and where the help's wait hears it.
#[derive(Default)]
struct Halted {
    halted: bool,
    wake: Option<std::sync::mpsc::Sender<Option<bool>>>,
}

impl Halt {
    pub(crate) fn now(&self) {
        let mut halt = self.0.lock().unwrap();
        halt.halted = true;
        if let Some(tx) = halt.wake.take() {
            let _ = tx.send(None);
        }
    }

    // Starts the help unless it was halted, and from then on a halt reaches
    // its wait at `tx`. Under the lock, a halt comes either first, and
    // nothing starts, or after, and ends what started. None: halted.
    fn start(&self, cmd: &mut std::process::Command, tx: &std::sync::mpsc::Sender<Option<bool>>) -> Option<std::io::Result<std::process::Child>> {
        let mut halt = self.0.lock().unwrap();
        if halt.halted {
            return None;
        }
        halt.wake = Some(tx.clone());
        Some(cmd.spawn())
    }
}

/// What `agy login --help` said: whether it lists `--no-browser`, and whether its answer was
/// whole, read to its end from a help that exited 0 within its guard.
#[derive(Default)]
struct Help {
    lists_no_browser: bool,
    whole: bool,
}

/// Asks `agy login --help` in a home of its own in the sign-in's staging folder, removed
/// after it, so nothing it might write reaches a real home or the sign-in's own.
fn agy_help(bin: &Path, prefix: &[String], staging: &Path, path: &str, time: &HelpTime, halt: &Halt) -> Help {
    let home = staging.join("help-home");
    if std::fs::DirBuilder::new().mode(0o700).create(&home).is_err() {
        return Help::default();
    }
    let said = ask_agy_help(bin, prefix, &home, path, time, halt);
    let _ = std::fs::remove_dir_all(&home);
    said
}

fn ask_agy_help(bin: &Path, prefix: &[String], home: &Path, path: &str, time: &HelpTime, halt: &Halt) -> Help {
    use std::io::Read as _;
    use std::os::unix::process::CommandExt as _;
    use std::process::Stdio;
    use std::sync::mpsc;
    let Ok((mut reader, writer)) = std::io::pipe() else { return Help::default() };
    let Ok(err) = writer.try_clone() else { return Help::default() };
    // (Made by `fds::command`, as every program the daemon starts: none of the daemon's
    // descriptors stays open in it. In a process group of its own, so that it ends with
    // whatever it started.)
    let mut cmd = olo_armada_proto::fds::command(bin);
    cmd.args(prefix)
        .args(["login", "--help"])
        .env_clear()
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .env("DBUS_SESSION_BUS_ADDRESS", format!("unix:path={}/no-bus", home.display()))
        .env("BROWSER", "/bin/false")
        .env("TERM", "dumb")
        .env("NO_COLOR", "1")
        .env("PATH", path)
        .current_dir(home)
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(writer)
        .stderr(err);
    // (Whether what it prints names the flag, and whether the help has been reaped: until
    // then its group's number is its own, so a signal to the group reaches nothing else.)
    let heard = Arc::new(AtomicBool::new(false));
    let reaped = Arc::new(Mutex::new(false));
    let (give, take) = mpsc::channel::<std::process::Child>();
    let (tx, rx) = mpsc::channel();
    // One thread reads the help to its end, so that it never waits on a full pipe, waits
    // for its exit and reaps it. It starts first, so no help is started that nothing reaps.
    let reading = {
        let (heard, reaped, tx) = (heard.clone(), reaped.clone(), tx.clone());
        #[cfg(test)]
        let watch = time.clone();
        std::thread::Builder::new().name("agy-login-help".into()).spawn(move || {
            const FLAG: &[u8] = b"--no-browser";
            let Ok(mut child) = take.recv() else { return };
            // (Each read is searched with the end of the one before, so a flag split between
            // two reads is found too, however much comes before it.)
            let (mut buf, mut intact) = ([0u8; 8192], true);
            let mut window = Vec::with_capacity(buf.len() + FLAG.len());
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        window.extend_from_slice(&buf[..n]);
                        if window.windows(FLAG.len()).any(|w| w == FLAG) {
                            heard.store(true, Ordering::SeqCst);
                        }
                        let keep = window.len().min(FLAG.len() - 1);
                        window.drain(..window.len() - keep);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => {
                        intact = false;
                        break;
                    }
                }
            }
            // (It may close its output and run on: its exit is waited for, leaving it
            // unreaped, and then whatever it left in its group ends.)
            if let Ok(group) = libc::pid_t::try_from(child.id()) {
                exited_unreaped(group);
                // SAFETY: kill has no preconditions.
                unsafe { libc::kill(-group, libc::SIGKILL) };
            }
            #[cfg(test)]
            watch.step(HelpStep::BeforeReap);
            let mut reaped = reaped.lock().unwrap();
            let succeeded = child.wait().is_ok_and(|status| status.success());
            *reaped = true;
            drop(reaped);
            let _ = tx.send(Some(intact && succeeded));
        })
    };
    if reading.is_err() {
        return Help::default();
    }
    let child = halt.start(&mut cmd, &tx);
    drop(tx);
    // (The command holds the pipe's writing ends: they go with it, so the reading ends.)
    drop(cmd);
    let Some(Ok(child)) = child else { return Help::default() };
    let group = libc::pid_t::try_from(child.id()).ok();
    if give.send(child).is_err() {
        return Help::default();
    }
    let first = rx.recv_timeout(time.answer);
    let whole = match first {
        Ok(Some(whole)) => whole,
        Ok(None) | Err(_) => {
            // Halted, or no whole answer in time: the help ends now, with anything it
            // started, and the thread reaps it.
            let reaped = reaped.lock().unwrap();
            if let Some(group) = group
                && !*reaped
            {
                // SAFETY: kill has no preconditions.
                unsafe { libc::kill(-group, libc::SIGKILL) };
            }
            drop(reaped);
            #[cfg(test)]
            if first.is_err() {
                time.step(HelpStep::GuardRanOut);
            }
            // (Only the reaper's word ends this wait before its time. A halt that comes
            // now, after the time to answer ran out, finds the help ending already.)
            let until = Instant::now() + time.reap;
            while let Ok(None) = rx.recv_timeout(until.saturating_duration_since(Instant::now())) {
                #[cfg(test)]
                time.step(HelpStep::HaltIgnored);
            }
            false
        }
    };
    Help { lists_no_browser: heard.load(Ordering::SeqCst), whole }
}

/// Waits for child `pid` to exit without reaping it.
fn exited_unreaped(pid: libc::pid_t) {
    let Ok(id) = libc::id_t::try_from(pid) else { return };
    loop {
        // SAFETY: an all-zero siginfo_t is valid, and waitid only writes into it.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: info is writable for the duration of the call.
        if unsafe { libc::waitid(libc::P_PID, id, &mut info, libc::WEXITED | libc::WNOWAIT) } == 0
            || std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted
        {
            return;
        }
    }
}

pub use crate::account_path::account_bin_dirs;

/// Find a provider program on the same PATH its agent will use.
pub fn find_program(home: &Path, cli: CliKind) -> Option<PathBuf> {
    crate::account_path::find(home, cli.as_str())
}

pub fn cli_display_name(cli: CliKind) -> &'static str {
    match cli {
        CliKind::Claude => "Claude Code",
        CliKind::Codex => "Codex",
        CliKind::Antigravity => "Antigravity",
        CliKind::Pi => "Pi",
        CliKind::Command => "Command",
    }
}

pub(crate) fn private_config(cli: CliKind, bin: PathBuf, root: PathBuf, path: String) -> PtySpawnConfig {
    private_login_config(cli, bin, root, path, false)
}

/// [`private_config`] for Add Account's terminal, where an agy that signs in on plain
/// lines (`line_mode`) runs `agy login --no-browser`.
pub(crate) fn private_login_config(cli: CliKind, bin: PathBuf, root: PathBuf, path: String, line_mode: bool) -> PtySpawnConfig {
    let mut env = BTreeMap::from([
        ("HOME".into(), root.to_string_lossy().into_owned()),
        ("DBUS_SESSION_BUS_ADDRESS".into(), "unix:path=/dev/null".into()),
        ("TERM".into(), "xterm-256color".into()),
        ("PATH".into(), path),
        ("BROWSER".into(), "/bin/false".into()),
        ("DISABLE_AUTOUPDATER".into(), "1".into()),
        ("CLAUDE_CODE_DISABLE_AUTO_MEMORY".into(), "1".into()),
    ]);
    for (name, path) in [("XDG_CONFIG_HOME", ".config"), ("XDG_CACHE_HOME", ".cache"),
        ("XDG_DATA_HOME", ".local/share"), ("XDG_STATE_HOME", ".local/state"), ("TMPDIR", "tmp")] {
        env.insert(name.into(), root.join(path).to_string_lossy().into_owned());
    }
    login_config(cli, bin, root, env, olo_armada_pty::Inherit::Nothing, line_mode)
}

fn login_config(cli: CliKind, bin_path: PathBuf, staging_dir: PathBuf, mut env: BTreeMap<String, String>, inherit: olo_armada_pty::Inherit, line_mode: bool) -> PtySpawnConfig {
    let bin_s = bin_path.to_string_lossy().to_string();
    let argv = match cli {
        CliKind::Antigravity if line_mode => vec![bin_s, "login".into(), "--no-browser".into()],
        CliKind::Antigravity => vec![bin_s],
        CliKind::Claude => {
            env.insert("CLAUDE_CONFIG_DIR".into(), staging_dir.join(".claude").to_string_lossy().to_string());
            vec![bin_s, "auth".into(), "login".into()]
        }
        CliKind::Codex => {
            env.insert("CODEX_HOME".into(), staging_dir.join(".codex").to_string_lossy().to_string());
            vec![bin_s, "-c".into(), "cli_auth_credentials_store=\"file\"".into(), "login".into(), "--device-auth".into()]
        }
        _ => unreachable!(),
    };

    PtySpawnConfig {
        argv,
        cwd: staging_dir.clone(),
        cols: 160,
        rows: 48,
        env: env.into_iter().map(|(k, v)| (k.into(), v.into())).collect(),
        env_strip: STRIP_ENV.iter().map(|s| (*s).to_owned()).collect(),
        allow_token_pool: false,
        // (Started on the thread of the person who asked, which ends long before the
        // sign-in does: never bound to it by an init's parent-death signal.)
        init: None,
        supervise: None,
        run: 0,
        personal: false,
        inherit,
        job: None,
        gate: None,
    }
}

/// The file under `home` that holds `cli`'s sign-in.
fn token_rel_path(cli: CliKind, home: &Path) -> Option<&'static str> {
    match cli {
        CliKind::Antigravity => Some(agy_token_rel(home)),
        CliKind::Claude => Some(CLAUDE_TOKEN_REL),
        CliKind::Codex => Some(CODEX_TOKEN_REL),
        CliKind::Pi | CliKind::Command => None,
    }
}

/// The file agy reads its sign-in from under `home`, by agy's own rule: the unified file
/// while the marker exists, and the legacy file while it does not. agy follows a link to
/// the marker, so this does too.
pub(crate) fn agy_token_rel(home: &Path) -> &'static str {
    if std::fs::metadata(home.join(AGY_UNIFIED_MARKER_REL)).is_ok() { AGY_UNIFIED_TOKEN_REL } else { AGY_TOKEN_REL }
}

struct TokenMeta {
    email: Option<String>,
    auth_method: Option<String>,
    expires_at: Option<String>,
}

fn parse_token_metadata(cli: CliKind, bytes: &[u8]) -> Result<TokenMeta, String> {
    let v: serde_json::Value = serde_json::from_slice(bytes).map_err(|e| format!("invalid JSON: {e}"))?;
    match cli {
        CliKind::Antigravity => {
            let access = v.get("token").and_then(|t| t.get("access_token")).and_then(|s| s.as_str()).map(str::trim).unwrap_or("");
            if access.is_empty() {
                return Err("missing access_token".into());
            }
            // (agy 1.6 reads a sign-in from its file only where its auth_method is "consumer",
            // a Google account's. To agy, any other value, or none, is an "unrecognized saved
            // credential format".)
            if v.get("auth_method").and_then(|s| s.as_str()) != Some("consumer") {
                return Err("its auth_method is not \"consumer\", the only kind agy reads".into());
            }
            let email = v.get("id_token_email").and_then(|s| s.as_str()).map(str::trim).filter(|s| !s.is_empty()).map(ToOwned::to_owned);
            let auth_method = Some("consumer".to_owned());
            let expires_at = v.get("token").and_then(|t| t.get("expiry")).and_then(|s| s.as_str()).map(str::trim).filter(|s| !s.is_empty()).map(ToOwned::to_owned);
            Ok(TokenMeta { email, auth_method, expires_at })
        }
        CliKind::Claude => {
            let oauth = v.get("claudeAiOauth").or_else(|| v.get("oauth"));
            let access = oauth.and_then(|o| o.get("accessToken").or_else(|| o.get("access_token"))).and_then(|s| s.as_str()).map(str::trim).unwrap_or("");
            if access.is_empty() {
                return Err("missing Claude OAuth accessToken".into());
            }
            let email = v.get("email").or_else(|| oauth.and_then(|o| o.get("email"))).and_then(|s| s.as_str()).map(str::trim).filter(|s| !s.is_empty()).map(ToOwned::to_owned);
            let sub = oauth.and_then(|o| o.get("subscriptionType")).and_then(|s| s.as_str()).map(ToOwned::to_owned);
            Ok(TokenMeta { email, auth_method: sub.or_else(|| Some("oauth".into())), expires_at: None })
        }
        CliKind::Codex => {
            let tokens = v.get("tokens");
            let access = tokens.and_then(|t| t.get("access_token")).and_then(|s| s.as_str()).map(str::trim).unwrap_or("");
            let api_key = v.get("OPENAI_API_KEY").and_then(|s| s.as_str()).map(str::trim).unwrap_or("");
            if access.is_empty() && api_key.is_empty() {
                return Err("missing Codex access_token".into());
            }
            let email = tokens.and_then(|t| t.get("id_token")).and_then(|s| s.as_str()).and_then(extract_jwt_email);
            Ok(TokenMeta { email, auth_method: Some(if !access.is_empty() { "oauth".into() } else { "api_key".into() }), expires_at: None })
        }
        _ => Err("unsupported CLI".into()),
    }
}

fn extract_jwt_email(jwt: &str) -> Option<String> {
    let payload_b64 = jwt.split('.').nth(1)?;
    // Minimal URL-safe base64 decoder without extra crate dep.
    let mut bytes = Vec::with_capacity((payload_b64.len() * 3) / 4);
    let mut buf = 0u32;
    let mut bits = 0u32;
    for b in payload_b64.bytes() {
        let val = match b {
            b'A'..=b'Z' => (b - b'A') as u32,
            b'a'..=b'z' => (b - b'a' + 26) as u32,
            b'0'..=b'9' => (b - b'0' + 52) as u32,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            b'=' => break,
            _ => return None,
        };
        buf = (buf << 6) | val;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            bytes.push(((buf >> bits) & 0xff) as u8);
        }
    }
    let val: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    val.get("email").and_then(|s| s.as_str()).map(str::trim).filter(|s| !s.is_empty()).map(ToOwned::to_owned)
}

fn write_xdg_open_shim(shim_path: &Path, url_file: &Path) -> std::io::Result<()> {
    let url_quoted = shell_single_quote(&url_file.to_string_lossy());
    let tmp_quoted = shell_single_quote(&format!("{}.tmp", url_file.display()));
    let script = format!("#!/bin/sh\ncase \"$1\" in\n  https://*|http://*)\n    printf '%s\\n' \"$1\" > {tmp_quoted} && mv -f {tmp_quoted} {url_quoted}\n    ;;\nesac\nexit 0\n");
    std::fs::write(shim_path, script)?;
    std::fs::set_permissions(shim_path, std::fs::Permissions::from_mode(0o755))
}

fn shell_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn drive_login_session(active: Arc<ActiveLogin>, url_file: PathBuf, manager: &AgyAuthManager) {
    let written = || staged_sign_in(active.cli, &active.staging_dir);
    let fail = |error: String| {
        let mut snap = active.snapshot.lock().unwrap();
        if !finished(snap.state) {
            snap.state = AgyLoginState::Failed;
            snap.error = Some(error);
            snap.detail = Some(format!("Existing {} account was left untouched.", cli_display_name(active.cli)));
        }
    };
    let deadline = Instant::now() + Duration::from_secs(600);
    let mut selected_oauth = false;
    let mut reported_refusals = 0;

    while Instant::now() < deadline {
        if active.cancelled.load(Ordering::SeqCst) {
            break;
        }

        // 1. Check whether CLI wrote a valid credential file into staging. (agy's line mode
        //    is read only once agy has ended well: agy can save a sign-in and then ask for a
        //    plan.)
        //    (While it runs, a file that does not parse may be half written.)
        if !active.line_mode
            && let Ok(Some(staged)) = written()
        {
            manager.install_signed_in(&active, staged, deadline);
            cleanup_session(&active);
            return;
        }

        let pty_opt = active.pty.lock().unwrap().clone();
        let Some(pty) = pty_opt else { break };
        let screen = pty.plain_text(48);

        // 2. For Antigravity's full-screen sign-in, auto-select `1. Google OAuth` when the
        //    login chooser renders.
        if active.cli == CliKind::Antigravity && !active.line_mode && !selected_oauth && (screen.contains("Select login method") || screen.contains("Google OAuth")) {
            selected_oauth = true;
            let _ = pty.write_input(b"\r".to_vec());
            // (A sign-in cancelled since the check above keeps its own line.)
            let mut snap = active.snapshot.lock().unwrap();
            if !finished(snap.state) {
                snap.detail = Some("Selecting Google OAuth and waiting for sign-in URL…".into());
            }
        }

        // agy's line mode asks which plan to use, on lines this sign-in cannot answer yet.
        if active.line_mode && (screen.contains("Select a plan") || screen.contains("Enter plan number")) {
            fail(AGY_PLAN_ERROR.into());
            cleanup_session(&active);
            return;
        }

        // 3. Extract the OAuth / device verification URL and optional device code. (In
        //    agy's line mode the link is whole once the prompt for the code follows it.)
        let need_url = active.snapshot.lock().unwrap().auth_url.is_none();
        let need_code = active.cli == CliKind::Codex && active.snapshot.lock().unwrap().device_code.is_none();
        if need_url || need_code {
            let whole = !active.line_mode || screen.contains("Paste the authorization code");
            let found_url = if need_url && whole { read_url_file(&url_file).or_else(|| extract_oauth_url_from_screen(&screen)) } else { None };
            let found_device_code = if need_code { extract_device_code(&screen) } else { None };
            let mut snap = active.snapshot.lock().unwrap();
            // (A sign-in that has finished since the check above, cancelled most likely, gets
            // no link or code after its end.)
            if (found_url.is_some() || found_device_code.is_some()) && !finished(snap.state) {
                if let Some(url) = found_url {
                    snap.auth_url = Some(url);
                }
                if let Some(dc) = found_device_code {
                    snap.device_code = Some(dc);
                }
                // (Codex can print its link before its code: the instruction follows the code
                // when it comes.)
                if snap.auth_url.is_some() && matches!(snap.state, AgyLoginState::Starting | AgyLoginState::AwaitingCode) {
                    snap.state = AgyLoginState::AwaitingCode;
                    snap.detail = Some(if snap.device_code.is_some() {
                        "Open the URL in your browser and enter the one-time code shown above. Sign-in finishes automatically.".into()
                    } else {
                        PASTE_CODE.into()
                    });
                }
            }
        }

        // 4. Handle exit. (By now the terminal is read to its end and the code is known.)
        if !pty.is_alive() {
            let code = pty.exit_code().unwrap_or(-1);
            let name = cli_display_name(active.cli);
            if !active.line_mode || code == 0 {
                match written() {
                    Ok(Some(staged)) => {
                        manager.install_signed_in(&active, staged, deadline);
                        cleanup_session(&active);
                        return;
                    }
                    Err(why) => {
                        fail(format!("{name} ended without a sign-in Armada can install: {why}."));
                        cleanup_session(&active);
                        return;
                    }
                    Ok(None) => {}
                }
            }
            if !active.cancelled.load(Ordering::SeqCst) {
                let said = if active.line_mode { agy_line_error(&pty.plain_text(48)) } else { None };
                fail(said.map_or_else(|| format!("{name} sign-in exited before completing (exit {code})."), str::to_owned));
            }
            cleanup_session(&active);
            return;
        }

        if active.line_mode
            && active.code_submitted.load(Ordering::SeqCst)
            && let Some((before, _)) = screen.rsplit_once("Paste the authorization code")
            && agy_line_error(before) == Some(AGY_CODE_REFUSED)
        {
            // Some versions ask again after the rejection and never exit.
            fail(AGY_CODE_REFUSED.into());
            cleanup_session(&active);
            return;
        }
        if !active.line_mode && (reported_refusals != 0 || active.code_submitted.load(Ordering::SeqCst)) {
            // The old prompt can still show an earlier refusal while the program checks
            // a fresh code. Count only the rows still visible, without retaining their text.
            let visible = screen.lines().filter(|line| line.contains("invalid_grant") || line.contains("Failed to exchange") || line.contains("authentication failed")).count();
            reported_refusals = reported_refusals.min(visible);
            let mut snap = active.snapshot.lock().unwrap();
            if visible > reported_refusals && snap.state == AgyLoginState::Exchanging {
                reported_refusals = visible;
                snap.state = AgyLoginState::AwaitingCode;
                snap.detail = Some(PASTE_CODE.into());
                snap.error = Some("Provider rejected that authorization code. Try signing in again or paste a fresh code.".into());
                active.code_submitted.store(false, Ordering::SeqCst);
            }
        }

        std::thread::sleep(Duration::from_millis(80));
    }

    if !active.cancelled.load(Ordering::SeqCst) {
        let mut snap = active.snapshot.lock().unwrap();
        if !matches!(snap.state, AgyLoginState::Completed | AgyLoginState::Failed | AgyLoginState::Cancelled) {
            snap.state = AgyLoginState::Failed;
            snap.error = Some(format!("{} sign-in timed out after 10 minutes.", cli_display_name(active.cli)));
        }
    }
    cleanup_session(&active);
}

const PASTE_CODE: &str = "Open the URL in your browser, sign in, and paste the authorization code below.";
/// What the sign-in says when agy asks which plan to use for the account.
const AGY_PLAN_ERROR: &str = "Antigravity asks which plan to use for this Google account, and this sign-in cannot ask you yet. Run “agy login” in a terminal on this host to sign in and choose a plan.";
/// What the sign-in says when Google refused the code.
const AGY_CODE_REFUSED: &str = "Google did not accept that authorization code. It may have expired or been used already. Start a new sign-in and try again.";
/// What the sign-in says when agy could not reach Google.
const AGY_OFFLINE: &str = "Antigravity could not reach Google to finish signing in. Check this host’s network connection, then start a new sign-in.";
/// What the sign-in says of any other error agy gave.
const AGY_FAILED: &str = "Antigravity could not finish signing in. Start a new sign-in, or run “agy login” in a terminal on this host to see Antigravity’s own error.";

/// Our words for how `agy login --no-browser` ended, where its last line starting "Error:"
/// says it failed. None of agy's words are passed on, since agy can repeat what was pasted.
fn agy_line_error(screen: &str) -> Option<&'static str> {
    let line = screen.lines().rev().find_map(|l| l.trim().strip_prefix("Error:"))?;
    Some(if line.contains("invalid_grant") {
        AGY_CODE_REFUSED
    } else if line.contains("Post \"") {
        // (Go's words for a request that had no answer, such as `token exchange failed: Post
        // "https://oauth2.googleapis.com/token": dial tcp: …`. agy logs "network error" with
        // it.)
        AGY_OFFLINE
    } else {
        AGY_FAILED
    })
}

fn cleanup_session(active: &ActiveLogin) {
    if let Some(pty) = active.pty.lock().unwrap().take()
        && pty.is_alive()
    {
        pty.terminate(Duration::from_millis(200));
    }
    let _ = std::fs::remove_dir_all(&active.staging_dir);
}

fn read_url_file(url_file: &Path) -> Option<String> {
    let raw = String::from_utf8(read_regular_bounded(url_file, 64 * 1024)?).ok()?;
    let trimmed = raw.trim();
    if (trimmed.starts_with("https://") || trimmed.starts_with("http://")) && !trimmed.contains(char::is_whitespace) { Some(trimmed.to_owned()) } else { None }
}

fn extract_oauth_url_from_screen(screen: &str) -> Option<String> {
    let start = screen
        .find("https://accounts.google.com/")
        .or_else(|| screen.find("https://auth.openai.com/"))
        .or_else(|| screen.find("https://claude.ai/"))
        .or_else(|| screen.find("https://console.anthropic.com/"))
        .or_else(|| screen.find("https://"))?;
    let tail = &screen[start..];
    let mut url = String::new();
    for line in tail.lines() {
        let part = line.trim();
        if part.is_empty() {
            if !url.is_empty() {
                break;
            }
            continue;
        }
        if !url.is_empty() && (part.contains(' ') || part.starts_with('─') || part.starts_with("Copy ") || part.starts_with('(')) {
            break;
        }
        if let Some((link, _)) = part.split_once(char::is_whitespace) {
            url.push_str(link);
            break;
        }
        url.push_str(part);
        if part.len() < 70 {
            break;
        }
    }
    url.truncate(url.trim_end_matches(['.', ',', ';', ':', '!', '?', ')', ']', '>', '"', '。', '，']).len());
    (url.starts_with("https://") && url.len() > 20).then_some(url)
}

/// Extract a device-auth verification code like `ABCD-12345` printed by `codex login --device-auth`.
fn extract_device_code(screen: &str) -> Option<String> {
    for tok in screen.split_whitespace() {
        let clean = tok.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '-');
        if let Some((a, b)) = clean.split_once('-')
            && (3..=5).contains(&a.len())
            && (4..=6).contains(&b.len())
            && a.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
            && b.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
        {
            return Some(clean.to_owned());
        }
    }
    None
}

/// A missing file is an empty store. Anything we cannot safely read is unknown.
fn pi_file(path: &Path) -> Option<serde_json::Map<String, serde_json::Value>> {
    match path.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(Default::default()),
        Ok(meta) if meta.is_file() => serde_json::from_slice(&read_regular_bounded(path, MAX_TOKEN_FILE)?).ok(),
        _ => None,
    }
}

fn pi_env_key(name: &str) -> bool {
    std::env::var(name).is_ok_and(|value| !value.trim().is_empty())
}

/// Pi can run commands and interpolate variables. Never run a command on a status
/// request. Only recognise references to the provider keys Armada passes to Pi.
fn pi_key(value: &str) -> Option<bool> {
    let key = value.trim();
    if key.starts_with('!') {
        return None;
    }
    if key.contains('$') {
        let name = key.strip_prefix('$')?;
        let name = name.strip_prefix('{').and_then(|s| s.strip_suffix('}')).unwrap_or(name);
        return (olo_armada_pty::pty::PROVIDER_KEYS.contains(&name) && pi_env_key(name)).then_some(true);
    }
    Some(!key.is_empty())
}

/// The most a provider's token file is read of.
const MAX_TOKEN_FILE: u64 = 1024 * 1024;

/// `path`'s bytes where it is a regular file of at most `max` (not a link, a pipe or a
/// device): what the provider's program wrote, which it could make anything. (Read whole by
/// its name, a pipe there held the sign-in past its ten minutes.)
pub(crate) fn read_regular_bounded(path: &Path, max: u64) -> Option<Vec<u8>> {
    use std::io::Read as _;
    let file = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.file_type().is_file() || meta.len() > max {
        return None;
    }
    let mut out = Vec::new();
    file.take(max + 1).read_to_end(&mut out).ok()?;
    (out.len() as u64 <= max).then_some(out)
}

/// A step of putting a sign-in in the home that failed.
enum Missed {
    /// A file did not reach its place.
    Place(String),
    /// A folder whose names changed could not be synced to the disk.
    Sync(std::io::Error),
    /// An older sign-in file, `~/{rel}`, stayed.
    Remove(&'static str, std::io::Error),
}

impl Missed {
    /// Said where the sign-in failed: the program reads the account it read before.
    fn failure(&self, cli: CliKind) -> String {
        match self {
            Missed::Place(why) => why.clone(),
            Missed::Sync(_) => format!("The host couldn’t save the {} sign-in folder to disk. Check the disk and try again.", cli_display_name(cli)),
            Missed::Remove(rel, _) => format!("The host couldn’t remove ~/{rel}. Check the folder’s permissions and try again."),
        }
    }

    /// Said where the new account is in use all the same.
    fn warning(&self) -> String {
        match self {
            Missed::Remove(rel, e) => {
                format!("The new account is in use, though the older sign-in file at ~/{rel} could not be removed: {e}. You can remove that file by hand.")
            }
            Missed::Sync(e) => {
                format!("The new account is in use, though the folder could not be synced to disk: {e}. The sign-in could be lost if the host loses power before the disk writes it.")
            }
            Missed::Place(why) => why.clone(),
        }
    }
}

fn install_token_atomic(real_home: &Path, rel_path: &str, token_bytes: &[u8]) -> Result<(), Missed> {
    let target = real_home.join(rel_path);
    let cannot_save = || Missed::Place(format!("The host couldn’t save ~/{rel_path}. Check the folder’s permissions and free space."));
    let parent = target.parent().ok_or_else(cannot_save)?;
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(parent).map_err(|_| cannot_save())?;

    // (A name of its own, made new, never through a link: one guessed and left there as a
    // link had this write go to whatever it led to.)
    let tmp = parent.join(format!(".armada-auth-token.tmp.{}", new_id()));
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).custom_flags(libc::O_NOFOLLOW).mode(0o600).open(&tmp).map_err(|_| cannot_save())?;
    let placed = (|| {
        f.write_all(token_bytes).and_then(|()| f.sync_all()).map_err(|_| cannot_save())?;
        if rel_path == AGY_TOKEN_REL {
            return publish_legacy(real_home, &tmp, &f, &target, parent);
        }
        std::fs::rename(&tmp, &target).map_err(|_| cannot_save())?;
        sync_dir(parent)
    })();
    if placed.is_err() && same_file(&tmp, &f) {
        let _ = std::fs::remove_file(&tmp);
    }
    placed
}

fn same_file(path: &Path, file: &std::fs::File) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    matches!((path.symlink_metadata(), file.metadata()), (Ok(a), Ok(b)) if (a.dev(), a.ino()) == (b.dev(), b.ino()))
}

/// agy keeps reading the unified account until its marker is gone. Keep
/// the previous legacy file until the switch has succeeded too.
fn publish_legacy(home: &Path, tmp: &Path, file: &std::fs::File, target: &Path, parent: &Path) -> Result<(), Missed> {
    use std::io::ErrorKind::NotFound;
    let marker = home.join(AGY_UNIFIED_MARKER_REL);
    let cannot_save = || Missed::Place(format!("The host couldn’t save ~/{AGY_TOKEN_REL}. Check the folder’s permissions and free space."));
    match marker.symlink_metadata() {
        Err(e) if e.kind() == NotFound => {
            std::fs::rename(tmp, target).map_err(|_| cannot_save())?;
            return sync_dir(parent);
        }
        Err(e) => return Err(Missed::Remove(AGY_UNIFIED_MARKER_REL, e)),
        Ok(_) => {}
    }
    let previous = parent.join(format!(".armada-previous.{}", new_id()));
    let saved = match std::fs::OpenOptions::new().read(true).custom_flags(libc::O_PATH | libc::O_NOFOLLOW).open(target) {
        Ok(old) if old.metadata().is_ok_and(|m| m.is_file()) => {
            std::fs::hard_link(target, &previous).map_err(|_| cannot_save())?;
            if !same_file(&previous, &old) {
                return Err(cannot_save());
            }
            Some(old)
        }
        Err(e) if e.kind() == NotFound => None,
        Ok(_) | Err(_) => return Err(cannot_save()),
    };
    let remove_saved = || {
        if let Some(old) = &saved {
            if !same_file(&previous, old) {
                return Err(cannot_save());
            }
            std::fs::remove_file(&previous).map_err(|_| cannot_save())?;
        }
        Ok(())
    };
    if !same_file(tmp, file) || saved.as_ref().is_some_and(|old| !same_file(target, old)) || std::fs::rename(tmp, target).is_err() {
        remove_saved()?;
        return Err(cannot_save());
    }
    let switched = sync_dir(parent).and_then(|()| remove_stale(home, AGY_UNIFIED_MARKER_REL));
    // A failed stat is not proof that the marker went away. Restore
    // the previous file only while both names still belong to this switch.
    if switched.is_err() && !matches!(marker.symlink_metadata(), Err(e) if e.kind() == NotFound) && same_file(target, file) {
        if let Some(old) = &saved {
            if !same_file(&previous, old) {
                return Err(cannot_save());
            }
            std::fs::rename(&previous, target).map_err(|_| cannot_save())?;
        } else {
            std::fs::remove_file(target).map_err(|_| cannot_save())?;
        }
        sync_dir(parent)?;
    } else if saved.is_some() {
        remove_saved()?;
        sync_dir(parent)?;
    }
    switched
}

/// Makes the names in `dir` durable: a rename or a removal there is on disk.
fn sync_dir(dir: &Path) -> Result<(), Missed> {
    std::fs::File::open(dir).and_then(|d| d.sync_all()).map_err(Missed::Sync)
}

/// A sign-in the program wrote into its staging home, read whole and checked before the real
/// home changes.
struct Staged {
    /// The file under the home it goes to.
    rel: &'static str,
    token: Vec<u8>,
    /// agy's marker for a unified sign-in, as agy wrote it.
    marker: Option<Vec<u8>>,
    meta: TokenMeta,
}

/// What `cli`'s sign-in program wrote into `staging`: nothing yet, or all of it; or why it
/// cannot be installed. (agy's sign-in is in the file agy itself would read there.)
fn staged_sign_in(cli: CliKind, staging: &Path) -> Result<Option<Staged>, String> {
    let Some(rel) = token_rel_path(cli, staging) else { return Ok(None) };
    let path = staging.join(rel);
    if matches!(std::fs::symlink_metadata(&path), Err(e) if e.kind() == std::io::ErrorKind::NotFound) {
        return Ok(None);
    }
    let token = read_regular_bounded(&path, MAX_TOKEN_FILE).ok_or("its sign-in is not a regular file of at most 1 MiB")?;
    let meta = parse_token_metadata(cli, &token)?;
    let marker = match rel {
        AGY_UNIFIED_TOKEN_REL => Some(read_regular_bounded(&staging.join(AGY_UNIFIED_MARKER_REL), MAX_MARKER_FILE).ok_or("its unified sign-in marker is not a regular file of at most 4 KiB")?),
        _ => None,
    };
    Ok(Some(Staged { rel, token, marker, meta }))
}

/// The sign-in `cli`'s program reads under `home` now, where it is a file that can be read.
fn reads_now(home: &Path, cli: CliKind) -> Option<Vec<u8>> {
    read_regular_bounded(&home.join(token_rel_path(cli, home)?), MAX_TOKEN_FILE)
}

/// Installs agy's new sign-in in `home` in the layout agy wrote it in staging, so agy reads
/// the new account. The token goes first. For a unified sign-in the marker follows, and the
/// legacy token is removed last. For a legacy sign-in the marker and the unified token are
/// removed once the legacy token is on disk. No other account's token stays behind.
fn install_agy(home: &Path, staged: &Staged) -> Result<(), Missed> {
    install_token_atomic(home, staged.rel, &staged.token)?;
    match &staged.marker {
        Some(marker) => {
            install_token_atomic(home, AGY_UNIFIED_MARKER_REL, marker)?;
            remove_stale(home, AGY_TOKEN_REL)
        }
        None => remove_stale(home, AGY_UNIFIED_TOKEN_REL),
    }
}

/// Removes `rel` under `home` where it is there, durably.
fn remove_stale(home: &Path, rel: &'static str) -> Result<(), Missed> {
    let path = home.join(rel);
    match std::fs::remove_file(&path) {
        Ok(()) => sync_dir(path.parent().unwrap_or(home)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(Missed::Remove(rel, e)),
    }
}

const SIGN_IN_REPLACED: &str = "A new sign-in replaced this one.";

fn cancelled_detail(cli: CliKind) -> String {
    format!("Sign-in canceled. Existing {} account unchanged.", cli_display_name(cli))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verifies the complete interactive Antigravity sign-in lifecycle against a mock `agy` CLI:
    /// login chooser auto-select -> unwrapped OAuth URL capture via xdg-open shim -> code submission ->
    /// atomic 0600 token installation -> status reflects the new email without leaking tokens.
    #[test]
    fn interactive_agy_login_captures_url_submits_code_and_installs_token() {
        let root = crate::engine::tests::short_test_dir("aa");
        let state_dir = root.join("state");
        let home_dir = root.join("home");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(&home_dir).unwrap();

        let fake_agy = root.join("fake-agy");
        std::fs::write(
            &fake_agy,
            r#"#!/bin/sh
echo "Welcome to the Antigravity CLI. You are currently not signed in."
echo "Select login method:"
echo " > 1. Google OAuth"
IFS= read -r _choice
xdg-open "https://accounts.google.com/o/oauth2/auth?client_id=test&state=xyz123"
echo "Paste the authorization code below:"
IFS= read -r code
if [ "$code" = "REFUSED" ]; then
  echo "Failed to exchange code: invalid_grant"
  echo "Paste the authorization code below:"
  IFS= read -r code
fi
if [ "$code" = "VALID-CODE-42" ]; then
  left=300
  while [ ! -f "$0.release" ]; do
    left=$((left - 1))
    [ "$left" -gt 0 ] || { echo "Timed out waiting for the test to release the exchange" >&2; exit 2; }
    sleep 0.1
  done
  mkdir -p "$HOME/.gemini/antigravity-cli"
  printf '{"token":{"access_token":"tok_secret_123","refresh_token":"ref_456","expiry":"2026-12-31T00:00:00Z"},"auth_method":"consumer","id_token_email":"sam@example.com"}' > "$HOME/.gemini/antigravity-cli/antigravity-oauth-token"
  echo "Signed in!"
  exit 0
fi
echo "Failed to exchange code: invalid_grant"
exit 1
"#,
        )
        .unwrap();
        std::fs::set_permissions(&fake_agy, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mgr = Arc::new(AgyAuthManager::with_agy_binary(state_dir, home_dir.clone(), fake_agy));
        let before = mgr.status();
        assert!(before.cli_available);
        assert!(!before.signed_in);

        let started = mgr.start_login().unwrap();
        assert_eq!(started.state, AgyLoginState::AwaitingCode, "expected AwaitingCode: {started:?}");
        assert_eq!(started.auth_url.as_deref(), Some("https://accounts.google.com/o/oauth2/auth?client_id=test&state=xyz123"));

        mgr.submit_code(&started.login_id, "REFUSED").unwrap();
        let again = settled(&mgr, &started.login_id);
        assert_eq!(again.state, AgyLoginState::AwaitingCode);
        assert!(again.error.is_some());
        assert_eq!(again.detail, started.detail, "the host still says it is exchanging a rejected code");

        // Leave the first refusal on screen while the program checks the second code.
        let mut done = mgr.submit_code(&started.login_id, "VALID-CODE-42").unwrap();
        std::fs::write(root.join("fake-agy.release"), []).unwrap();
        assert_eq!(done.state, AgyLoginState::Exchanging, "the first refusal was reported again for a fresh code");
        assert!(done.error.is_none());
        let deadline = Instant::now() + Duration::from_secs(30);
        while done.state == AgyLoginState::Exchanging && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
            done = mgr.poll_login(&started.login_id).unwrap();
        }
        assert_eq!(done.state, AgyLoginState::Completed, "expected Completed: {done:?}");
        assert_eq!(done.email.as_deref(), Some("sam@example.com"));
        assert_eq!(done.restarting_agents, Some(0));
        let late = mgr.submit_code(&started.login_id, "late").unwrap();
        assert_eq!((late.state, late.email), (done.state, done.email));

        let after = mgr.status();
        assert!(after.signed_in);
        assert_eq!(after.email.as_deref(), Some("sam@example.com"));
        assert_eq!(after.auth_method.as_deref(), Some("consumer"));

        let installed = home_dir.join(AGY_TOKEN_REL);
        let mode = std::fs::metadata(&installed).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "token file must be 0600");

        // Verify device-code extraction helper for Codex --device-auth.
        assert_eq!(extract_device_code("Enter code WXYZ-98765 at https://auth.openai.com/codex/device"), Some("WXYZ-98765".into()));

    }

    /// A link longer than a row of the sign-in's terminal (160 columns).
    const LONG_URL: &str = "https://accounts.google.com/o/oauth2/auth?access_type=offline&client_id=test&code_challenge=0123456789abcdefghijklmnopqrstuvwxyz0123456789abcdefghijklmnopqrstuvwxyz0123456789abcdefghijklmnopqrstuvwxyz0123456789abcdefghijklmnopqrstuvwxyz&state=s1";

    /// A fake `agy` 1.6. Its help lists `--no-browser`, on stderr as agy's does. A word in
    /// the file `help-mode` beside it has the help hang on the fifo `gate`: after closing its
    /// output (`closed`), with no output at all (`stall`), or the first time only, until the
    /// gate opens (`hold`). Each help writes its process id to `help.pid` and a line to
    /// `asked`.
    ///
    /// `agy login --no-browser` prints the link and the prompt as agy does, reads the code,
    /// and does what the code names: a unified sign-in (`unified:EMAIL`), one whose marker is
    /// too big to be agy's (`bigmarker:EMAIL`), a legacy one (`legacy:EMAIL`), one agy itself
    /// would not read (`enterprise:EMAIL`), a plan to choose after saving the sign-in
    /// (`plan`), a code Google refuses (`bad`), Google out of reach (`offline`), or another
    /// error that repeats the code.
    fn fake_line_agy(root: &Path) -> PathBuf {
        let fake = root.join("fake-agy");
        let script = r#"#!/bin/sh
d=$(dirname "$0")
if [ "$1 $2" = "login --help" ]; then
  echo $$ > "$d/help.pid"
  echo asked >> "$d/asked"
  case "$(cat "$d/help-mode" 2>/dev/null)" in
    closed) echo "  --no-browser" >&2; exec >&- 2>&-; read -r x < "$d/gate";;
    stall) read -r x < "$d/gate";;
    hold) exec 3<>"$d/gate"; mkdir "$d/held" 2>/dev/null && read -r x <&3;;
    fail-once) rm "$d/help-mode"; echo "agy: could not start" >&2; exit 1;;
    long) printf '%65503s' x >&2;;
  esac
  echo "Usage: agy login [flags]" >&2
  echo "  --no-browser  Print the sign-in URL and paste the authorization code instead of opening a browser" >&2
  exit 0
fi
[ "$1 $2" = "login --no-browser" ] || { echo "started as: $*"; exit 2; }
echo "Open this URL in a browser to sign in with Google:"
echo
if [ -f "$d/inline" ]; then echo '  https://accounts.google.com/test?state=s1. Open this link in a browser.'; else echo "  LONG_URL"; fi
echo
echo "Paste the authorization code (or full callback URL) and press Enter:"
IFS= read -r code
dir="$HOME/.gemini/antigravity-cli"
mkdir -p "$dir"
token() { printf '{"token":{"access_token":"tok_secret","refresh_token":"ref","expiry":"2026-12-31T00:00:00Z"},"auth_method":"consumer","id_token_email":"%s"}' "$1"; }
case "$code" in
  unified:*) token "${code#unified:}" > "$dir/antigravity-oauth-token-unified"; : > "$HOME/.gemini/antigravity-unified-session"; echo "Signed in."; exit 0;;
  bigmarker:*) token "${code#bigmarker:}" > "$dir/antigravity-oauth-token-unified"; printf '%4097s' x > "$HOME/.gemini/antigravity-unified-session"; echo "Signed in."; exit 0;;
  legacy:*) token "${code#legacy:}" > "$dir/antigravity-oauth-token"; echo "Signed in."; exit 0;;
  enterprise:*) printf '{"token":{"access_token":"tok_secret"},"auth_method":"enterprise","id_token_email":"%s"}' "${code#enterprise:}" > "$dir/antigravity-oauth-token"; echo "Signed in."; exit 0;;
  plan) token planned@example.com > "$dir/antigravity-oauth-token-unified"; : > "$HOME/.gemini/antigravity-unified-session"
    echo "Select a plan:"; echo "  1. Plan A"; echo "  2. Plan B"; printf "Enter plan number (1-2, or q to cancel): "; IFS= read -r n; exit 1;;
  bad) echo 'Error: token exchange failed: oauth2: "invalid_grant" "Malformed auth code."'; exit 1;;
  retry) echo 'Error: invalid_grant'; echo 'Paste the authorization code:'; IFS= read -r again; exit 1;;
  offline) echo 'Error: token exchange failed: Post "https://oauth2.googleapis.com/token": dial tcp: lookup oauth2.googleapis.com: no such host'; exit 1;;
  *) echo "Error: could not use $code"; exit 1;;
esac
"#;
        std::fs::write(&fake, script.replace("LONG_URL", LONG_URL)).unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        fake
    }

    /// A manager over a fresh state folder and home of `root`, with `agy` the fake.
    fn line_manager(root: &Path) -> (Arc<AgyAuthManager>, PathBuf) {
        line_manager_guarded(root, AGY_HELP_HANG_GUARD)
    }

    /// As [`line_manager`], giving agy's help `guard` to answer in.
    fn line_manager_guarded(root: &Path, guard: Duration) -> (Arc<AgyAuthManager>, PathBuf) {
        let (state_dir, home_dir) = (root.join("state"), root.join("home"));
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(&home_dir).unwrap();
        let mgr = AgyAuthManager::with_agy_binary(state_dir, home_dir.clone(), fake_line_agy(root));
        mgr.set_help_guard(guard, guard);
        (Arc::new(mgr), home_dir)
    }

    #[test]
    fn a_sign_in_link_ends_before_the_sentence_beside_it() {
        let root = crate::engine::tests::short_test_dir("inline");
        let (mgr, _) = line_manager(&root);
        std::fs::write(root.join("inline"), "").unwrap();
        let started = settled(&mgr, &mgr.start_login().unwrap().login_id);
        mgr.cancel_login(&started.login_id).unwrap();
        assert_eq!(started.auth_url.as_deref(), Some("https://accounts.google.com/test?state=s1"));
    }

    #[test]
    fn a_code_too_long_for_the_terminal_never_submits_its_prefix() {
        let root = crate::engine::tests::short_test_dir("long-code");
        let (mgr, _) = line_manager(&root);
        let started = settled(&mgr, &mgr.start_login().unwrap().login_id);
        let refused = mgr.submit_code(&started.login_id, &"é".repeat(2048)).is_err();
        let ended = mgr.cancel_login(&started.login_id).unwrap();
        assert!(refused, "a 4096-byte code reached the terminal");
        assert_eq!(ended.state, AgyLoginState::Cancelled);
    }

    #[test]
    fn a_line_mode_rejection_does_not_wait_for_the_program_to_exit() {
        let root = crate::engine::tests::short_test_dir("line-retry");
        let (mgr, _) = line_manager(&root);
        let started = settled(&mgr, &mgr.start_login().unwrap().login_id);
        let refused = mgr.submit_code(&started.login_id, "retry").unwrap();
        mgr.cancel_login(&started.login_id).unwrap();
        assert_eq!(refused.error.as_deref(), Some(AGY_CODE_REFUSED));
        assert_ne!(refused.state, AgyLoginState::Exchanging);
    }

    /// A fifo at `path` that nothing writes to, until a test opens it.
    fn gate(path: &Path) {
        let c = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: `c` is a valid C string for the call's length.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0, "mkfifo");
    }

    /// Lets the help that `gate` holds answer, or fails where that help has gone. (The fake
    /// holds the gate open before it says it is held, so a writer finds it there.)
    fn release(gate: &Path) {
        use std::io::Write as _;
        let opened = std::fs::OpenOptions::new().write(true).custom_flags(libc::O_NONBLOCK).open(gate);
        let mut gate = opened.expect("the held help had ended before it was released");
        gate.write_all(b"go\n").unwrap();
    }

    /// What `f` gives, in a thread of its own, or a panic once it has hung.
    fn unhung<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        rx.recv_timeout(Duration::from_secs(75)).expect("it hung")
    }

    /// The sign-in once it no longer starts or exchanges. (Its thread reads the program's
    /// terminal every 80 ms; the guard ends only a test that hangs.)
    fn settled(mgr: &AgyAuthManager, login_id: &str) -> AgyLoginSession {
        let guard = Instant::now() + Duration::from_secs(75);
        loop {
            let sess = mgr.poll_login(login_id).unwrap();
            if !matches!(sess.state, AgyLoginState::Starting | AgyLoginState::Exchanging) || Instant::now() > guard {
                return sess;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// A line-mode sign-in with `code` pasted, once agy has ended, checking on the way that
    /// the dialog got the whole link though it wraps on the terminal.
    fn line_sign_in(mgr: &Arc<AgyAuthManager>, code: &str) -> AgyLoginSession {
        let started = settled(mgr, &mgr.start_login().unwrap().login_id);
        assert_eq!(started.state, AgyLoginState::AwaitingCode, "{started:?}");
        assert_eq!(started.auth_url.as_deref(), Some(LONG_URL), "the link, whole");
        mgr.submit_code(&started.login_id, code).unwrap();
        settled(mgr, &started.login_id)
    }

    /// A sign-in with agy 1.6's line mode is left in the layout agy reads, and status reads
    /// the account agy reads. A unified sign-in leaves the unified token and its marker, and
    /// the legacy token of the account before goes. A legacy one leaves the legacy token, and
    /// the marker and the unified token go. (Fault: the daemon watched only the legacy file,
    /// which agy 1.6 does not write, so a sign-in waited out its ten minutes and installed
    /// nothing, 2026-12-18. And a legacy sign-in over a unified one left agy on the account
    /// before.)
    #[test]
    fn agy_line_sign_in_leaves_the_layout_agy_reads() {
        let root = crate::engine::tests::short_test_dir("al");
        let (mgr, home) = line_manager(&root);
        let legacy = home.join(AGY_TOKEN_REL);
        let (unified, marker) = (home.join(AGY_UNIFIED_TOKEN_REL), home.join(AGY_UNIFIED_MARKER_REL));
        std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        std::fs::write(&legacy, br#"{"token":{"access_token":"tok_old"},"auth_method":"consumer","id_token_email":"old@example.com"}"#).unwrap();
        assert_eq!(mgr.status().email.as_deref(), Some("old@example.com"));
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;

        let done = line_sign_in(&mgr, "unified:new@example.com");
        assert_eq!(done.state, AgyLoginState::Completed, "{done:?}");
        assert_eq!(done.email.as_deref(), Some("new@example.com"));
        assert_eq!(mgr.status().email.as_deref(), Some("new@example.com"), "status reads the unified token");
        assert_eq!(mode(&unified), 0o600);
        assert!(marker.is_file(), "the marker that has agy read the unified token");
        assert!(!legacy.exists(), "the account before was left in the legacy file");

        let done = line_sign_in(&mgr, "legacy:later@example.com");
        assert_eq!(done.state, AgyLoginState::Completed, "{done:?}");
        assert_eq!(mgr.status().email.as_deref(), Some("later@example.com"), "status reads the legacy token");
        assert_eq!(mode(&legacy), 0o600);
        assert!(!marker.exists(), "the marker left: agy would read the account before");
        assert!(!unified.exists(), "the account before was left in the unified file");
    }

    /// agy 1.6's line-mode sign-in ends when agy does, on what agy said, and always in our own
    /// words: a code Google refused, Google out of reach, a plan to choose with how to choose
    /// one, and any other error whatever was pasted. A sign-in agy itself would not read is
    /// refused as well, and status refuses one in the home. Nothing is installed, not even the
    /// token agy saved before it asked for a plan. (Fault: the full-screen sign-in waited at
    /// agy's plan list, and at "Press any key to go back." after an error it did not know,
    /// until its ten minutes ran out. A short pasted code reached the error line.)
    #[test]
    fn agy_line_sign_in_ends_on_agys_errors() {
        let root = crate::engine::tests::short_test_dir("ae");
        let (mgr, home) = line_manager(&root);
        let unreadable = "Antigravity ended without a sign-in Armada can install: its auth_method is not \"consumer\", the only kind agy reads.";
        let cases = [
            ("bad", AGY_CODE_REFUSED),
            ("offline", AGY_OFFLINE),
            ("plan", AGY_PLAN_ERROR),
            ("4/0AeanS0bLongPastedAuthorizationCode0123456789", AGY_FAILED),
            ("CODE-42", AGY_FAILED),
            ("enterprise:e@example.com", unreadable),
        ];
        for (code, said) in cases {
            let done = line_sign_in(&mgr, code);
            assert_eq!(done.state, AgyLoginState::Failed, "{code}: {done:?}");
            assert_eq!(done.error.as_deref(), Some(said), "{code}");
        }
        assert!(!home.join(".gemini").exists(), "a sign-in that failed installed something");
        let legacy = home.join(AGY_TOKEN_REL);
        std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        std::fs::write(&legacy, br#"{"token":{"access_token":"tok_x"},"auth_method":"enterprise","id_token_email":"e@example.com"}"#).unwrap();
        assert!(!mgr.status().signed_in, "status took a sign-in agy refuses");
    }

    /// A sign-in that fails part way through, over a home already signed in, says which
    /// account agy reads after it. A marker too big to be agy's stops it before the home
    /// changes. An old file that cannot be removed once the new account is in use leaves it
    /// signed in. One that keeps agy on the account before leaves it Failed. (Fault: the token
    /// went in before the marker was checked, so a sign-in said Failed while agy read the new
    /// account, 2026-12-18 review.)
    #[test]
    fn agy_sign_in_that_fails_part_way_says_which_account_agy_reads() {
        let root = crate::engine::tests::short_test_dir("ap");
        let (mgr, home) = line_manager(&root);
        let (legacy, unified, marker) = (home.join(AGY_TOKEN_REL), home.join(AGY_UNIFIED_TOKEN_REL), home.join(AGY_UNIFIED_MARKER_REL));
        std::fs::create_dir_all(unified.parent().unwrap()).unwrap();
        let old = br#"{"token":{"access_token":"tok_old"},"auth_method":"consumer","id_token_email":"old@example.com"}"#;
        std::fs::write(&unified, old).unwrap();
        std::fs::write(&marker, b"").unwrap();

        let done = line_sign_in(&mgr, "bigmarker:new@example.com");
        assert_eq!(done.state, AgyLoginState::Failed, "{done:?}");
        assert_eq!(std::fs::read(&unified).unwrap(), old, "the account before was replaced");
        assert_eq!(std::fs::read(&marker).unwrap(), b"", "the marker before was replaced");
        assert_eq!(mgr.status().email.as_deref(), Some("old@example.com"));

        // (A folder where the legacy token is to be removed.)
        std::fs::create_dir(&legacy).unwrap();
        let done = line_sign_in(&mgr, "unified:new@example.com");
        assert_eq!(done.state, AgyLoginState::Completed, "agy reads the new account: {done:?}");
        assert_eq!(done.detail.as_deref(), Some("Signed in to Antigravity as new@example.com."));
        let warning = done.warning.as_deref().expect("the file left behind was not said");
        let start = "The new account is in use, though the older sign-in file at ~/.gemini/antigravity-cli/antigravity-oauth-token could not be removed: ";
        assert!(warning.starts_with(start) && warning.ends_with(". You can remove that file by hand."), "{warning}");
        assert_eq!(mgr.status().email.as_deref(), Some("new@example.com"));

        // (A folder in the marker's place, which agy takes for the marker.)
        std::fs::remove_dir(&legacy).unwrap();
        std::fs::write(&legacy, old).unwrap();
        std::fs::remove_file(&marker).unwrap();
        std::fs::create_dir(&marker).unwrap();
        let done = line_sign_in(&mgr, "legacy:later@example.com");
        assert_eq!(done.state, AgyLoginState::Failed, "agy still reads the account before: {done:?}");
        assert_eq!(mgr.status().email.as_deref(), Some("new@example.com"));
        assert_eq!(std::fs::read(&legacy).unwrap(), old, "the failed switch replaced the earlier file");
        assert!(done.error.as_deref().is_some_and(|e| e.contains(AGY_UNIFIED_MARKER_REL)));
    }

    /// agy's help holds up no sign-in, and only a whole answer is kept for the program. A
    /// help that prints the flag, closes its output and runs on is ended at its guard: the
    /// flag serves that sign-in, and the help is asked again at the next. So is a help that
    /// stalls or exits 1. A help that answers and exits 0 is not asked again. (Fault: the
    /// daemon waited for the help's exit with no limit, and kept a help that hung or failed
    /// once as "no line mode" for good, 2026-12-18 reviews.)
    #[test]
    fn agy_help_that_hangs_or_fails_holds_up_no_sign_in() {
        let root = crate::engine::tests::short_test_dir("ah");
        gate(&root.join("gate"));
        let (mgr, _) = line_manager_guarded(&root, Duration::from_secs(1));
        let asked = || std::fs::read_to_string(root.join("asked")).map_or(0, |a| a.lines().count());
        let start = || {
            let started = unhung({
                let mgr = mgr.clone();
                move || mgr.start_login().unwrap()
            });
            settled(&mgr, &started.login_id)
        };

        std::fs::write(root.join("help-mode"), "closed").unwrap();
        let started = start();
        assert_eq!(started.auth_url.as_deref(), Some(LONG_URL), "the flag it printed was not used: {started:?}");
        let help: libc::pid_t = std::fs::read_to_string(root.join("help.pid")).unwrap().trim().parse().unwrap();
        // SAFETY: signal 0 only asks whether the process is there.
        assert_eq!(unsafe { libc::kill(help, 0) }, -1, "the help runs on");
        mgr.cancel_login(&started.login_id).unwrap();

        std::fs::write(root.join("help-mode"), "stall").unwrap();
        for _ in 0..2 {
            let stalled = start();
            mgr.cancel_login(&stalled.login_id).unwrap();
        }
        assert_eq!(asked(), 3, "a help that gave no whole answer was not asked again");

        std::fs::write(root.join("help-mode"), "fail-once").unwrap();
        let failed = start();
        assert_eq!(failed.state, AgyLoginState::Failed, "without the flag, the full-screen sign-in: {failed:?}");
        let answered = start();
        assert_eq!(answered.auth_url.as_deref(), Some(LONG_URL), "a help that failed once was kept: {answered:?}");
        mgr.cancel_login(&answered.login_id).unwrap();
        assert_eq!(asked(), 5);
        let again = start();
        assert_eq!(again.auth_url.as_deref(), Some(LONG_URL), "{again:?}");
        assert_eq!(asked(), 5, "a whole answer was asked for again");
        mgr.cancel_login(&again.login_id).unwrap();
    }

    /// A help that prints a long preamble before `--no-browser` still brings the line-mode
    /// sign-in. Here the flag straddles the 64 KiB mark. (Fault: only the first 64 KiB were
    /// searched, and that whole answer was kept as "no line mode" until the program
    /// changed, 2026-12-18 review.)
    #[test]
    fn a_flag_after_a_long_help_preamble_is_found() {
        let root = crate::engine::tests::short_test_dir("al");
        std::fs::write(root.join("help-mode"), "long").unwrap();
        let (mgr, _) = line_manager(&root);
        let started = settled(&mgr, &mgr.start_login().unwrap().login_id);
        assert_eq!((started.state, started.auth_url.as_deref()), (AgyLoginState::AwaitingCode, Some(LONG_URL)), "{started:?}");
        mgr.cancel_login(&started.login_id).unwrap();
    }

    /// The words for a folder that could not be synced after the new account was in use. (A
    /// failed sync cannot be made to happen in a test, so its words are checked here.)
    #[test]
    fn a_folder_that_could_not_be_synced_is_said_in_the_warning() {
        let missed = Missed::Sync(std::io::Error::from_raw_os_error(libc::EIO));
        let said = "The new account is in use, though the folder could not be synced to disk: Input/output error (os error 5). The sign-in could be lost if the host loses power before the disk writes it.";
        assert_eq!(missed.warning(), said);
    }

    /// Codex can print its link before its code. Once the code comes, the sign-in's line is
    /// the one for a device code, which the dialog shows under the code. (Fault: the line kept
    /// "paste the authorization code below", which the device form has no field for,
    /// 2026-12-18 review.)
    #[test]
    fn a_codex_code_after_its_link_brings_the_device_line() {
        let root = crate::engine::tests::short_test_dir("ac");
        gate(&root.join("gate"));
        let fake = root.join("fake-codex");
        let script = "#!/bin/sh\nd=$(dirname \"$0\")\nexec 3<>\"$d/gate\"\necho 'Open this link: https://auth.openai.com/codex/device'\nread -r x <&3\necho 'Enter this one-time code: WXYZ-98765'\nexec /bin/cat\n";
        std::fs::write(&fake, script).unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let (state_dir, home_dir) = (root.join("state"), root.join("home"));
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(&home_dir).unwrap();
        let mgr = Arc::new(AgyAuthManager::with_overrides(state_dir, home_dir, HashMap::from([(CliKind::Codex, fake)])));
        let started = unhung({
            let mgr = mgr.clone();
            move || mgr.start_login_for(CliKind::Codex).unwrap()
        });
        let linked = settled(&mgr, &started.login_id);
        assert_eq!((linked.state, linked.device_code.as_deref()), (AgyLoginState::AwaitingCode, None), "{linked:?}");
        release(&root.join("gate"));
        let guard = Instant::now() + Duration::from_secs(75);
        let coded = loop {
            let sess = mgr.poll_login(&started.login_id).unwrap();
            if sess.device_code.is_some() || Instant::now() > guard {
                break sess;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(coded.device_code.as_deref(), Some("WXYZ-98765"), "{coded:?}");
        let line = "Open the URL in your browser and enter the one-time code shown above. Sign-in finishes automatically.";
        assert_eq!(coded.detail.as_deref(), Some(line));
        mgr.cancel_login(&started.login_id).unwrap();
    }

    /// A sign-in that ends after the driver's check for a cancel keeps its own line: no link,
    /// code or instruction is written after its end. Here the sign-in reads as cancelled
    /// before the program prints its link, as when a Cancel lands just after that check.
    /// (Fault: the driver wrote the link, the code and the device line over a cancelled
    /// sign-in, so `oa agy login poll` printed a link beside Cancelled, 2026-12-18 review.)
    #[test]
    fn a_cancelled_sign_in_gets_no_link_after_its_end() {
        let root = crate::engine::tests::short_test_dir("ag");
        let fake = root.join("fake-codex");
        // The terminal buffers input even before the child starts reading.
        // The old FIFO could have no reader when cancellation won the race.
        let script = "#!/bin/sh\nread -r ready || exit 1\necho 'Open this link: https://auth.openai.com/codex/device'\necho 'Enter this one-time code: WXYZ-98765'\nread -r finish\n";
        std::fs::write(&fake, script).unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let (state_dir, home_dir) = (root.join("state"), root.join("home"));
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(&home_dir).unwrap();
        let mgr = Arc::new(AgyAuthManager::with_overrides(state_dir, home_dir, HashMap::from([(CliKind::Codex, fake)])));
        let started = unhung({
            let mgr = mgr.clone();
            move || mgr.start_login_for(CliKind::Codex).unwrap()
        });
        let active = mgr.sessions.lock().unwrap().get(&started.login_id).cloned().unwrap();
        let said = cancelled_detail(CliKind::Codex);
        assert!(active.staging_dir.exists(), "the sign-in had no staging");
        {
            let mut snap = active.snapshot.lock().unwrap();
            snap.state = AgyLoginState::Cancelled;
            snap.detail = Some(said.clone());
        }
        // (The link and the code on the program's screen, then the program's end: the driver
        // reads that screen at least once before it removes the staging.)
        let pty = active.pty.lock().unwrap().clone().unwrap();
        pty.write_input(b"\n".to_vec()).unwrap();
        let guard = Instant::now() + Duration::from_secs(75);
        while !pty.plain_text(48).contains("WXYZ-98765") {
            assert!(Instant::now() < guard, "the program never printed its code");
            std::thread::sleep(Duration::from_millis(20));
        }
        pty.write_input(b"\n".to_vec()).unwrap();
        while active.staging_dir.exists() {
            assert!(Instant::now() < guard, "the sign-in never ended");
            std::thread::sleep(Duration::from_millis(20));
        }
        let ended = mgr.poll_login(&started.login_id).unwrap();
        assert_eq!((ended.state, ended.auth_url.as_deref(), ended.device_code.as_deref(), ended.detail.as_deref()), (AgyLoginState::Cancelled, None, None, Some(said.as_str())), "{ended:?}");
    }

    /// A finished sign-in keeps its outcome when a newer one starts, and only the newest
    /// finished ones are kept. (Fault: each start cancelled every sign-in ever made, so an
    /// old failure read as Cancelled, and none was ever let go, 2026-12-18 review.)
    #[test]
    fn a_finished_sign_in_keeps_its_outcome() {
        let root = crate::engine::tests::short_test_dir("af");
        let (mgr, _) = line_manager(&root);
        // (The tenth start finds nine finished, one more than are kept.)
        let ids: Vec<String> = (0..KEPT_FINISHED + 2).map(|_| line_sign_in(&mgr, "bad").login_id).collect();
        for error in [mgr.poll_login(&ids[0]).unwrap_err(), mgr.cancel_login(&ids[0]).unwrap_err(), mgr.submit_code(&ids[0], "late").unwrap_err()] {
            assert!(!error.contains(&ids[0]), "the expired sign-in's internal ID reached the caller");
        }
        for id in &ids[1..] {
            let kept = mgr.poll_login(id).unwrap();
            assert_eq!((kept.state, kept.error.as_deref()), (AgyLoginState::Failed, Some(AGY_CODE_REFUSED)), "{kept:?}");
        }
    }

    /// Of two sign-ins started together, only the newer can install. One still starting when
    /// a newer one starts ends Cancelled, its staging gone. (Fault: each start listed the
    /// sign-ins to end before the other was known, so both ran and the older one could
    /// install over the newer, 2026-12-18 review.)
    #[test]
    fn a_newer_sign_in_replaces_one_still_starting() {
        let root = crate::engine::tests::short_test_dir("an");
        gate(&root.join("gate"));
        std::fs::write(root.join("help-mode"), "hold").unwrap();
        let (mgr, _) = line_manager(&root);
        let first = {
            let mgr = mgr.clone();
            std::thread::spawn(move || mgr.start_login().unwrap())
        };
        let guard = Instant::now() + Duration::from_secs(75);
        while !root.join("held").exists() {
            assert!(Instant::now() < guard, "the first sign-in never asked agy's help");
            std::thread::sleep(Duration::from_millis(20));
        }
        let second = settled(&mgr, &mgr.start_login().unwrap().login_id);
        assert_eq!(second.state, AgyLoginState::AwaitingCode, "{second:?}");
        // (The first sign-in's help answers now.)
        release(&root.join("gate"));
        let first = unhung(move || first.join().unwrap());
        assert_eq!(first.state, AgyLoginState::Cancelled, "{first:?}");
        let staging = root.join("state").join(format!("provider-signin-{}-{}", CliKind::Antigravity.as_str(), first.login_id));
        assert!(!staging.exists(), "the first sign-in's staging stayed");

        mgr.submit_code(&second.login_id, "unified:second@example.com").unwrap();
        assert_eq!(settled(&mgr, &second.login_id).state, AgyLoginState::Completed);
        assert_eq!(mgr.status().email.as_deref(), Some("second@example.com"));

        // A replacement must also be explained when the older dialog already has its link.
        let linked = settled(&mgr, &mgr.start_login().unwrap().login_id);
        assert_eq!(linked.state, AgyLoginState::AwaitingCode);
        let last = mgr.start_login().unwrap();
        let cancelled = mgr.cancel_login(&last.login_id).unwrap();
        let replaced = mgr.poll_login(&linked.login_id).unwrap();
        assert_eq!(replaced.state, AgyLoginState::Cancelled);
        assert_eq!(first.detail.as_deref(), Some("A new sign-in replaced this one."));
        assert_eq!(replaced.detail, first.detail);
        assert_eq!(cancelled.detail.as_deref(), Some("Sign-in canceled. Existing Antigravity account unchanged."));
    }
}

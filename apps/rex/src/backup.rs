//! Direct-to-cloud backups for far Rex hosts (`olo-diskbackup-host`).
//!
//! Each Rex host runs its own static musl `olo-diskbackup-host` service
//! (`~/.local/share/olo/backup/`, systemd user unit `olo-backup.service`).
//! All backup data, compression, encryption, validation, pruning, and
//! restoration flow directly between the Rex host and the cloud target (Google
//! Drive) — zero backup traffic passes through this desktop.
//!
//! Olo Rex Client:
//! - probes a connected SSH host once on connect / Check Again (`probe`),
//! - deploys, upgrades, starts, and removes `olo-diskbackup-host` over SSH,
//! - streams live state via `olo-diskbackup-host watch` ONLY while Preferences
//!   is showing that host's page or Host Restore window (zero polling at rest),
//! - handles `BackupAct` actions from Preferences ▸ Olo Rex Client ▸ Hosts ▸
//!   `<host>` ▸ Backups and `BackupRestoreDo` actions from Host Restore,
//! - pipes OAuth & encryption credentials strictly via SSH stdin (never argv or
//!   temp files).

use std::{
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

use olo_diskbackup::{
    Key, Repo,
    drive::Drive,
    host::{self, Ask, ProbeStatus, RestoreEntry, RestoreProgress, View, Where},
};
use olo_diskbackup_ui::{BackupAct, DriveChoices, apply_settings_act, restore::beside_name};
use olo_google::accounts::{self, Service};
use olo_protocol::diskbackup::{Doing, Target};
use olo_rex_client::provision::shell_word;
use olo_rex_panels::records::{BackupRestoreDo, BackupStands, HostBackupPage, HostBackupRestorePage, RestoreConfirm, RestoreTarget};
use olo_system::secrets;
use serde_json::Value;

use crate::{hub::RexHub, pool::Reach};

/// Where the host backup daemon lives under the remote account's home.
const DIR: &str = ".local/share/olo/backup";
/// Systemd user unit name on the Rex host.
const UNIT: &str = "olo-backup.service";
/// Encryption key title in Olo Passwords (shared with desktop DiskBackup).
const KEY_TITLE: &str = "DiskBackup Key";

/// Whether this build of Olo Rex Client carries static `olo-diskbackup-host`
/// binaries for Linux hosts (absent if built with `OLO_DISKBACKUP_HOST_SKIP`).
pub fn carried() -> bool {
    olo_diskbackup_host_builds::builds().iter().any(|b| !b.bytes.is_empty())
}

/// Versioned binary filename on the remote host.
fn program() -> String {
    format!("olo-diskbackup-host-{}", olo_diskbackup_host_builds::ID.chars().filter(char::is_ascii_alphanumeric).collect::<String>())
}

fn endpoints() -> olo_diskbackup::oauth::Endpoints {
    match std::env::var("OLO_DISKBACKUP_GOOGLE_API") {
        Ok(base) if !base.is_empty() => olo_diskbackup::oauth::Endpoints { auth: format!("{base}/auth"), token: format!("{base}/token"), api: base },
        _ => olo_diskbackup::oauth::Endpoints::default(),
    }
}

async fn run(reach: &Reach, script: &str, input: Option<&[u8]>) -> Result<(bool, String), String> {
    let command = format!("sh -c {}", shell_word(script));
    let ran = match input {
        Some(input) => reach.ssh.put(&reach.target, reach.askpass.clone(), &command, input).await,
        None => reach.ssh.exec(&reach.target, reach.askpass.clone(), &command, &mut |_| {}).await,
    }
    .map_err(|e| e.to_string())?;
    Ok((ran.ok(), ran.output))
}

fn last(said: &str) -> String {
    said.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("the host said nothing").trim().trim_start_matches("olo-diskbackup-host: ").to_owned()
}

/// Single-command SSH probe of `olo-diskbackup-host` on a far host.
const PROBE: &str = r#"d="$HOME"/.local/share/olo/backup; if [ ! -x "$d/olo-diskbackup-host" ]; then echo none; exit 0; fi; echo "link $(readlink "$d/olo-diskbackup-host" 2> /dev/null)"; echo "version $("$d/olo-diskbackup-host" --version 2> /dev/null)"; if out=$(echo '{"do":"status"}' | "$d/olo-diskbackup-host" ctl 2> /dev/null); then echo "status $out"; else echo stopped; fi"#;

/// Parse the output of [`PROBE`] into [`BackupStands`].
pub fn read_probe(said: &str) -> BackupStands {
    let mut stands = BackupStands::default();
    for line in said.lines().map(str::trim) {
        if let Some(link) = line.strip_prefix("link ") {
            stands.installed = true;
            stands.current = link.trim() == program();
        } else if let Some(version) = line.strip_prefix("version ") {
            stands.installed = true;
            stands.speaks = version.trim().strip_prefix("olo-diskbackup-host ").and_then(|v| v.parse::<u32>().ok()) == Some(host::VERSION);
        } else if let Some(status) = line.strip_prefix("status ") {
            stands.running = true;
            if let Ok(parsed) = serde_json::from_str::<ProbeStatus>(status) {
                stands.status = Some(parsed);
            }
        }
    }
    stands
}

/// Probe `olo-diskbackup-host` on a Rex host over SSH.
pub async fn probe(reach: &Reach) -> Result<BackupStands, String> {
    let (_, said) = run(reach, PROBE, None).await?;
    Ok(read_probe(&said))
}

/// Send one [`Ask`] to `olo-diskbackup-host ctl` over SSH stdin and parse the
/// JSON reply.
pub async fn ask(reach: &Reach, ask: &Ask) -> Result<Value, String> {
    let line = serde_json::to_string(ask).map_err(|e| e.to_string())?;
    let ran = reach.ssh.put(&reach.target, reach.askpass.clone(), &format!("\"$HOME\"/{DIR}/olo-diskbackup-host ctl"), line.as_bytes()).await.map_err(|e| e.to_string())?;
    if ran.output.len() > 2 * host::MOST_SAID {
        return Err(olo_kit::words::tr("The backup service there answered more than expected.").to_string());
    }
    if !ran.ok() {
        return Err(if ran.output.trim().is_empty() { olo_kit::words::tr("The backup service there didn’t answer.").to_string() } else { last(&ran.output) });
    }
    let raw = ran.output.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or_default();
    let reply: Value = serde_json::from_str(raw).map_err(|_| olo_kit::words::tr("The backup service there answered something unexpected.").to_string())?;
    if let Some(err) = reply["error"].as_str() {
        return Err(err.to_owned());
    }
    Ok(reply)
}

/// Script that swaps the `olo-diskbackup-host` symlink, asks any running copy
/// to pause & save its resume marker cleanly (`upgrade`), installs/restarts
/// `olo-backup.service` (or starts it detached if systemd user isn't present),
/// and waits until its socket answers `status`.
fn service_script(name: &str) -> String {
    format!(
        "set -e; d=\"$HOME\"/{DIR}; ln -sfn {name} \"$d/olo-diskbackup-host\"; \
         echo '{{\"do\":\"upgrade\"}}' | \"$d/olo-diskbackup-host\" ctl > /dev/null 2>&1 || \
         echo '{{\"do\":\"stop_service\"}}' | \"$d/olo-diskbackup-host\" ctl > /dev/null 2>&1 || true; \
         export XDG_RUNTIME_DIR=\"${{XDG_RUNTIME_DIR:-/run/user/$(id -u)}}\"; \
         if command -v systemctl > /dev/null 2>&1 && systemctl --user show-environment > /dev/null 2>&1; then \
           u=\"${{XDG_CONFIG_HOME:-$HOME/.config}}/systemd/user\"; mkdir -p \"$u\"; \
           printf '[Unit]\\nDescription=Olo DiskBackup\\n\\n[Service]\\nExecStart=%s/olo-diskbackup-host serve\\nRestart=on-failure\\nRestartSec=5\\n\\n[Install]\\nWantedBy=default.target\\n' \"$d\" > \"$u/{UNIT}\"; \
           systemctl --user daemon-reload; systemctl --user enable {UNIT} > /dev/null 2>&1 || true; \
           systemctl --user restart {UNIT}; \
           loginctl enable-linger \"$(id -un)\" > /dev/null 2>&1 || true; \
         else (setsid nohup \"$d/olo-diskbackup-host\" serve > /dev/null 2>&1 &); fi; \
         i=0; while [ $i -lt 40 ]; do if echo '{{\"do\":\"status\"}}' | \"$d/olo-diskbackup-host\" ctl > /dev/null 2>&1; then echo running; exit 0; fi; i=$((i + 1)); sleep 0.25; done; \
         echo 'it did not start'; exit 5"
    )
}

/// Deploy (or upgrade) `olo-diskbackup-host` onto the Rex host and start
/// `olo-backup.service`.
pub async fn install(reach: &Reach) -> Result<(), String> {
    let name = program();
    let (_, said) = run(reach, &format!("uname -sm; [ -x \"$HOME\"/{DIR}/{name} ] && \"$HOME\"/{DIR}/{name} --version"), None).await?;
    let mut lines = said.lines();
    let uname = lines.next().unwrap_or_default().trim().to_owned();
    let there = lines.any(|l| l.trim() == format!("olo-diskbackup-host {}", host::VERSION));
    if !there {
        let mut kind = uname.split_whitespace();
        let (system, machine) = (kind.next().unwrap_or_default(), kind.next().unwrap_or_default());
        let Some(bytes) = (system == "Linux").then(|| olo_diskbackup_host_builds::for_machine(machine)).flatten() else {
            return Err(if uname.is_empty() {
                olo_kit::words::tr("Olo has no backup service for that host.").to_string()
            } else {
                olo_kit::tr!("Olo has no backup service for {}.", uname).to_string()
            });
        };
        let takes = format!(
            "set -e; d=\"$HOME\"/{DIR}; mkdir -p \"$d\"; chmod 700 \"$d\"; t=\"$d/.new.$$\"; trap 'rm -f \"$t\"' EXIT; cat > \"$t\"; \
             if [ \"$(wc -c < \"$t\" | tr -d ' ')\" != {len} ]; then echo 'it came short'; exit 3; fi; chmod 755 \"$t\"; \
             if ! \"$t\" --version > /dev/null 2>&1; then echo 'it does not run here'; exit 4; fi; mv -f \"$t\" \"$d/{name}\"",
            len = bytes.len()
        );
        let (ok, said) = run(reach, &takes, Some(bytes)).await?;
        if !ok {
            return Err(olo_kit::tr!("The backup service couldn’t be put there: {}", last(&said)).to_string());
        }
    }
    let (ok, said) = run(reach, &service_script(&name), None).await?;
    if !ok {
        return Err(olo_kit::tr!("The backup service couldn’t be started there: {}", last(&said)).to_string());
    }
    // Remove old versioned binaries cleanly once the new one answers.
    let _ = run(reach, &format!("d=\"$HOME\"/{DIR}; find \"$d\" -type f -name 'olo-diskbackup-host-*' ! -name {name} -mmin +10 -exec rm -f {{}} + 2> /dev/null || true"), None).await;
    Ok(())
}

/// Start an already-installed `olo-backup.service` (re-installing if the binary
/// is missing or broken).
pub async fn start_service(reach: &Reach) -> Result<(), String> {
    let script = format!(
        "set -e; d=\"$HOME\"/{DIR}; \
         export XDG_RUNTIME_DIR=\"${{XDG_RUNTIME_DIR:-/run/user/$(id -u)}}\"; \
         if command -v systemctl > /dev/null 2>&1 && systemctl --user show-environment > /dev/null 2>&1 && [ -f \"${{XDG_CONFIG_HOME:-$HOME/.config}}/systemd/user/{UNIT}\" ]; then \
           systemctl --user start {UNIT}; \
         else (setsid nohup \"$d/olo-diskbackup-host\" serve > /dev/null 2>&1 &); fi; \
         i=0; while [ $i -lt 40 ]; do if echo '{{\"do\":\"status\"}}' | \"$d/olo-diskbackup-host\" ctl > /dev/null 2>&1; then echo running; exit 0; fi; i=$((i + 1)); sleep 0.25; done; \
         echo 'it did not start'; exit 5"
    );
    let (ok, said) = run(reach, &script, None).await?;
    if ok {
        Ok(())
    } else if carried() {
        install(reach).await
    } else {
        Err(olo_kit::tr!("The backup service couldn’t be started: {}", last(&said)).to_string())
    }
}

/// Remove `olo-diskbackup-host`, its systemd user unit, and its local config /
/// credentials / cache from the host. Backups already in cloud storage are NOT
/// touched.
pub async fn remove(reach: &Reach) -> Result<(), String> {
    let gone = format!(
        "d=\"$HOME\"/{DIR}; export XDG_RUNTIME_DIR=\"${{XDG_RUNTIME_DIR:-/run/user/$(id -u)}}\"; \
         if command -v systemctl > /dev/null 2>&1; then \
           systemctl --user disable --now {UNIT} > /dev/null 2>&1 || true; \
           rm -f \"${{XDG_CONFIG_HOME:-$HOME/.config}}/systemd/user/{UNIT}\"; \
           systemctl --user daemon-reload > /dev/null 2>&1 || true; \
         fi; \
         echo '{{\"do\":\"stop_service\"}}' | \"$d/olo-diskbackup-host\" ctl > /dev/null 2>&1 || true; \
         rm -rf \"$d\" \"${{XDG_CACHE_HOME:-$HOME/.cache}}/olo-diskbackup-host\"; echo removed"
    );
    let (ok, said) = run(reach, &gone, None).await?;
    if ok { Ok(()) } else { Err(olo_kit::tr!("It couldn’t be removed: {}", last(&said)).to_string()) }
}

/// Read Google accounts connected on this desktop that are allowed Google Drive.
pub fn drive_choices() -> DriveChoices {
    let all = accounts::accounts();
    let (allowed, others): (Vec<_>, Vec<_>) = all.into_iter().partition(|a| a.allowed(Service::DiskBackup));
    DriveChoices { accounts: allowed.into_iter().map(|a| a.address).collect(), others: others.len() }
}

/// Call Olo Passwords, starting it if needed (blocking: always run on a worker).
fn passwords(request: &olo_keychain::Request) -> Result<olo_keychain::Response, String> {
    let mut started = false;
    loop {
        match olo_keychain::call(request) {
            Ok(olo_keychain::Response::Error { ref message }) => return Err(message.clone()),
            Ok(r) => return Ok(r),
            Err(olo_keychain::CallError::NotRunning) if !started => {
                started = true;
                let _ = olo_xdg::spawn_detached("olo-passwords");
                for _ in 0..50 {
                    std::thread::sleep(Duration::from_millis(200));
                    if olo_keychain::socket_path().exists() {
                        break;
                    }
                }
            }
            Err(e) => return Err(e.to_string()),
        }
    }
}

fn desktop_keyring_key() -> Option<Key> {
    if let Ok(hex) = std::env::var("OLO_DISKBACKUP_KEY") {
        return Key::from_hex(&hex);
    }
    secrets::lookup(secrets::DISKBACKUP_KEY.attributes).ok().flatten().and_then(|bytes| Key::from_hex(&String::from_utf8_lossy(&bytes)))
}

fn keep_key_in_passwords(key: &Key) -> Result<(), String> {
    let request = olo_keychain::Request::KeepSecret {
        title: KEY_TITLE.into(),
        secret: key.to_hex(),
        note: olo_kit::words::tr(
            "The key to DiskBackup's backups: without it they can't be read. DiskBackup keeps a copy in this computer's keyring; on another computer or Rex host, it reads it from here.",
        )
        .into(),
    };
    match passwords(&request)? {
        olo_keychain::Response::Saved { .. } => Ok(()),
        other => Err(format!("Passwords answered {other:?}")),
    }
}

fn keys_in_passwords() -> Result<Vec<Key>, String> {
    let request = olo_keychain::Request::Secrets { title: KEY_TITLE.into() };
    match passwords(&request)? {
        olo_keychain::Response::Secrets { ref values } => Ok(values.iter().filter_map(|v| Key::from_hex(v)).collect()),
        ref other => Err(format!("Passwords answered {other:?}")),
    }
}

/// Prepared Google Drive credentials + encryption key for a Rex host.
struct PreparedDrive {
    account: String,
    folder: String,
    client: olo_diskbackup::oauth::Client,
    refresh_token: String,
    key_hex: String,
    key_in_passwords: bool,
}

/// On this desktop (blocking thread): read OAuth tokens for `address`, find or
/// create `"Olo DiskBackup"` in Google Drive, and resolve/create the shared
/// encryption key (checking desktop keyring and Olo Passwords so multiple
/// computers and Rex hosts share one encrypted Google Drive repo seamlessly).
fn prepare_google_drive(address: &str) -> Result<PreparedDrive, String> {
    let settings = || olo_kit::words::menu_path(&["Preferences", "Integrations", "Google"]);
    let account =
        accounts::accounts().into_iter().find(|a| a.address.eq_ignore_ascii_case(address)).ok_or_else(|| olo_kit::tr!("{} isn’t connected to Olo. Connect it in {}.", address, settings()))?;
    if !account.allowed(Service::DiskBackup) {
        return Err(olo_kit::tr!("Olo can’t access Google Drive for {}. Sign in again in {} and allow access.", address, settings()));
    }
    let secret = accounts::secret(&account.address)
        .filter(|s| !s.refresh_token.is_empty())
        .ok_or_else(|| olo_kit::tr!("Olo couldn’t read the Google Drive sign-in for {} from the keyring. Sign in again in {}.", account.address, settings()))?;
    let ep = endpoints();
    let folder = Drive::folder(&secret.client, &secret.refresh_token, &ep)?;
    let store: Arc<dyn olo_diskbackup::Store> = Arc::new(Drive::new(secret.client.clone(), secret.refresh_token.clone(), account.address.clone(), folder.clone(), Arc::default(), Arc::default(), ep));

    let local_key = desktop_keyring_key();
    let candidate = local_key.clone().unwrap_or_else(Key::generate);
    let (key, mut in_passwords) = match Repo::open(store.clone(), candidate.clone(), None) {
        Ok(r) => (r.key().clone(), false),
        Err(olo_diskbackup::Error::NoRepository) => {
            // Fresh Drive repo: reuse desktop keyring key if present, or our newly generated key.
            (candidate, false)
        }
        Err(olo_diskbackup::Error::WrongKey) => {
            // Existing repo in Drive (e.g. from another computer or desktop): look up its key in Passwords.
            let keys = keys_in_passwords().map_err(|e| olo_kit::tr!("Passwords couldn’t provide the key for the existing backup in Google Drive ({}).", e))?;
            let found = keys
                .into_iter()
                .find_map(|k| Repo::open(store.clone(), k, None).ok().map(|r| r.key().clone()))
                .ok_or_else(|| olo_kit::tr!("None of the keys named “{}” in Passwords could open the existing backup in Google Drive.", KEY_TITLE))?;
            (found, true)
        }
        Err(e) => return Err(e.to_string()),
    };

    if !in_passwords {
        // Best-effort: save into Olo Passwords if Passwords is already running & unlocked.
        if let Ok(olo_keychain::Response::Secrets { ref values }) = olo_keychain::call(&olo_keychain::Request::Secrets { title: KEY_TITLE.into() }) {
            let already = values.iter().any(|v| Key::from_hex(v).is_some_and(|k| k.to_hex() == key.to_hex()));
            in_passwords = already
                || matches!(
                    olo_keychain::call(&olo_keychain::Request::KeepSecret {
                        title: KEY_TITLE.into(),
                        secret: key.to_hex(),
                        note: "The key to DiskBackup's backups: without it they can't be read.".into(),
                    }),
                    Ok(olo_keychain::Response::Saved { .. })
                );
        }
    }

    Ok(PreparedDrive { account: account.address, folder, client: secret.client, refresh_token: secret.refresh_token, key_hex: key.to_hex(), key_in_passwords: in_passwords })
}

// ---- Live page & restore session state (served over manage socket) ------

// A saved key can be reassigned while a page or a worker is still open.
#[derive(Clone, PartialEq, Eq)]
struct BackupHost {
    key: String,
    instance: u64,
}

impl BackupHost {
    fn matches(&self, key: &str, instance: u64) -> bool {
        self.key == key && self.instance == instance
    }

    fn owns(&self, page: &HostBackupRestorePage) -> bool {
        self.matches(&page.host_key, page.host_instance_id)
    }
}

struct ActiveWatch {
    host: BackupHost,
    id: u64,
    task: tokio::task::JoinHandle<()>,
}

#[derive(Default)]
struct Manager {
    /// Host currently shown on the Backups/Host page in Preferences, if any.
    shown_host: Option<BackupHost>,
    /// Live state for the Backups tab of `shown_host`.
    page: HostBackupPage,
    /// Open Host Restore window state, if any.
    restore: Option<HostBackupRestorePage>,
    // A new selection retires the previous destination check, even
    // for the same snapshot and directory on the same host.
    restore_request: u64,
    /// Background `olo-diskbackup-host watch` SSH stream, active only while
    /// `shown_host` or `restore` is open for that host.
    watch: Option<ActiveWatch>,
    next_watch: u64,
}

static MANAGER: OnceLock<Mutex<Manager>> = OnceLock::new();

fn manager() -> &'static Mutex<Manager> {
    MANAGER.get_or_init(Default::default)
}

fn mgr() -> std::sync::MutexGuard<'static, Manager> {
    manager().lock().unwrap_or_else(|e| e.into_inner())
}

fn notify() {
    crate::manage::changed();
}

// Keep host replacement and handoff ordered. Never take the hub lock
// while holding the backup manager, or hold either across host I/O.
fn with_live_host<T>(hub: &RexHub, key: &str, instance: u64, apply: impl FnOnce(&mut Manager) -> T) -> Option<T> {
    let state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
    if instance == 0 || !state.has_host_instance(key, instance) {
        return None;
    }
    Some(apply(&mut mgr()))
}

pub(crate) fn retire(key: &str, instance: u64) {
    if mgr().retire(key, instance) {
        notify();
    }
}

/// Current live `HostBackupPage` for `key` (embedded in `HostPage::backup_page`).
pub fn page_for(key: &str) -> Option<HostBackupPage> {
    let m = mgr();
    m.shown_host.as_ref().filter(|h| h.key == key).map(|_| m.page.clone())
}

/// Current live `HostBackupRestorePage` (served as `Page::BackupRestore`).
pub fn restore_page() -> Option<HostBackupRestorePage> {
    mgr().restore.clone()
}

/// Called when Preferences switches which far host is shown (or closes the
/// Host page). Starts/stops the zero-polling `olo-diskbackup-host watch` stream
/// and refreshes connected Google account choices.
pub fn show_host(hub: &Arc<RexHub>, key: Option<&str>) {
    // The sample hosts have no transport. Opening a page must never
    // probe their addresses or look up the desktop's cloud accounts.
    if crate::server::demo_mode() {
        return;
    }
    let (shown, changed_host) = {
        let state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
        let host = key.and_then(|k| state.hosts.get(k).map(|h| BackupHost { key: k.to_owned(), instance: h.host_instance_id }));
        let mut m = mgr();
        let changed = m.shown_host != host;
        if changed {
            m.shown_host = host.clone();
            m.page = HostBackupPage::default();
        }
        (host, changed)
    };
    if let Some(host) = shown {
        if changed_host {
            refresh_drive_choices(hub, &host.key);
        }
        ensure_watch(hub, &host);
    } else {
        maybe_stop_watch(hub);
    }
}

/// Refresh the list of desktop Google accounts allowed for Google Drive.
pub fn refresh_drive_choices(hub: &Arc<RexHub>, key: &str) {
    if crate::server::demo_mode() {
        return;
    }
    let Some(host) = mgr().shown_host.as_ref().filter(|h| h.key == key).cloned() else { return };
    hub.rt.spawn(async move {
        let choices = tokio::task::spawn_blocking(drive_choices).await.unwrap_or_default();
        {
            let mut m = mgr();
            if m.shown_host.as_ref() == Some(&host) {
                m.page.drive_choices = choices;
            }
        }
        notify();
    });
}

fn maybe_stop_watch(hub: &Arc<RexHub>) {
    let want = {
        let mut m = mgr();
        let wanted = m.shown_host.clone().or_else(|| m.restore.as_ref().map(|r| BackupHost { key: r.host_key.clone(), instance: r.host_instance_id }));
        if wanted.is_none()
            && let Some(w) = m.watch.take()
        {
            w.task.abort();
        }
        wanted
    };
    if let Some(host) = want {
        ensure_watch(hub, &host);
    }
}

/// Keep one watch for the instance being shown.
fn ensure_watch(hub: &Arc<RexHub>, host: &BackupHost) {
    let Some((reach, _)) = crate::pool::reach(hub, &host.key).filter(|(r, _)| r.host_instance_id == host.instance) else { return };
    let _ = with_live_host(hub, &host.key, host.instance, |m| {
        if !m.wants(host) {
            return;
        }
        if let Some(w) = &m.watch {
            if w.host == *host && !w.task.is_finished() {
                return;
            }
            w.task.abort();
        }
        m.next_watch += 1;
        let id = m.next_watch;
        let task = hub.rt.spawn(watch_loop(hub.clone(), host.clone(), reach, id));
        m.watch = Some(ActiveWatch { host: host.clone(), id, task });
    });
}

fn restart_watch(hub: &Arc<RexHub>, host: &BackupHost) {
    mgr().stop_watch(&host.key, host.instance);
    ensure_watch(hub, host);
}

fn probe_status_from_view(v: &View) -> ProbeStatus {
    let progress_pct = v.state.progress.as_ref().and_then(|p| if p.total_bytes > 0 { Some(((p.bytes as f64 / p.total_bytes as f64) * 100.0).round().clamp(0.0, 100.0) as u8) } else { None });
    ProbeStatus {
        version: host::VERSION,
        pid: v.state.pid,
        host: v.host.clone(),
        home: v.home.clone(),
        enabled: v.settings.enabled,
        target: v.settings.target.clone(),
        doing: v.state.doing.clone(),
        last_ok: v.state.last_ok,
        last_error: v.state.last.as_ref().and_then(|l| l.error.clone()),
        last_stopped: v.state.last.as_ref().is_some_and(|l| l.error.as_deref() == Some(olo_protocol::diskbackup::STOPPED)),
        damaged: v.state.last.as_ref().and_then(|l| l.check.as_ref()).is_some_and(|c| !c.problems.is_empty()),
        snapshots: v.state.snapshots,
        progress_pct,
        key_in_passwords: v.settings.key_in_passwords,
    }
}

fn format_restore_progress(rp: &RestoreProgress) -> (String, bool) {
    if let Some(res) = &rp.result {
        return match res {
            Ok(msg) => (msg.clone(), false),
            Err(err) => (err.clone(), true),
        };
    }
    if rp.files > 0 {
        let files = olo_kit::diskbackup::files(rp.files);
        let size = olo_kit::diskbackup::size(rp.bytes);
        let message =
            if rp.current.is_empty() { olo_kit::tr!("Restoring: {} so far…", olo_kit::tr!("{} ({})", files, size)) } else { olo_kit::tr!("Restoring: {}, {} so far. {}", files, size, rp.current) };
        (message, false)
    } else if !rp.current.is_empty() {
        (rp.current.clone(), false)
    } else {
        (olo_kit::words::tr("Restoring…").into(), false)
    }
}

async fn watch_loop(hub: Arc<RexHub>, host: BackupHost, reach: Reach, id: u64) {
    let mut quick_ends = 0u32;
    let mut looked_target: Option<Target> = None;
    loop {
        if !mgr().watching(&host, id) {
            return;
        }
        let probed = probe(&reach).await;
        hub.set_backup(&host.key, reach.host_instance_id, probed.clone());
        let runs = probed.as_ref().is_ok_and(|p| p.installed && p.running && p.speaks);
        if !runs {
            {
                let mut m = mgr();
                if !m.watching(&host, id) {
                    return;
                }
                if m.shown_host.as_ref() == Some(&host) {
                    m.page.view = None;
                    m.page.where_ = None;
                }
            }
            notify();
            // Do not poll a host without a running backup service; wait for an
            // explicit Check Again / install / start action to restart watch.
            return;
        }

        let started = tokio::time::Instant::now();
        let mut out = match reach.ssh.exec_stdout(&reach.target, reach.askpass.clone(), &format!("\"$HOME\"/{DIR}/olo-diskbackup-host watch")).await {
            Ok(o) => o,
            Err(_) => {
                quick_ends += 1;
                let wait = Duration::from_secs(1u64 << quick_ends.min(5));
                tokio::time::sleep(wait).await;
                continue;
            }
        };
        let mut pending = Vec::new();
        loop {
            match out.next_chunk().await {
                Ok(Some(chunk)) => {
                    pending.extend_from_slice(&chunk);
                    while let Some(end) = pending.iter().position(|&b| b == b'\n') {
                        let line: Vec<u8> = pending.drain(..=end).collect();
                        let text = String::from_utf8_lossy(&line);
                        let Ok(view) = serde_json::from_str::<View>(text.trim()) else { continue };
                        let target_now = view.settings.target.clone();
                        let ps = probe_status_from_view(&view);
                        let mut updated_stands = probed.as_ref().ok().cloned().unwrap_or_default();
                        updated_stands.installed = true;
                        updated_stands.running = true;
                        updated_stands.speaks = true;
                        updated_stands.status = Some(ps);
                        hub.set_backup(&host.key, reach.host_instance_id, Ok(updated_stands));

                        {
                            let mut m = mgr();
                            if !m.watching(&host, id) {
                                return;
                            }
                            if m.shown_host.as_ref() == Some(&host) {
                                m.page.view = Some(view.clone());
                            }
                            if let Some(r) = m.restore.as_mut().filter(|r| host.owns(r)) {
                                r.home = view.home.clone();
                                r.snapshots = view.snapshots.clone();
                                if let Some(rp) = &view.restore {
                                    r.restoring = rp.active;
                                    r.status = format_restore_progress(rp);
                                }
                            }
                        }
                        notify();

                        if target_now != Target::None && looked_target.as_ref() != Some(&target_now) {
                            looked_target = Some(target_now);
                            let (r2, owner) = (reach.clone(), host.clone());
                            tokio::spawn(async move {
                                let res = ask(&r2, &Ask::LookAt).await.and_then(|v| serde_json::from_value::<Where>(v).map_err(|e| e.to_string()));
                                {
                                    let mut m = mgr();
                                    if m.watching(&owner, id) && m.shown_host.as_ref() == Some(&owner) {
                                        m.page.where_ = Some(res);
                                    }
                                }
                                notify();
                            });
                        } else if target_now == Target::None {
                            looked_target = None;
                            let mut m = mgr();
                            if m.watching(&host, id) && m.shown_host.as_ref() == Some(&host) {
                                m.page.where_ = None;
                            }
                        }
                    }
                    if pending.len() > host::MOST_SAID {
                        break;
                    }
                }
                Ok(None) | Err(_) => break,
            }
        }
        quick_ends = if started.elapsed() < Duration::from_secs(10) { quick_ends + 1 } else { 0 };
        let wait = if quick_ends <= 1 { Duration::from_millis(500) } else { Duration::from_secs(1u64 << quick_ends.min(5)) };
        tokio::time::sleep(wait).await;
    }
}

fn set_busy_note(host: &BackupHost, busy: bool, note: Option<(String, bool)>) {
    {
        let mut m = mgr();
        if m.shown_host.as_ref() == Some(host) {
            m.page.busy = busy;
            if note.is_some() || !busy {
                m.page.note = note;
            }
        }
    }
    notify();
}

/// Handle one [`BackupAct`] emitted by the Backups tab for the currently shown
/// far host.
pub fn handle_act(hub: &Arc<RexHub>, key: &str, act: BackupAct) {
    // Handle desktop-only / URL actions immediately.
    match &act {
        BackupAct::ShowTarget => {
            let target = {
                let m = mgr();
                m.page.view.as_ref().map(|v| v.settings.target.clone())
            };
            if let Some(Target::GoogleDrive { folder, .. }) = target {
                let url = format!("https://drive.google.com/drive/folders/{folder}");
                let _ = olo_xdg::open::open(&olo_xdg::open::Target::Url(url));
            }
            return;
        }
        BackupAct::OpenIntegrations => {
            olo_kit::app_menu::open_settings("integrations");
            return;
        }
        BackupAct::OpenRestore
        | BackupAct::AddFolderDialog
        | BackupAct::ChooseFolder
        | BackupAct::OpenDriveSetup
        | BackupAct::AskDelete { .. }
        | BackupAct::AskValidateFull { .. }
        | BackupAct::AskEraseAll
        | BackupAct::AskDisconnectDrive
        | BackupAct::AskRemoveService => return,
        _ => {}
    }

    let Some((reach, host_name)) = crate::pool::reach(hub, key) else { return };
    let host = BackupHost { key: key.to_owned(), instance: reach.host_instance_id };
    let hub_c = hub.clone();

    // Settings-mutating actions apply to current host settings and push via Ask::SetSettings.
    {
        let mut m = mgr();
        if m.shown_host.as_ref() != Some(&host) {
            return;
        }
        if let Some(mut next_s) = m.page.view.as_ref().map(|v| v.settings.clone())
            && apply_settings_act(&mut next_s, &act)
        {
            if let Some(v) = m.page.view.as_mut() {
                v.settings = next_s.clone();
            }
            drop(m);
            notify();
            hub.rt.spawn(async move {
                if let Err(e) = ask(&reach, &Ask::SetSettings { settings: next_s }).await {
                    set_busy_note(&host, false, Some((e, true)));
                }
            });
            return;
        }
    }

    match act {
        BackupAct::BackUpNow => {
            hub.rt.spawn(async move {
                if let Err(e) = ask(&reach, &Ask::BackUpNow).await {
                    set_busy_note(&host, false, Some((e, true)));
                }
            });
        }
        BackupAct::Stop => {
            hub.rt.spawn(async move {
                if let Err(e) = ask(&reach, &Ask::Stop).await {
                    set_busy_note(&host, false, Some((e, true)));
                }
            });
        }
        BackupAct::Validate { snapshots, full } => {
            hub.rt.spawn(async move {
                if let Err(e) = ask(&reach, &Ask::Validate { snapshots, full }).await {
                    set_busy_note(&host, false, Some((e, true)));
                }
            });
        }
        BackupAct::Delete { snapshots, unfinished } => {
            hub.rt.spawn(async move {
                if let Err(e) = ask(&reach, &Ask::Delete { snapshots, unfinished }).await {
                    set_busy_note(&host, false, Some((e, true)));
                }
            });
        }
        BackupAct::EraseAll => {
            hub.rt.spawn(async move {
                if let Err(e) = ask(&reach, &Ask::EraseAll).await {
                    set_busy_note(&host, false, Some((e, true)));
                }
            });
        }
        BackupAct::RefreshTarget => {
            hub.rt.spawn(async move {
                let res = ask(&reach, &Ask::LookAt).await.and_then(|v| serde_json::from_value::<Where>(v).map_err(|e| e.to_string()));
                {
                    let mut m = mgr();
                    if m.shown_host.as_ref() == Some(&host) {
                        m.page.where_ = Some(res);
                    }
                }
                notify();
            });
        }
        BackupAct::ConnectGoogleDrive { account } => {
            set_busy_note(&host, true, Some((olo_kit::tr!("Setting up backups on {}…", host_name), false)));
            hub.rt.spawn(async move {
                let result: Result<(), String> = async {
                    let probed = probe(&reach).await?;
                    if !(probed.installed && probed.running && probed.speaks) {
                        set_busy_note(&host, true, Some((olo_kit::tr!("Installing backup service on {}…", host_name), false)));
                        install(&reach).await?;
                    }
                    set_busy_note(&host, true, Some((olo_kit::tr!("Preparing {}’s Google Drive…", account), false)));
                    let acct = account.clone();
                    let prep = tokio::task::spawn_blocking(move || prepare_google_drive(&acct)).await.map_err(|e| e.to_string())??;
                    set_busy_note(&host, true, Some((olo_kit::tr!("Connecting {} directly to Google Drive…", host_name), false)));
                    ask(
                        &reach,
                        &Ask::SetGoogleDrive {
                            account: prep.account,
                            folder: prep.folder,
                            client: prep.client,
                            refresh_token: prep.refresh_token,
                            key_hex: prep.key_hex,
                            key_in_passwords: prep.key_in_passwords,
                        },
                    )
                    .await?;
                    Ok(())
                }
                .await;
                match result {
                    Ok(()) => {
                        set_busy_note(&host, false, None);
                        restart_watch(&hub_c, &host);
                    }
                    Err(e) => {
                        set_busy_note(&host, false, Some((e, true)));
                        hub_c.ask_backup(&host.key);
                    }
                }
            });
        }
        BackupAct::DisconnectDrive => {
            set_busy_note(&host, true, Some((olo_kit::words::tr("Disconnecting Google Drive…").into(), false)));
            hub.rt.spawn(async move {
                match ask(&reach, &Ask::Disconnect).await {
                    Ok(_) => {
                        set_busy_note(&host, false, Some((olo_kit::words::tr("Disconnected from Google Drive. Existing backups in Drive stay as they are.").into(), false)));
                        hub_c.ask_backup(&host.key);
                    }
                    Err(e) => set_busy_note(&host, false, Some((e, true))),
                }
            });
        }
        BackupAct::KeepKeyInPasswords => {
            set_busy_note(&host, true, Some((olo_kit::words::tr("Saving encryption key in Passwords…").into(), false)));
            hub.rt.spawn(async move {
                let res: Result<(), String> = async {
                    let reply = ask(&reach, &Ask::ExportKey).await?;
                    let hex = reply["key_hex"].as_str().ok_or_else(|| "the host didn’t return a key".to_string())?;
                    let parsed = Key::from_hex(hex).ok_or_else(|| "the host returned an invalid key".to_string())?;
                    tokio::task::spawn_blocking(move || keep_key_in_passwords(&parsed)).await.map_err(|e| e.to_string())??;
                    let view_val = ask(&reach, &Ask::View).await?;
                    let mut view: View = serde_json::from_value(view_val).map_err(|e| e.to_string())?;
                    view.settings.key_in_passwords = true;
                    ask(&reach, &Ask::SetSettings { settings: view.settings }).await?;
                    Ok(())
                }
                .await;
                match res {
                    Ok(()) => set_busy_note(&host, false, Some((olo_kit::words::tr("Encryption key saved in Passwords (“DiskBackup Key”).").into(), false))),
                    Err(e) => set_busy_note(&host, false, Some((e, true))),
                }
            });
        }
        BackupAct::StartService => {
            set_busy_note(&host, true, Some((olo_kit::tr!("Starting backup service on {}…", host_name), false)));
            hub.rt.spawn(async move {
                match start_service(&reach).await {
                    Ok(()) => {
                        set_busy_note(&host, false, None);
                        restart_watch(&hub_c, &host);
                    }
                    Err(e) => {
                        set_busy_note(&host, false, Some((e, true)));
                        hub_c.ask_backup(&host.key);
                    }
                }
            });
        }
        BackupAct::UpdateService => {
            set_busy_note(&host, true, Some((olo_kit::tr!("Updating backup service on {}…", host_name), false)));
            hub.rt.spawn(async move {
                match install(&reach).await {
                    Ok(()) => {
                        set_busy_note(&host, false, Some((olo_kit::tr!("Backup service on {} is up to date.", host_name), false)));
                        restart_watch(&hub_c, &host);
                    }
                    Err(e) => {
                        set_busy_note(&host, false, Some((e, true)));
                        hub_c.ask_backup(&host.key);
                    }
                }
            });
        }
        BackupAct::RemoveService => {
            set_busy_note(&host, true, Some((olo_kit::tr!("Removing backup service from {}…", host_name), false)));
            hub.rt.spawn(async move {
                match remove(&reach).await {
                    Ok(()) => {
                        {
                            let mut m = mgr();
                            if m.shown_host.as_ref() == Some(&host) {
                                m.page.busy = false;
                                m.page.view = None;
                                m.page.where_ = None;
                                m.page.note = Some((olo_kit::tr!("Backup service removed from {}. Backups already in Google Drive stay as they are.", host_name), false));
                            }
                            m.stop_watch(&host.key, host.instance);
                        }
                        hub_c.set_backup(&host.key, reach.host_instance_id, Ok(BackupStands::default()));
                        notify();
                    }
                    Err(e) => {
                        set_busy_note(&host, false, Some((e, true)));
                        hub_c.ask_backup(&host.key);
                    }
                }
            });
        }
        _ => {}
    }
}

// ---- Host Restore window backend (`Page::BackupRestore`) ---------------

/// Open or close the Host Restore session for `key`.
pub fn show_restore(hub: &Arc<RexHub>, key: Option<&str>) -> bool {
    let Some(key) = key else {
        {
            let mut m = mgr();
            m.replace_restore_page(None);
        }
        maybe_stop_watch(hub);
        notify();
        return true;
    };
    let Some((reach, host_name)) = crate::pool::reach(hub, key) else { return false };
    let host = BackupHost { key: key.to_owned(), instance: reach.host_instance_id };
    let Some((selected_snapshot, init_dir, request)) = with_live_host(hub, key, host.instance, |m| {
        let cached = m.page.view.as_ref().filter(|_| m.shown_host.as_ref() == Some(&host));
        let (home, snapshots) = cached.map(|v| (v.home.clone(), v.snapshots.clone())).unwrap_or_default();
        let selected_snapshot = snapshots.first().map(|s| s.id.clone());
        m.replace_restore_page(Some(HostBackupRestorePage {
            host_key: key.to_owned(),
            host_instance_id: host.instance,
            host_name,
            home: home.clone(),
            snapshots,
            selected_snapshot: selected_snapshot.clone(),
            dir: home.clone(),
            entries: Vec::new(),
            loading: true,
            status: (olo_kit::words::tr("Opening backups…").into(), false),
            restoring: false,
            confirm_replace: None,
        }));
        (selected_snapshot, home, m.restore_request)
    }) else {
        return false;
    };
    ensure_watch(hub, &host);
    notify();

    hub.rt.spawn(async move {
        // Fetch fresh view if we didn't already have snapshots or home dir.
        let (snap_id, dir) = match selected_snapshot {
            Some(id) if !init_dir.is_empty() => (id, init_dir),
            _ => match ask(&reach, &Ask::View).await.and_then(|v| serde_json::from_value::<View>(v).map_err(|e| e.to_string())) {
                Ok(view) => {
                    let first = view.snapshots.first().map(|s| s.id.clone());
                    let home = view.home.clone();
                    {
                        let mut m = mgr();
                        let Some(r) = m.restore_for(&host.key, host.instance, request) else { return };
                        r.home = home.clone();
                        r.snapshots = view.snapshots;
                        r.selected_snapshot = first.clone();
                        r.dir = home.clone();
                        if first.is_none() {
                            r.loading = false;
                            r.status = (olo_kit::words::tr("No backups have finished yet.").into(), false);
                        }
                    }
                    notify();
                    match first {
                        Some(id) => (id, home),
                        None => return,
                    }
                }
                Err(e) => {
                    let mut m = mgr();
                    let Some(r) = m.restore_for(&host.key, host.instance, request) else { return };
                    r.loading = false;
                    r.status = (e, true);
                    drop(m);
                    notify();
                    return;
                }
            },
        };
        load_restore_dir(&reach, &host.key, request, snap_id, dir).await;
    });
    true
}

async fn load_restore_dir(reach: &Reach, key: &str, request: u64, snapshot: String, path: String) {
    let reply = ask(reach, &Ask::ListDir { snapshot: snapshot.clone(), path }).await;
    {
        let mut m = mgr();
        let Some(r) = m.restore_for(key, reach.host_instance_id, request) else { return };
        if r.selected_snapshot.as_deref() != Some(snapshot.as_str()) {
            return;
        }
        r.loading = false;
        match reply {
            Ok(v) => {
                if let Some(d) = v["dir"].as_str() {
                    r.dir = d.to_owned();
                }
                r.entries = serde_json::from_value::<Vec<RestoreEntry>>(v["entries"].clone()).unwrap_or_default();
                if !r.restoring {
                    r.status = (String::new(), false);
                }
            }
            Err(e) => {
                r.entries.clear();
                r.status = (e, true);
            }
        }
    }
    notify();
}

/// Handle one [`BackupRestoreDo`] action from Preferences' Host Restore window.
pub fn restore_do(hub: &Arc<RexHub>, target: RestoreTarget, what: BackupRestoreDo) -> bool {
    let key = target.host.clone();
    if key.is_empty() || target.host_instance_id == 0 {
        return false;
    }
    // A saved key can now point to a different endpoint. Only use a
    // connection to the instance whose files the person reviewed.
    let (home, snapshot_time) = {
        let m = mgr();
        let Some(r) = m.restore.as_ref().filter(|r| r.target() == target) else { return false };
        let time = target.snapshot.as_deref().and_then(|id| r.snapshots.iter().find(|s| s.id == id)).map_or(0, |s| s.time);
        (r.home.clone(), time)
    };
    let Some((reach, _)) = crate::pool::reach(hub, &key).filter(|(r, _)| r.host_instance_id == target.host_instance_id) else { return false };

    match what {
        BackupRestoreDo::SelectSnapshot { id } => {
            let path = if target.dir.is_empty() { home } else { target.dir.clone() };
            return list_restore_dir(hub, reach, target, id, path);
        }
        BackupRestoreDo::ListDir { path } => {
            let Some(snap) = target.snapshot.clone() else { return false };
            return list_restore_dir(hub, reach, target, snap, path);
        }
        BackupRestoreDo::Up => {
            let Some(snap) = target.snapshot.clone() else { return false };
            let parent = PathBuf::from(&target.dir).parent().map(|p| p.display().to_string()).unwrap_or_else(|| "/".into());
            return list_restore_dir(hub, reach, target, snap, parent);
        }
        BackupRestoreDo::RestoreHere { names } => {
            return begin_restore_check(hub, reach, &target, snapshot_time, None, names);
        }
        BackupRestoreDo::RestoreTo { names, dest_dir } => {
            let dest = dest_dir.trim();
            if dest.is_empty() {
                return false;
            }
            return begin_restore_check(hub, reach, &target, snapshot_time, Some(dest), names);
        }
        BackupRestoreDo::ConfirmRestore { keep_both } => {
            let Some(choice) = with_live_host(hub, &key, reach.host_instance_id, |m| m.confirmed_restore(&target)).flatten() else { return false };
            return start_remote_restore(hub, reach, choice, keep_both);
        }
        BackupRestoreDo::CancelConfirm => {
            let mut m = mgr();
            if m.confirmed_restore(&target).is_none() {
                return false;
            }
            m.retire_choice();
        }
        BackupRestoreDo::Stop => {
            let state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
            if !state.has_host_instance(&key, reach.host_instance_id) {
                return false;
            }
            let mut m = mgr();
            let Some(r) = m.restore.as_mut().filter(|r| r.target() == target) else { return false };
            r.status = (olo_kit::words::tr("Stopping…").into(), false);
            m.retire_choice();
            hub.rt.spawn(async move {
                let _ = ask(&reach, &Ask::StopRestore).await;
            });
        }
    }
    notify();
    true
}

fn list_restore_dir(hub: &Arc<RexHub>, reach: Reach, target: RestoreTarget, snapshot: String, path: String) -> bool {
    let queued = with_live_host(hub, &target.host, reach.host_instance_id, |m| {
        let Some(r) = m.restore.as_mut().filter(|r| r.target() == target) else { return false };
        r.selected_snapshot = Some(snapshot.clone());
        r.loading = true;
        m.retire_choice();
        let request = m.restore_request;
        let key = target.host.clone();
        hub.rt.spawn(async move { load_restore_dir(&reach, &key, request, snapshot, path).await });
        true
    })
    .unwrap_or(false);
    if queued {
        notify();
    }
    queued
}

fn begin_restore_check(hub: &Arc<RexHub>, reach: Reach, target: &RestoreTarget, snapshot_time: i64, destination: Option<&str>, names: Vec<String>) -> bool {
    let dest_dir = destination.unwrap_or(&target.dir);
    let Some(snap) = target.snapshot.clone() else { return false };
    if names.is_empty() {
        return false;
    }
    let join = |base: &str, name: &str| {
        let b = base.trim_end_matches('/');
        if b.is_empty() { format!("/{name}") } else { format!("{b}/{name}") }
    };
    let replace_pairs: Vec<(String, String)> = names.iter().map(|n| (join(&target.dir, n), join(dest_dir, n))).collect();
    let keep_both_pairs: Vec<(String, String)> = names.iter().map(|n| (join(&target.dir, n), join(dest_dir, &beside_name(n, snapshot_time)))).collect();
    let dest_paths: Vec<String> = replace_pairs.iter().map(|(_, to)| to.clone()).collect();
    let plan = RestoreConfirm { question: String::new(), restore_here: destination.is_none(), parent: None, snapshot_id: snap, snapshot_time, existing: Vec::new(), replace_pairs, keep_both_pairs };
    with_live_host(hub, &target.host, reach.host_instance_id, |m| {
        let Some(choice) = m.prepare_restore(target, plan) else { return false };
        let hub_c = hub.clone();
        hub.rt.spawn(async move {
            let reply = ask(&reach, &Ask::CheckExists { paths: dest_paths, check_parent: !choice.plan.restore_here }).await;
            if let Some(ready) = checked_destinations(manager(), choice, reply) {
                start_remote_restore(&hub_c, reach, ready, false);
            } else {
                notify();
            }
        });
        true
    })
    .unwrap_or(false)
}

struct RestoreChoice {
    key: String,
    host_instance_id: u64,
    request: u64,
    plan: RestoreConfirm,
}

impl Manager {
    fn wants(&self, host: &BackupHost) -> bool {
        self.shown_host.as_ref() == Some(host) || self.restore.as_ref().is_some_and(|r| host.owns(r))
    }

    fn watching(&self, host: &BackupHost, id: u64) -> bool {
        self.wants(host) && self.watch.as_ref().is_some_and(|w| w.id == id && w.host == *host)
    }

    fn stop_watch(&mut self, key: &str, instance: u64) {
        if self.watch.as_ref().is_some_and(|w| w.host.matches(key, instance))
            && let Some(w) = self.watch.take()
        {
            w.task.abort();
        }
    }

    fn retire(&mut self, key: &str, instance: u64) -> bool {
        self.stop_watch(key, instance);
        let shown = self.shown_host.as_ref().is_some_and(|host| host.matches(key, instance));
        if shown {
            self.shown_host = None;
            self.page = HostBackupPage::default();
        }
        let restoring = self.restore.as_ref().is_some_and(|r| r.host_key == key && r.host_instance_id == instance);
        if restoring {
            self.replace_restore_page(None);
        }
        shown || restoring
    }

    fn restore_for(&mut self, key: &str, instance: u64, request: u64) -> Option<&mut HostBackupRestorePage> {
        if request != self.restore_request {
            return None;
        }
        self.restore.as_mut().filter(|r| r.host_key == key && r.host_instance_id == instance)
    }

    fn replace_restore_page(&mut self, page: Option<HostBackupRestorePage>) {
        self.restore_request += 1;
        self.restore = page;
    }

    fn retire_choice(&mut self) {
        self.restore_request += 1;
        if let Some(page) = &mut self.restore {
            page.confirm_replace = None;
        }
    }

    fn prepare_restore(&mut self, target: &RestoreTarget, plan: RestoreConfirm) -> Option<RestoreChoice> {
        self.restore.as_ref().filter(|r| &r.target() == target && !r.loading && !r.restoring)?;
        self.retire_choice();
        Some(RestoreChoice { key: target.host.clone(), host_instance_id: target.host_instance_id, request: self.restore_request, plan })
    }

    fn confirmed_restore(&mut self, target: &RestoreTarget) -> Option<RestoreChoice> {
        if target.question.as_deref().is_none_or(str::is_empty) {
            return None;
        }
        let page = self.restore.as_mut().filter(|r| &r.target() == target && !r.loading && !r.restoring)?;
        let plan = page.confirm_replace.take()?;
        Some(RestoreChoice { key: target.host.clone(), host_instance_id: target.host_instance_id, request: self.restore_request, plan })
    }

    fn current_choice(&mut self, choice: &RestoreChoice) -> Option<&mut HostBackupRestorePage> {
        self.restore_for(&choice.key, choice.host_instance_id, choice.request).filter(|r| r.selected_snapshot.as_deref() == Some(choice.plan.snapshot_id.as_str()) && !r.loading && !r.restoring)
    }

    // Check and queue under one lock. The callback only enqueues a
    // worker. The worker does all the communication with the host.
    fn queue_restore(&mut self, choice: RestoreChoice, instance: u64, keep_both: bool, submit: impl FnOnce(String, Ask)) -> bool {
        if choice.host_instance_id != instance {
            return false;
        }
        let Some(page) = self.current_choice(&choice) else { return false };
        page.restoring = true;
        page.confirm_replace = None;
        page.status = (olo_kit::words::tr("Starting restore on host…").into(), false);
        let RestoreChoice { key, plan, .. } = choice;
        let request = if keep_both {
            Ask::RestoreBeside { parent: plan.parent, snapshot: plan.snapshot_id, pairs: plan.keep_both_pairs }
        } else if !plan.existing.is_empty() && plan.existing.len() == plan.replace_pairs.len() {
            Ask::Restore { parent: plan.parent, snapshot: plan.snapshot_id, pairs: plan.replace_pairs }
        } else {
            Ask::RestoreChecked { parent: plan.parent, snapshot: plan.snapshot_id, pairs: plan.replace_pairs, replace: plan.existing, restore_here: plan.restore_here }
        };
        submit(key, request);
        true
    }

    fn restore_refused(&mut self, key: &str, instance: u64, generation: u64, request: &Ask, error: String) {
        let Some(page) = self.restore_for(key, instance, generation) else { return };
        page.restoring = false;
        let older = match request {
            Ask::RestoreBeside { .. } => error.starts_with("bad request: unknown variant `restore_beside`"),
            Ask::RestoreChecked { .. } => error.starts_with("bad request: unknown variant `restore_checked`"),
            _ => false,
        };
        let why = if older {
            // Never retry this as Restore. It can replace an edited copy.
            olo_kit::tr!("{}’s backup service is from an older Olo. Update it to manage backups here: existing settings and backups stay untouched.", page.host_name).to_string()
        } else {
            error
        };
        page.status = (why, true);
    }
}

/// A valid reply names the exact subset of destinations that exist.
/// A missing field or an invalid path cannot authorize replacement.
fn checked_destinations(manager: &Mutex<Manager>, mut choice: RestoreChoice, reply: Result<Value, String>) -> Option<RestoreChoice> {
    let plan = &choice.plan;
    let checked = reply.and_then(|value| {
        let unexpected = || olo_kit::words::tr("Unexpected reply from the host.").to_string();
        if value.get("error").is_some() {
            return Err(unexpected());
        }
        let parent = value.get("parent").map(|id| serde_json::from_value(id.clone()).map_err(|_| unexpected())).transpose()?;
        let paths = value["existing"].as_array().ok_or_else(unexpected)?;
        let mut requested: std::collections::HashSet<_> = plan.replace_pairs.iter().map(|(_, to)| to.as_str()).collect();
        let existing = paths.iter().map(|path| path.as_str().filter(|p| requested.remove(*p)).map(str::to_owned).ok_or_else(unexpected)).collect::<Result<Vec<_>, _>>()?;
        Ok((existing, parent))
    });
    let mut m = manager.lock().unwrap_or_else(|e| e.into_inner());
    let page = m.current_choice(&choice)?;
    page.confirm_replace = None;
    match checked {
        Err(why) => {
            page.status = (if why.trim().is_empty() { olo_kit::words::tr("The host didn’t answer").into() } else { why }, true);
        }
        Ok((paths, parent)) => {
            choice.plan.parent = parent;
            if paths.is_empty() {
                return Some(choice);
            }
            page.status = (String::new(), false);
            choice.plan.question = uuid::Uuid::new_v4().to_string();
            choice.plan.existing = paths;
            page.confirm_replace = Some(choice.plan);
        }
    }
    None
}

fn start_remote_restore(hub: &Arc<RexHub>, reach: Reach, choice: RestoreChoice, keep_both: bool) -> bool {
    let generation = choice.request;
    let instance = reach.host_instance_id;
    let key = choice.key.clone();
    let queued = with_live_host(hub, &key, instance, |m| {
        m.queue_restore(choice, instance, keep_both, |key, request| {
            let hub_c = hub.clone();
            hub.rt.spawn(async move {
                if !hub_c.state.lock().unwrap_or_else(|e| e.into_inner()).has_host_instance(&key, instance) {
                    return;
                }
                if let Err(e) = ask(&reach, &request).await {
                    mgr().restore_refused(&key, instance, generation, &request, e);
                    notify();
                }
            });
        })
    })
    .unwrap_or(false);
    notify();
    queued
}

/// Human-readable status tooltip for Olo Rex Client's bottom-right `Mark::Backup` indicator.
pub fn indicator_has(name: &str, stands: &Result<BackupStands, String>) -> crate::hub::Has {
    use crate::hub::Has;
    match stands {
        Err(why) => Has { on: false, said: olo_kit::tr!("Backups on “{}” couldn’t be checked: {}", name, why).to_string() },
        Ok(b) if !b.installed => Has { on: false, said: olo_kit::tr!("Backups aren’t set up on “{}”. Click to set them up.", name).to_string() },
        Ok(b) if !b.running => Has { on: false, said: olo_kit::tr!("Backup service on “{}” is stopped. Click to open Backups.", name).to_string() },
        Ok(b) => match &b.status {
            None => Has { on: false, said: olo_kit::tr!("Backups on “{}” aren’t set up yet. Click to open Backups.", name).to_string() },
            Some(s) if s.target == Target::None => Has { on: false, said: olo_kit::tr!("Backups aren’t set up on “{}”. Click to set them up.", name).to_string() },
            Some(s) if !s.enabled => Has { on: false, said: olo_kit::tr!("Backups on “{}” are paused. Click to open Backups.", name).to_string() },
            Some(s) => {
                let said = if matches!(s.doing, Doing::BackingUp) {
                    match s.progress_pct {
                        Some(pct) => olo_kit::tr!("Backing up “{}” ({}). Click to open Backups.", name, olo_kit::style::percent(f64::from(pct), 0)),
                        None => olo_kit::tr!("Backing up “{}”… Click to open Backups.", name),
                    }
                } else if let Some(err) = &s.last_error {
                    olo_kit::tr!("Backups on “{}” had an error: {}. Click to open Backups.", name, err)
                } else if let Some(t) = s.last_ok {
                    olo_kit::tr!("Backups active on “{}” (last backed up {}). Click to open Backups.", name, olo_diskbackup_ui::words::ago(t))
                } else {
                    olo_kit::tr!("Backups active on “{}” ({}). Click to open Backups.", name, s.target.describe())
                };
                Has { on: true, said: said.to_string() }
            }
        },
    }
}

#[cfg(test)]
#[path = "../../../tools/dev/test_language.rs"]
mod test_language;

#[cfg(test)]
mod tests {
    use super::*;
    use olo_protocol::diskbackup::Target;

    const STUDIO: u64 = 17;

    fn restore_window() -> Mutex<Manager> {
        let page = HostBackupRestorePage { host_key: "studio".into(), host_instance_id: STUDIO, selected_snapshot: Some("morning".into()), ..Default::default() };
        Mutex::new(Manager { restore: Some(page), ..Default::default() })
    }

    fn prepare(state: &Mutex<Manager>, plan: RestoreConfirm) -> RestoreChoice {
        let mut m = state.lock().unwrap();
        let target = m.restore.as_ref().unwrap().target();
        m.prepare_restore(&target, plan).unwrap()
    }

    fn choose(state: &Mutex<Manager>, file: &str) -> RestoreChoice {
        let plan = RestoreConfirm { snapshot_id: "morning".into(), replace_pairs: vec![(format!("/src/{file}"), format!("/dst/{file}"))], ..Default::default() };
        prepare(state, plan)
    }

    #[test]
    fn a_restore_ignores_an_earlier_choice_of_files_from_the_same_snapshot() {
        use serde_json::json;
        let state = restore_window();
        let first = choose(&state, "one");
        let second = choose(&state, "two");
        assert!(checked_destinations(&state, second, Ok(json!({"existing":["/dst/two"]}))).is_none());
        let late = checked_destinations(&state, first, Ok(json!({"existing":[]})));
        let m = state.into_inner().unwrap();
        let question = m.restore.unwrap().confirm_replace;
        assert!(late.is_none() && question.is_some_and(|plan| plan.existing == ["/dst/two"]), "a late result started the old restore or erased the new question");
    }

    #[test]
    fn a_restore_answer_cannot_consume_another_question_about_the_same_file() {
        let state = restore_window();
        let ask = || {
            let choice = choose(&state, "one");
            assert!(checked_destinations(&state, choice, Ok(serde_json::json!({"existing":["/dst/one"]}))).is_none());
            state.lock().unwrap().restore.as_ref().unwrap().target()
        };
        let first = ask();
        let next = ask();
        let mut m = state.into_inner().unwrap();
        let mut wrong = next.clone();
        wrong.host = "other".into();
        let mut wrong_instance = next.clone();
        wrong_instance.host_instance_id = STUDIO + 1;
        for stale in [first, wrong, wrong_instance] {
            assert!(m.confirmed_restore(&stale).is_none());
            assert_eq!(m.restore.as_ref().unwrap().target(), next);
        }
        let choice = m.confirmed_restore(&next).expect("the new question can still be answered");
        let mut queued = false;
        assert!(m.queue_restore(choice, STUDIO, false, |key, request| {
            assert_eq!(key, "studio");
            assert!(matches!(request, Ask::Restore { pairs, .. } if pairs == [("/src/one".to_owned(), "/dst/one".to_owned())]));
            queued = true;
        }));
        assert!(queued);
    }

    #[test]
    fn a_host_replacement_cannot_inherit_a_restore_confirmation() {
        let state = restore_window();
        let ask = || {
            let choice = choose(&state, "one");
            assert!(checked_destinations(&state, choice, Ok(serde_json::json!({"existing":["/dst/one"]}))).is_none());
            state.lock().unwrap().restore.as_ref().unwrap().target()
        };
        let replacement = STUDIO + 1;
        let old = ask();
        {
            let mut m = state.lock().unwrap();
            let accepted = m.confirmed_restore(&old).unwrap();
            // The address changed after the click but before the worker was queued.
            assert!(!m.queue_restore(accepted, replacement, false, |_, _| panic!("the replacement received the old restore")));
            assert!(!m.restore.as_ref().unwrap().restoring);
        }
        let unanswered = ask();
        {
            let mut m = state.lock().unwrap();
            assert!(m.retire("studio", STUDIO));
            assert!(m.restore.is_none());
            m.replace_restore_page(Some(HostBackupRestorePage { host_key: "studio".into(), host_instance_id: replacement, selected_snapshot: Some("morning".into()), ..Default::default() }));
        }
        let fresh = ask();
        let mut m = state.into_inner().unwrap();
        assert!(!m.retire("studio", STUDIO));
        assert!(m.confirmed_restore(&unanswered).is_none());
        let choice = m.confirmed_restore(&fresh).expect("the new host still has its own question");
        let mut sent = None;
        assert!(m.queue_restore(choice, replacement, false, |_, request| sent = Some(request)));
        assert!(matches!(sent, Some(Ask::Restore { snapshot, pairs, .. }) if snapshot == "morning" && pairs == [("/src/one".to_owned(), "/dst/one".to_owned())]));
    }

    #[test]
    fn a_restore_handoff_requires_the_same_open_request() {
        use serde_json::json;
        // Capture only what Rex would send. There is no connection or worker.
        let mut sent = Vec::new();
        for change in ["unchanged", "closed", "reopened", "new choice"] {
            let state = restore_window();
            let clear = checked_destinations(&state, choose(&state, "one"), Ok(json!({"existing":[]}))).unwrap();
            if change == "closed" {
                state.lock().unwrap().replace_restore_page(None);
            } else if change == "reopened" {
                let mut m = state.lock().unwrap();
                let page = m.restore.clone();
                m.replace_restore_page(None);
                m.replace_restore_page(page);
            } else if change == "new choice" {
                let _ = choose(&state, "two");
            }
            state.lock().unwrap().queue_restore(clear, STUDIO, false, |key, request| {
                let Ask::RestoreChecked { snapshot, pairs, replace, restore_here, .. } = request else { panic!("an unoccupied path needs a checked restore") };
                assert!(replace.is_empty() && !restore_here);
                assert_eq!((key.as_str(), snapshot.as_str()), ("studio", "morning"));
                assert_eq!(pairs, [("/src/one".to_owned(), "/dst/one".to_owned())]);
                sent.push(change);
            });
        }
        assert_eq!(sent, ["unchanged"], "a restore reached the worker after the window closed or the selection changed");
    }

    #[test]
    fn a_checked_restore_reports_whether_the_person_picked_the_folder() {
        use serde_json::json;
        for restore_here in [false, true] {
            let state = restore_window();
            let mut choice = choose(&state, "one");
            choice.plan.restore_here = restore_here;
            choice.plan.replace_pairs[0].1 = "/src/one".into();
            let clear = checked_destinations(&state, choice, Ok(json!({"existing":[]}))).unwrap();
            let mut sent = None;
            assert!(state.lock().unwrap().queue_restore(clear, STUDIO, false, |_, request| sent = Some(serde_json::to_value(request).unwrap())));
            let mut wire = sent.unwrap();
            assert_eq!(wire["restore_here"], restore_here);
            wire.as_object_mut().unwrap().remove("restore_here");
            assert!(matches!(serde_json::from_value::<Ask>(wire).unwrap(), Ask::RestoreChecked { restore_here: false, .. }));
        }
    }

    #[test]
    fn keep_both_cannot_mean_replace_to_an_older_backup_service() {
        // The former wire format. Extra fields on a Restore request
        // are ignored, so a flag on that request would be unsafe.
        #[derive(serde::Deserialize)]
        #[serde(tag = "do", rename_all = "snake_case")]
        enum Old {
            Restore { snapshot: String, pairs: Vec<(String, String)> },
        }
        for keep in [false, true] {
            let state = restore_window();
            let mut choice = choose(&state, "one");
            choice.plan.existing = vec!["/dst/one".into()];
            choice.plan.keep_both_pairs = vec![("/src/one".into(), "/dst/one copy".into())];
            let mut sent = None;
            let generation = choice.request;
            state.lock().unwrap().queue_restore(choice, STUDIO, keep, |_, request| {
                sent = Some(serde_json::to_value(request).unwrap());
            });
            let wire = sent.expect("Rex queued the chosen restore");
            let old = serde_json::from_value::<Old>(wire.clone());
            if keep {
                assert!(old.is_err(), "an older service would replace a file for Keep Both");
                assert_eq!(wire["do"], "restore_beside");
                assert_eq!(wire["pairs"][0][1], "/dst/one copy");
                let mut m = state.into_inner().unwrap();
                m.restore.as_mut().unwrap().host_name = "Studio".into();
                let request: Ask = serde_json::from_value(wire).unwrap();
                m.restore_refused("studio", STUDIO, generation, &request, format!("bad request: {}", old.err().unwrap()));
                let page = m.restore.unwrap();
                let expected = olo_kit::tr!("{}’s backup service is from an older Olo. Update it to manage backups here: existing settings and backups stay untouched.", "Studio");
                assert_eq!(page.status, (expected.to_string(), true));
                assert!(!page.restoring);
            } else {
                let Old::Restore { snapshot, pairs } = old.expect("the ordinary request is unchanged");
                assert_eq!(snapshot, "morning");
                assert_eq!(pairs, [("/src/one".to_owned(), "/dst/one".to_owned())]);
            }
        }
    }

    #[test]
    fn a_restore_replaces_only_the_files_named_in_the_question() {
        use serde_json::json;
        for existing in [vec![], vec!["/dst/two"]] {
            let state = restore_window();
            let mut choice = choose(&state, "one");
            choice.plan.replace_pairs.push(("/src/two".into(), "/dst/two".into()));
            let clear = checked_destinations(&state, choice, Ok(json!({"existing":existing})));
            let mut m = state.into_inner().unwrap();
            let choice = clear.unwrap_or_else(|| {
                let question = m.restore.as_ref().unwrap().target();
                m.confirmed_restore(&question).unwrap()
            });
            let mut sent = None;
            let generation = choice.request;
            assert!(m.queue_restore(choice, STUDIO, false, |_, request| sent = Some(request)));
            let request = sent.unwrap();
            let wire = serde_json::to_value(&request).unwrap();
            assert_eq!(wire["do"], "restore_checked", "a newly arrived file could be replaced: {wire}");
            assert_eq!(wire["replace"], json!(existing));
            assert_eq!(wire["pairs"], json!([["/src/one", "/dst/one"], ["/src/two", "/dst/two"]]));
            m.restore.as_mut().unwrap().host_name = "Studio".into();
            m.restore_refused("studio", STUDIO, generation, &request, "bad request: unknown variant `restore_checked`".into());
            let page = m.restore.unwrap();
            let update = olo_kit::tr!("{}’s backup service is from an older Olo. Update it to manage backups here: existing settings and backups stay untouched.", "Studio");
            assert_eq!(page.status, (update.to_string(), true));
            assert!(!page.restoring);
        }
    }

    #[test]
    fn a_selected_restore_folder_stays_with_the_answer_and_host_request() {
        use serde_json::json;
        let id = json!({"device": 73, "inode": 152});
        for (existing, keep) in [(false, false), (true, false), (true, true)] {
            let state = restore_window();
            let mut choice = choose(&state, "one");
            choice.plan.keep_both_pairs = vec![("/src/one".into(), "/dst/one copy".into())];
            let paths = if existing { vec!["/dst/one"] } else { vec![] };
            let clear = checked_destinations(&state, choice, Ok(json!({"existing":paths,"parent":id})));
            let mut manager = state.into_inner().unwrap();
            let request = clear.unwrap_or_else(|| {
                let question = manager.restore.as_ref().unwrap().target();
                manager.confirmed_restore(&question).unwrap()
            });
            let mut sent = None;
            assert!(manager.queue_restore(request, STUDIO, keep, |_, ask| sent = Some(serde_json::to_value(ask).unwrap())));
            assert_eq!(sent.unwrap()["parent"], id, "lost the checked folder");
        }
        let state = restore_window();
        let malformed = json!({"existing":[],"parent":{"device":73}});
        assert!(checked_destinations(&state, choose(&state, "one"), Ok(malformed)).is_none());
        assert!(state.into_inner().unwrap().restore.unwrap().status.1);
    }

    #[test]
    fn a_restore_needs_a_complete_destination_check() {
        use serde_json::json;
        // The real reply and page boundary, with no connection, worker
        // or file operation. The returned plan would start the transfer.
        let plan = RestoreConfirm {
            snapshot_id: "morning".into(),
            replace_pairs: vec![("/src/one".into(), "/dst/one".into()), ("/src/two".into(), "/dst/two".into())],
            keep_both_pairs: vec![("/src/one".into(), "/dst/one copy".into()), ("/src/two".into(), "/dst/two copy".into())],
            ..Default::default()
        };
        let check = |reply| {
            let page = HostBackupRestorePage { host_key: "studio".into(), host_instance_id: STUDIO, selected_snapshot: Some("morning".into()), ..Default::default() };
            let state = Mutex::new(Manager { restore: Some(page), ..Default::default() });
            let choice = prepare(&state, plan.clone());
            let next = checked_destinations(&state, choice, reply).map(|ready| ready.plan);
            (next, state.into_inner().unwrap().restore.unwrap())
        };
        let (next, clear) = check(Ok(json!({"existing":[]})));
        assert_eq!(next.as_ref(), Some(&plan));
        assert!(!clear.status.1 && clear.confirm_replace.is_none());
        let (next, conflict) = check(Ok(json!({"existing":["/dst/two"]})));
        assert!(next.is_none());
        let question = conflict.confirm_replace.as_ref().unwrap().question.clone();
        assert!(!question.is_empty());
        assert_eq!(conflict.confirm_replace, Some(RestoreConfirm { question, existing: vec!["/dst/two".into()], ..plan.clone() }));
        for reply in [
            Err("unreachable".into()),
            Ok(json!({"existing":["/dst/one","/dst/one"]})),
            Ok(json!({})),
            Ok(json!({"existing":null})),
            Ok(json!({"existing":[false]})),
            Ok(json!({"existing":["/dst/other"]})),
            Ok(json!({"existing":[],"error":true})),
        ] {
            let (next, page) = check(reply.clone());
            assert!(next.is_none() && page.confirm_replace.is_none() && !page.restoring, "a failed check allowed a restore: {reply:?}");
            assert!(page.status.1 && !page.status.0.is_empty(), "the Restore window did not explain {reply:?}");
            if let Err(why) = reply {
                assert_eq!(page.status.0, why);
            }
        }
        // A valid result belongs only to the host and snapshot that
        // requested it. A later selection must remain untouched.
        for (key, instance, snapshot) in [("studio", STUDIO, "evening"), ("elsewhere", STUDIO, "morning"), ("studio", STUDIO + 1, "morning")] {
            let old = HostBackupRestorePage { host_key: key.into(), host_instance_id: instance, selected_snapshot: Some(snapshot.into()), ..Default::default() };
            let original = HostBackupRestorePage { host_key: "studio".into(), host_instance_id: STUDIO, selected_snapshot: Some("morning".into()), ..Default::default() };
            let state = Mutex::new(Manager { restore: Some(original), ..Default::default() });
            let choice = prepare(&state, plan.clone());
            state.lock().unwrap().restore = Some(old.clone());
            assert!(checked_destinations(&state, choice, Ok(json!({"existing":[]}))).is_none());
            assert_eq!(state.into_inner().unwrap().restore, Some(old));
        }
    }

    #[test]
    fn a_missing_drive_account_names_the_translated_settings_and_keeps_the_address() {
        test_language::in_locale("de", "UTC", &[("OLO_GOOGLE_ACCOUNTS", "/dev/null")], || {
            assert_eq!(accounts::path(), PathBuf::from("/dev/null"));
            let note = prepare_google_drive("Open@example.invalid").err().unwrap();
            assert_eq!(note, "Open@example.invalid ist nicht mit Olo verbunden. Verbinden Sie das Konto unter Einstellungen\u{a0}▸\u{a0}Integrationen\u{a0}▸\u{a0}Google.");
        });
    }

    #[test]
    fn the_backup_indicator_translates_progress_and_keeps_the_host_and_reason() {
        test_language::in_language("de", || {
            let status = ProbeStatus {
                enabled: true,
                target: Target::GoogleDrive { account: "test@example.invalid".into(), folder: "Open".into() },
                doing: Doing::BackingUp,
                progress_pct: Some(64),
                ..Default::default()
            };
            let active = BackupStands { installed: true, running: true, current: true, speaks: true, status: Some(status) };
            let progress = indicator_has("Open", &Ok(active));
            assert!(progress.on);
            assert_eq!(progress.said, "„Open“ wird gesichert (64\u{a0}%). Klicken Sie hier, um Backups zu öffnen.");
            let error = indicator_has("Save", &Err("Connection refused".into()));
            assert!(!error.on);
            assert_eq!(error.said, "Backups auf „Save“ konnten nicht geprüft werden (Connection refused).");
        });
    }

    #[test]
    fn host_backup_probe_parses_every_state_and_indicator() {
        assert_eq!(read_probe("none\n"), BackupStands::default());

        let old = read_probe("link olo-diskbackup-host-deadbeef\nversion olo-diskbackup-host 99\nstopped\n");
        assert!(old.installed && !old.running && !old.current && !old.speaks);
        assert!(!old.active());

        let status = ProbeStatus {
            version: host::VERSION,
            pid: 42,
            enabled: true,
            target: Target::GoogleDrive { account: "ben@example.com".into(), folder: "abc".into() },
            doing: Doing::BackingUp,
            last_ok: None,
            last_error: None,
            snapshots: 3,
            progress_pct: Some(64),
            ..Default::default()
        };
        let active = read_probe(&format!("link {}\nversion olo-diskbackup-host {}\nstatus {}\n", program(), host::VERSION, serde_json::to_string(&status).unwrap()));
        assert!(active.installed && active.running && active.current && active.speaks && active.active());
        let ind = indicator_has("ovh", &Ok(active));
        assert!(ind.on);
        assert!(ind.said.contains("64%"), "{}", ind.said);

        let paused = BackupStands { installed: true, running: true, current: true, speaks: true, status: Some(ProbeStatus { enabled: false, ..status }) };
        assert!(!paused.active());
        let ind_paused = indicator_has("ovh", &Ok(paused));
        assert!(!ind_paused.on);
        assert!(ind_paused.said.contains("paused"), "{}", ind_paused.said);
    }
}

//! A far computer's Token Manager, shown and managed from this one: what Olo Rex Client does
//! for a Rex host's pool and Olo Agent Armada for a armada host's, the same. Each
//! computer's pool is its own (`olo_token_pool::gateway::hosted`): a host's has its own
//! accounts, serves the agents there with this computer off, and has no window there. It
//! is shown in the Token Manager app's own window ([`PoolWindow`]: Accounts, Activity,
//! Service), of that host:
//!
//! - what the window shows is what the host's pool says, kept on a watch
//!   (`olo-pool-host watch`: a line each time something of it changes, nothing while
//!   nothing does) and put into a pool of the window's own that holds nothing else
//!   (`Shared::show`);
//! - what the window does ([`Act`]) is asked of the host's pool over its control socket
//!   (`olo-pool-host ctl`, [`Ask`]): a line of JSON in, a line out, the account's own
//!   files the only key;
//! - a sign-in made for the host's pool alone (Sign In Again on a row, Sign In
//!   Separately…) is made here, in the person's browser ([`browser`]: the page comes back
//!   to this computer), and given to the host's pool ([`AccountChange::Take`], the row it is for
//!   named);
//! - **Sync from Desktop…** lists this computer's pool's accounts ([`sync`]), and moves
//!   those the person ticks: this computer's pool gives them (over its own socket,
//!   [`Ask::GiveForSync`]) and the host's takes them ([`AccountChange::Take`]). A sign-in sent is never
//!   written to a command line or a file on the way: it goes down the connection's own
//!   stream to the host's program.
//!
//! The pool's program is put on a host, updated and taken away from here too
//! ([`install`], [`remove`]): carried in this app's build ([`host_builds`]), put in the
//! account's own folder, and run as the account's own service. An update hands over to
//! the new program with nothing under way cut ([`Ask::Upgrade`]).
//!
//! How the host is reached is the caller's ([`Reach`]: commands run as the account
//! there; Rex's over its SSH connections, Agent Armada's over its own, or run here for
//! this computer's own account).

use std::{collections::HashMap, future::Future, pin::Pin, sync::Arc, time::Duration};

use olo_kit::WindowHandle;
use olo_token_pool::{
    gateway::{ResetConfirmation, Shared, Synced, Taken, Took, same_account},
    host::{self, AccountChange, Ask, View},
    import::Found,
    model::{Provider, next_login},
    signin,
    websignin::Ended,
};
use serde_json::Value;
use tokio::sync::mpsc;

use crate::{
    PROVIDERS,
    aggregate::Tab,
    browser, client_index, host_builds,
    sync::{self, SheetMsg, SyncSheet},
    ui::{Act, Note, Of, PoolWindow, Service, Stands as ServiceStands, Told, Waited, WinMsg, window_options},
};

/// Where the pool's program lives on a host, under the account's home.
const DIR: &str = ".local/share/olo/pool";
/// The account's own unit that runs it.
const UNIT: &str = "olo-pool.service";

/// What [`service_script`] exits with when the pool running there has a claim under way and
/// can't hand over yet: it was left running, on its own program.
pub const DEFERRED: u32 = 6;

/// How long [`service_script`] waits for a pool it started to answer, in seconds of the host's
/// clock, the askings included: a busy host took more than ten to start one.
const START_WITHIN: u32 = 75;

/// How long [`service_script`] waits to hear whether a pool runs there, in seconds.
const RUNS_WITHIN: u32 = 30;

/// How long [`service_script`] waits for the running pool to hand over, in seconds: longer than
/// `ctl` itself waits, so that `ctl` ends first and says why.
const HANDS_OVER_WITHIN: u64 = host::ASKED_WITHIN.as_secs() + 10;

/// Allow for all three waits, the account check, systemd and the kill grace periods.
const SERVICE_WITHIN: Duration = Duration::from_secs(RUNS_WITHIN as u64 + HANDS_OVER_WITHIN + START_WITHIN as u64 + 120);

/// How a host's account is reached: commands run there as that account.
pub trait Reach: Clone + Send + Sync + 'static {
    /// A saved host can change address under the same key. Reconnects
    /// to the same profile keep its window and any edits in progress.
    fn window_instance(&self) -> u64 {
        0
    }

    /// `command` run by the account's shell there, with `input` on its standard input:
    /// whether it ended well, and what it wrote (both of its outputs, in order).
    fn command(&self, command: &str, input: Option<&[u8]>) -> impl Future<Output = Result<(bool, String), String>> + Send;
    /// `command` run there and what it writes to its standard output handed to `chunk`
    /// as it comes, until it ends, the connection does, or `chunk` answers false.
    fn follow(&self, command: &str, chunk: &mut (dyn FnMut(&[u8]) -> bool + Send)) -> impl Future<Output = Followed> + Send;
}

/// How a command followed ([`Reach::follow`]) came to its end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Followed {
    /// It couldn't be started.
    NotBegun,
    /// It ended, or whoever followed it had enough.
    Ended,
    /// The connection failed under it.
    Broke,
}

/// How a host's pool stands, as it was last asked ([`probe`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PoolStands {
    /// Its program is there.
    pub installed: bool,
    /// Its service answers.
    pub running: bool,
    /// The program there is the one this Olo carries.
    pub current: bool,
    /// It speaks what this Olo does (`host::VERSION`): one from before can't be shown
    /// or managed until it's updated.
    pub speaks: bool,
    /// Highest protocol reported by the linked program or the running service.
    pub protocol: Option<u64>,
    /// How many accounts it said it has.
    pub accounts: Option<usize>,
    /// Turned off there: its clients pass through.
    pub off: bool,
    /// Human-readable Olo release name reported by the host's pool (`v2026.12.10.3`), if known.
    pub release: Option<String>,
    /// The linked program can have another release while an update is in progress.
    pub disk_release: Option<String>,
    /// Target of the `olo-pool-host` symlink (`olo-pool-host-<ID>`), if known.
    pub link: Option<String>,
}

/// Human-readable Olo release name stamped into this build (`v2026.12.10.3`), or `None` in dev builds.
pub fn app_release() -> Option<String> {
    olo_armada_proto::release::format_release_name(option_env!("OLO_RELEASE_TAG"), option_env!("OLO_RELEASE_VERSION"))
}

impl PoolStands {
    // Compare the serving release as before. A newer linked program or
    // protocol is enough to rule out a replacement during handover.
    fn release_order(&self, app_release: Option<&str>) -> Option<std::cmp::Ordering> {
        if self.protocol.is_some_and(|v| v > u64::from(host::VERSION)) {
            return Some(std::cmp::Ordering::Greater);
        }
        let app = app_release.map(str::trim).filter(|s| !s.is_empty())?;
        if self.disk_release != self.release
            && let Some(disk) = self.disk_release.as_deref()
            && olo_armada_proto::release::compare_release_tags(disk, app).is_gt()
        {
            return Some(std::cmp::Ordering::Greater);
        }
        let host = self.release.as_deref().map(str::trim).filter(|s| !s.is_empty())?;
        Some(olo_armada_proto::release::compare_release_tags(host, app))
    }

    /// A newer protocol also rules out replacement on a build without a release tag.
    pub fn newer_than(&self, app_release: Option<&str>) -> bool {
        self.release_order(app_release).is_some_and(|order| order.is_gt())
    }

    /// Builds without a comparable release name use the build ID and protocol.
    pub fn behind_for(&self, carried: bool, app_release: Option<&str>) -> bool {
        if !self.installed || !carried {
            return false;
        }
        match self.release_order(app_release) {
            Some(std::cmp::Ordering::Less) => true,
            Some(std::cmp::Ordering::Greater) => false,
            Some(std::cmp::Ordering::Equal) => !self.speaks,
            None => !(self.current && self.speaks),
        }
    }

    /// [`Self::behind_for`] using this build's stamped release identity.
    pub fn behind(&self, carried: bool) -> bool {
        self.behind_for(carried, app_release().as_deref())
    }
}

/// Told how the host's pool stands each time it is asked, or what the watch shows of it
/// changes it (its accounts, off): for whatever else of the caller's shows it.
pub type OnStood = Arc<dyn Fn(Result<PoolStands, String>) + Send + Sync>;

/// A word as a shell takes it whole.
fn shell_word(s: &str) -> String {
    if !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-./@:+".contains(&b)) { s.to_owned() } else { format!("'{}'", s.replace('\'', "'\\''")) }
}

/// Whether this Olo carries the pool's program for hosts at all (built
/// without zig, it doesn't: `apps/pool/build.rs`).
pub fn carried() -> bool {
    host_builds::builds().iter().any(|b| !b.bytes.is_empty())
}

/// The carried program's name on a host: its build's own.
pub fn program() -> String {
    format!("olo-pool-host-{}", host_builds::ID.chars().filter(char::is_ascii_alphanumeric).collect::<String>())
}

/// A script run on the host by the account's shell, with `input` on its
/// standard input: whether it ended well, and what it wrote.
async fn run<R: Reach>(reach: &R, script: &str, input: Option<&[u8]>) -> Result<(bool, String), String> {
    reach.command(&format!("sh -c {}", shell_word(script)), input).await
}

// The same command can fail in Armada or in Rex, which has no Providers tab.
const CHANGED: &str = "Token Manager changed on the host. Check its status before trying again.";

fn last(said: &str) -> String {
    let line = said.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("the host said nothing").trim().trim_start_matches("olo-pool-host: ");
    // Keep the shell's existing response independent of the window that shows it.
    if line == "Token Manager changed. Check Providers." {
        return CHANGED.to_owned();
    }
    if line == olo_token_pool::replacement::INCOMPATIBLE { olo_kit::words::tr(olo_token_pool::replacement::INCOMPATIBLE).to_owned() } else { line.to_owned() }
}

/// What [`PROBE`] wrote, read.
pub fn read_probe(said: &str) -> PoolStands {
    let mut stands = PoolStands::default();
    let mut disk_release: Option<String> = None;
    let mut live_release: Option<String> = None;
    let (mut file_version, mut live_version) = (None, None);
    for line in said.lines().map(str::trim) {
        if let Some(link) = line.strip_prefix("link ") {
            stands.installed = true;
            let trimmed = link.trim();
            if !trimmed.is_empty() {
                stands.link = Some(trimmed.to_owned());
            }
            stands.current = trimmed == program();
        } else if let Some(version) = line.strip_prefix("version ") {
            stands.installed = true;
            file_version = version.trim().strip_prefix("olo-pool-host ").and_then(|v| v.parse::<u64>().ok());
        } else if let Some(release) = line.strip_prefix("release ") {
            let trimmed = release.trim();
            if !trimmed.is_empty() {
                disk_release = Some(trimmed.to_owned());
            }
        } else if let Some(status) = line.strip_prefix("status ") {
            stands.running = true;
            if let Ok(v) = serde_json::from_str::<Value>(status) {
                // (A pool from before may still list Antigravity's: not the
                // pool's to count.)
                stands.accounts = v["accounts"].as_array().map(|a| a.iter().filter(|a| a["provider"].as_str().and_then(Provider::parse).is_none_or(|p| p.is_served())).count());
                stands.off = v["off"] == true;
                live_version = v["version"].as_u64();
                live_release = v["release"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
            }
        }
    }
    stands.protocol = file_version.max(live_version);
    stands.speaks = stands.protocol == Some(u64::from(host::VERSION)) && file_version.zip(live_version).is_none_or(|(disk, live)| disk == live);
    stands.release = live_release.or_else(|| disk_release.clone());
    stands.disk_release = disk_release;
    stands
}

/// Asks the host what it has of the pool: the program its folder links,
/// what that program speaks, its stamped release (where present), and
/// whether its service answers (with how many accounts). One command, of
/// what every version of the program tolerates.
const PROBE: &str = r#"d="$HOME"/.local/share/olo/pool; if [ ! -x "$d/olo-pool-host" ]; then echo none; exit 0; fi; echo "link $(readlink "$d/olo-pool-host" 2> /dev/null)"; echo "version $("$d/olo-pool-host" --version 2> /dev/null)"; if rel=$("$d/olo-pool-host" --release 2> /dev/null) && [ -n "$rel" ]; then echo "release $rel"; fi; if out=$(echo '{"do":"status"}' | "$d/olo-pool-host" ctl 2> /dev/null); then printf 'status %s\n' "$out"; else echo stopped; exit 0; fi"#;

pub async fn probe<R: Reach>(reach: &R) -> Result<PoolStands, String> {
    let (ok, said) = run(reach, PROBE, None).await?;
    probe_answer(ok, &said)
}

// A move can install Token Manager on a host that reports it missing.
// A failed command or an incomplete reply cannot authorize that step.
fn probe_answer(ok: bool, said: &str) -> Result<PoolStands, String> {
    let stands = read_probe(said);
    let absent = said.lines().any(|line| line.trim() == "none");
    let stopped = said.lines().any(|line| line.trim() == "stopped");
    let complete =
        if stands.installed { !absent && stands.protocol.is_some() && if stands.running { !stopped && stands.accounts.is_some() } else { stopped } } else { absent && !stopped && !stands.running };
    if ok && complete { Ok(stands) } else { Err(olo_kit::words::tr("Token Manager there didn’t answer.").to_string()) }
}

/// Only the service window needs the host's logout policy. Give all
/// three lookups one deadline so a stalled login service can't delay a
/// working pool indefinitely. A missing tool or a timeout tells us nothing.
fn service_probe() -> String {
    let check = format!(
        r#"systemctl --user is-active --quiet {UNIT} &&
        account=$(id -un) && [ -n "$account" ] &&
        linger=$(loginctl show-user -p Linger -- "$account") &&
        [ "$linger" = Linger=no ] && printf '%s' "$account""#
    );
    format!(
        r#"{PROBE}
if owner=$(timeout -k 1 2 /bin/sh -c {} 2>/dev/null) && [ -n "$owner" ]; then printf 'session-only %s\n' "$owner"; fi"#,
        shell_word(&check)
    )
}

fn logout_warning(said: &str) -> Option<String> {
    let owner = said.lines().find_map(|line| line.strip_prefix("session-only "))?;
    if owner.is_empty() || owner.chars().any(char::is_control) {
        return None;
    }
    Some(logout_notice(owner))
}

pub(crate) fn logout_notice(owner: &str) -> String {
    let command = format!("loginctl enable-linger -- {}", shell_word(owner));
    olo_kit::tr!("Token Manager may stop when you sign out. To keep it running, ask an administrator to run {} as root.", command).to_string()
}

/// Why an asking of a pool came to nothing: it said so itself (nothing
/// was done, for certain), or its answer never came (done or not isn't
/// known: a connection lost, a service that ended as it was asked).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failed {
    Refused(String),
    Unsure(String),
}

impl Failed {
    fn for_window(self) -> String {
        match self {
            Failed::Refused(why) => olo_kit::words::of_said(&why),
            Failed::Unsure(diagnostic) => diagnostic,
        }
    }

    pub fn said(self) -> String {
        match self {
            Failed::Refused(why) | Failed::Unsure(why) => why,
        }
    }
}

/// Keep a complete refusal together with any request for confirmation.
fn answered(line: &str, there: bool) -> Result<Value, Failed> {
    let other = if there { olo_kit::words::tr("Token Manager there answered something else.") } else { olo_kit::words::tr("Token Manager answered something else.") };
    serde_json::from_str(line).map_err(|_| Failed::Unsure(other.to_string()))
}

fn checked(answer: Value) -> Result<Value, Failed> {
    match answer["error"].as_str() {
        Some(why) if matches!(why.strip_prefix("not understood: unknown variant `").and_then(|s| s.split_once('`')), Some(("change_account" | "give_for_sync" | "return_sync", _))) => {
            Err(Failed::Refused("Update Token Manager on the host before changing accounts.".to_owned()))
        }
        Some(why) => Err(Failed::Refused(why.to_owned())),
        None => Ok(answer),
    }
}

// Rex combines the command's output with notices from the login shell.
fn reply_line(output: &str) -> &str {
    output.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or_default()
}

/// Only a refusal before any account changed can release the giver.
/// Older hosts reject the whole ChangeAccount request while decoding it.
/// Their other errors can also mean a save failed after taking the batch.
fn take_response(output: &str, ok: bool, guarded: bool, count: usize) -> Result<Value, Failed> {
    let unclear = || Failed::Unsure(olo_kit::words::tr("Token Manager there answered something else.").to_string());
    let reply = answered(if ok { reply_line(output) } else { output }, true)?;
    let fields = reply.as_object().ok_or_else(unclear)?;
    if reply["transfer_uncertain"] == true {
        return Err(Failed::Unsure(olo_kit::words::tr("Saving Token Manager’s accounts is taking longer than it should.").to_string()));
    }
    if ok && reply["ok"] == true && reply["taken"].as_array().is_some_and(|rows| rows.len() == count) && fields.len() == 2 {
        return Ok(reply);
    }
    if !ok && let Some(error) = reply["error"].as_str() {
        let refused = reply["not_taken"] == true && fields.keys().all(|k| matches!(k.as_str(), "error" | "not_taken" | "confirm_reset"));
        let unsupported = guarded
            && fields.keys().all(|k| matches!(k.as_str(), "error" | "version"))
            && error.strip_prefix("not understood: unknown variant `change_account`").is_some_and(|rest| rest.is_empty() || rest.starts_with(", expected "));
        if refused || unsupported {
            return Ok(reply);
        }
    }
    Err(unclear())
}

/// A complete reply may include both a refusal and an account-specific
/// confirmation. Never offer to retry an incomplete transfer.
async fn response<R: Reach>(reach: &R, ask: &Ask) -> Result<Value, Failed> {
    let unsure = |why: String| Failed::Unsure(why);
    let taking = match ask {
        Ask::ChangeAccount { change: AccountChange::Take { accounts, .. }, .. } => Some((true, accounts.len())),
        Ask::Take { accounts, .. } => Some((false, accounts.len())),
        _ => None,
    };
    let private = taking.is_some() || matches!(ask, Ask::GiveForSync { .. } | Ask::ReturnSync { .. });
    let line = serde_json::to_string(ask).map_err(|e| unsure(e.to_string()))?;
    let (ok, output) = reach
        .command(&format!("\"$HOME\"/{DIR}/olo-pool-host ctl"), Some(line.as_bytes()))
        .await
        .map_err(|why| unsure(if private { olo_kit::words::tr("Token Manager there didn’t answer.").to_string() } else { why }))?;
    if output.len() > 2 * host::MOST_SAID {
        return Err(unsure(olo_kit::words::tr("Token Manager there answered more than an answer is.").to_string()));
    }
    if let Some((guarded, count)) = taking {
        return take_response(&output, ok, guarded, count);
    }
    if !ok {
        // ctl returns nonzero for a refusal too.
        if let Ok(reply) = serde_json::from_str::<Value>(&output)
            && reply["error"].is_string()
        {
            return Ok(reply);
        }
        if private || output.contains("\"confirm_reset\"") || output.contains("\"receipt\"") {
            return Err(unsure(olo_kit::words::tr("Token Manager there answered something else.").to_string()));
        }
        return Err(unsure(if output.trim().is_empty() { olo_kit::words::tr("Token Manager there didn’t answer.").to_string() } else { last(&output) }));
    }
    answered(reply_line(&output), true)
}

async fn ask_surely<R: Reach>(reach: &R, ask: &Ask) -> Result<Value, Failed> {
    checked(response(reach, ask).await?)
}

fn change_account(change: AccountChange) -> Ask {
    Ask::ChangeAccount { change, confirmation: None }
}

/// None means the person canceled. An unattended move has no window
/// and returns the host's refusal without consenting on anyone's behalf.
async fn ask_in_window<R: Reach, V: olo_kit::View>(reach: &R, ask: &mut Ask, window: Option<(&WindowHandle<V>, &Shared)>) -> Result<Option<Value>, Failed> {
    let reply = response(reach, ask).await?;
    if reply["error"].is_string()
        && let Ask::ChangeAccount { change, confirmation } = ask
        && confirmation.is_none()
        && let Some((window, shared)) = window
        && let Ok(needed) = serde_json::from_value::<ResetConfirmation>(reply["confirm_reset"].clone())
        && !needed.token.is_empty()
        && !matches!(change, AccountChange::Remove { id } | AccountChange::SignIn { id } if *id != needed.account)
    {
        let (tx, choice) = tokio::sync::oneshot::channel();
        crate::ui::ask_about_reset(window, shared, &needed.account, matches!(change, AccountChange::Remove { .. }), move |yes| {
            let _ = tx.send(yes);
        });
        if !choice.await.unwrap_or(false) {
            return Ok(None);
        }
        *confirmation = Some(needed);
        return ask_surely(reach, ask).await.map(Some);
    }
    checked(reply).map(Some)
}

/// One thing asked of the host's pool, and its answer.
pub async fn ask<R: Reach>(reach: &R, ask: &Ask) -> Result<Value, String> {
    ask_surely(reach, ask).await.map_err(Failed::said)
}

/// Run as the account that owns the pool. Older pools omit the marker
/// entirely. An unreadable file or a link also needs a capable successor.
/// The running owner checks its own open file again at handover.
pub fn check_account_program(candidate: &str, role: &[u8]) -> String {
    let word = shell_word(std::str::from_utf8(role).unwrap().trim_end());
    let why = shell_word(olo_token_pool::replacement::INCOMPATIBLE);
    format!(
        r#"command -v timeout >/dev/null 2>&1 || {{ echo 'timeout: command not found' >&2; exit 127; }}
cfg="${{XDG_CONFIG_HOME:-$HOME/.config}}/olo"
clients="$cfg/pool-clients.json"
if [ -e "$cfg/pool.accounts" ] || [ -L "$cfg/pool.accounts" ] || [ -L "$clients" ] ||
   {{ [ -d "$cfg" ] && [ ! -x "$cfg" ]; }} ||
   {{ [ -e "$clients" ] && {{ [ ! -f "$clients" ] || [ ! -r "$clients" ] || grep -q '"accounts_required"' "$clients" || [ "$?" -ne 1 ]; }}; }}; then
  if ! word=$(timeout -k 1 9 {candidate} --account-pool-revision) || [ "$word" != {word} ]; then
    echo {why}
    exit 8
  fi
fi"#
    )
}

/// The script that puts the program `name` in its place and its service to
/// work: the account's own unit where it has systemd (kept running while
/// it is signed out, where the host lets it), else started now. When a
/// pool is already running (`own=1`), it is asked to hand over in place
/// (`{"do":"upgrade"}`): nothing under way is cut, and the service isn't
/// restarted. If handover is deferred or fails for any reason while the
/// pool is running, the previous symlink is restored and the running pool
/// is left untouched. The new ctl asks the old service for its status.
/// Only a missing listener permits a fresh start. A timeout or a lost
/// reply leaves the link alone and exits with 7. A previous build can
/// still be starting at that point. Only the candidate's own executable
/// answering on the socket permits the caller to prune older builds.
///
/// It ends the shell it runs in, and sets variables there: a caller with
/// more to do, or a trap, runs it in a subshell.
///
/// Its ports are the pool's own (`gateway::PORT`, `intercept::PORT`) unless
/// another account's pool on the same machine has them (a host shared by
/// two people, or by a person and an Agent Armada account): then the next
/// pair free, noted beside the program (`ports`) and given to the service
/// from then on. (Without it the second account's pool said "Can’t listen"
/// and never started.)
pub fn service_script(name: &str) -> String {
    service_for(name, Placement::Setup)
}

#[derive(Clone, Copy)]
enum Placement<'a> {
    Setup,
    Missing,
    Running(&'a str),
}

fn service_for(name: &str, placement: Placement<'_>) -> String {
    // Recheck the link after locking the folder. The owner can change
    // while the client uploads a build or checks the account settings.
    let quoted_name = shell_word(name);
    let switch = format!(r#"ln -sfn {quoted_name} "$d/olo-pool-host""#);
    let change_link = match placement {
        Placement::Setup => switch,
        // No force flag. Even if a file appears after the probe, leave it alone.
        Placement::Missing => format!(r#"[ "$own" = 0 ] && ln -sT {quoted_name} "$d/olo-pool-host" 2>/dev/null || {{ echo 'Token Manager changed. Check Providers.'; exit 7; }}"#),
        Placement::Running(link) => {
            format!(r#"[ "$own" = 1 ] && [ -x "$d/olo-pool-host" ] && [ "$prev" = {} ] || {{ echo 'Token Manager changed. Check Providers.'; exit 7; }}; {switch}"#, shell_word(link))
        }
    };
    let direct = matches!(placement, Placement::Running(_));
    let setup = if direct { "false" } else { "true" };
    let prune = if direct { format!("{}; ", prune_while_locked(name)) } else { String::new() };
    let (gateway, proxy) = (olo_token_pool::gateway::PORT, olo_token_pool::intercept::PORT);
    let probe = shell_word(host::OWNER_PROBE);
    let ready = shell_word(host::READY_PROBE);
    // Reserve the final second of each budget for SIGKILL, including
    // the last status request before the startup deadline.
    let probe_wait = RUNS_WITHIN - 1;
    let handover_wait = HANDS_OVER_WITHIN - 1;
    let check = check_account_program(&format!(r#""$d"/{quoted_name}"#), olo_token_pool::replacement::ACCOUNT_HOST);
    // A service started before the probe can still become the owner.
    // Keep the previous unit until the candidate answers. An installer
    // or user that changed our file while we waited keeps that change.
    let unit = format!(
        r#"u="${{XDG_CONFIG_HOME:-$HOME/.config}}/systemd/user"
mkdir -p "$u"
service="$u/{UNIT}"
write_unit() {{
  printf '[Unit]\nDescription=Olo Token Manager\n\n[Service]\n%bExecStart=%s/olo-pool-host serve\nRestart=on-failure\nRestartSec=5\n\n[Install]\nWantedBy=default.target\n' "$ports" "$d"
}}
if [ "$own" = 0 ]; then
  stage=$(mktemp -d "$u/.olo-pool.XXXXXXXX")
  trap 'rm -f -- "$stage/old" "$stage/next" "$stage/ours"; rmdir "$stage"' EXIT
  if [ -e "$service" ] || [ -L "$service" ]; then
    saved_unit="$stage/old"
    ln -P -- "$service" "$saved_unit"
  fi
  write_unit > "$stage/next"
  ln -- "$stage/next" "$stage/ours"
  mv -fT -- "$stage/next" "$service"
  systemctl --user daemon-reload && systemctl --user start {UNIT} || {{
    failed=$?
    restore
    exit "$failed"
  }}
else
  write_unit > "$service"
  systemctl --user daemon-reload
fi"#
    );
    let restore = format!(
        r#"restore() {{
  [ "$(readlink "$d/olo-pool-host")" = {quoted_name} ] || return 0
  if [ -n "$prev" ]; then
    case "$prev" in /*) original="$prev" ;; *) original="$d/$prev" ;; esac
    if [ -x "$original" ]; then ln -sfn "$prev" "$d/olo-pool-host"; fi
  fi
  if [ -n "$stage" ] && [ ! -L "$service" ] && [ "$service" -ef "$stage/ours" ] && write_unit | cmp -s - "$service"; then
    if [ -n "$saved_unit" ]; then
      mv -fT -- "$saved_unit" "$service"
    else
      rm -f -- "$service"
    fi
    systemctl --user daemon-reload
  fi
}}"#
    );
    format!(
        "set -e; d=\"$HOME\"/{DIR}; \
             {check}; \
             kept() {{ echo \"The running Token Manager could not hand over (left running): ${{1:-no answer}}\"; exit 7; }}; \
             exec 9<\"$d\"; \
             owner=$(echo {probe} | timeout -k 1 {probe_wait} \"$d\"/{quoted_name} ctl --lock-pool-update 2>/dev/null) || kept; \
             [ \"$d\" -ef /proc/self/fd/9 ] && [ -x \"$d\"/{quoted_name} ] || kept; \
             prev=$(readlink \"$d/olo-pool-host\" 2> /dev/null || true); \
             case \"$owner\" in \
               '{{\"running\":true}}') [ -n \"$prev\" ] || kept; own=1 ;; \
               '{{\"running\":false}}') own=0 ;; \
               *) kept ;; \
             esac; \
             {change_link}; \
             stage=; service=; saved_unit=; {restore}; \
             taken() {{ awk -v p=\"$1\" 'BEGIN {{ h = sprintf(\"%04X\", p) }} $4 == \"0A\" && toupper(substr($2, length($2) - 3)) == h {{ f = 1 }} END {{ exit !f }}' /proc/net/tcp /proc/net/tcp6 2> /dev/null; }}; \
             gp=; pp=; new_ports=; \
             if [ -f \"$d/ports\" ]; then read -r gp pp < \"$d/ports\" || true; \
             elif [ $own = 0 ] && {{ taken {gateway} || taken {proxy}; }}; then \
               gp=$(({proxy} + 1)); while taken $gp || taken $((gp + 1)); do gp=$((gp + 2)); done; pp=$((gp + 1)); new_ports=1; \
             fi; \
             ports=; if [ -n \"$gp\" ] && [ -n \"$pp\" ]; then export OLO_POOL_PORT=$gp OLO_POOL_PROXY_PORT=$pp; ports=\"Environment=OLO_POOL_PORT=$gp\\nEnvironment=OLO_POOL_PROXY_PORT=$pp\\n\"; fi; \
             up=0; \
             if [ $own = 1 ]; then \
               if out=$(echo '{{\"do\":\"upgrade\"}}' | timeout -k 1 {handover_wait} \"$d/olo-pool-host\" ctl 2>&1) && echo \"$out\" | grep -q '\"upgrading\"[[:space:]]*:[[:space:]]*true'; then up=1; \
               else \
                 restore; \
                 if echo \"$out\" | grep -q '\"deferred\"'; then echo 'A reset credit is being claimed there: try again in a minute.'; exit {DEFERRED}; fi; \
                 kept \"$(printf '%s\\n' \"$out\" | tail -n 1)\"; \
               fi; \
             fi; \
             export XDG_RUNTIME_DIR=\"${{XDG_RUNTIME_DIR:-/run/user/$(id -u)}}\"; \
             if {setup} && command -v systemctl > /dev/null 2>&1 && systemctl --user show-environment > /dev/null 2>&1; then \
               {unit}; \
             elif [ $up = 0 ]; then (setsid nohup \"$d/olo-pool-host\" serve 9<&- > /dev/null 2>&1 &); fi; \
             now() {{ IFS=' .' read -r s _ < /proc/uptime && echo $s; }}; by=$(($(now) + {START_WITHIN})); \
             while at=$(now) && left=$((by - at - 1)) && [ $left -gt 0 ]; do \
               if status=$(echo {ready} | timeout -k 1 $left \"$d\"/{quoted_name} ctl 2>/dev/null); then \
                 if [ \"$status\" = '{{\"current\":true}}' ] && [ \"$(readlink \"$d/olo-pool-host\")\" = {quoted_name} ]; then \
                   if [ -n \"$new_ports\" ] && [ ! -e \"$d/ports\" ] && [ ! -L \"$d/ports\" ]; then (set -C; printf '%s %s\\n' \"$gp\" \"$pp\" > \"$d/ports\"); fi; \
                   if [ -n \"$service\" ]; then systemctl --user enable {UNIT} > /dev/null 2>&1 || true; loginctl enable-linger \"$(id -un)\" > /dev/null 2>&1 || true; fi; \
                   {prune}echo running; exit 0; \
                 fi; \
                 restore; kept 'the service did not confirm the new build'; \
               else case $? in 124|137) break ;; esac; fi; sleep 0.25; \
             done; \
             if [ $own = 0 ] && {{ [ -n \"$prev\" ] || [ -n \"$saved_unit\" ]; }}; then restore; fi; \
             echo 'it did not start'; exit 5"
    )
}

/// The shell line that removes the builds from before the program `name`:
/// files right in the pool's folder that the account may run, by a build's
/// own name ([`program`]: 16 hex digits), put there more than ten minutes
/// ago. Whatever else a person keeps there stays.
pub fn remove_old_builds(name: &str) -> String {
    // Set Up Again ends the switch in a subshell. Reacquire its lock
    // and confirm this build still owns the service before pruning.
    let ready = shell_word(host::READY_PROBE);
    let wait = RUNS_WITHIN - 1;
    let quoted = shell_word(name);
    let prune = prune_while_locked(name);
    format!(
        r#"(
  d="$HOME"/{DIR}
  [ "$(readlink "$d/olo-pool-host")" = {quoted} ] || exit 0
  exec 9<"$d"
  status=$(echo {ready} | timeout -k 1 {wait} "$d"/{quoted} ctl --lock-pool-update) || exit 0
  [ "$status" = '{{"current":true}}' ] && [ "$d" -ef /proc/self/fd/9 ] &&
    [ -x "$d/olo-pool-host" ] && [ "$(readlink "$d/olo-pool-host")" = {quoted} ] || exit 0
  {prune}
) 2>/dev/null || true"#
    )
}

fn prune_while_locked(name: &str) -> String {
    let (id, name) = ("[0-9a-f]".repeat(16), shell_word(name));
    format!("LC_ALL=C find \"$HOME\"/{DIR} -maxdepth 1 -type f -perm -100 -name 'olo-pool-host-{id}' ! -name {name} -mmin +10 -exec rm -f {{}} + 2> /dev/null || true")
}

/// A handover can outlast the short command timeout. Follow its output
/// under one service deadline. EOF alone cannot tell us how the shell exited.
async fn run_service(reach: &impl Reach, action: &str) -> Result<(bool, String), String> {
    const EXIT: &str = "\nolo-pool-service:";
    let script = format!("exec 2>&1\n(\n{action}\n)\nprintf '{EXIT}%s\\n' \"$?\"");
    let command = format!("sh -c {}", shell_word(&script));
    let mut output = Vec::new();
    let mut overflow = false;
    let mut collect = |chunk: &[u8]| {
        if chunk.len() > host::MOST_SAID - output.len() {
            overflow = true;
            return false;
        }
        output.extend_from_slice(chunk);
        true
    };
    let done = tokio::time::timeout(SERVICE_WITHIN, reach.follow(&command, &mut collect)).await;
    let output = String::from_utf8_lossy(&output);
    if overflow {
        return Err(olo_kit::words::tr("Token Manager there answered more than an answer is.").to_string());
    }
    if let Ok(Followed::Ended) = done
        && let Some((said, code)) = output.strip_suffix('\n').and_then(|s| s.rsplit_once(EXIT))
        && let Ok(code) = code.parse::<u8>()
    {
        return Ok((code == 0, said.to_owned()));
    }
    Err(olo_kit::words::tr("Token Manager there didn’t answer.").to_string())
}

/// The pool's program this Olo carries put on the host and its service
/// started with it (or handed over to it, where one runs): an install,
/// and an update. Its accounts are the host's own: none is sent.
pub async fn install<R: Reach>(reach: &R) -> Result<(), String> {
    put_program(reach, Placement::Setup).await
}

/// Install only if the service is still missing. Set Up Again uses
/// [`install`] to replace an existing installation deliberately.
pub async fn install_missing<R: Reach>(reach: &R) -> Result<(), String> {
    if probe(reach).await?.installed {
        return Err(olo_kit::words::tr(CHANGED).to_string());
    }
    put_program(reach, Placement::Missing).await
}

/// Start the installed service only after an explicit Start. A host with
/// no user unit runs the linked program with the ports chosen at setup.
pub async fn start_existing<R: Reach>(reach: &R, app_release: Option<&str>) -> Result<(), String> {
    let stood = probe(reach).await?;
    let Some(link) = stood.link.as_deref().filter(|_| stood.installed && !stood.running && !stood.newer_than(app_release)) else {
        return Err(olo_kit::words::tr(CHANGED).to_string());
    };
    let (ok, said) = run_service(reach, &start_script(link)).await?;
    if !ok {
        let why = last(&said);
        let reply = serde_json::from_str::<Value>(&why).ok();
        return Err(olo_kit::words::of_said(reply.as_ref().and_then(|v| v["error"].as_str()).unwrap_or(&why)));
    }
    if !said.lines().last().and_then(|line| serde_json::from_str::<Value>(line).ok()).is_some_and(|v| v["accounts"].is_array()) {
        return Err(olo_kit::words::tr("Token Manager there didn’t answer.").to_string());
    }
    Ok(())
}

fn start_script(link: &str) -> String {
    let check = check_account_program(r#""$bin""#, olo_token_pool::replacement::ACCOUNT_HOST);
    let expected = shell_word(link);
    format!(
        r#"set -e
d="$HOME"/{DIR}
bin="$d/olo-pool-host"
unit="${{XDG_CONFIG_HOME:-$HOME/.config}}/systemd/user/{UNIT}"
{check}
export XDG_RUNTIME_DIR="${{XDG_RUNTIME_DIR:-/run/user/$(id -u)}}"
load=not-found
if [ -e "$unit" ] || [ -L "$unit" ]; then
  load=present
elif command -v systemctl >/dev/null 2>&1 && systemctl --user show-environment >/dev/null 2>&1; then
  load=$(systemctl --user show -p LoadState --value {UNIT}) || [ "$load" = not-found ] || exit 5
fi
[ -x "$bin" ] && [ "$(readlink "$bin")" = {expected} ] || {{ echo 'Token Manager changed. Check Providers.'; exit 7; }}
if [ "$load" != not-found ]; then
  "$bin" service start
else
  if [ -f "$d/ports" ]; then
    read -r gp pp < "$d/ports" || true
    [ -n "$gp" ] && [ -n "$pp" ] || exit 5
    export OLO_POOL_PORT=$gp OLO_POOL_PROXY_PORT=$pp
  fi
  (setsid nohup "$bin" serve </dev/null >/dev/null 2>&1 &)
fi
now() {{ IFS=' .' read -r s _ < /proc/uptime && echo $s; }}
by=$(($(now) + {START_WITHIN}))
while at=$(now) && left=$((by - at - 1)) && [ $left -gt 0 ]; do
  if status=$(echo '{{"do":"status"}}' | timeout -k 1 $left "$bin" ctl 2>/dev/null); then
    printf '%s\n' "$status"
    exit 0
  fi
  sleep 0.25
done
echo 'it did not start'
exit 5"#
    )
}

/// Compare the host with the release shown in the update offer.
/// Leave a missing, current or newer pool alone. A stopped service
/// still needs an explicit Start.
pub async fn update_existing<R: Reach>(reach: &R, app_release: Option<&str>) -> Result<(), String> {
    let (ok, said) = run(reach, PROBE, None).await?;
    if ok && said.trim() == "none" {
        return Ok(());
    }
    let stood = probe_answer(ok, &said)?;
    let changed = || olo_kit::words::tr(CHANGED).to_string();
    let Some(link) = stood.link.as_deref().filter(|_| stood.installed && stood.running) else { return Err(changed()) };
    if stood.disk_release.is_some() && stood.disk_release != stood.release {
        return Err(changed());
    }
    if !stood.behind_for(true, app_release) {
        return Ok(());
    }
    if !carried() {
        return Err(olo_kit::words::tr("Olo has no Token Manager for that host.").to_string());
    }
    put_program(reach, Placement::Running(link)).await
}

fn put_error(said: &str) -> String {
    let why = last(said);
    if why == CHANGED {
        return olo_kit::words::tr(CHANGED).to_string();
    }
    olo_kit::tr!("Token Manager couldn’t be put there: {}", why).to_string()
}

async fn put_program(reach: &impl Reach, placement: Placement<'_>) -> Result<(), String> {
    let name = program();
    let (_, said) = run(reach, &format!("uname -sm; [ -x \"$HOME\"/{DIR}/{name} ] && \"$HOME\"/{DIR}/{name} --version"), None).await?;
    let mut lines = said.lines();
    let uname = lines.next().unwrap_or_default().trim().to_owned();
    let there = lines.any(|l| l.trim() == format!("olo-pool-host {}", host::VERSION));
    if !there {
        let mut kind = uname.split_whitespace();
        let (system, machine) = (kind.next().unwrap_or_default(), kind.next().unwrap_or_default());
        let Some(bytes) = (system == "Linux").then(|| host_builds::for_machine(machine)).flatten() else {
            return Err(if uname.is_empty() { olo_kit::words::tr("Olo has no Token Manager for that host.").to_string() } else { olo_kit::tr!("Olo has no Token Manager for {}.", uname).to_string() });
        };
        // (Whole, able to run there, and in its place in one move.)
        let check = check_account_program(r#""$t""#, olo_token_pool::replacement::ACCOUNT_HOST);
        let prepare = match placement {
            Placement::Running(link) => {
                format!(r#"[ -x "$d/olo-pool-host" ] && [ "$(readlink "$d/olo-pool-host")" = {} ] || {{ echo 'Token Manager changed. Check Providers.'; exit 7; }}"#, shell_word(link))
            }
            Placement::Missing => r#"[ ! -e "$d/olo-pool-host" ] && [ ! -L "$d/olo-pool-host" ] || { echo 'Token Manager changed. Check Providers.'; exit 7; }; mkdir -p -m 700 "$d""#.to_owned(),
            Placement::Setup => r#"mkdir -p "$d"; chmod 700 "$d""#.to_owned(),
        };
        let takes = format!(
            "set -e; d=\"$HOME\"/{DIR}; {prepare}; t=\"$d/.new.$$\"; trap 'rm -f \"$t\"' EXIT; cat > \"$t\"; \
             if [ \"$(wc -c < \"$t\" | tr -d ' ')\" != {len} ]; then echo 'it came short'; exit 3; fi; chmod 755 \"$t\"; \
             if ! \"$t\" --version > /dev/null 2>&1; then echo 'it does not run here'; exit 4; fi; {check}; mv -f \"$t\" \"$d/{name}\"",
            len = bytes.len()
        );
        let (ok, said) = run(reach, &takes, Some(bytes)).await?;
        if !ok {
            return Err(put_error(&said));
        }
    }
    let (ok, said) = run_service(reach, &service_for(&name, placement)).await?;
    if !ok {
        if !matches!(placement, Placement::Setup) {
            return Err(put_error(&said));
        }
        return Err(olo_kit::tr!("Token Manager’s service couldn’t be started there: {}", last(&said)).to_string());
    }
    // (The programs from before, once the one in their place runs: never
    // the one a copy still finishing was started from before it has ended;
    // it is found again at the next update otherwise.)
    if !matches!(placement, Placement::Running(_)) {
        let _ = run(reach, &remove_old_builds(&name), None).await;
    }
    Ok(())
}

/// The host's pool taken away: its service, the clients there put back on
/// their own sign-ins, its accounts' sign-ins, its files and its program.
/// The accounts themselves (the subscriptions) aren't touched.
pub async fn remove<R: Reach>(reach: &R) -> Result<(), String> {
    let gone = format!(
        "d=\"$HOME\"/{DIR}; export XDG_RUNTIME_DIR=\"${{XDG_RUNTIME_DIR:-/run/user/$(id -u)}}\"; \
         if command -v systemctl > /dev/null 2>&1; then systemctl --user disable --now {UNIT} > /dev/null 2>&1 || true; rm -f \"${{XDG_CONFIG_HOME:-$HOME/.config}}/systemd/user/{UNIT}\"; systemctl --user daemon-reload > /dev/null 2>&1 || true; fi
         echo '{{\"do\":\"stop\"}}' | \"$d/olo-pool-host\" ctl > /dev/null 2>&1 || true; \
         \"$d/olo-pool-host\" put-back 2>&1 || true; \"$d/olo-pool-host\" forget 2>&1 || true; rm -rf \"$d\"; echo removed"
    );
    let (ok, said) = run(reach, &gone, None).await?;
    if ok { Ok(()) } else { Err(olo_kit::tr!("It couldn’t be removed: {}", last(&said)).to_string()) }
}

/// One thing asked of this computer's own pool, over its socket
/// (`host::desktop_socket`). Blocks: never on a thread that draws.
fn ask_desktop(ask: &Ask) -> Result<Value, Failed> {
    use std::io::Write as _;
    let not_running = || Failed::Unsure(olo_kit::words::tr("Token Manager isn’t running on this computer. Open it, then try again.").to_string());
    let mut stream = std::os::unix::net::UnixStream::connect(host::desktop_socket()).map_err(|_| not_running())?;
    let line = serde_json::to_string(ask).map_err(|e| Failed::Unsure(e.to_string()))?;
    stream.write_all(format!("{line}\n").as_bytes()).map_err(|e| Failed::Unsure(e.to_string()))?;
    let said = host::read_said(&stream, Duration::from_secs(60)).map_err(Failed::Unsure)?;
    if said.trim().is_empty() {
        return Err(not_running());
    }
    checked(answered(&said, false)?)
}

/// The pool that gives in a sync: this computer's, or a host's.
enum Giver<'a, R> {
    Desktop,
    Host(&'a R),
}

impl<R: Reach> Giver<'_, R> {
    async fn ask(&self, ask: Ask) -> Result<Value, Failed> {
        match self {
            Giver::Desktop => tokio::task::spawn_blocking(move || ask_desktop(&ask)).await.unwrap_or_else(|e| Err(Failed::Unsure(e.to_string()))),
            Giver::Host(reach) => ask_surely(*reach, &ask).await,
        }
    }
}

/// The giver's accounts `ids` moved to the pool of the host at `to`
/// (`to_key`: that host, as the giver marks what it gave; `to_name`, and
/// the giver's `from_name`: for what is said). Given, then taken: what the
/// taker made of each.
///
/// Only one pool may renew a sign-in. The sender marks the accounts as
/// given before sending them. Cancel or a definite refusal releases only
/// the marks made by this transfer. If the reply went missing, the other
/// pool might have the sign-in, so the marks stay until another sync.
async fn hand_over<R: Reach>(
    giver: Giver<'_, R>,
    from_name: &str,
    ids: Vec<String>,
    to: &R,
    to_key: &str,
    to_name: &str,
    window: Option<(&WindowHandle<SyncSheet>, &Shared)>,
) -> Result<Vec<Taken>, String> {
    let mut given = giver.ask(Ask::GiveForSync { ids, to: to_key.to_owned() }).await.map_err(Failed::for_window)?;
    let invalid = || olo_kit::words::tr("Token Manager gave nothing to sync.").to_string();
    let accounts: Vec<Synced> = serde_json::from_value(given.get_mut("accounts").ok_or_else(invalid)?.take()).map_err(|_| invalid())?;
    if accounts.is_empty() {
        return Ok(Vec::new());
    }
    let receipt = given["receipt"].as_str().filter(|s| !s.is_empty()).ok_or_else(invalid)?.to_owned();
    let mut take = change_account(AccountChange::Take { accounts, from: from_name.to_owned() });
    let refusal = match ask_in_window(to, &mut take, window).await {
        Ok(Some(took)) => return serde_json::from_value(took["taken"].clone()).map_err(|_| olo_kit::words::tr("Token Manager there answered something else.").to_string()),
        Ok(None) => None,
        Err(Failed::Refused(why)) => Some(why),
        Err(Failed::Unsure(why)) => {
            return Err(olo_kit::tr!("The accounts were sent, but {} didn’t confirm it has them ({}). Sync them again: nothing is lost.", to_name, why.trim_end_matches('.')).to_string());
        }
    };
    // Replaying Take here could replace a newer sign-in or recreate a
    // removed account while the person was answering the question.
    if !giver.ask(Ask::ReturnSync { receipt }).await.is_ok_and(|reply| reply["ok"] == true) {
        return Err(olo_kit::words::tr("Token Manager couldn’t undo this sync. Check which computer has the account before trying again.").to_string());
    }
    let Some(why) = refusal else { return Ok(Vec::new()) };
    let why = olo_kit::words::of_said(&why);
    Err(olo_kit::tr!("{} couldn’t take the accounts ({}). Nothing was moved.", to_name, why.trim_end_matches(['.', '。', '।'])).to_string())
}

/// This computer's name, as a host's pool notes where an account came
/// from.
fn this_computer() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname").map(|h| h.trim().to_owned()).ok().filter(|h| !h.is_empty()).unwrap_or_else(|| "desktop".into())
}

/// A host's pool moved to another host (Rex's move of a host): the
/// destination given the pool's program if it hasn't it, then the
/// accounts the source's pool can give (signed in there, its own; `only`:
/// those alone, by their ids there) given to the destination's. Their ids
/// at the destination. Made again after a failure, it sends again what
/// didn't arrive.
pub async fn move_accounts<R: Reach>(from: &R, from_name: &str, to: &R, to_key: &str, to_name: &str, only: Option<&[String]>) -> Result<Vec<String>, String> {
    let check_replacement = |pool: &PoolStands| {
        if pool.newer_than(app_release().as_deref()) {
            return Err(olo_kit::words::tr("Token Manager on this host is newer. Update Olo on this computer.").to_string());
        }
        if pool.installed && !pool.speaks && !carried() {
            return Err(olo_kit::words::tr("This version of Olo can’t manage Token Manager on this host.").to_string());
        }
        Ok(())
    };
    let there = probe(to).await?;
    if !(there.installed && there.running && there.speaks) {
        check_replacement(&there)?;
        install(to).await?;
    }
    // (A pool from before on the one they leave: updated first, its
    // accounts kept; it knows nothing of giving one otherwise, and the
    // move stopped on "unknown" from it.)
    let here = probe(from).await?;
    if here.installed && !here.speaks {
        check_replacement(&here)?;
        install(from).await?;
    }
    let view: View = serde_json::from_value(ask(from, &Ask::View { running: false }).await?).map_err(|_| olo_kit::words::tr("Token Manager there answered something else.").to_string())?;
    let ids: Vec<String> = view
        .accounts
        .iter()
        .filter(|a| only.is_none_or(|only| only.contains(&a.id)))
        .filter(|a| a.signed_out.is_none() && a.kept_on.as_deref().is_none_or(|k| k == to_key) && view.sign_ins.get(&a.id).is_some_and(|s| s.renewable))
        .map(|a| a.id.clone())
        .collect();
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    Ok(hand_over(Giver::Host(from), from_name, ids, to, to_key, to_name, None).await?.into_iter().map(|t| t.id).collect())
}

// ---- The window --------------------------------------------------------

/// One window per saved profile. Keep a previous profile's window
/// with its original connection if the saved key changes hands.
type PoolWindows = HashMap<(String, u64), WindowHandle<PoolWindow>>;
static WINDOWS: std::sync::LazyLock<std::sync::Mutex<PoolWindows>> = std::sync::LazyLock::new(Default::default);

/// What a window's own thread tells the task that acts for it.
enum Tell {
    Act(Act),
    /// Sync from Desktop… was chosen: its sheet, opened.
    Sheet(WindowHandle<SyncSheet>),
    /// The sheet's Sync: these accounts of this computer's.
    Sync(Vec<String>),
}

/// Host `key`'s Token Manager window opened (or brought forward).
/// `reach`: how it is reached; `name`: what the host is called; `stood`: told how its
/// pool stands; `spawn`: runs the task that acts for the window, on the caller's runtime.
pub fn open<R: Reach>(reach: R, key: &str, name: String, stood: OnStood, spawn: impl FnOnce(Pin<Box<dyn Future<Output = ()> + Send>>)) {
    open_for_host(reach, key, name, stood, |task, rx| spawn(Box::pin(task.run(rx))));
}

fn open_for_host<R: Reach>(reach: R, key: &str, name: String, stood: OnStood, started: impl FnOnce(Task<R>, mpsc::UnboundedReceiver<Tell>)) -> WindowHandle<PoolWindow> {
    let profile = (key.to_owned(), reach.window_instance());
    {
        let mut open = WINDOWS.lock().unwrap_or_else(|e| e.into_inner());
        open.retain(|_, win| win.is_open());
        if let Some(win) = open.get(&profile)
            && olo_kit::raise(Some(win))
        {
            return win.clone();
        }
    }
    // (A pool of this window's own that holds what the host's says, and
    // nothing else: no vault, no gateway, no account of this computer's.)
    let shared = Shared::new(olo_token_pool::store::Saved::default(), None, olo_token_pool::upstream::Upstreams::fake("http://127.0.0.1:9"), || {});
    let (tx, rx) = mpsc::unbounded_channel::<Tell>();
    let told = Told { service: Service { stands: ServiceStands::Checking, ..Service::default() }, ..Told::default() };
    let (host, to_task, shown, first) = (name.clone(), tx.clone(), shared.clone(), told.clone());
    let title = olo_kit::tr!("Token Manager on {}", name).to_string();
    let win = olo_kit::open_window(window_options(title, "pool"), move |cx| {
        let sheet_host = host.clone();
        let act = move |act: Act| {
            // (Its sheet is a window: opened here, on a looper, and told
            // to the task that fills it and makes the sync.)
            if act == Act::Sync {
                let go = to_task.clone();
                let sheet = SyncSheet::open(sheet_host.clone(), Arc::new(move |ids| drop(go.send(Tell::Sync(ids)))));
                let _ = to_task.send(Tell::Sheet(sheet));
            } else {
                let _ = to_task.send(Tell::Act(act));
            }
        };
        PoolWindow::new(shown, Of { host: Some(host), act: std::rc::Rc::new(act) }, first, Tab::Accounts, cx)
    });
    WINDOWS.lock().unwrap_or_else(|e| e.into_inner()).insert(profile, win.clone());
    let task = Task { stood, key: key.to_owned(), name, reach, shared, win: win.clone(), told, sheet: None, running: false, probed: None, signing: None };
    started(task, rx);
    win
}

/// What became of something asked of the host, for the task's loop.
enum Came {
    /// The host's pool asked how it stands.
    Probed(Result<PoolStands, String>, Option<String>),
    /// A line of the watch numbered so (none: it ended). One of a watch
    /// let go since is nothing.
    Watched(u64, Option<String>),
    /// An asking answered: what to say of it.
    Answered(Act, Result<Value, Failed>),
    ChangeCanceled,
    /// The program put there or taken away, or its service started (what
    /// to say if it couldn't be): then asked again.
    Changed(String, Result<(), String>),
    /// The sheet's rows read.
    Rows(Result<Vec<sync::Row>, String>),
    Synced(Result<Vec<Taken>, String>),
    /// What runs there, for the Service tab.
    Running(Result<Value, String>),
    /// The page of the sign-in waited for in the browser (its token),
    /// opened: its address.
    Page(Arc<signin::Cancel>, String),
    /// That sign-in (its token) ended: made, for the row it was begun
    /// for, or why not.
    SignedIn(Arc<signin::Cancel>, Option<String>, Result<Found, Ended>),
    /// A sign-in made given to the host's pool: the row it was made for
    /// instead, if it turned out another account's (its name and email),
    /// who it is, and what the pool made of it.
    Given(Option<(String, String)>, Option<String>, Result<Value, Failed>),
}

/// The task that acts for one window: it asks the host how its pool
/// stands, keeps the watch, carries out what the window asks, and tells
/// the window what came of it. It ends with the window.
struct Task<R: Reach> {
    stood: OnStood,
    key: String,
    name: String,
    reach: R,
    shared: Arc<Shared>,
    win: WindowHandle<PoolWindow>,
    told: Told,
    sheet: Option<WindowHandle<SyncSheet>>,
    /// The Service tab is shown: what runs there is asked for.
    running: bool,
    /// How it stood when last asked: what the Host window's row says,
    /// kept in step with what the watch shows since (its accounts, off).
    probed: Option<PoolStands>,
    /// The sign-in waited for in the browser, if one is: its wait's
    /// token (Cancel Sign-In, another begun, the window closed end it).
    signing: Option<Arc<signin::Cancel>>,
}

/// How often what runs on the host is asked for while the Service tab
/// shows it.
const RUNNING_EVERY: Duration = Duration::from_secs(5);

impl<R: Reach> Task<R> {
    fn tell(&self) {
        self.win.messenger().send(WinMsg::Told(self.told.clone()));
    }

    fn note(&mut self, text: String, error: bool) {
        self.told.note = Some(Note::from((text, error)));
    }

    /// How the service stands, from what the host said of it.
    fn stands(&mut self, probed: &Result<PoolStands, String>, logout: Option<String>) {
        let service = &mut self.told.service;
        service.doing = None;
        service.install = false;
        service.update = false;
        match probed {
            Err(why) => (service.stands, service.detail) = (ServiceStands::Unreachable, Some(why.clone())),
            Ok(p) if !p.installed => {
                service.stands = ServiceStands::NotInstalled;
                service.install = carried();
                service.detail = None;
            }
            Ok(p) if (!p.speaks || !p.running) && p.newer_than(app_release().as_deref()) => {
                service.stands = ServiceStands::Incompatible;
                service.detail = Some(olo_kit::words::tr("Token Manager on this host is newer. Update Olo on this computer.").to_string());
            }
            Ok(p) if (p.link.is_none() && (!p.running || !p.speaks)) || (p.running && !p.speaks && !carried()) => {
                service.stands = ServiceStands::Incompatible;
                service.detail = Some(olo_kit::words::tr("This version of Olo can’t manage Token Manager on this host.").to_string());
            }
            Ok(p) if !p.running => (service.stands, service.detail) = (ServiceStands::Stopped, None),
            Ok(p) if !p.speaks => {
                (service.stands, service.detail) = (
                    ServiceStands::Outdated,
                    Some(olo_kit::tr!("{}’s Token Manager is from an older Olo. Update it to see and manage it here: its accounts stay, and nothing it’s answering is cut.", self.name).to_string()),
                );
            }
            Ok(p) => {
                (service.stands, service.detail) = (ServiceStands::Running, logout);
                service.update = p.link.is_some() && p.behind(carried());
            }
        }
    }

    async fn run(mut self, mut rx: mpsc::UnboundedReceiver<Tell>) {
        let (came_tx, mut came) = mpsc::unbounded_channel::<Came>();
        let mut watching: Option<tokio::task::JoinHandle<()>> = None;
        let probe_after = |reach: &R, tx: &mpsc::UnboundedSender<Came>, wait: Duration| {
            let (reach, tx) = (reach.clone(), tx.clone());
            tokio::spawn(async move {
                tokio::time::sleep(wait).await;
                let result = match run(&reach, &service_probe(), None).await {
                    Ok((ok, said)) => Came::Probed(probe_answer(ok, &said), logout_warning(&said)),
                    Err(why) => Came::Probed(Err(why), None),
                };
                drop(tx.send(result));
            });
        };
        let probe_now = |reach: &R, tx: &mpsc::UnboundedSender<Came>| probe_after(reach, tx, Duration::ZERO);
        probe_now(&self.reach, &came_tx);
        // (A watch that ends as soon as it begins, again and again (a
        // service that keeps failing, a connection that keeps dropping),
        // is begun again ever later: never asked in a loop.)
        let (mut watch_began, mut quick_ends) = (tokio::time::Instant::now(), 0u32);
        let mut watch_no = 0u64;
        let mut tick = tokio::time::interval(RUNNING_EVERY);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                told = rx.recv() => match told {
                    // (The window gone: its watch with it.)
                    None | Some(Tell::Act(Act::Closed)) => break,
                    Some(Tell::Sheet(sheet)) => {
                        self.sheet = Some(sheet);
                        self.read_rows(&came_tx);
                    }
                    Some(Tell::Sync(ids)) => {
                        let (reach, key, tx) = (self.reach.clone(), self.key.clone(), came_tx.clone());
                        let name = self.name.clone();
                        let (sheet, shared) = (self.sheet.clone(), self.shared.clone());
                        tokio::spawn(async move {
                            let window = sheet.as_ref().map(|s| (s, shared.as_ref()));
                            drop(tx.send(Came::Synced(hand_over(Giver::<R>::Desktop, &this_computer(), ids, &reach, &key, &name, window).await)));
                        });
                    }
                    Some(Tell::Act(act)) => self.act(act, &came_tx),
                },
                Some(came) = came.recv() => match came {
                    Came::Probed(probed, logout) => {
                        self.stands(&probed, logout);
                        self.probed = probed.as_ref().ok().cloned();
                        (self.stood)(probed.clone());
                        let runs = self.told.service.stands == ServiceStands::Running;
                        if runs && watching.as_ref().is_none_or(tokio::task::JoinHandle::is_finished) {
                            let (reach, tx) = (self.reach.clone(), came_tx.clone());
                            watch_began = tokio::time::Instant::now();
                            watch_no += 1;
                            watching = Some(tokio::spawn(watch(reach, tx, watch_no)));
                        }
                        if !runs {
                            // (Nothing of it to show: what the window had goes.)
                            self.shared.show(&View::default());
                            self.win.messenger().send(WinMsg::Changed);
                        }
                        self.tell();
                    }
                    Came::Watched(no, _) if no != watch_no => {}
                    Came::Watched(_, Some(line)) => {
                        if let Ok(view) = serde_json::from_str::<View>(&line) {
                            self.shown(&view);
                        }
                    }
                    // (The watch ended: the service stopped, was replaced, or
                    // the connection went. How it stands now is asked again.)
                    Came::Watched(_, None) => {
                        watching = None;
                        quick_ends = if watch_began.elapsed() < Duration::from_secs(10) { quick_ends + 1 } else { 0 };
                        let wait = if quick_ends <= 1 { Duration::from_millis(500) } else { Duration::from_secs(1 << quick_ends.min(6)) };
                        probe_after(&self.reach, &came_tx, wait);
                    }
                    Came::ChangeCanceled => {
                        self.told.importing = None;
                        self.told.note = None;
                        self.tell();
                    }
                    Came::Answered(act, answer) => {
                        // (Handed over to a copy of itself: the one that
                        // answered is no longer the pool to watch. The
                        // new one is asked how it stands, and watched.)
                        if act == Act::Restart && answer.is_ok() {
                            if let Some(old) = watching.take() {
                                old.abort();
                                watch_no += 1;
                            }
                            probe_after(&self.reach, &came_tx, Duration::from_secs(1));
                        }
                        self.answered(act, answer);
                        self.tell();
                    }
                    Came::Changed(what, done) => {
                        if let Err(why) = done {
                            self.note(format!("{what}: {why}"), true);
                        }
                        // (Whatever was watched may be the copy before, still
                        // finishing: the one that answers now is watched.)
                        if let Some(old) = watching.take() {
                            old.abort();
                            watch_no += 1;
                        }
                        probe_now(&self.reach, &came_tx);
                        self.tell();
                    }
                    Came::Rows(rows) => {
                        if let Some(sheet) = &self.sheet {
                            sheet.messenger().send(SheetMsg::Loaded(rows));
                        }
                    }
                    Came::Synced(done) => {
                        if let Some(sheet) = self.sheet.take() {
                            sheet.messenger().send(SheetMsg::Done(done.as_ref().map(|_| ()).map_err(Clone::clone)));
                            // (It didn't go, or not all the way: the sheet
                            // stays, with its accounts as they stand now,
                            // those given and not yet there ticked again.)
                            if done.is_err() {
                                self.sheet = Some(sheet);
                                self.read_rows(&came_tx);
                            }
                        }
                        if let Ok(taken) = done {
                            self.note(sync::done_said(&taken, &self.name), false);
                            if let Some(first) = taken.first() {
                                let n = self.told.joined.as_ref().map_or(1, |(_, n)| n + 1);
                                self.told.joined = Some((first.id.clone(), n));
                            }
                            self.tell();
                        }
                    }
                    Came::Running(answer) => {
                        if let Ok(view) = answer.and_then(|v| serde_json::from_value::<View>(v).map_err(|e| e.to_string()))
                            && let Some(running) = view.running
                        {
                            self.win.messenger().send(WinMsg::FoundRunning(Box::new(running)));
                        }
                    }
                    Came::Page(token, page) => {
                        if self.waited_for(&token)
                            && let Some(w) = self.told.waiting.as_mut()
                        {
                            w.page = Some(page);
                            self.tell();
                        }
                    }
                    // (One cancelled, or replaced by another: nothing.)
                    Came::SignedIn(token, ..) if !self.waited_for(&token) => {}
                    Came::SignedIn(_, target, found) => {
                        (self.signing, self.told.waiting) = (None, None);
                        match found {
                            Ok(found) => self.give(found, target, &came_tx),
                            Err(Ended::Cancelled) => {}
                            Err(Ended::Failed(why)) => self.told.failed(why),
                        }
                        self.tell();
                    }
                    Came::Given(instead_of, email, took) => {
                        self.given(instead_of, email, took);
                        self.tell();
                    }
                },
                _ = tick.tick(), if self.running && self.told.service.stands == ServiceStands::Running => {
                    let (reach, tx) = (self.reach.clone(), came_tx.clone());
                    tokio::spawn(async move { drop(tx.send(Came::Running(ask(&reach, &Ask::View { running: true }).await))) });
                }
            }
        }
        if let Some(watching) = watching {
            watching.abort();
        }
        if let Some(sheet) = self.sheet.take() {
            sheet.messenger().send(SheetMsg::Cancel);
        }
        // (The window gone with a sign-in waited for: its wait ended, its
        // port let go.)
        if let Some(signing) = self.signing.take() {
            signing.cancel();
        }
    }

    /// Whether `token` is the wait of the sign-in waited for now.
    fn waited_for(&self, token: &Arc<signin::Cancel>) -> bool {
        self.signing.as_ref().is_some_and(|now| Arc::ptr_eq(now, token))
    }

    /// A sign-in for the host's pool begun in the browser here (`target`:
    /// for that row of the host's, its email in the page's field; none:
    /// whichever account signs in there), waited for with Cancel Sign-In
    /// and its time in the window's footer. One at a time: another begun
    /// takes its place.
    fn sign_in_separately(&mut self, p: Provider, target: Option<String>, came: &mpsc::UnboundedSender<Came>) {
        if let Err(why) = self.shared.check_sign_in(p) {
            self.told.failed(why);
            self.tell();
            return;
        }
        if let Some(was) = self.signing.take() {
            was.cancel();
        }
        let hint = target.as_deref().and_then(|t| self.shared.snapshot().account(t).and_then(|a| a.email.clone()));
        let cancel = Arc::new(signin::Cancel::default());
        let until = std::time::Instant::now() + browser::WAIT;
        self.signing = Some(cancel.clone());
        self.told.note = None;
        self.told.waiting = Some(Waited { provider: p, target: target.clone(), until, browser: true, page: None });
        self.tell();
        let tx = came.clone();
        // (A thread of its own: it waits on the person, minutes long.)
        let _ = std::thread::Builder::new().name("pool-sign-in".into()).spawn(move || {
            let (page_to, token) = (tx.clone(), cancel.clone());
            let found = browser::sign_in(p, hint.as_deref(), &cancel, until, move |url| drop(page_to.send(Came::Page(token, url.to_owned()))));
            drop(tx.send(Came::SignedIn(cancel, target, found)));
        });
    }

    /// A sign-in made in the browser given to the host's pool, as the
    /// account it is: the row it was made for where it is that row's
    /// account (named, for a pool that has two rows of one email), else
    /// that account's own row there, or a new one. Sent again, a moment
    /// on, where the host's answer never came (it has it or it hasn't:
    /// the same one given twice is one account).
    fn give(&mut self, found: Found, target: Option<String>, came: &mpsc::UnboundedSender<Came>) {
        if let Err(why) = self.shared.check_sign_in(found.provider) {
            self.told.failed(why);
            self.tell();
            return;
        }
        let row = target.as_deref().and_then(|t| self.shared.snapshot().account(t).cloned());
        let instead_of = row
            .as_ref()
            .and_then(|a| Some((a.name.clone(), a.email.clone()?)))
            .filter(|(_, was)| found.email.as_deref().is_some_and(|is| !same_account(found.provider, Some(was), found.provider, Some(is))));
        let email = found.email.clone();
        let synced = Synced {
            name: found.name(),
            provider: found.provider,
            email: found.email,
            plan: found.plan,
            org: found.org,
            login: next_login(0),
            for_id: target.filter(|_| instead_of.is_none()),
            credential: found.credential,
        };
        // (Said while it goes: its pole in the footer.)
        let said = olo_kit::tr!("Giving the sign-in to {}…", self.name).to_string();
        self.told.note = Some(Note { quiet_from: Some(said.len()), ..Note::from((said, false)) });
        let (reach, tx, win, shared) = (self.reach.clone(), came.clone(), self.win.clone(), self.shared.clone());
        tokio::spawn(async move {
            let mut ask = change_account(AccountChange::Take { accounts: vec![synced], from: this_computer() });
            let mut tries = 0;
            let took = loop {
                match ask_in_window(&reach, &mut ask, Some((&win, &shared))).await {
                    Err(Failed::Unsure(_)) if tries < 2 => {
                        tries += 1;
                        tokio::time::sleep(Duration::from_secs(2)).await;
                    }
                    Ok(None) => return drop(tx.send(Came::ChangeCanceled)),
                    Ok(Some(v)) => break Ok(v),
                    Err(e) => break Err(e),
                }
            };
            drop(tx.send(Came::Given(instead_of, email, took)));
        });
    }

    /// What the host's pool made of a sign-in given to it, said.
    fn given(&mut self, instead_of: Option<(String, String)>, email: Option<String>, took: Result<Value, Failed>) {
        let taken = took.and_then(|v| {
            serde_json::from_value::<Vec<Taken>>(v["taken"].clone())
                .ok()
                .and_then(|t| t.into_iter().next())
                .ok_or_else(|| Failed::Unsure(olo_kit::words::tr("Token Manager there answered something else.").to_string()))
        });
        match taken {
            Ok(taken) => {
                let again = taken.took != Took::Added;
                self.told.signed_in(&taken.id, &taken.name, again);
                // (Not the account Sign In Again was chosen for: said
                // whole, once, with what to do.)
                if let (Some((wanted, was)), Some(is)) = (instead_of, email) {
                    let n = self.told.import_failed.as_ref().map_or(1, |(n, _)| n + 1);
                    self.told.import_failed = Some((n, browser::another_said((&wanted, &was), &is, &taken.name, again)));
                }
            }
            Err(Failed::Refused(why)) => {
                let why = olo_kit::words::of_said(&why);
                self.told.failed(olo_kit::tr!("{} couldn’t take the sign-in ({}). Nothing was changed there: sign in again.", self.name, why.trim_end_matches(['.', '。', '।'])).to_string())
            }
            Err(Failed::Unsure(why)) => {
                self.told.failed(
                    olo_kit::tr!("The sign-in was made, but {} didn’t confirm it has it ({}). If its account still reads signed out there, sign in again.", self.name, why.trim_end_matches('.'))
                        .to_string(),
                );
            }
        }
    }

    /// The sheet's rows read: this computer's pool's accounts against
    /// the host's, as both stand now.
    fn read_rows(&self, came: &mpsc::UnboundedSender<Came>) {
        let (reach, key, tx) = (self.reach.clone(), self.key.clone(), came.clone());
        tokio::spawn(async move {
            let rows = async {
                let desk = Giver::<R>::Desktop.ask(Ask::View { running: false }).await.map_err(Failed::for_window)?;
                let desk: View = serde_json::from_value(desk).map_err(|_| olo_kit::words::tr("Token Manager answered something else.").to_string())?;
                let there: View =
                    serde_json::from_value(ask(&reach, &Ask::View { running: false }).await?).map_err(|_| olo_kit::words::tr("Token Manager there answered something else.").to_string())?;
                Ok(sync::rows(&desk, &there, &key))
            }
            .await;
            drop(tx.send(Came::Rows(rows)));
        });
    }

    /// What the host's pool says of itself now, shown.
    fn shown(&mut self, view: &View) {
        self.shared.show(view);
        if let Some(wait) = &self.told.waiting
            && let Err(why) = self.shared.check_sign_in(wait.provider)
            && let Some(cancel) = self.signing.take()
        {
            cancel.cancel();
            self.told.waiting = None;
            self.told.failed(why);
            self.tell();
        }
        // (The Host window's row: "3 accounts", "Off". It said what the
        // last probe had, "0 accounts" after a sync had brought one.)
        if let Some(stands) = self.probed.as_mut().filter(|s| s.accounts != Some(view.accounts.len()) || s.off != view.off) {
            (stands.accounts, stands.off) = (Some(view.accounts.len()), view.off);
            (self.stood)(Ok(stands.clone()));
        }
        let mut clients = [false; 2];
        for (p, on) in &view.clients {
            if PROVIDERS.contains(p) {
                clients[client_index(*p)] = *on;
            }
        }
        let before = self.told.clone();
        let service = &mut self.told.service;
        (service.since, service.port) = ((view.since > 0).then_some(view.since), view.proxy_port);
        self.told.clients = Some(clients);
        self.win.messenger().send(WinMsg::Changed);
        if before != self.told {
            self.tell();
        }
    }

    /// One of the window's askings, begun: answered in `came`.
    fn act(&mut self, act: Act, came: &mpsc::UnboundedSender<Came>) {
        let asked = match &act {
            Act::Add(provider) => change_account(AccountChange::Add { provider: *provider }),
            Act::SignIn(id) => change_account(AccountChange::SignIn { id: id.clone() }),
            Act::Rename(id, name) => Ask::Rename { id: id.clone(), name: name.clone() },
            Act::Remove(id) => change_account(AccountChange::Remove { id: id.clone() }),
            Act::Enable(id, on) => Ask::Enable { id: id.clone(), on: *on },
            Act::Redeem { id, credit } => Ask::Redeem { id: id.clone(), credit: Some(credit.clone()) },
            Act::Refresh(_) => Ask::Refresh,
            Act::NeverCredits(on) => Ask::NeverCredits { on: *on },
            Act::Client(provider, on) => Ask::Client { provider: *provider, on: *on },
            Act::Capture => Ask::Capture,
            Act::RestartCodex => {
                (self.told.restarting_codex, self.told.codex_note) = (true, None);
                self.tell();
                Ask::RestartCodex
            }
            Act::Power(on) => Ask::Power { on: *on },
            Act::Restart => {
                self.told.service.doing = Some(olo_kit::words::tr("Restarting…").to_string());
                self.tell();
                Ask::Restart
            }
            // (Try Again, of a host that wasn't reached: asked again.)
            Act::CheckService => {
                self.told.service = Service { stands: ServiceStands::Checking, ..Service::default() };
                self.tell();
                let _ = came.send(Came::Changed(String::new(), Ok(())));
                return;
            }
            Act::Install | Act::Update | Act::Start | Act::Uninstall => {
                let (what, doing) = match &act {
                    Act::Uninstall => (olo_kit::words::tr("Couldn’t remove"), olo_kit::words::tr("Removing…")),
                    Act::Start => (olo_kit::words::tr("Couldn’t start"), olo_kit::words::tr("Starting…")),
                    Act::Install => (olo_kit::words::tr("Couldn’t install"), olo_kit::words::tr("Installing…")),
                    _ => (olo_kit::words::tr("Couldn’t update"), olo_kit::words::tr("Updating…")),
                };
                self.told.service.doing = Some(doing.to_string());
                self.told.note = None;
                self.tell();
                let (reach, tx, what) = (self.reach.clone(), came.clone(), what.to_string());
                tokio::spawn(async move {
                    let done = if act == Act::Uninstall {
                        remove(&reach).await
                    } else if act == Act::Install {
                        install_missing(&reach).await
                    } else if act == Act::Update {
                        update_existing(&reach, app_release().as_deref()).await
                    } else {
                        start_existing(&reach, app_release().as_deref()).await
                    };
                    drop(tx.send(Came::Changed(what, done)));
                });
                return;
            }
            Act::Running(on) => {
                self.running = *on;
                return;
            }
            // (This computer's record alone: a host's isn't shown.)
            Act::SetRecordAside => return,
            Act::SignInSeparately(provider, target) => return self.sign_in_separately(*provider, target.clone(), came),
            Act::SignedIn(found, target) => {
                self.give((**found).clone(), target.clone(), came);
                self.tell();
                return;
            }
            // (The one waited for in the browser: a host's own sign-in is
            // read there in a moment, with nothing to cancel.)
            Act::CancelSignIn => {
                if let Some(signing) = self.signing.take() {
                    signing.cancel();
                    (self.told.waiting, self.told.note) = (None, None);
                    self.tell();
                }
                return;
            }
            // (The sheet is the window's own to open.)
            Act::Tab(_) | Act::Closed | Act::Sync => return,
        };
        // (What was said before goes as something new is asked.)
        if !matches!(act, Act::Refresh(_) | Act::Enable(..)) {
            self.told.note = None;
            if matches!(act, Act::Add(_) | Act::SignIn(_)) {
                self.told.importing = match &act {
                    Act::Add(p) => Some(*p),
                    _ => self
                        .shared
                        .snapshot()
                        .account(match &act {
                            Act::SignIn(id) => id,
                            _ => "",
                        })
                        .map(|a| a.provider),
                };
            }
            self.tell();
        }
        let (reach, tx, win, shared) = (self.reach.clone(), came.clone(), self.win.clone(), self.shared.clone());
        tokio::spawn(async move {
            let mut ask = asked;
            let message = match ask_in_window(&reach, &mut ask, Some((&win, &shared))).await.transpose() {
                Some(result) => Came::Answered(act, result),
                None => Came::ChangeCanceled,
            };
            drop(tx.send(message));
        });
    }

    /// What the host's pool answered to `act`, said in the window.
    fn answered(&mut self, act: Act, answer: Result<Value, Failed>) {
        let name_of = |id: &str| self.shared.snapshot().account(id).map(|a| a.name.clone()).unwrap_or_default();
        match (act, answer) {
            (Act::Add(_) | Act::SignIn(_), answer) => {
                self.told.importing = None;
                match answer {
                    Ok(v) => self.told.signed_in(v["id"].as_str().unwrap_or_default(), v["name"].as_str().unwrap_or_default(), v["again"] == true),
                    Err(Failed::Refused(why)) => self.told.failed(why),
                    Err(Failed::Unsure(why)) => self.told.failed_shown(crate::ui::failed_short(&why), why),
                }
            }
            (Act::Remove(_), Ok(v)) => self.note(olo_kit::tr!("{} left Token Manager.", v["name"].as_str().unwrap_or_default()).to_string(), false),
            (Act::Redeem { id, .. }, Ok(_)) => self.note(olo_kit::tr!("{}’s quota was reset.", name_of(&id)).to_string(), false),
            (Act::Client(p, on), Ok(_)) => {
                let said = if on { olo_kit::tr!("{} uses Token Manager from its next request.", p.client()) } else { olo_kit::tr!("{} is back to its own sign-in from its next request.", p.client()) };
                self.note(said.to_string(), false);
            }
            (Act::Power(on), Ok(_)) => {
                // (Shown at once: the host's next view says it too, a
                // moment later, and Turn On pressed in between turned it
                // off again.)
                self.shared.set_off(!on);
                let said = if on { olo_kit::words::tr("Token Manager is on.") } else { olo_kit::words::tr("Token Manager is off: clients use their own sign-ins from their next request.") };
                self.note(said.to_string(), false);
            }
            (Act::RestartCodex, answer) => {
                self.told.restarting_codex = false;
                self.told.codex_note = Some(match answer {
                    Ok(v) => (olo_kit::tr!("Restarted Codex service (pid {}).", v["pid"].as_i64().unwrap_or(0)).to_string(), false),
                    Err(why) => (why.for_window(), true),
                });
            }
            // (Handed over to a copy of itself: the watch ends with the
            // one that answered, and it's asked again how it stands.)
            (Act::Restart, Ok(_)) => self.note(olo_kit::words::tr("Token Manager’s service started again; what it had under way finishes first.").to_string(), false),
            (Act::Restart, Err(why)) => {
                self.told.service.doing = None;
                self.note(why.for_window(), true);
            }
            (_, Err(why)) => self.note(why.for_window(), true),
            (_, Ok(_)) => {}
        }
    }
}

/// The host's pool watched (`olo-pool-host watch`): each line it says
/// told, until it ends (the service stopped or replaced, the window
/// closed, the connection gone).
async fn watch<R: Reach>(reach: R, came: mpsc::UnboundedSender<Came>, no: u64) {
    let mut pending: Vec<u8> = Vec::new();
    let lines = came.clone();
    let followed = reach
        .follow(&format!("\"$HOME\"/{DIR}/olo-pool-host watch"), &mut move |chunk: &[u8]| {
            pending.extend_from_slice(chunk);
            while let Some(end) = pending.iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = pending.drain(..=end).collect();
                if lines.send(Came::Watched(no, Some(String::from_utf8_lossy(&line).trim().to_owned()))).is_err() {
                    return false;
                }
            }
            // (A line longer than a view is: not one of the pool's.)
            pending.len() <= host::MOST_SAID
        })
        .await;
    if followed == Followed::Broke {
        // (Asked again in a moment, never at once and for ever where it
        // can't be watched.)
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    drop(came.send(Came::Watched(no, None)));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacing_a_host_opens_its_own_pool_and_keeps_the_previous_rename() {
        use olo_kit::lint;
        use olo_token_pool::model::Account;

        #[derive(Clone)]
        struct Host(u64);
        impl Reach for Host {
            fn window_instance(&self) -> u64 {
                self.0
            }
            async fn command(&self, _: &str, _: Option<&[u8]>) -> Result<(bool, String), String> {
                unreachable!()
            }
            async fn follow(&self, _: &str, _: &mut (dyn FnMut(&[u8]) -> bool + Send)) -> Followed {
                unreachable!()
            }
        }
        let _lint = lint::Lint::new();
        let show = |instance, name: &str| {
            let win = open_for_host(Host(instance), "build", "Studio".into(), Arc::new(|_| {}), |mut task, _| {
                let account = Account::new("same-id".into(), name.to_owned(), Provider::Codex);
                task.told.service.stands = ServiceStands::Running;
                task.shown(&View { version: host::VERSION, hosted: true, loaded: true, accounts: vec![account], ..View::default() });
            });
            lint::until_drawn(&win, "the host pool window", |_, cx| !cx.commit_held() && !cx.resize_pending());
            win
        };
        let rename = |window: &WindowHandle<PoolWindow>| window.messenger().send(WinMsg::Account("same-id".into(), "rename".into()));
        let editing = |window: &WindowHandle<PoolWindow>| lint::drawn(window, |cx| olo_kit::agent::tree(cx).nodes.into_iter().find(|n| n.role == "TextInput" && !n.offscreen).and_then(|n| n.value));
        let first = show(1, "Atlas");
        rename(&first);
        lint::drawn(&first, |cx| cx.headless_key("x->x")).recv_timeout(lint::DRAWN_GUARD).unwrap();
        let draft = editing(&first);

        let second = show(2, "Birch");
        let fresh = editing(&second);
        rename(&second);
        let current = show(2, "Birch");
        let old_edit = editing(&first);
        let new_edit = editing(&current);
        first.close();
        second.close();
        assert_eq!(draft.as_deref(), Some("Atlasx"));
        assert_eq!(fresh, None);
        assert_eq!(old_edit, draft);
        assert_eq!(new_edit.as_deref(), Some("Birch"));
    }

    #[test]
    fn a_running_pool_reports_when_the_last_logout_can_stop_it() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = crate::test_dir::new("pool-logout-");
        let home = root.path();
        let bin = home.join("bin");
        let pool = home.join(DIR);
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&pool).unwrap();
        let tool = |path, body: &str| {
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
        };
        for tool in ["readlink", "timeout"] {
            std::os::unix::fs::symlink(format!("/usr/bin/{tool}"), bin.join(tool)).unwrap();
        }
        tool(pool.join("olo-pool-host"), &format!(r#"case "$1" in --version) echo 'olo-pool-host {}';; ctl) echo '{{"accounts":[]}}';; esac"#, host::VERSION));
        tool(bin.join("id"), r#"echo "sam's team""#);
        tool(bin.join("systemctl"), r#"[ "$ACTIVE" = yes ] && [ "$*" = "--user is-active --quiet olo-pool.service" ]"#);
        tool(
            bin.join("loginctl"),
            r#"[ "$1" = show-user ] || exit 1
echo "Linger=$LINGER"
[ "$RESULT" = stall ] && exec /usr/bin/sleep 15
exit "$RESULT""#,
        );
        let status = |active, linger, result| {
            let out = std::process::Command::new("/usr/bin/timeout")
                .env_clear()
                .env("PATH", &bin)
                .env("HOME", home)
                .env("ACTIVE", active)
                .env("LINGER", linger)
                .env("RESULT", result)
                .args(["-k", "1", "8", "/bin/sh", "-c", &service_probe()])
                .output()
                .unwrap();
            assert!(out.status.success(), "private host probe failed or stalled: {out:?}");
            let said = String::from_utf8(out.stdout).unwrap();
            let p = read_probe(&said);
            assert!(p.running && p.speaks);
            logout_warning(&said)
        };
        let notice = status("yes", "no", "0").expect("a running service hid the risk of signing out");
        assert!(notice.contains(r#"loginctl enable-linger -- 'sam'\''s team'"#), "{notice}");
        assert!(status("yes", "yes", "0").is_none());
        assert!(status("yes", "unknown", "0").is_none());
        assert!(status("yes", "no", "1").is_none(), "an unreadable setting is unknown");
        assert!(status("yes", "no", "stall").is_none(), "a partial answer is unknown");
        assert!(status("no", "no", "0").is_none(), "a standalone pool is independent of the user service");
    }

    fn install_with_status(exit: Option<u8>) -> (Option<i32>, String, String, std::path::PathBuf) {
        use std::os::unix::fs::PermissionsExt as _;
        let root = crate::test_dir::new("install-status-");
        let home = root.path();
        let bin = home.join("bin");
        let pool = home.join(DIR);
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&pool).unwrap();
        let tool = |p: std::path::PathBuf, body: &str| {
            std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700)).unwrap();
        };
        for name in ["ln", "mkdir", "readlink", "id", "awk", "sleep", "grep", "tail"] {
            std::os::unix::fs::symlink(format!("/usr/bin/{name}"), bin.join(name)).unwrap();
        }
        tool(bin.join("systemctl"), r#"echo "$*" >> "$HOME/calls"; exit 0"#);
        tool(bin.join("loginctl"), "exit 0");
        tool(pool.join("old"), "exit 3");
        tool(pool.join("new"), "exit 3");
        std::os::unix::fs::symlink("old", pool.join("olo-pool-host")).unwrap();
        if let Some(code) = exit {
            tool(
                bin.join("timeout"),
                &format!(
                    r#"echo "$*" >> "$HOME/calls"
case "$*" in *new*ctl*) exit {code} ;; *) echo '{{"accounts":[]}}' ;; esac"#
                ),
            );
        } else {
            // Keep the old startup loop bounded in the missing-tool control.
            std::fs::write(home.join("clock"), "100.00 0.00\n").unwrap();
            std::fs::remove_file(bin.join("sleep")).unwrap();
            tool(bin.join("sleep"), r#"echo '200.00 0.00' > "$HOME/clock""#);
        }
        let out =
            std::process::Command::new("/bin/sh").env_clear().env("PATH", &bin).env("HOME", home).args(["-c", &service_script("new").replace("/proc/uptime", "\"$HOME/clock\"")]).output().unwrap();
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr),
            std::fs::read_to_string(home.join("calls")).unwrap_or_default(),
            std::fs::read_link(pool.join("olo-pool-host")).unwrap(),
        )
    }

    #[test]
    fn setup_prunes_only_old_builds_with_ascii_hex_ids() {
        use std::os::unix::fs::PermissionsExt as _;
        let home = crate::test_dir::new("pool-prune-");
        let pool = home.path().join(DIR);
        std::fs::create_dir_all(&pool).unwrap();
        let current = "olo-pool-host-0123456789abcdef";
        let old = "olo-pool-host-bbbbbbbbbbbbbbbb";
        // Some UTF-8 locales sort é inside the shell pattern's a-f range.
        let other = "olo-pool-host-0123456789abcdéf";
        for name in [current, old, other] {
            let mut file = std::fs::File::create(pool.join(name)).unwrap();
            std::io::Write::write_all(&mut file, b"#!/bin/sh\necho '{\"current\":true}'\n").unwrap();
            file.set_permissions(std::fs::Permissions::from_mode(0o700)).unwrap();
            file.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(3600)).unwrap();
        }
        let prune = || {
            std::process::Command::new("/bin/sh")
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("HOME", home.path())
                .env("LC_ALL", "en_US.utf8")
                .args(["-c", &remove_old_builds(current)])
                .output()
                .unwrap()
        };
        let link = pool.join("olo-pool-host");
        std::os::unix::fs::symlink(old, &link).unwrap();
        assert!(prune().status.success());
        assert!(link.is_file(), "a stale cleanup deleted a later installer's active build");
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(current, &link).unwrap();
        let out = prune();
        assert!(out.status.success() && !pool.join(old).exists(), "{out:?}");
        assert!(pool.join(current).exists());
        assert!(pool.join(other).exists(), "a file outside the build naming scheme was deleted");
    }

    #[test]
    fn setup_refuses_an_old_pool_that_binds_after_the_owner_probe() {
        for previous in [None, Some("18241 18242\n")] {
            late_owner(previous, "old");
        }
    }

    #[test]
    fn setup_records_only_confirmed_ports_and_keeps_concurrent_edits() {
        for startup in ["new", "timeout", "edited", "custom"] {
            late_owner(None, startup);
        }
    }

    #[test]
    fn setup_after_a_failed_reload_restores_the_unit_without_starting_it() {
        late_owner(Some("18241 18242\n"), "failed-reload");
    }

    #[test]
    fn setup_after_a_failed_start_keeps_prior_settings_and_allows_a_retry() {
        for startup in ["failed-start", "failed-edited", "failed-fresh"] {
            late_owner(None, startup);
        }
    }

    fn late_owner(previous: Option<&str>, startup: &str) {
        use std::os::unix::fs::PermissionsExt as _;
        let root = crate::test_dir::new("late-pool-");
        let home = root.path();
        let bin = home.join("bin");
        let pool = home.join(DIR);
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&pool).unwrap();
        let tool = |at: std::path::PathBuf, body: &str| {
            std::fs::write(&at, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(at, std::fs::Permissions::from_mode(0o700)).unwrap();
        };
        let link = pool.join("olo-pool-host");
        if !matches!(startup, "custom" | "failed-fresh") {
            std::os::unix::fs::symlink("old", &link).unwrap();
        }
        let ports = pool.join("ports");
        if let Some(pair) = previous {
            std::fs::write(&ports, pair).unwrap();
        }
        let service = home.join(".config/systemd/user").join(UNIT);
        std::fs::create_dir_all(service.parent().unwrap()).unwrap();
        let original = if startup == "custom" {
            "[Service]\nExecStart=%h/.local/share/olo/pool/old serve\nEnvironment=OLO_POOL_PORT=18101\nEnvironment=OLO_POOL_PROXY_PORT=18102\n"
        } else if previous.is_some() {
            "[Service]\nEnvironment=OLO_POOL_PORT=18241\nEnvironment=OLO_POOL_PROXY_PORT=18242\n"
        } else {
            "[Service]\nType=simple\n"
        };
        if startup != "failed-fresh" {
            std::fs::write(&service, original).unwrap();
        }
        // The old process took a default port between the probe and
        // start. Do not inspect this machine's listening sockets.
        tool(bin.join("awk"), &format!(r#"[ "$2" = "p={}" ]"#, olo_token_pool::gateway::PORT));
        // systemd has already launched the old image. Its socket becomes available
        // only after the link changes and start returns on the already active unit.
        tool(
            bin.join("systemctl"),
            r#"echo "$*" >> "$HOME/calls"
if [ ! -f "$HOME/refused" ]; then
  case "$2:$STARTUP" in
    daemon-reload:failed-reload|start:failed-*)
      grep -q 'ExecStart=.*olo-pool-host serve' "$HOME/.config/systemd/user/olo-pool.service" || exit 1
      if [ "$STARTUP" = failed-edited ]; then
        echo edited > "$HOME/.config/systemd/user/olo-pool.service"
        echo '18301 18302' > "$HOME/.local/share/olo/pool/ports"
      fi
      echo failed > "$HOME/refused"
      exit 42 ;;
  esac
fi
if [ "$2" = start ]; then
  [ "$(readlink "$HOME/.local/share/olo/pool/olo-pool-host")" = new ] || exit 1
  if [ "$STARTUP" = new ] || [ "$STARTUP" = failed-fresh ]; then
    [ ! -e "$HOME/.local/share/olo/pool/ports" ] || exit 1
    echo new > "$HOME/owner"
    exit 0
  fi
  if [ "$STARTUP" = edited ]; then
    echo edited > "$HOME/.config/systemd/user/olo-pool.service"
    echo '18301 18302' > "$HOME/.local/share/olo/pool/ports"
  fi
  echo old > "$HOME/owner"
fi"#,
        );
        tool(bin.join("loginctl"), "exit 0");
        tool(bin.join("sleep"), r#"echo '200.00 0.00' > "$HOME/clock""#);
        tool(pool.join("old"), "exit 3");
        tool(
            pool.join("new"),
            r#"read -r request
echo "$request" >> "$HOME/calls"
owner=
if [ -f "$HOME/owner" ]; then read -r owner < "$HOME/owner"; fi
case "$request" in
  *if_running*) if [ -n "$owner" ]; then echo '{"running":true}'; else echo '{"running":false}'; fi ;;
  *if_current*) [ "$STARTUP" != timeout ] && [ "$STARTUP" != custom ] || exit 137
    if [ "$owner" = new ]; then echo '{"current":true}'; else echo '{"current":false}'; fi ;;
  *status*) [ -n "$owner" ] && echo '{"accounts":[]}' ;;
  *upgrade*) [ "$owner" = old ] || exit 1; echo new > "$HOME/owner"; echo '{"upgrading":true}' ;;
  *) exit 1 ;;
esac"#,
        );
        std::fs::write(home.join("clock"), "100.00 0.00\n").unwrap();
        let script = format!("set -e\n(\n{}\n)\necho prune >> \"$HOME/calls\"", service_script("new").replace("/proc/uptime", "\"$HOME/clock\""));
        let install = || {
            std::process::Command::new("/bin/sh").env_clear().env("PATH", format!("{}:/usr/bin:/bin", bin.display())).env("HOME", home).env("STARTUP", startup).args(["-c", &script]).output().unwrap()
        };
        let out = install();
        let calls = std::fs::read_to_string(home.join("calls")).unwrap();
        if startup.starts_with("failed-") {
            assert_eq!(out.status.code(), Some(42), "{out:?}");
            assert_eq!(calls.contains("--user start "), startup != "failed-reload");
            assert!(!calls.contains("prune") && !calls.contains("restart") && !calls.contains("stop"), "{calls}");
            assert!(!std::fs::read_dir(service.parent().unwrap()).unwrap().any(|f| f.unwrap().file_name().as_encoded_bytes().starts_with(b".olo-pool.")));
            if startup == "failed-fresh" {
                assert!(!service.exists() && !ports.exists());
                let retry = install();
                assert!(retry.status.success() && service.exists() && ports.exists(), "{retry:?}");
            } else {
                let edited = startup == "failed-edited";
                assert_eq!(std::fs::read_to_string(&service).unwrap(), if edited { "edited\n" } else { original });
                assert_eq!(std::fs::read_to_string(ports).ok().as_deref(), if edited { Some("18301 18302\n") } else { previous });
                assert_eq!(std::fs::read_link(link).unwrap(), std::path::Path::new("old"));
            }
            return;
        }
        assert!(calls.contains("if_running") && calls.contains("--user start olo-pool.service") && home.join("owner").exists(), "{calls}");
        if startup == "new" {
            assert!(out.status.success() && calls.contains("prune"), "{out:?}");
            let gp = olo_token_pool::intercept::PORT + 1;
            let pp = gp + 1;
            assert_eq!(std::fs::read_to_string(ports).unwrap(), format!("{gp} {pp}\n"));
            assert!(std::fs::read_to_string(service).unwrap().contains(&format!("Environment=OLO_POOL_PORT={gp}\nEnvironment=OLO_POOL_PROXY_PORT={pp}\n")));
            return;
        }
        assert!(!calls.contains("prune") && !calls.contains("restart") && !calls.contains("stop"), "{calls}");
        let timed_out = matches!(startup, "timeout" | "custom");
        assert_eq!(out.status.code(), Some(if timed_out { 5 } else { 7 }), "{out:?}");
        if startup != "custom" {
            assert_eq!(std::fs::read_link(&link).unwrap(), std::path::Path::new("old"));
        }
        if startup == "edited" {
            assert_eq!(std::fs::read_to_string(service).unwrap(), "edited\n");
            assert_eq!(std::fs::read_to_string(ports).unwrap(), "18301 18302\n");
            return;
        }
        assert_eq!(std::fs::read_to_string(&ports).ok().as_deref(), previous, "the refused build changed the port file");
        assert_eq!(std::fs::read_to_string(&service).unwrap(), original, "the refused build changed the service ports");
        if timed_out {
            return;
        }

        // On retry the old listener is visible. Let it hand over without a second start.
        let retry = install();
        assert!(retry.status.success(), "{retry:?}");
        let calls = std::fs::read_to_string(home.join("calls")).unwrap();
        assert_eq!(calls.matches("--user start ").count(), 1, "{calls}");
        assert_eq!(calls.matches("upgrade").count(), 1, "{calls}");
        assert_eq!(calls.matches("prune").count(), 1, "{calls}");
        assert!(!calls.contains("restart") && !calls.contains("stop"), "{calls}");
        assert_eq!(std::fs::read_link(link).unwrap(), std::path::Path::new("new"));
        let service = std::fs::read_to_string(service).unwrap();
        assert_eq!(service.contains("Environment=OLO_POOL_PORT=18241\nEnvironment=OLO_POOL_PROXY_PORT=18242\n"), previous.is_some());
        assert_eq!(service.contains("Environment=OLO_POOL_PORT="), previous.is_some());
    }

    #[test]
    fn setup_an_unknown_status_never_restarts_the_pool() {
        for code in [3, 1, 124, 137, 0] {
            let (status, _, calls, link) = install_with_status(Some(code));
            assert_eq!((status, link.as_path()), (Some(7), std::path::Path::new("old")), "{calls}");
            assert!(!calls.contains("restart") && !calls.contains("daemon-reload"), "{calls}");
            assert!(calls.contains(&format!("-k 1 {} ", RUNS_WITHIN - 1)) && calls.contains("/new ctl"), "{calls}");
        }
    }

    #[test]
    fn setup_missing_timeout_is_reported_before_the_link_changes() {
        let (status, why, calls, link) = install_with_status(None);
        assert!(why.contains("timeout") && !why.contains("it did not start"), "{why}");
        assert_ne!(status, Some(0));
        assert!(calls.is_empty(), "{calls}");
        assert_eq!(link, std::path::Path::new("old"));
    }

    #[tokio::test]
    async fn a_stale_update_cannot_install_or_start_token_manager() {
        #[derive(Clone)]
        struct Host(Result<(bool, &'static str), &'static str>, Arc<std::sync::atomic::AtomicBool>);
        impl Reach for Host {
            async fn command(&self, _: &str, input: Option<&[u8]>) -> Result<(bool, String), String> {
                assert!(input.is_none() && !self.1.swap(true, std::sync::atomic::Ordering::SeqCst), "the update went on after the host changed");
                self.0.map(|(ok, said)| (ok, said.to_owned())).map_err(str::to_owned)
            }
            async fn follow(&self, _: &str, _: &mut (dyn FnMut(&[u8]) -> bool + Send)) -> Followed {
                panic!("a stale offer tried to switch the service")
            }
        }
        // The host can change after the daemon offers an update. A newer
        // release stays installed even when its protocol differs.
        for (ok, answer, unchanged) in [
            (true, "link current\nversion olo-pool-host 3\nrelease v2026.12.10.3\nstatus {\"accounts\":[],\"release\":\"v2026.12.10.3\"}\n", true),
            (true, "link newer\nversion olo-pool-host 4\nrelease v2026.12.10.10\nstatus {\"accounts\":[],\"release\":\"v2026.12.10.10\"}\n", true),
            (true, "link next\nversion olo-pool-host 3\nrelease v2026.12.31\nstatus {\"accounts\":[]}\n", true),
            (true, "link next\nversion olo-pool-host 99\nstatus {\"accounts\":[]}\n", true),
            (true, "link next\nversion olo-pool-host 3\nstatus {\"accounts\":[],\"version\":99}\n", true),
            (true, "link unknown\nversion ?\nstatus {\"accounts\":[]}\n", false),
            (true, "none\n", true),
            (false, "none\n", false),
            (true, "none\nstopped\n", false),
            (true, "none\nlink old\nversion olo-pool-host 3\nstatus {\"accounts\":[],\"release\":\"v2026.12.10.3\"}\n", false),
            (true, "link old\nversion olo-pool-host 3\nstopped\nstatus {\"accounts\":[],\"release\":\"v2026.12.10.3\"}\n", false),
            (true, "link old\nversion olo-pool-host 3\nstopped\n", false),
            (true, "link old\nstatus {}\n", false),
            (true, "link newer\nversion olo-pool-host 3\nrelease v2026.12.31\nstatus {\"accounts\":[],\"release\":\"v2026.12.07\"}\n", false),
        ] {
            let host = Host(Ok((ok, answer)), Default::default());
            let result = update_existing(&host, Some("v2026.12.10.3")).await;
            assert_eq!(result.is_ok(), unchanged, "{answer:?} gave {result:?}");
            assert!(host.1.load(std::sync::atomic::Ordering::SeqCst));
        }
        for answer in [
            "link current\nversion olo-pool-host 3\nstatus {\"accounts\":[]}\n",
            "link next\nversion olo-pool-host 99\nstopped\n",
            "link next\nversion olo-pool-host 3\nrelease v2026.12.11\nstopped\n",
            "link unknown\nversion ?\nstopped\n",
            "none\n",
        ] {
            let host = Host(Ok((true, answer)), Default::default());
            assert!(start_existing(&host, Some("v2026.12.10.3")).await.is_err());
        }
        let appeared = Host(Ok((true, "link other\nversion olo-pool-host 3\nstopped\n")), Default::default());
        let changed = olo_kit::words::tr("Token Manager changed on the host. Check its status before trying again.");
        assert_eq!(install_missing(&appeared).await.unwrap_err(), changed);
        let stayed = Host(Ok((true, "link previous\nversion olo-pool-host 3\nstopped\n")), Default::default());
        assert_eq!(update_existing(&stayed, None).await.unwrap_err(), changed);

        // A change between the probe and Start comes back from the host's shell.
        #[derive(Clone)]
        struct Replaced;
        impl Reach for Replaced {
            async fn command(&self, _: &str, _: Option<&[u8]>) -> Result<(bool, String), String> {
                Ok((true, "link previous\nversion olo-pool-host 3\nstopped\n".into()))
            }
            async fn follow(&self, _: &str, chunk: &mut (dyn FnMut(&[u8]) -> bool + Send)) -> Followed {
                chunk(b"Token Manager changed. Check Providers.\n\nolo-pool-service:7\n");
                Followed::Ended
            }
        }
        assert_eq!(start_existing(&Replaced, None).await.unwrap_err(), changed);
        let lost = Host(Err("connection closed"), Default::default());
        assert_eq!(update_existing(&lost, Some("v2026.12.10.3")).await, Err("connection closed".into()));
    }

    #[tokio::test]
    async fn moving_accounts_leaves_a_newer_pool_on_either_host_alone() {
        #[derive(Clone)]
        struct Host(&'static str);
        impl Reach for Host {
            async fn command(&self, cmd: &str, input: Option<&[u8]>) -> Result<(bool, String), String> {
                if let Some(asking) = input {
                    assert!(matches!(serde_json::from_slice::<Ask>(asking), Ok(Ask::View { running: false })));
                    return Ok((true, serde_json::to_string(&View::default()).unwrap()));
                }
                assert!(cmd.contains("--version") && !cmd.contains("uname -sm"), "a move attempted an install");
                Ok((true, self.0.into()))
            }
            async fn follow(&self, _: &str, _: &mut (dyn FnMut(&[u8]) -> bool + Send)) -> Followed {
                panic!("a move tried to replace the service")
            }
        }
        // The older status format omits version. The linked program still reports it.
        let compatible = Host("link same\nversion olo-pool-host 3\nrelease v2999.12.31\nstatus {\"accounts\":[]}\n");
        assert!(move_accounts(&compatible, "from", &compatible, "to", "to", None).await.unwrap().is_empty());
        for answer in ["link next\nversion olo-pool-host 99\nstatus {\"accounts\":[]}\n", "link next\nversion olo-pool-host 3\nstatus {\"accounts\":[],\"version\":99}\n"] {
            let next = Host(answer);
            assert!(move_accounts(&next, "from", &compatible, "to", "to", None).await.is_err());
            assert!(move_accounts(&compatible, "from", &next, "to", "to", None).await.is_err());
        }
    }

    #[tokio::test]
    async fn start_uses_the_existing_service_or_its_saved_ports() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};
        use std::sync::atomic::{AtomicUsize, Ordering};
        #[derive(Clone)]
        struct Host(std::path::PathBuf, Option<Arc<AtomicUsize>>);
        impl Host {
            fn run(&self, command: &str) -> (bool, String) {
                let out = std::process::Command::new("/usr/bin/timeout")
                    .env_clear()
                    .env("HOME", &self.0)
                    .env("PATH", self.0.join("bin"))
                    .env("XDG_RUNTIME_DIR", &self.0)
                    .args(["-k", "1", "8", "/bin/sh", "-c", command])
                    .output()
                    .unwrap();
                (out.status.success(), String::from_utf8(out.stdout).unwrap())
            }
        }
        impl Reach for Host {
            async fn command(&self, command: &str, input: Option<&[u8]>) -> Result<(bool, String), String> {
                assert!(input.is_none());
                Ok(self.run(command))
            }
            async fn follow(&self, command: &str, chunk: &mut (dyn FnMut(&[u8]) -> bool + Send)) -> Followed {
                if let Some(attempts) = &self.1 {
                    attempts.fetch_add(1, Ordering::Relaxed);
                    return Followed::Broke;
                }
                let (ok, said) = self.run(command);
                assert!(ok, "the service command did not finish");
                chunk(said.as_bytes());
                Followed::Ended
            }
        }
        let root = crate::test_dir::new("pool-start-");
        let home = root.path();
        let pool = home.join(DIR);
        let bin = home.join("bin");
        let unit = home.join(".config/systemd/user").join(UNIT);
        let started = home.join("started");
        for dir in [pool.as_path(), bin.as_path(), unit.parent().unwrap()] {
            std::fs::create_dir_all(dir).unwrap();
        }
        for tool in ["sh", "readlink", "timeout", "sleep"] {
            symlink(format!("/usr/bin/{tool}"), bin.join(tool)).unwrap();
        }
        let tool = |path, body: &str| {
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
        };
        for cmd in ["setsid", "nohup"] {
            tool(bin.join(cmd), r#"exec "$@""#);
        }
        tool(
            pool.join("previous"),
            r#"case "$1" in
  --version) echo 'olo-pool-host 3' ;;
  service) [ "$2" = start ] && echo unit > "$HOME/started" ;;
  serve) echo "$OLO_POOL_PORT $OLO_POOL_PROXY_PORT" > "$HOME/started" ;;
  ctl) [ -s "$HOME/started" ] || exit 3; echo '{"accounts":[]}' ;;
  *) exit 1 ;;
esac"#,
        );
        symlink("previous", pool.join("olo-pool-host")).unwrap();
        std::fs::write(pool.join("ports"), "49387 49388\n").unwrap();
        std::fs::write(&unit, "old unit").unwrap();
        let host = Host(home.to_owned(), None);
        let attempts = Arc::new(AtomicUsize::new(0));
        assert!(start_existing(&Host(home.to_owned(), Some(attempts.clone())), None).await.is_err());
        assert_eq!(attempts.load(Ordering::Relaxed), 1, "the connection must break on the first Start after the probe");
        assert!(!started.exists());
        start_existing(&host, None).await.unwrap();
        assert_eq!(std::fs::read_to_string(&started).unwrap(), "unit\n");
        assert_eq!(std::fs::read_to_string(&unit).unwrap(), "old unit");
        std::fs::remove_file(&started).unwrap();
        std::fs::remove_file(&unit).unwrap();
        start_existing(&host, None).await.unwrap();
        assert_eq!(std::fs::read_to_string(&started).unwrap(), "49387 49388\n");
        assert!(!unit.exists());
        assert_eq!(std::fs::read_link(pool.join("olo-pool-host")).unwrap().to_str(), Some("previous"));
    }

    #[tokio::test]
    async fn setup_waits_past_the_short_command_limit_for_the_service() {
        #[derive(Clone)]
        struct Host(Followed, &'static [u8]);
        impl Reach for Host {
            async fn command(&self, cmd: &str, _: Option<&[u8]>) -> Result<(bool, String), String> {
                if cmd.contains("uname -sm") {
                    Ok((true, format!("Linux x86_64\nolo-pool-host {}\n", host::VERSION)))
                } else if cmd.contains("daemon-reload") {
                    Err("the short command limit expired".into())
                } else if cmd.contains("readlink") {
                    Ok((true, "link old\nversion olo-pool-host 3\nrelease v2026.12.07\nstatus {\"accounts\":[],\"release\":\"v2026.12.07\"}\n".into()))
                } else {
                    Ok((true, String::new()))
                }
            }
            async fn follow(&self, cmd: &str, chunk: &mut (dyn FnMut(&[u8]) -> bool + Send)) -> Followed {
                assert!(cmd.contains("daemon-reload"));
                chunk(b"running\n\nolo-pool-");
                chunk(self.1);
                self.0
            }
        }
        // The older service already has the next executable staged. The
        // update still needs its handover receipt before reporting success.
        let app = Some("v2026.12.10.3");
        let updated = update_existing(&Host(Followed::Ended, b"service:0\n"), app).await;
        if carried() {
            updated.unwrap();
            assert!(update_existing(&Host(Followed::Broke, b"service:0\n"), app).await.is_err());
        } else {
            assert_eq!(updated, Err(olo_kit::words::tr("Olo has no Token Manager for that host.").to_string()));
        }
        install(&Host(Followed::Ended, b"service:0\n")).await.unwrap();
        assert!(install(&Host(Followed::Broke, b"service:0\n")).await.is_err());
        assert!(install(&Host(Followed::Ended, b"service:0")).await.is_err());
        assert!(install(&Host(Followed::Ended, b"service:7\n")).await.is_err());
        assert!(SERVICE_WITHIN > Duration::from_secs(u64::from(RUNS_WITHIN + START_WITHIN) + HANDS_OVER_WITHIN + 10));
    }

    #[tokio::test]
    async fn only_a_complete_refusal_returns_the_sign_in_to_the_giver() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        #[derive(Clone, Default)]
        struct Peer {
            reply: Option<&'static str>,
            old: bool,
            given: Arc<AtomicBool>,
            returned: Arc<AtomicBool>,
        }
        impl Reach for Peer {
            async fn command(&self, _: &str, input: Option<&[u8]>) -> Result<(bool, String), String> {
                let wire: Value = serde_json::from_slice(input.unwrap()).unwrap();
                if self.old && wire["do"] != "give" {
                    return Ok((false, r#"{"error":"not understood: unknown variant `give_for_sync`"}"#.into()));
                }
                if self.reply.is_none() && matches!(wire["do"].as_str(), Some("give" | "give_for_sync")) {
                    self.given.store(true, Ordering::Relaxed);
                    return Ok((true, r#"{"ok":true,"receipt":"transfer-1","accounts":[{"name":"Sam","provider":"claude","credential":{"access":"fake"}}]}"#.into()));
                }
                let request: Ask = serde_json::from_value(wire).unwrap();
                match (request, self.reply) {
                    (Ask::ChangeAccount { change: AccountChange::Take { .. }, confirmation: None }, Some(answer)) => {
                        let line = answer.lines().last().unwrap_or_default();
                        let success = serde_json::from_str::<Value>(line).is_ok_and(|reply| reply["error"].is_null());
                        Ok((success, answer.into()))
                    }
                    (Ask::ReturnSync { receipt }, None) => {
                        assert_eq!(receipt, "transfer-1");
                        self.returned.store(true, Ordering::Relaxed);
                        Ok((true, r#"{"ok":true}"#.into()))
                    }
                    _ => panic!("unexpected request"),
                }
            }
            async fn follow(&self, _: &str, _: &mut (dyn FnMut(&[u8]) -> bool + Send)) -> Followed {
                unreachable!()
            }
        }
        let unsupported = r#"{"error":"not understood: unknown variant `change_account`"}"#;
        for (answer, returned) in [
            (r#"{"not_taken":true,"error":"account missing"}"#, true),
            (unsupported, true),
            (r#"{"error":"not understood: unknown variant `change_account`, expected one of `take`, `view` at line 1 column 23","version":3}"#, true),
            (r#"{"error":"not understood: unknown variant `change_account`","taken":[]}"#, false),
            (r#"{"transfer_uncertain":true}"#, false),
            (r#"{"ok":true,"taken":[{"id":"a","name":"Sam","provider":"claude","took":"added"}],"not_taken":true}"#, false),
            (r#"{"ok":true,"taken":[{"id":"a","name":"Sam","provider":"claude","took":"added"}],"transfer_uncertain":true}"#, false),
            (r#"{"error":"private vault path"}"#, false),
            (r#"{"error":"private vault path","not_taken":true,"transfer_uncertain":true}"#, false),
            (r#"{"error":"private vault path","not_taken":true,"taken":[]}"#, false),
            ("", false),
            (r#"{"error":"private vault path""#, false),
        ] {
            let from = Peer::default();
            let to = Peer { reply: Some(answer), ..Default::default() };
            let why = hand_over(Giver::Host(&from), "sam", vec!["a".into()], &to, "kim", "kim", None).await.unwrap_err();
            assert!(from.given.load(Ordering::Relaxed));
            assert_eq!(from.returned.load(Ordering::Relaxed), returned, "{answer}");
            assert!(!why.contains("private vault path"), "a sync error displayed a host diagnostic");
        }
        let from = Peer::default();
        let accepted = r#"Welcome to the build host.
{"ok":true,"taken":[{"id":"a","name":"Sam","provider":"claude","took":"added"}]}"#;
        let to = Peer { reply: Some(accepted), ..Default::default() };
        let took = hand_over(Giver::Host(&from), "sam", vec!["a".into()], &to, "kim", "kim", None).await.unwrap();
        assert_eq!(took[0].id, "a");
        assert!(!from.returned.load(Ordering::Relaxed));

        // A giver too old to accept a guarded return must keep the sign-in.
        let from = Peer { old: true, ..Default::default() };
        let to = Peer { reply: Some(unsupported), ..Default::default() };
        let why = hand_over(Giver::Host(&from), "sam", vec!["a".into()], &to, "kim", "kim", None).await.unwrap_err();
        assert!(!from.given.load(Ordering::Relaxed), "an older giver lost ownership");
        assert_eq!(why, olo_kit::words::tr("Update Token Manager on the host before changing accounts."));

        // Closing Sync while the host answers must return ownership, too.
        let _lint = olo_kit::lint::Lint::new();
        let sheet = SyncSheet::open("kim".into(), Arc::new(|_| {}));
        let mut saved = olo_token_pool::store::Saved::default();
        saved.accounts.push(olo_token_pool::model::Account::new("host-work".into(), "Work".into(), Provider::Claude));
        let shared = Shared::new(saved, None, olo_token_pool::upstream::Upstreams::fake("http://127.0.0.1:9"), || {});
        let from = Peer::default();
        let to = Peer { reply: Some(r#"{"not_taken":true,"error":"confirm","confirm_reset":{"account":"host-work","token":"one"}}"#), ..Default::default() };
        sheet.close();
        let sync = hand_over(Giver::Host(&from), "sam", vec!["a".into()], &to, "kim", "kim", Some((&sheet, &shared)));
        assert!(tokio::time::timeout(olo_kit::lint::DRAWN_GUARD, sync).await.unwrap().unwrap().is_empty());
        assert!(from.returned.load(Ordering::Relaxed));
    }

    #[tokio::test]
    async fn a_failed_probe_is_not_an_absent_token_manager() {
        #[derive(Clone)]
        struct Host(bool, &'static str);
        impl Reach for Host {
            async fn command(&self, _: &str, _: Option<&[u8]>) -> Result<(bool, String), String> {
                Ok((self.0, self.1.to_owned()))
            }
            async fn follow(&self, _: &str, _: &mut (dyn FnMut(&[u8]) -> bool + Send)) -> Followed {
                unreachable!()
            }
        }
        assert!(probe(&Host(false, "command refused\n")).await.is_err());
        assert!(probe(&Host(true, "Welcome back\n")).await.is_err());
        assert!(probe(&Host(true, "link previous\nversion olo-pool-host 2\n")).await.is_err());
        assert!(probe(&Host(true, "link previous\nversion olo-pool-host 2\nstatus {\n")).await.is_err());
        assert!(!probe(&Host(true, "Welcome back\nnone\n")).await.unwrap().installed);
    }

    /// What a host answers the probe, read: no pool; one from before this
    /// Olo (which must be updated before it can be shown); this Olo's own,
    /// running, with its accounts counted (never an Antigravity one an
    /// older pool still lists); and one whose service doesn't answer.
    /// Read wrongly, the app would offer to manage a pool it can't speak to,
    /// or to install over one that is there.
    #[test]
    fn what_a_host_has_of_the_pool_is_read() {
        assert_eq!(read_probe("none\n"), PoolStands::default());
        let old = read_probe("link olo-pool-host-0123abcd\nversion olo-pool-host 2\nstatus {\"accounts\":[{\"provider\":\"claude\"},{\"provider\":\"agy\"}],\"version\":2,\"release\":\"v2026.12.07\"}\n");
        assert_eq!(
            old,
            PoolStands {
                installed: true,
                running: true,
                current: false,
                speaks: false,
                protocol: Some(2),
                accounts: Some(1),
                off: false,
                release: Some("v2026.12.07".into()),
                disk_release: None,
                link: Some("olo-pool-host-0123abcd".into()),
            }
        );
        let ours = read_probe(&format!(
            "link {}\nversion olo-pool-host {}\nrelease v2026.12.10.2\nstatus {{\"accounts\":[],\"off\":true,\"release\":\"v2026.12.10.3\"}}\n",
            program(),
            host::VERSION
        ));
        assert_eq!(
            ours,
            PoolStands {
                installed: true,
                running: true,
                current: true,
                speaks: true,
                protocol: Some(u64::from(host::VERSION)),
                accounts: Some(0),
                off: true,
                release: Some("v2026.12.10.3".into()),
                disk_release: Some("v2026.12.10.2".into()),
                link: Some(program()),
            }
        );
        let stopped = read_probe(&format!("link {}\nversion olo-pool-host {}\nrelease v2026.12.10.3\nstopped\n", program(), host::VERSION));
        assert_eq!(
            stopped,
            PoolStands {
                installed: true,
                running: false,
                current: true,
                speaks: true,
                protocol: Some(u64::from(host::VERSION)),
                accounts: None,
                off: false,
                release: Some("v2026.12.10.3".into()),
                disk_release: Some("v2026.12.10.3".into()),
                link: Some(program()),
            }
        );
    }

    /// An upgrade handover error (or deferral) while the pool runs must never
    /// stop or restart the running pool: it restores the previous symlink so
    /// the host still reports the running version as behind and leaves active
    /// agent requests untouched.
    #[test]
    fn a_running_pool_is_never_stopped_or_restarted_when_upgrade_handover_fails() {
        use std::os::unix::fs::PermissionsExt as _;

        let folder = crate::test_dir::new("handover-");
        let root = folder.path();
        let home = root.join("home");
        let pool_dir = home.join(DIR);
        let bin_dir = root.join("bin");
        let runtime = root.join("runtime");
        std::fs::create_dir_all(&pool_dir).unwrap();
        std::fs::create_dir_all(&bin_dir).unwrap();
        std::fs::create_dir_all(&runtime).unwrap();
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700)).unwrap();

        let ctl_log = root.join("ctl.log");
        let sys_log = root.join("systemctl.log");
        let mode_file = root.join("upgrade-mode");
        // An empty file means no listener. A number is the probe's exit code.
        let silent = root.join("silent");

        // Stand-in systemctl and loginctl that never touch the real host's services.
        let fake_systemctl = bin_dir.join("systemctl");
        std::fs::write(&fake_systemctl, format!("#!/bin/sh\necho \"$*\" >> {}\nexit 0\n", shell_word(&sys_log.to_string_lossy()))).unwrap();
        std::fs::set_permissions(&fake_systemctl, std::fs::Permissions::from_mode(0o755)).unwrap();
        let fake_loginctl = bin_dir.join("loginctl");
        std::fs::write(&fake_loginctl, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&fake_loginctl, std::fs::Permissions::from_mode(0o755)).unwrap();

        let fake_timeout = bin_dir.join("timeout");
        std::fs::write(&fake_timeout, format!("#!/bin/sh\nshift 3\n[ ! -s {0} ] || exit $(cat {0})\nexec \"$@\"\n", shell_word(&silent.to_string_lossy()))).unwrap();
        std::fs::set_permissions(&fake_timeout, std::fs::Permissions::from_mode(0o755)).unwrap();

        // Stand-in olo-pool-host binary logging every `ctl` line and returning
        // the upgrade reply chosen by `mode_file`.
        let make_pool_bin = |name: &str| {
            let p = pool_dir.join(name);
            std::fs::write(
                &p,
                format!(
                    "#!/bin/sh\nif [ \"$1\" = ctl ]; then\n  read -r line\n  echo \"{name}:$line\" >> {}\n  case \"$line\" in\n    *'\"if_running\"'*) if [ -e {} ]; then echo '{{\"running\":false}}'; else echo '{{\"running\":true}}'; fi ;;\n    *'\"if_current\"'*) echo '{{\"current\":true}}'; exit 0 ;;\n    *'\"status\"'*) echo '{{\"ok\":true,\"accounts\":[]}}'; exit 0 ;;\n    *'\"upgrade\"'*)\n      mode=$(cat {} 2>/dev/null || echo error)\n      case \"$mode\" in\n        upgrading) echo '{{\"ok\":true,\"upgrading\": true,\"pid\":42}}'; exit 0 ;;\n        deferred) echo '{{\"error\":\"claim in progress\",\"deferred\":true}}'; exit 0 ;;\n        *) echo '{{\"error\":\"the new version could not start\"}}'; exit 0 ;;\n      esac\n      ;;\n    *'\"stop\"'*) echo '{{\"stopping\":true}}'; exit 0 ;;\n  esac\nfi\nexit 0\n",
                    shell_word(&ctl_log.to_string_lossy()),
                    shell_word(&silent.to_string_lossy()),
                    shell_word(&mode_file.to_string_lossy())
                ),
            )
            .unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        make_pool_bin("olo-pool-host-old");
        make_pool_bin("olo-pool-host-new");

        let link = pool_dir.join("olo-pool-host");
        let run = |mode: &str, placement: Placement<'_>| {
            let _ = std::fs::remove_file(&link);
            std::os::unix::fs::symlink("olo-pool-host-old", &link).unwrap();
            std::fs::write(&ctl_log, "").unwrap();
            std::fs::write(&sys_log, "").unwrap();
            std::fs::write(&mode_file, mode).unwrap();
            let path = format!("{}:{}", bin_dir.display(), std::env::var("PATH").unwrap_or_default());
            std::process::Command::new("sh")
                .args(["-c", &service_for("olo-pool-host-new", placement)])
                .env("CLAUDE_CONFIG_DIR", home.join("claude"))
                .env("CODEX_HOME", home.join("codex"))
                .env("HOME", &home)
                .env("XDG_RUNTIME_DIR", &runtime)
                .env("XDG_CONFIG_HOME", home.join(".config"))
                .env("PATH", path)
                .output()
                .unwrap()
        };

        // During the owner check a different installer can have
        // replaced the link, or the host can have removed the pool.
        let regular_timeout = std::fs::read_to_string(&fake_timeout).unwrap();
        make_pool_bin("olo-pool-host-newer");
        for (change, after) in [("ln -sfn olo-pool-host-newer", Some("olo-pool-host-newer")), ("rm -f", None)] {
            let during_probe = format!(r#"{change} "$HOME/{DIR}/olo-pool-host""#);
            std::fs::write(&fake_timeout, regular_timeout.replacen("shift 3", &format!("{during_probe}\nshift 3"), 1)).unwrap();
            let answer = run("upgrading", Placement::Running("olo-pool-host-old"));
            assert!(!answer.status.success());
            assert_eq!(std::fs::read_link(&link).ok().as_deref(), after.map(std::path::Path::new));
            assert!(!std::fs::read_to_string(&ctl_log).unwrap().contains("upgrade"));
            assert!(std::fs::read_to_string(&sys_log).unwrap().is_empty());
        }
        std::fs::write(&fake_timeout, regular_timeout).unwrap();
        std::fs::write(&silent, "").unwrap();
        // A second installer populated the folder after an Install offer.
        assert_eq!(run("upgrading", Placement::Missing).status.code(), Some(7));
        assert_eq!(std::fs::read_link(&link).unwrap(), std::path::Path::new("olo-pool-host-old"));
        assert!(std::fs::read_to_string(&sys_log).unwrap().is_empty());
        let stopped = run("upgrading", Placement::Running("olo-pool-host-old"));
        assert!(!stopped.status.success());
        assert_eq!(std::fs::read_link(&link).unwrap(), std::path::Path::new("olo-pool-host-old"));
        assert!(std::fs::read_to_string(&sys_log).unwrap().is_empty());
        std::fs::remove_file(&silent).unwrap();
        let deferred = run("deferred", Placement::Running("olo-pool-host-old"));
        assert_eq!(deferred.status.code(), Some(DEFERRED as i32));
        assert_eq!(std::fs::read_link(&link).unwrap(), std::path::Path::new("olo-pool-host-old"));
        assert!(run("upgrading", Placement::Running("olo-pool-host-old")).status.success());
        assert_eq!(std::fs::read_link(&link).unwrap(), std::path::Path::new("olo-pool-host-new"));
        assert!(std::fs::read_to_string(&sys_log).unwrap().is_empty(), "an in-place update changed the unit");

        let run_case = |mode: &str| run(mode, Placement::Setup);

        // 1. Handover error while running: exits 7, restores old symlink, never stops or restarts.
        let err_out = run_case("error");
        assert_eq!(err_out.status.code(), Some(7), "stdout={} stderr={}", String::from_utf8_lossy(&err_out.stdout), String::from_utf8_lossy(&err_out.stderr));
        assert_eq!(std::fs::read_link(&link).unwrap().to_string_lossy(), "olo-pool-host-old", "failed handover must restore the previous symlink");
        let ctl_seen = std::fs::read_to_string(&ctl_log).unwrap();
        assert!(!ctl_seen.contains("\"stop\""), "must never send stop to a running pool on upgrade error: {ctl_seen}");
        let sys_seen = std::fs::read_to_string(&sys_log).unwrap();
        assert!(!sys_seen.contains("restart"), "must never restart systemd unit on upgrade error: {sys_seen}");

        // 2. Handover deferred while running: exits 6, restores old symlink, never stops or restarts.
        let def_out = run_case("deferred");
        assert_eq!(def_out.status.code(), Some(6), "stdout={} stderr={}", String::from_utf8_lossy(&def_out.stdout), String::from_utf8_lossy(&def_out.stderr));
        assert_eq!(std::fs::read_link(&link).unwrap().to_string_lossy(), "olo-pool-host-old", "deferred handover must restore the previous symlink");
        let ctl_seen = std::fs::read_to_string(&ctl_log).unwrap();
        assert!(!ctl_seen.contains("\"stop\""), "must never send stop on deferred handover: {ctl_seen}");
        let sys_seen = std::fs::read_to_string(&sys_log).unwrap();
        assert!(!sys_seen.contains("restart"), "must never restart systemd unit on deferred handover: {sys_seen}");

        // 3. Successful handover while running: exits 0, keeps new symlink, never stops or restarts.
        let ok_out = run_case("upgrading");
        assert!(ok_out.status.success(), "stdout={} stderr={}", String::from_utf8_lossy(&ok_out.stdout), String::from_utf8_lossy(&ok_out.stderr));
        assert_eq!(std::fs::read_link(&link).unwrap().to_string_lossy(), "olo-pool-host-new");
        let ctl_seen = std::fs::read_to_string(&ctl_log).unwrap();
        assert!(!ctl_seen.contains("\"stop\""), "handover must not stop pool: {ctl_seen}");
        let sys_seen = std::fs::read_to_string(&sys_log).unwrap();
        assert!(!sys_seen.contains("restart"), "handover must not restart systemd unit: {sys_seen}");

        // 4. One that doesn't say whether it runs: nothing is changed, whatever ended the asking.
        for ended in ["124", "125", "126", "127", "137"] {
            std::fs::write(&silent, ended).unwrap();
            let out = run_case("upgrading");
            let said = String::from_utf8_lossy(&out.stdout).trim().to_owned();
            let restarted = std::fs::read_to_string(&sys_log).unwrap().contains("restart");
            let runs = std::fs::read_link(&link).unwrap().to_string_lossy().into_owned();
            assert_eq!(
                (out.status.code(), said.as_str(), restarted, runs.as_str()),
                (Some(7), "The running Token Manager could not hand over (left running): no answer", false, "olo-pool-host-old"),
                "the asking ended with {ended}"
            );
        }

        // 5. None runs, and the program installed can't be run: the new one is started.
        std::fs::write(&silent, "").unwrap();
        std::fs::write(pool_dir.join("olo-pool-host-old"), b"\x7fELF\0").unwrap();
        let out = run_case("upgrading");
        assert!(out.status.success(), "stdout={} stderr={}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert_eq!(std::fs::read_link(&link).unwrap(), std::path::Path::new("olo-pool-host-new"));
        assert!(std::fs::read_to_string(&sys_log).unwrap().contains("--user start olo-pool.service"));
        make_pool_bin("olo-pool-host-old");

        // An older host can answer upgrade but cannot keep a pending change.
        let config = home.join(".config/olo");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(config.join("pool-clients.json"), r#"{"accounts_required":true}"#).unwrap();
        assert!(!run_case("upgrading").status.success(), "installed a host without Account Pool support");
        assert_eq!(std::fs::read_link(&link).unwrap(), std::path::Path::new("olo-pool-host-old"));
        assert!(!std::fs::read_to_string(&ctl_log).unwrap().contains("upgrade"));
        assert!(std::fs::read_to_string(&sys_log).unwrap().is_empty());

        let new = pool_dir.join("olo-pool-host-new");
        let body = std::fs::read_to_string(&new).unwrap();
        std::fs::write(&new, body.replacen("#!/bin/sh", "#!/bin/sh\nif [ \"$1\" = --account-pool-revision ]; then echo 'olo-pool-host Account Pool 1'; exit 0; fi", 1)).unwrap();
        assert!(run_case("upgrading").status.success());
        assert_eq!(std::fs::read_link(&link).unwrap(), std::path::Path::new("olo-pool-host-new"));
    }

    /// On a busy host Token Manager took more than ten seconds to answer once started, and
    /// Set Up failed with "it did not start" while it was starting. One that listens and never
    /// answers was asked 240 times for up to 120 s each, eight hours in all.
    #[test]
    fn a_pool_is_waited_for_a_minute_and_no_longer_whether_it_answers() {
        use std::os::unix::fs::PermissionsExt as _;
        let folder = crate::test_dir::new("slow-start-");
        let root = folder.path();
        let (home, bin) = (root.join("home"), root.join("bin"));
        let program = |at: std::path::PathBuf, body: String| {
            std::fs::create_dir_all(at.parent().unwrap()).unwrap();
            std::fs::write(&at, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&at, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        for quiet in ["systemctl", "loginctl"] {
            program(bin.join(quiet), "exit 0".into());
        }
        // (The host's clock is the test's. A sleep moves it by 5 s, as on a host that busy, and an
        // asking nobody answers by what it was given, or by the 120 s `ctl` gives up after.)
        let (clock, stuck) = (root.join("uptime"), root.join("stuck"));
        let on = |by: &str| format!("IFS=. read -r t _ < '{0}'; echo \"$((t + {by})).00 0.00\" > '{0}'", clock.display());
        program(bin.join("sleep"), on("5"));
        program(
            bin.join("timeout"),
            format!(
                "k=$2; shift 2; n=$1; shift\nread -r request\ncase \"$request\" in *if_running*) echo '{{\"running\":false}}'; exit 0 ;; esac\nif [ -e '{}' ]; then {}; exit 137; fi\nexec \"$@\"",
                stuck.display(),
                on("n + k")
            ),
        );
        let ran = |answers_at: u32| {
            let _ = std::fs::remove_dir_all(&home);
            std::fs::write(&clock, "1000.00 0.00\n").unwrap();
            program(
                home.join(DIR).join("olo-pool-host-new"),
                format!(
                    "[ \"$1\" = ctl ] || exit 1\nif [ -e '{}' ]; then {}; exit 1; fi\nIFS=. read -r t _ < '{}'; [ $t -ge {} ] && echo '{{\"current\":true}}'",
                    stuck.display(),
                    on("120"),
                    clock.display(),
                    1000 + answers_at
                ),
            );
            let out = std::process::Command::new("sh")
                .args(["-c", &service_for("olo-pool-host-new", Placement::Missing).replace("/proc/uptime", &format!("'{}'", clock.display()))])
                .env_clear()
                .env("HOME", &home)
                .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
                .output()
                .unwrap();
            let now = std::fs::read_to_string(&clock).unwrap();
            let took = now.split('.').next().unwrap().parse::<u32>().unwrap() - 1000;
            (out.status.code(), String::from_utf8_lossy(&out.stdout).trim().to_owned(), took)
        };
        assert_eq!(ran(60), (Some(0), "running".into(), 60));
        let gave_up = |after: u32| (Some(5), "it did not start".to_owned(), after);
        assert_eq!(ran(u32::MAX - 1000), gave_up(START_WITHIN), "one that never listens");
        std::fs::write(&stuck, "").unwrap();
        assert_eq!(ran(0), gave_up(START_WITHIN), "a hung request used the kill grace and left no time for another sleep");
    }

    #[test]
    fn pool_stands_never_marks_newer_release_behind_and_keeps_dev_rule() {
        let stands = |release: Option<&str>, current: bool, speaks: bool| PoolStands {
            installed: true,
            current,
            speaks,
            release: release.map(str::to_owned),
            ..Default::default()
        };

        // Host older than app -> behind.
        assert!(stands(Some("v2026.12.07"), false, true).behind_for(true, Some("v2026.12.10.3")));
        // Host same release as app and speaks -> not behind even when build ID differs.
        assert!(!stands(Some("v2026.12.10.3"), false, true).behind_for(true, Some("v2026.12.10.3")));
        // Host newer than app -> never behind (never offer downgrade).
        assert!(!stands(Some("v2026.12.11"), false, true).behind_for(true, Some("v2026.12.10.3")));
        assert!(!stands(Some("v2026.12.11"), false, false).behind_for(true, Some("v2026.12.10.3")));
        // Dev builds (either side has no release name) -> keep build-ID + speaks rule.
        assert!(stands(None, false, true).behind_for(true, Some("v2026.12.10.3")));
        assert!(stands(Some("v2026.12.11"), false, true).behind_for(true, None));
        assert!(!stands(None, true, true).behind_for(true, None));
        // Not carried -> never behind.
        assert!(!stands(Some("v2026.12.07"), false, true).behind_for(false, Some("v2026.12.10.3")));
    }
}

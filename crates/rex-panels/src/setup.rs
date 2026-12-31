//! A host being set up to run Rex, from the Add Host window: where it
//! stands ([`Setup`], [`Stage`]), and what an address typed there is
//! ([`Address`]). Olo Rex Client keeps these and does the work
//! (`apps/rex/src/setup.rs`); they are said over its manage socket (the
//! `setup` page) and drawn by [`crate::setup_panel`] in Preferences.

use olo_rex_client::{
    AgentKey, ServerMode, SshTarget,
    provision::{RootBy, Step},
};
use serde::{Deserialize, Deserializer, Serialize};

/// An alert's icon, by its name in the kit. (Under a name of its own: a
/// field written `&'static str` is taken by serde's derive as borrowed
/// from what is read, which nothing read from a socket can give.)
pub type Icon = &'static str;

/// An alert's icon read back: one of those a stage names.
fn icon_named<'de, D: Deserializer<'de>>(from: D) -> Result<Icon, D::Error> {
    let name = String::deserialize(from)?;
    Ok(["stop", "warning", "info", "key"].into_iter().find(|known| *known == name).unwrap_or("stop"))
}

/// Where a host's setting up stands.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    /// Asking the host how it stands.
    Looking,
    /// What it needs, for the person to agree to.
    Confirm { steps: Vec<Step>, ends_sessions: bool },
    /// Signing in as root, before anything is changed.
    Root { steps: Vec<Step> },
    /// Root there took none of the keys offered: which to offer.
    RootKey {
        steps: Vec<Step>,
        keys: Vec<AgentKey>,
        chosen: usize,
        /// Only offer Open Passwords when Rex identified its SSH agent.
        #[serde(default)]
        olo_agent: bool,
    },
    /// Step `at` of them is running; `said`, the last line it wrote.
    Working { steps: Vec<Step>, at: usize, said: String, stopping: bool },
    /// It didn't go: `what`, in a few words (the window's heading);
    /// `why`, what Rex has to say of it (how things stand there, what to
    /// do); `said`, what the host said, in its own words (or nothing).
    /// `icon`: the alert's (something stopped; or only: look at this).
    Failed {
        what: String,
        why: String,
        said: String,
        #[serde(deserialize_with = "icon_named")]
        icon: Icon,
    },
    /// The host was looked at, and it can't be set up from here (another
    /// system than Ubuntu and Fedora, no systemd): `what`, in a few words;
    /// `why`, what it is and what to do. Only Back: trying again changes
    /// nothing (both looks, 2026-11-25: Try Again was its default button).
    Cant { what: String, why: String },
    /// The host is as it should be, and added.
    Done,
}

/// A host being set up.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Setup {
    /// The name it will go by.
    pub name: String,
    pub target: SshTarget,
    pub mode: ServerMode,
    pub stage: Stage,
    /// The key root is offered (its fingerprint); none: the agent's, in turn.
    pub root_key: Option<String>,
    /// How root's steps reach root: with sudo where the account may use
    /// it without a password (asked as the host is looked at), else a
    /// root login.
    pub root_by: RootBy,
}

impl Setup {
    /// Only an empty key list from Olo's own agent offers Open Passwords.
    pub fn passwords_target(&self) -> Option<&SshTarget> {
        matches!(&self.stage, Stage::RootKey { keys, olo_agent: true, .. } if keys.is_empty()).then_some(&self.target)
    }

    /// The host, as the person typed it (no account, no port).
    pub fn host(&self) -> &str {
        &self.target.host
    }

    /// `root@HOST`, as it is said to the person.
    pub fn root(&self) -> String {
        format!("root@{}", self.target.host)
    }

    /// The account that connects, as it is said to the person.
    pub fn account(&self) -> &str {
        self.target.user.as_deref().unwrap_or_default()
    }
}

/// The name a host goes by when it is given none: the host in its
/// address, by its first part ("ssh://you@build.example:2222" is
/// "build"), not the address whole; a numeric address is itself.
pub fn host_name_from(address: &str) -> String {
    let rest = address.trim();
    let rest = rest.split_once("://").map_or(rest, |(_, r)| r);
    let rest = rest.rsplit_once('@').map_or(rest, |(_, r)| r);
    let rest = rest.split(['/', '?']).next().unwrap_or(rest);
    // (A port after the host; an IPv6 address in brackets keeps its colons.)
    let host = match rest.strip_prefix('[').and_then(|r| r.split_once(']')) {
        Some((v6, _)) => v6,
        None => rest.rsplit_once(':').filter(|(_, port)| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit())).map_or(rest, |(host, _)| host),
    };
    if host.is_empty() {
        return address.trim().to_owned();
    }
    // (A name's first part is the name people say, "build" of
    // "build.example"; a number is itself, whole.)
    let numeric = host.contains(':') || host.bytes().all(|b| b.is_ascii_digit() || b == b'.');
    if numeric { host.to_owned() } else { host.split('.').next().unwrap_or(host).to_owned() }
}

/// What an address typed into Add Host is.
#[derive(Clone, Debug, PartialEq)]
pub enum Address {
    Empty,
    /// A host reached over SSH as an account of the person's own.
    Ssh(SshTarget),
    /// An SSH address that won't do, and why (said under the field).
    Unfit(&'static str),
    /// Any other address (a tailnet name, a URL): added as it is.
    Other,
}

/// What `typed` is. An SSH address names the account to connect as, and
/// not root: root is asked for only to set a server up, and a
/// connection kept as root would run every terminal there as root.
pub fn address(typed: &str) -> Address {
    let typed = typed.trim();
    if typed.is_empty() {
        return Address::Empty;
    }
    if !typed.starts_with("ssh://") {
        return Address::Other;
    }
    match SshTarget::parse(typed) {
        Err(_) => Address::Unfit(/* words */ "That isn’t an SSH address: ssh://you@host"),
        Ok(target) => match target.user.as_deref() {
            None => Address::Unfit(/* words */ "Name the account to connect as: ssh://you@host"),
            Some("root") => Address::Unfit(/* words */ "Connect as your own account, not as root."),
            Some(_) => Address::Ssh(target),
        },
    }
}

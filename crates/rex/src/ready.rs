//! A host's account made ready in one go. Ben, 2026-11-22: "have a way
//! in the rex app where i can have rex auto-setup my user on a remote
//! server like install claude code, agy, codex, copy my local
//! settings, configure the remote ones to go through token pool, and
//! so on. do it in a way where we can extend this over time too, e.g.
//! choosing what repos to clone and how to set them up and so on to
//! get everything up and running for a user as quickly and easily as
//! possible on a new remote server".
//!
//! Each [`Step`] is one thing the account is given. The host is asked
//! how each stands ([`LOOK`], [`Account::read`]), the Host window shows
//! it, and the steps that aren't done are run one after another
//! ([`Step::run`]), each shown as it runs and each safe to run again.
//! Everything is the account's own: nothing is done as root, nothing
//! outside its home.
//!
//! Written so a step is a small thing to add: a variant, its words, a
//! line of [`LOOK`], a script. The agents are put there by their
//! makers' own installers, fetched on the host (Claude Code's from
//! claude.ai, Codex's from chatgpt.com, the Antigravity CLI's from
//! antigravity.google: each puts its program in `~/.local/bin`); the
//! host's own Token Manager, where there is one, points Claude Code and
//! Codex at itself (`olo-pool-host`).

use crate::provision::shell_word;

/// One thing an account is given.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Step {
    /// `~/.local/bin` on the path of the account's shells: where the
    /// agents' installers put them, and where Rex is.
    Path,
    /// Claude Code.
    Claude,
    /// Codex.
    Codex,
    /// The Antigravity CLI (`agy`).
    Antigravity,
    /// Git told who the person is (their name and address, as this
    /// computer's git has them).
    Git,
}

/// Where each agent's installer is fetched from: its maker's own.
/// (`OLO_REX_READY_FROM`, a folder's address: the same file names under
/// it, for Olo's tests, which install stand-ins.)
const CLAUDE: &str = "https://claude.ai/install.sh";
const CODEX: &str = "https://chatgpt.com/codex/install.sh";
const ANTIGRAVITY: &str = "https://antigravity.google/cli/install.sh";

impl Step {
    /// In the order they are run: the path first, so that what the
    /// installers check for is so.
    pub const ALL: [Step; 5] = [Step::Path, Step::Claude, Step::Codex, Step::Antigravity, Step::Git];

    pub fn id(self) -> &'static str {
        match self {
            Step::Path => "path",
            Step::Claude => "claude",
            Step::Codex => "codex",
            Step::Antigravity => "agy",
            Step::Git => "git",
        }
    }

    pub fn of(id: &str) -> Option<Step> {
        Step::ALL.into_iter().find(|s| s.id() == id)
    }

    /// What it is called in the window.
    pub fn title(self) -> &'static str {
        match self {
            Step::Path => "Program folder",
            Step::Claude => "Claude Code",
            Step::Codex => "Codex",
            Step::Antigravity => "Antigravity",
            Step::Git => "Git identity",
        }
    }

    /// What doing it does, in a line.
    pub fn why(self) -> &'static str {
        match self {
            Step::Path => "~/.local/bin: where the agents and Rex are put, so your shells there find them.",
            Step::Claude => "Anthropic’s coding agent.",
            Step::Codex => "OpenAI’s coding agent.",
            Step::Antigravity => "Google’s coding agent (agy).",
            Step::Git => "Your name and address on commits made there, as on this computer.",
        }
    }

    /// The script that does it, for `sh` as the account. `who`: the
    /// person's name and address for git, where this computer knows
    /// them ([`Step::Git`] can't be done without). `from`: a folder's
    /// address to fetch the installers from instead of their makers'
    /// (tests).
    pub fn run(self, who: Option<&(String, String)>, from: Option<&str>) -> Option<String> {
        let fetched = |name: &str, real: &str, shell: &str| {
            let url = match from {
                Some(folder) => format!("{}/{name}", folder.trim_end_matches('/')),
                None => real.to_owned(),
            };
            // (Fetched whole, then run: a download that broke off isn't
            // half a script run. With nothing to read from, so an
            // installer that would ask takes its own answers.)
            format!(
                r#"set -eu
command -v curl > /dev/null 2>&1 || {{ echo "curl isn't installed on this host: the installer is fetched with it." >&2; exit 1; }}
export PATH="$HOME/.local/bin:$PATH"
f=$(mktemp)
trap 'rm -f "$f"' EXIT
curl -fsSL --retry 2 -o "$f" {url}
{shell} "$f" < /dev/null
"#,
                url = shell_word(&url),
            )
        };
        Some(match self {
            Step::Path => PATH.to_owned(),
            Step::Claude => fetched("claude.sh", CLAUDE, "bash"),
            Step::Codex => fetched("codex.sh", CODEX, "sh"),
            Step::Antigravity => fetched("agy.sh", ANTIGRAVITY, "bash"),
            Step::Git => {
                let (name, email) = who?;
                format!("set -eu\n{GIT_FIRST}git config --global user.name {}\ngit config --global user.email {}\n", shell_word(name), shell_word(email))
            }
        })
    }
}

/// git, installed with sudo by the system's own package manager where the
/// host has none (Ben, 2026-11-25: "if there is stuff that we need to
/// install on the fedora host that's fine too the rex host setup should
/// handle it for fedora": a Fedora cloud image has no git), else said.
/// The one thing here done as root, and only where git is missing.
pub(crate) const GIT_FIRST: &str = r#"if ! command -v git > /dev/null 2>&1; then
  sudo -n true 2> /dev/null || { echo "git isn't installed on this host, and installing it needs sudo without a password." >&2; exit 1; }
  . /etc/os-release 2> /dev/null || true
  case "${ID:-}" in
    fedora) sudo -n dnf -y install git-core ;;
    ubuntu|debian) sudo -n env DEBIAN_FRONTEND=noninteractive apt-get -y -q update && sudo -n env DEBIAN_FRONTEND=noninteractive apt-get -y -q install git ;;
    *) echo "git isn't installed on this host, and Rex installs it only on Ubuntu and Fedora." >&2; exit 1 ;;
  esac
fi
"#;

/// Puts `~/.local/bin` on the path of the account's shells: a line in
/// the files its shells read as they start, those that are there (and
/// `~/.profile`, made if no file for a sign-in's shell is), marked as
/// Olo's and put once. A shell that has it already is left alone
/// ([`LOOK`] asks a sign-in's shell).
const PATH: &str = r##"set -eu
mkdir -p "$HOME/.local/bin"
line='case ":$PATH:" in *":$HOME/.local/bin:"*) ;; *) PATH="$HOME/.local/bin:$PATH"; export PATH ;; esac  # Olo: programs in ~/.local/bin'
put() {
  grep -q 'Olo: programs in ~/.local/bin' "$1" 2> /dev/null && return 0
  printf '\n%s\n' "$line" >> "$1"
}
any=
for f in "$HOME/.bash_profile" "$HOME/.bash_login" "$HOME/.profile" "$HOME/.zprofile"; do
  [ -f "$f" ] && { put "$f"; any=1; }
done
[ -n "$any" ] || put "$HOME/.profile"
for f in "$HOME/.bashrc" "$HOME/.zshrc"; do
  [ -f "$f" ] && put "$f"
done
true
"##;

/// `script` run so that it ends when whoever asked for it lets go: a
/// command run over SSH goes on by itself after its channel closes (an
/// installer half way through a download would, to its end). The
/// script runs in a group of its own with nothing to read; beside it
/// something reads what the command was given to read, which ends
/// when the channel does, and then ends the whole group. What the
/// script answers is what this answers.
// (Its process group ended with `kill -TERM "-$p"`: dash, /bin/sh on
// Debian and Ubuntu hosts, takes no `--` there ("Illegal number: -"), and
// its fallback ended the script alone, what it had started going on to
// its end. Found on the dev server, 2026-11-24.)
pub fn cancellable(script: &str) -> String {
    format!(
        r#"exec 3<&0
if command -v setsid > /dev/null 2>&1; then setsid sh -c {script} < /dev/null & else sh -c {script} < /dev/null & fi
p=$!
( cat <&3 > /dev/null 2>&1; kill -TERM "-$p" 2> /dev/null || kill -TERM "$p" 2> /dev/null ) &
w=$!
wait "$p"
rc=$?
kill "$w" 2> /dev/null
exit $rc
"#,
        script = shell_word(script)
    )
}

/// A line an installer wrote, as it is said in a window: what was
/// last written on it (a progress bar draws over itself with carriage
/// returns), without a terminal's colours and movements, trimmed.
pub fn plain_line(line: &str) -> String {
    let line = line.rsplit('\r').find(|part| !part.trim().is_empty()).unwrap_or("");
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            // (CSI: to its final byte; another escape: its one letter.)
            if chars.peek() == Some(&'[') {
                chars.next();
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            } else {
                chars.next();
            }
        } else if !c.is_control() {
            out.push(c);
        }
    }
    out.trim().to_owned()
}

/// How an account stands, as last heard.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Account {
    /// `~/.local/bin` is on the path of a sign-in's shell.
    pub path: bool,
    /// Each agent's version, where it is there.
    pub claude: Option<String>,
    pub codex: Option<String>,
    pub antigravity: Option<String>,
    /// Who git takes the person for there: a name and an address
    /// (either may be empty).
    pub git: Option<(String, String)>,
    /// What the steps need of the host: curl to fetch the installers,
    /// git for its identity.
    pub has_curl: bool,
    pub has_git: bool,
    /// The account is an administrator there (in `wheel`, `sudo` or
    /// `admin`): it may install git with sudo where the host has none (a
    /// Fedora cloud image has none). Told by its groups, not by trying
    /// sudo, which a host may log, or mail to its administrators.
    pub admin: bool,
}

impl Account {
    /// What a host answered [`LOOK`].
    pub fn read(output: &str) -> Account {
        let said = |name: &str| output.lines().find_map(|line| line.strip_prefix(name).and_then(|rest| rest.strip_prefix(' ')).map(str::trim));
        let version = |name: &str| said(name).filter(|v| !v.is_empty() && *v != "-").map(version_said);
        let yes = |name: &str| said(name) == Some("yes");
        Account {
            path: yes("path"),
            claude: version("claude"),
            codex: version("codex"),
            antigravity: version("agy"),
            git: said("git-name").zip(said("git-email")).map(|(n, e)| (n.to_owned(), e.to_owned())).filter(|(n, e)| !n.is_empty() || !e.is_empty()),
            has_curl: yes("has-curl"),
            has_git: yes("has-git"),
            admin: yes("admin"),
        }
    }

    /// Whether `step` is done. `who`: the name and address this
    /// computer's git has, which the host's is to be.
    pub fn done(&self, step: Step, who: Option<&(String, String)>) -> bool {
        match step {
            Step::Path => self.path,
            Step::Claude => self.claude.is_some(),
            Step::Codex => self.codex.is_some(),
            Step::Antigravity => self.antigravity.is_some(),
            // (Told who the person is, by whoever: a host whose git
            // has another name isn't said to be undone by this
            // computer's.)
            Step::Git => self.git.as_ref().is_some_and(|(name, email)| !name.is_empty() && !email.is_empty()) || (who.is_none() && self.git.is_some()),
        }
    }

    /// What `step` has, to say beside it: an agent's version, git's
    /// name and address.
    pub fn has(&self, step: Step) -> Option<String> {
        match step {
            Step::Path => None,
            Step::Claude => self.claude.clone(),
            Step::Codex => self.codex.clone(),
            Step::Antigravity => self.antigravity.clone(),
            Step::Git => self.git.as_ref().map(|(name, email)| match (name.is_empty(), email.is_empty()) {
                (false, false) => format!("{name} <{email}>"),
                (false, true) => name.clone(),
                _ => email.clone(),
            }),
        }
    }

    /// The steps not done yet that can be, in the order they are run.
    pub fn left(&self, who: Option<&(String, String)>) -> Vec<Step> {
        Step::ALL.into_iter().filter(|s| !self.done(*s, who) && (*s != Step::Git || who.is_some())).collect()
    }
}

/// A program's version out of what it says of itself: the first word
/// that begins with a figure ("2.1.331 (Claude Code)", "codex-cli
/// 0.172.0", "1.5.15"); what it said, where there is none.
fn version_said(said: &str) -> String {
    said.split_whitespace().find(|w| w.starts_with(|c: char| c.is_ascii_digit())).unwrap_or(said).trim_end_matches([',', ';']).to_owned()
}

/// Asks a host, as the account, how it stands: what [`Account::read`]
/// reads. (The path is a sign-in's shell's, asked of the account's own
/// shell: this command's is the SSH server's. An agent is looked for
/// where its installer puts it, then by name; each is asked its
/// version, and given ten seconds to say it.)
pub const LOOK: &str = r##"sh_of=${SHELL:-/bin/sh}
case "$( "$sh_of" -lc 'echo ":$PATH:"' 2> /dev/null < /dev/null | tail -n 1 )" in *":$HOME/.local/bin:"*) echo "path yes" ;; *) echo "path no" ;; esac
PATH="$HOME/.local/bin:$PATH"
for a in claude codex agy; do
  if command -v "$a" > /dev/null 2>&1; then
    v=$( (timeout 10 "$a" --version 2> /dev/null < /dev/null || true) | head -n 1 )
    echo "$a ${v:-there}"
  else
    echo "$a -"
  fi
done
if command -v git > /dev/null 2>&1; then
  echo "has-git yes"
  echo "git-name $(git config --global user.name 2> /dev/null || true)"
  echo "git-email $(git config --global user.email 2> /dev/null || true)"
else
  echo "has-git no"
fi
command -v curl > /dev/null 2>&1 && echo "has-curl yes" || echo "has-curl no"
case " $(id -Gn 2> /dev/null) " in *" wheel "*|*" sudo "*|*" admin "*) echo "admin yes" ;; *) echo "admin no" ;; esac
true
"##;

/// The name and address in a git configuration's text (`[user]`'s
/// `name` and `email`): what this computer's git takes the person for,
/// read from its file (`~/.gitconfig`, or git's under the config
/// folder) without asking git.
pub fn who_in(config: &str) -> Option<(String, String)> {
    let (mut in_user, mut name, mut email) = (false, None, None);
    for line in config.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_user = line.trim_start_matches('[').trim_end_matches(']').trim().eq_ignore_ascii_case("user");
            continue;
        }
        if !in_user || line.starts_with(['#', ';']) {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else { continue };
        let value = value.trim();
        // (A value in quotes is what is between them; a comment after
        // one that isn't, is none of it.)
        let value = match value.strip_prefix('"') {
            Some(rest) => rest.split('"').next().unwrap_or(rest).to_owned(),
            None => {
                let ends = [value.find(" #"), value.find(" ;")].into_iter().flatten().min().unwrap_or(value.len());
                value[..ends].trim().to_owned()
            }
        };
        match key.trim().to_ascii_lowercase().as_str() {
            "name" => name = Some(value),
            "email" => email = Some(value),
            _ => {}
        }
    }
    name.zip(email).filter(|(n, e)| !n.is_empty() && !e.is_empty())
}

#[cfg(test)]
mod tests;

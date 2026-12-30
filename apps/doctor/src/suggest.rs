//! Olo Doctor's suggestions (once Olo Suggestions, an app of its own):
//! what Olo suggests for the best of it, none of it needed (Olo works the
//! same without), each applied with a button and undone with another.
//! Looked at with the checks (`checks::look` merges them into one
//! `Report`: what's suggested as findings of kind `Suggestion`, what's
//! applied as fine, with its undo), applied by the same steps and helper.
//!
//! - **brush as the login shell**: brush (github.com/reubeno/brush), the
//!   bash-compatible shell written in Rust, built with Olo (`olo-brush`,
//!   installed with Olo's programs) and copied to /usr/local/bin/brush,
//!   listed in /etc/shells, tried, and made the login shell through
//!   AccountsService. A copy older than Olo's build is suggested again
//!   (Update brush); undone, the shell is the one it was before (kept
//!   in ~/.config/olo/suggestions.json as it's applied), else bash.
//! - **Programs worth having** (`TOOLS`): just (justfiles), uv (Python's
//!   packages and versions), mise (each project's tools at their
//!   versions) and worktrunk (`wt`, git worktrees): suggested while
//!   they're on no folder of PATH (nor ~/.local/bin, ~/.cargo/bin), from
//!   the system's repositories through PackageKit where Fedora carries
//!   them (just, uv), else from their maker's latest GitHub release into
//!   ~/.local/bin, its SHA-256 checked (`releases`). Installed, they're
//!   said to be; Olo doesn't take them away.
//! - **A build kept from before the kits, removed**: a build kept to
//!   fall back to (`tools/keep-build.sh`, ~/.local/olo-kept) made before
//!   Olo's own kits replaced GPUI (2026-11-11) runs GPUI, which is gone
//!   for good (Ben, 2026-11-16: "the doctor should handle removing that
//!   pre-kits login fallback"): its folder and its login screen entry
//!   removed, as `keep-build.sh --remove` does. Not the one running.
//! - **Worktrunk's worktrees where Terminal makes them**: with `wt`
//!   there, its `worktree-path` (~/.config/worktrunk/config.toml) set to
//!   Terminal's place (Preferences ▸ Terminal,
//!   `<place>/<repository>/<branch>`), the rest of its config as it was;
//!   undone, the value it had (or none) again.

use std::path::{Path, PathBuf};

use olo_kit::en;
use serde::{Deserialize, Serialize};

use crate::{
    checks::{
        Detail::{Data, List, Phrase, Swap},
        Finding, Fine, Fix, Join, Report, Severity, Undo,
    },
    fix::Step,
};

/// Where brush is installed as a login shell.
pub use olo_system::accounts::BRUSH;
use olo_system::accounts::login_shell;
const BRUSH_ID: &str = "brush-shell";

/// What's suggested now, and what's applied (with its undo).
pub fn scan() -> Report {
    let mut r = Report::default();
    brush(&mut r);
    tools(&mut r);
    worktrunk_place(&mut r);
    terminal_welcome(&mut r, olo_xdg::terminal_welcome_path());
    kept_builds(&mut r, &home(), std::env::current_exe().ok().as_deref());
    r
}

/// A welcome in Terminal (Ben, 2026-11-17: "olo doctor should offer a
/// suggestion to install an olo greeter/welcome message for the terminal
/// that shows the olo logo in full color"): a file's being there turns it
/// on (`olo_xdg::terminal_welcome_path`; olo-termd looks as each shell
/// opens), so installing it writes the file and undoing it removes it.
fn terminal_welcome(r: &mut Report, path: PathBuf) {
    let title = en!("A welcome in Terminal");
    if path.is_file() {
        r.fine.push(Fine { title: title.into(), detail: en!("A new shell opens with Olo's ring in color, what this computer is and how it's doing, and a haiku.").into() });
        r.undo.push(Undo { id: "undo:terminal-welcome".into(), title: title.into(), fix: Fix { label: en!("Remove Welcome").into(), root: false, steps: vec![Step::RemoveFile { path }] } });
    } else {
        r.keep_detail(
            "terminal-welcome",
            Phrase(
                en!("Show the Olo ring, system, CPU, memory, disk and battery information, and a haiku in each new shell. Only Terminal shows the welcome. Your shell files stay unchanged."),
                vec![],
            ),
        );
        r.findings.push(Finding {
            id: "terminal-welcome".into(),
            severity: Severity::Suggestion,
            title: title.into(),
            detail: "Open each new shell with Olo's ring in color, a summary of this computer (its system, processor, memory, disk, battery) and a haiku. Only in Olo's Terminal; nothing is added to your shell's files.".into(),
            fix: Some(Fix { label: en!("Install Welcome").into(), root: false, steps: vec![Step::WriteFile { path, content: "Olo Terminal's welcome is on while this file is here.\n".into(), mode: 0o644 }] }),
        });
    }
}

/// The day Olo's own kits replaced GPUI: a kept build from before it runs
/// GPUI.
const KITS_DAY: &str = "2026-11-11";

/// Kept builds (`fix::KEPT_BUILDS` in `home`) from before the kits,
/// suggested for removal; not the one `running` is from.
fn kept_builds(r: &mut Report, home: &Path, running: Option<&Path>) {
    let Ok(dir) = std::fs::read_dir(home.join(crate::fix::KEPT_BUILDS)) else { return };
    for e in dir.flatten() {
        let (path, name) = (e.path(), e.file_name().to_string_lossy().into_owned());
        if !e.file_type().is_ok_and(|t| t.is_dir()) || running.is_some_and(|exe| exe.starts_with(&path)) {
            continue;
        }
        // Its login entry says what it's called and what it was made from:
        // "Comment=A build of Olo kept to fall back to (cc785d65 of 2026-11-09)".
        let entry = std::fs::read_to_string(path.join("olo-kept.desktop")).unwrap_or_default();
        let field = |k: &str| entry.lines().find_map(|l| l.strip_prefix(k)).map(str::trim);
        let Some(made) = field("Comment=").and_then(|c| c.rsplit(" of ").next()).map(|d| d.trim_end_matches(')')) else { continue };
        if made.len() != KITS_DAY.len() || made >= KITS_DAY {
            continue;
        }
        let label = field("Name=").unwrap_or(&name);
        // (A number and its unit kept on one line.)
        let bytes = tree_size(&path);
        let size = olo_system::dnf::size_words(bytes).replace(' ', "\u{a0}");
        let title = format!("Remove “{label}” from the login screen");
        let id = format!("kept-build:{name}");
        r.keep_detail(&title, Phrase(en!("Remove “{}” from the login screen"), vec![Data(label.into())]));
        r.keep_detail(
            &id,
            Phrase(
                en!("This fallback build from {} uses GPUI. Removing the build frees {} and removes its login entry ({})."),
                vec![Data(made.into()), Swap(bytes), Data(format!("~/.local/olo-kept/{name}"))],
            ),
        );
        r.findings.push(Finding {
            id,
            severity: Severity::Suggestion,
            title,
            detail: format!(
                "A build of Olo kept to fall back to, made on {made}, before Olo's own kits: it runs GPUI, which Olo no longer uses. Removing it takes it off the login screen and frees {size} (~/.local/olo-kept/{name})."
            ),
            fix: Some(Fix { label: en!("Remove It").into(), root: true, steps: vec![Step::RemoveKeptBuild { home: home.to_owned(), name }] }),
        });
    }
}

/// How many bytes the files under `path` take (links not followed).
fn tree_size(path: &Path) -> u64 {
    let Ok(dir) = std::fs::read_dir(path) else { return 0 };
    dir.flatten()
        .map(|e| match e.file_type() {
            Ok(t) if t.is_dir() => tree_size(&e.path()),
            Ok(t) if t.is_file() => e.metadata().map_or(0, |m| m.len()),
            _ => 0,
        })
        .sum()
}

/// brush is the login shell: so said, with its undo (`previous` again).
pub(crate) fn applied_brush(r: &mut Report, user: String, previous: PathBuf) {
    let name = previous.file_name().map_or_else(|| previous.display().to_string(), |n| n.to_string_lossy().into_owned());
    let title = en!("brush is your login shell").to_owned();
    r.fine.push(Fine { title: title.clone(), detail: en!("New shells, Terminal's too, are brush. bash scripts run as before.").into() });
    let id = format!("undo:{BRUSH_ID}");
    let label = r.describe(&id, Phrase(en!("Use {} Again"), vec![Data(name)]));
    r.undo.push(Undo { id, title, fix: Fix { label, root: true, steps: vec![Step::SetLoginShell { user, shell: previous }] } });
}

/// Before `id` is applied: what it changes is kept, to be put back.
pub fn before(id: &str) {
    if id == WORKTRUNK_PLACE_ID {
        let mut s = saved();
        s.previous_worktree_path = worktree_path(&read_worktrunk_config());
        save(&s);
        return;
    }
    if id == BRUSH_ID
        && let Some((_, shell)) = login_shell()
        && shell != Path::new(BRUSH)
    {
        let mut s = saved();
        s.previous_shell = Some(shell);
        save(&s);
    }
}

/// What applying changed, to undo it.
#[derive(Default, Serialize, Deserialize)]
struct Saved {
    #[serde(default)]
    previous_shell: Option<PathBuf>,
    /// worktrunk's `worktree-path` before Olo set it (None: it had none).
    #[serde(default)]
    previous_worktree_path: Option<String>,
}

fn state_file() -> PathBuf {
    olo_xdg::config_dir().join("suggestions.json")
}

fn saved() -> Saved {
    std::fs::read(state_file()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

fn save(s: &Saved) {
    let path = state_file();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(json) = serde_json::to_vec_pretty(s) {
        let tmp = path.with_extension("json.new");
        if std::fs::write(&tmp, json).is_ok() {
            let _ = std::fs::rename(tmp, path);
        }
    }
}

/// Whether two files hold the same bytes (a copy that's current).
fn same_bytes(a: &Path, b: &Path) -> bool {
    let (Ok(ma), Ok(mb)) = (std::fs::metadata(a), std::fs::metadata(b)) else { return false };
    ma.len() == mb.len() && std::fs::read(a).ok() == std::fs::read(b).ok()
}

fn brush(r: &mut Report) {
    let Some((user, shell)) = login_shell() else { return };
    let ours = olo_xdg::find_program("olo-brush");
    let brush = Path::new(BRUSH);
    let current = ours.as_ref().is_some_and(|o| same_bytes(o, brush));
    if shell == brush && current {
        let previous = saved().previous_shell.filter(|p| p != brush && p.exists()).unwrap_or_else(|| PathBuf::from("/bin/bash"));
        return applied_brush(r, user, previous);
    }
    let detail =
        "brush (github.com/reubeno/brush) is a shell compatible with bash, written in Rust as Olo is. New shells, Terminal's too, use it; bash scripts run as before, and it's undone with a button.";
    let offer =
        Phrase(en!("brush (github.com/reubeno/brush) is a bash-compatible shell written in Rust. New shells use brush. Existing bash scripts still run. You can switch back in Olo Doctor."), vec![]);
    let Some(ours) = ours else {
        r.keep_detail(BRUSH_ID, List(Join::Sentences, vec![offer, Phrase(en!("The next Olo upgrade includes brush."), vec![])]));
        r.findings.push(Finding {
            id: BRUSH_ID.into(),
            severity: Severity::Suggestion,
            title: en!("Use brush as your shell").into(),
            detail: format!("{detail} (Olo's build of brush comes with its next upgrade.)"),
            fix: None,
        });
        return;
    };
    let (title, label) = if shell == brush {
        r.keep_detail(BRUSH_ID, Phrase(en!("Olo can update the older copy of brush in /usr/local/bin to the installed version."), vec![]));
        (en!("Update brush"), en!("Update brush"))
    } else {
        r.keep_detail(BRUSH_ID, offer);
        (en!("Use brush as your shell"), en!("Use brush"))
    };
    let mut steps = vec![Step::CopyFile { from: ours, to: brush.to_path_buf(), mode: 0o755 }, Step::AddShell { path: brush.to_path_buf() }, Step::TryShell { path: brush.to_path_buf() }];
    if shell != brush {
        steps.push(Step::SetLoginShell { user, shell: brush.to_path_buf() });
    }
    let detail = if shell == brush { "Your login shell is brush, but the copy in /usr/local/bin is older than Olo's build: it's updated.".to_owned() } else { detail.to_owned() };
    r.findings.push(Finding { id: BRUSH_ID.into(), severity: Severity::Suggestion, title: title.into(), detail, fix: Some(Fix { label: label.into(), root: true, steps }) });
}

/// A program Olo suggests, and where it comes from.
struct Tool {
    id: &'static str,
    name: &'static str,
    program: &'static str,
    what: &'static str,
    description: &'static str,
    from: From,
}

enum From {
    /// The system's repositories (PackageKit).
    Package(&'static str),
    /// Its maker's GitHub release.
    Release(crate::releases::Release),
}

/// The programs suggested, for this processor.
fn tool_list() -> Vec<Tool> {
    let (short, long) = if std::env::consts::ARCH == "aarch64" { ("arm64", "aarch64") } else { ("x64", "x86_64") };
    vec![
        Tool {
            id: "tool:just",
            name: "just",
            program: "just",
            description: en!("just runs commands from a project’s justfile, such as “just test” and “just deploy”."),
            what: "runs a project's commands from its justfile (“just test”, “just deploy”).",
            from: From::Package("just"),
        },
        Tool {
            id: "tool:uv",
            name: "uv",
            program: "uv",
            description: en!("uv installs Python and keeps each project’s packages separate."),
            what: "installs Python and its packages, fast, each project's apart.",
            from: From::Package("uv"),
        },
        Tool {
            id: "tool:mise",
            name: "mise",
            program: "mise",
            description: en!("When you enter a project, mise selects the versions of tools such as Node.js, Python and Go that the project requests."),
            what: "gives each project the versions of its tools it asks for (node, python, go and the rest), as it's entered.",
            from: From::Release(crate::releases::Release { repo: "jdx/mise".into(), asset: format!("mise-{{tag}}-linux-{short}"), sums: "SHASUMS256.txt".into(), member: None }),
        },
        Tool {
            id: "tool:worktrunk",
            name: "worktrunk",
            program: "wt",
            description: en!("worktrunk creates, switches and cleans up Git worktrees. “wt switch -c feature” creates a worktree for the feature branch."),
            what: "makes, switches between and cleans up git worktrees (“wt switch -c feature”), one per branch, as Terminal's New Worktree does.",
            from: From::Release(crate::releases::Release {
                repo: "max-sixty/worktrunk".into(),
                asset: format!("worktrunk-{long}-unknown-linux-musl.tar.xz"),
                sums: "{asset}.sha256".into(),
                member: Some("wt".into()),
            }),
        },
    ]
}

fn home() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
}

/// Where `program` is: a folder of PATH, else where installers put them
/// (~/.local/bin, ~/.cargo/bin), which a session's PATH may not have.
fn found(program: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut dirs: Vec<PathBuf> = std::env::split_paths(&path).collect();
    dirs.extend([home().join(".local/bin"), home().join(".cargo/bin")]);
    dirs.into_iter().map(|d| d.join(program)).find(|p| p.is_file())
}

fn tools(r: &mut Report) {
    for t in tool_list() {
        if let Some(at) = found(t.program) {
            let dir = at.parent().map(|d| match d.strip_prefix(home()) {
                Ok(rest) => format!("~/{}", rest.display()),
                Err(_) => d.display().to_string(),
            });
            let dir = dir.unwrap_or_default();
            let title = format!("{} is installed", t.name);
            let location = Phrase(en!("The program is in {}."), vec![Data(dir.clone())]);
            r.keep_detail(&title, List(Join::Sentences, vec![Phrase(t.description, vec![]), location]));
            r.fine.push(Fine { title, detail: format!("{} {} It's in {}.", t.name, t.what, dir) });
            continue;
        }
        let source = match &t.from {
            From::Package(_) => Phrase(en!("Olo installs it from the system repositories."), vec![]),
            From::Release(release) => {
                Phrase(en!("Olo checks the download from {} against the published checksum and installs it in ~/.local/bin."), vec![Data(format!("github.com/{}", release.repo))])
            }
        };
        r.keep_detail(t.id, List(Join::Sentences, vec![Phrase(t.description, vec![]), source]));
        let (root, steps, whence) = match t.from {
            From::Package(name) => (true, vec![Step::InstallPackages { names: vec![name.into()] }], "from the system's repositories".to_owned()),
            From::Release(release) => {
                let whence = format!("from github.com/{} into ~/.local/bin, checked against what its maker published", release.repo);
                (false, vec![Step::InstallRelease { name: t.name.into(), release, to: home().join(".local/bin").join(t.program) }], whence)
            }
        };
        let label = format!("Install {}", t.name);
        r.findings.push(Finding {
            id: t.id.into(),
            severity: Severity::Suggestion,
            title: format!("Install {}", t.name),
            detail: format!("{} {} It's installed {whence}.", t.name, t.what),
            fix: Some(Fix { label, root, steps }),
        });
    }
}

const WORKTRUNK_PLACE_ID: &str = "worktrunk-place";

fn worktrunk_config_path() -> PathBuf {
    let config = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).filter(|p| p.is_absolute()).unwrap_or_else(|| home().join(".config"));
    config.join("worktrunk/config.toml")
}

fn read_worktrunk_config() -> toml_edit::DocumentMut {
    std::fs::read_to_string(worktrunk_config_path()).ok().and_then(|t| t.parse().ok()).unwrap_or_default()
}

fn worktree_path(doc: &toml_edit::DocumentMut) -> Option<String> {
    doc.get("worktree-path").and_then(|v| v.as_str()).map(str::to_owned)
}

/// Terminal's place for worktrees as worktrunk's template: what New
/// Worktree… makes, `<place>/<repository>/<name>`.
fn terminal_template(place: &str) -> String {
    format!("{}/{{{{ repo }}}}/{{{{ branch | sanitize }}}}", place.trim_end_matches('/'))
}

/// Where Terminal makes worktrees (Preferences ▸ Terminal).
fn terminal_place() -> String {
    olo_protocol::Client::connect()
        .ok()
        .and_then(|mut c| match c.request(&olo_protocol::Request::GetSettings) {
            Ok(olo_protocol::Reply::Settings { settings }) => Some(settings.terminal.worktrees),
            _ => None,
        })
        .unwrap_or_else(|| olo_protocol::TerminalSettings::default().worktrees)
}

/// The config with `worktree-path` set to `value` (None: taken out), the
/// rest as it was.
fn with_worktree_path(mut doc: toml_edit::DocumentMut, value: Option<&str>) -> String {
    match value {
        Some(v) => {
            doc["worktree-path"] = toml_edit::value(v);
        }
        None => {
            doc.remove("worktree-path");
        }
    }
    doc.to_string()
}

fn worktrunk_place(r: &mut Report) {
    if found("wt").is_none() {
        return;
    }
    let place = terminal_place();
    let want = terminal_template(&place);
    let doc = read_worktrunk_config();
    let now = worktree_path(&doc);
    let path = worktrunk_config_path();
    let title = en!("Worktrunk makes worktrees where Terminal does").to_owned();
    let panel = crate::checks::Detail::Menu(&["Preferences", "Terminal"]);
    if now.as_deref() == Some(want.as_str()) {
        let before = saved().previous_worktree_path;
        let content = with_worktree_path(doc, before.as_deref());
        let label = if before.is_some() { en!("Put Worktrunk's Place Back") } else { en!("Use Worktrunk's Own Place") };
        r.keep_detail(&title, Phrase(en!("Terminal and “wt switch” both create worktrees in {} ({})."), vec![Data(format!("{place}/<repository>/<branch>")), panel]));
        r.fine.push(Fine { title: title.clone(), detail: format!("In {place}/<repository>/<branch>, as Preferences ▸ Terminal has it: Terminal and “wt switch” make them in one place.") });
        r.undo.push(Undo { id: format!("undo:{WORKTRUNK_PLACE_ID}"), title, fix: Fix { label: label.into(), root: false, steps: vec![Step::WriteFile { path, content, mode: 0o644 }] } });
        return;
    }
    let where_now = match &now {
        Some(t) => format!("in {t}"),
        None => "beside each repository (its own place)".into(),
    };
    let current = match now {
        Some(path) => Phrase(en!("Worktrunk currently creates worktrees in {}."), vec![Data(path)]),
        None => Phrase(en!("Worktrunk currently creates worktrees beside each repository."), vec![]),
    };
    let proposed = Phrase(en!("Olo can set Worktrunk to use the folder from {} ({}). Other Worktrunk settings stay unchanged."), vec![panel, Data(format!("{place}/<repository>/<name>"))]);
    r.keep_detail(WORKTRUNK_PLACE_ID, List(Join::Sentences, vec![current, proposed]));
    let content = with_worktree_path(doc, Some(&want));
    r.findings.push(Finding {
        id: WORKTRUNK_PLACE_ID.into(),
        severity: Severity::Suggestion,
        title: en!("Make worktrunk's worktrees where Terminal does").into(),
        detail: format!("worktrunk makes them {where_now}; Terminal's New Worktree… in {place}/<repository>/<name> (Preferences ▸ Terminal). Worktrunk is set to make them in Terminal's place, the rest of its settings left as they are."),
        fix: Some(Fix { label: en!("Use Terminal's Place").into(), root: false, steps: vec![Step::WriteFile { path, content, mode: 0o644 }] }),
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_terminal_and_login_suggestions_keep_user_labels_and_files() {
        crate::test_language::in_language("de", || {
            let scratch = crate::test_dir::new("doctor-suggestion-language-");
            let home = scratch.path();
            let kept = home.join(crate::fix::KEPT_BUILDS).join("Pat's-archive");
            std::fs::create_dir_all(&kept).unwrap();
            std::fs::write(kept.join("olo-kept.desktop"), "[Desktop Entry]\nName=Pat's Desktop\nComment=A build of Olo kept to fall back to (cc785d65 of 2026-11-09)\n").unwrap();
            let welcome = home.join("welcome");
            let mut r = Report::default();
            kept_builds(&mut r, home, None);
            terminal_welcome(&mut r, welcome.clone());
            let english = serde_json::to_value(&r).unwrap();
            let de = crate::app::shown(&r, "de");
            for text in ["Pat's Desktop", "~/.local/olo-kept/Pat's-archive", "Anmeldebildschirm entfernen", "Begrüßung einrichten"] {
                assert!(de.contains(text), "missing {text} in {de}");
            }
            assert_eq!(serde_json::to_value(&r).unwrap(), english);
            std::fs::write(&welcome, "welcome").unwrap();
            let mut r = Report::default();
            terminal_welcome(&mut r, welcome);
            applied_brush(&mut r, "pat".into(), "/bin/Pat's-shell".into());
            let de = crate::app::shown(&r, "de");
            for text in ["Begrüßung entfernen", "Anmeldeshell", "Pat's-shell"] {
                assert!(de.contains(text), "missing {text} in {de}");
            }
            let en = crate::app::shown(&r, "en");
            assert!(en.contains("Use Pat's-shell Again"), "{en}");
            assert_eq!(r.action("undo:brush-shell").unwrap().label, "Use Pat's-shell Again");
        });
    }

    /// Kept builds from before the kits are suggested for removal; one
    /// made after, the one running and what isn't a kept build aren't.
    #[test]
    fn builds_kept_from_before_the_kits_are_suggested_for_removal() {
        let scratch = crate::test_dir::new("doctor-kept-builds-");
        let home = scratch.path().to_owned();
        let kept = home.join(crate::fix::KEPT_BUILDS);
        let make = |name: &str, label: &str, made: &str| {
            let d = kept.join(name);
            std::fs::create_dir_all(d.join("bin")).unwrap();
            std::fs::write(d.join("bin/olo-session"), vec![0u8; 3000]).unwrap();
            let entry = format!("[Desktop Entry]\nName={label}\nComment=A build of Olo kept to fall back to (cc785d65 of {made})\n");
            std::fs::write(d.join("olo-kept.desktop"), entry).unwrap();
        };
        make("before-kits", "Olo Desktop (before the kits)", "2026-11-09");
        make("tiling", "Olo Desktop (before tiling)", "2026-11-14");
        make("in-use", "Olo Desktop (in use)", "2026-11-08");
        std::fs::write(kept.join("notes"), "not a build").unwrap();
        let mut r = Report::default();
        kept_builds(&mut r, &home, Some(&kept.join("in-use/bin/olo-session")));
        let ids: Vec<&str> = r.findings.iter().map(|f| f.id.as_str()).collect();
        assert_eq!(ids, ["kept-build:before-kits"]);
        let f = &r.findings[0];
        assert_eq!(f.severity, Severity::Suggestion);
        assert_eq!(f.title, "Remove “Olo Desktop (before the kits)” from the login screen");
        assert!(f.detail.contains("2026-11-09") && f.detail.contains("GPUI"), "{}", f.detail);
        let fix = f.fix.as_ref().unwrap();
        assert!(fix.root);
        assert_eq!(fix.steps, [Step::RemoveKeptBuild { home: home.clone(), name: "before-kits".into() }]);
    }

    #[test]
    fn worktrunk_follows_terminals_place() {
        assert_eq!(terminal_template("~/worktrees"), "~/worktrees/{{ repo }}/{{ branch | sanitize }}");
        assert_eq!(terminal_template("/srv/trees/"), "/srv/trees/{{ repo }}/{{ branch | sanitize }}");
        // The rest of its config kept, comments too.
        let doc: toml_edit::DocumentMut = "# mine\ncommit-generation = \"x\"\n".parse().unwrap();
        let set = with_worktree_path(doc, Some("~/worktrees/{{ repo }}/{{ branch | sanitize }}"));
        assert!(set.contains("# mine") && set.contains("commit-generation = \"x\""), "{set}");
        let doc: toml_edit::DocumentMut = set.parse().unwrap();
        assert_eq!(worktree_path(&doc).as_deref(), Some("~/worktrees/{{ repo }}/{{ branch | sanitize }}"));
        assert!(!with_worktree_path(doc, None).contains("worktree-path"));
    }

    #[test]
    fn tool_suggestions_translate_actions_and_keep_commands_and_worktree_paths() {
        let sandbox = crate::test_dir::new("doctor-tools-language-");
        let root = sandbox.path().to_str().unwrap();
        let socket = sandbox.path().join("absent.sock");
        let vars = [("HOME", root), ("PATH", root), ("XDG_CONFIG_HOME", root), ("XDG_STATE_HOME", root), ("OLO_SOCKET", socket.to_str().unwrap())];
        crate::test_language::in_locale("de", "UTC", &vars, || {
            let mut r = Report::default();
            tools(&mut r);
            assert_eq!(r.find("tool:worktrunk").unwrap().fix.as_ref().unwrap().label, "Install worktrunk");
            let english = serde_json::to_value(&r).unwrap();
            let de = crate::app::shown(&r, "de");
            for text in ["just test", "uv installieren", "mise installieren", "github.com/jdx/mise", "worktrunk installieren", "wt switch -c feature"] {
                assert!(de.contains(text), "missing {text} in {de}");
            }
            assert_eq!(serde_json::to_value(&r).unwrap(), english);
            let file = worktrunk_config_path();
            let config = "worktree-path = \"~/Sam's trees/{{ branch }}\"\n";
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(&file, config).unwrap();
            std::fs::write(home().join("wt"), "fixture").unwrap();
            let mut r = Report::default();
            worktrunk_place(&mut r);
            let de = crate::app::shown(&r, "de");
            assert!(de.contains("~/Sam's trees/{{ branch }}") && de.contains("Terminal-Ordner verwenden"), "{de}");
            assert_eq!(std::fs::read_to_string(file).unwrap(), config);
        });
    }

    #[test]
    fn programs_suggested_or_said_installed() {
        let r = scan();
        for t in tool_list() {
            let suggested = r.find(t.id).is_some();
            let installed = r.fine.iter().any(|f| f.title == format!("{} is installed", t.name));
            assert!(suggested != installed, "{}: {r:?}", t.name);
        }
    }

    /// The suggestion, from whatever this computer has: either suggested
    /// (with brush's steps, root) or applied (with its undo), never both.
    #[test]
    fn brush_suggested_or_applied() {
        let r = scan();
        let found = r.find(BRUSH_ID).is_some();
        let undo = r.undo.iter().any(|u| u.id == format!("undo:{BRUSH_ID}"));
        assert!(found != undo, "{r:?}");
        if let Some(fix) = r.find(BRUSH_ID).and_then(|f| f.fix.as_ref()) {
            assert!(fix.root && fix.steps.iter().any(|s| matches!(s, Step::TryShell { .. })));
        }
    }
}

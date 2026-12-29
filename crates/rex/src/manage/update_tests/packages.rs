//! Run the production transaction with stand-in packages in a disposable
//! filesystem. The outer process must have a regular user ID. Only the
//! private user namespace maps it to root. No host service or package
//! manager is mounted inside.

use super::*;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use sha2::{Digest, Sha256};
use std::{io::Read as _, os::unix::fs::PermissionsExt, path::PathBuf, process::Stdio, time::Duration};

const UNITS: [&str; 4] = ["rex.service", "rex-login-server.service", "rex.socket", "rex-login-server.socket"];
const SETTINGS: [&str; 5] =
    ["etc/rex/accounts.jsonc", "etc/rex/init.lua", "etc/pam.d/rex-login-server", "etc/systemd/system/rex.service.d/custom.conf", "etc/systemd/system/rex-login-server.socket.d/listen.conf"];

const SERVICE: &str = r#"#!/bin/sh
set -eu
[ "$1" = show ] && [ "$2" = --value ] && [ "$3" = -p ] || exit 60
case "$4" in
    ActiveState) cat "/state/$5" ;;
    ActiveEnterTimestampMonotonic) cat "/state/$5.started" ;;
    *) exit 61 ;;
esac
"#;

const OWNER: &str = r#"#!/bin/sh
set -eu
owner=$(cat /state/owner)
case "$0" in
    */dpkg-query)
        [ "$*" = "-S /usr/bin/rex" ] || exit 67
        printf '%s: /usr/bin/rex\n' "$owner" ;;
    */rpm)
        [ "$*" = "-qf --qf %{NAME} /usr/bin/rex" ] || exit 68
        printf '%s\n' "$owner" ;;
    *) exit 69 ;;
esac
"#;

// Compare the exact staged source, including the trust settings, before
// accepting the requested package. Only this script can change the fixture.
const PACKAGE: &str = r#"#!/bin/sh
set -eu
for last do :; done
case "$0" in
    */apt-get)
        source=${2#Dir::Etc::sourcelist=}
        cmp "$source" /state/wanted-source
        if [ "$last" = update ]; then
            if [ -e /state/swap ]; then echo 9000001 >/state/rex.service.started; fi
            if [ -e /state/swap-login ]; then echo 9000001 >/state/rex-login-server.service.started; fi
            exit 0
        fi
        case " $* " in *" install -y --only-upgrade --no-remove "*) ;; *) exit 62 ;; esac
        case " $* " in *" --allow-downgrades "*) op=downgrade ;; *) op=upgrade ;; esac
        ;;
    */dnf)
        source=${2#--setopt=reposdir=}/rex.repo
        cmp "$source" /state/wanted-source
        [ "$3" = --repo=rex ] && [ "$4" = --refresh ] || exit 63
        op=$5
        ;;
    *) exit 64 ;;
esac
[ "$last" = "$(cat /state/wanted-package)" ] || exit 65
[ "$op" = "$(cat /state/operation)" ] || exit 66
echo "$op" >>/state/changes
if [ -e /state/deny ]; then exit 42; fi
cp -p /state/replacement /usr/bin/rex.new
mv -fT /usr/bin/rex.new /usr/bin/rex
if [ -e /state/change-owner ]; then printf other >/state/owner; fi
if [ -e /state/start-login ]; then printf active >/state/rex-login-server.service; fi
if [ -e /state/stop-socket ]; then printf inactive >/state/rex.socket; fi
"#;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Shared,
    Login,
    Waiting,
    Stopped,
}

struct Packages {
    dir: tempfile::TempDir,
    method: Installation,
    mode: Mode,
    transactions: usize,
}

fn write(path: &Path, body: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
}

fn executable(path: &Path, body: &str) {
    write(path, body);
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn release(channel: Channel) -> (&'static str, &'static str, &'static str) {
    match channel {
        Channel::Stable => ("1.0.1", STABLE, "1.0.1"),
        Channel::Snapshot => ("1.1.0-snapshot.3930", SNAPSHOT, "1.1.0~alpha.3930"),
        Channel::Preview => unreachable!(),
    }
}

fn program(channel: Channel) -> String {
    let (version, commit, _) = release(channel);
    format!("#!/bin/sh\n[ \"$1\" = version ] || exit 90\nprintf 'rex {version}\\ncommit: {commit}\\n'\n")
}

impl Packages {
    fn new(method: Installation, mode: Mode) -> Self {
        assert_ne!(unsafe { libc::geteuid() }, 0, "run the fixture as a regular user");
        let host = Self { dir: crate::test_dir::new("rex-package-"), method, mode, transactions: 0 };
        let root = host.dir.path();
        for folder in ["etc", "bin", "tools", "state", "backups"] {
            fs::create_dir(root.join(folder)).unwrap();
        }
        for (unit, active) in UNITS.into_iter().zip(match mode {
            Mode::Shared => [true, false, true, false],
            Mode::Login => [false, true, false, true],
            Mode::Waiting => [false, false, true, false],
            Mode::Stopped => [false; 4],
        }) {
            write(&root.join("state").join(unit), if active { "active" } else { "inactive" });
            write(&root.join("state").join(format!("{unit}.started")), "3000000");
        }
        executable(&root.join("bin/rex"), &program(Channel::Stable));
        executable(&root.join("tools/systemctl"), SERVICE);
        write(&root.join("state/owner"), "rex");
        executable(&root.join("tools/rpm"), OWNER);
        executable(&root.join("tools/dpkg-query"), OWNER);
        executable(&root.join("tools/apt-get"), PACKAGE);
        executable(&root.join("tools/dnf"), PACKAGE);
        for file in SETTINGS {
            write(&root.join(file), &format!("unknown fixture setting in {file}\n"));
        }
        write(&root.join(host.source_path()), &host.source(Channel::Stable));
        host.prepare(Channel::Snapshot);
        host
    }

    fn source_path(&self) -> &'static str {
        if self.method == Installation::Apt { "etc/apt/sources.list.d/rex.sources" } else { "etc/yum.repos.d/rex.repo" }
    }

    fn source(&self, channel: Channel) -> String {
        let name = channel.name();
        if self.method == Installation::Apt {
            format!("Types: deb\nSuites: {name}\nSigned-By: /etc/rex/test-keyring.gpg\n")
        } else {
            format!("[rex]\nname=Rex ({name})\nbaseurl=https://pkgs.superlogical.com/rex/rpm/{name}/$basearch/\ngpgcheck=1\n")
        }
    }

    fn package(&self, channel: Channel) -> String {
        let version = release(channel).2;
        if self.method == Installation::Apt { version.to_owned() } else { format!("{version}-1") }
    }

    fn prepare(&self, channel: Channel) {
        let dir = self.dir.path().join("state");
        let package = self.package(channel);
        write(&dir.join("wanted-source"), &self.source(channel));
        write(&dir.join("wanted-package"), &format!("rex{}{package}", if self.method == Installation::Apt { "=" } else { "-" }));
        write(&dir.join("operation"), if channel == Channel::Stable { "downgrade" } else { "upgrade" });
        executable(&dir.join("replacement"), &program(channel));
    }

    fn installed(&self) -> Channel {
        let current = fs::read_to_string(self.dir.path().join("bin/rex")).unwrap();
        [Channel::Stable, Channel::Snapshot].into_iter().find(|channel| current == program(*channel)).expect("unknown program")
    }

    fn settings_unchanged(&self, backup: &Path) {
        let root = self.dir.path();
        for file in SETTINGS {
            let before = format!("unknown fixture setting in {file}\n");
            assert_eq!(fs::read_to_string(root.join(file)).unwrap(), before);
            assert_eq!(fs::read_to_string(backup.join(file)).unwrap(), before);
        }
        assert_eq!(fs::metadata(backup).unwrap().permissions().mode() & 0o077, 0);
    }

    fn backups(&self) -> Vec<PathBuf> {
        fs::read_dir(self.dir.path().join("backups")).unwrap().map(|item| item.unwrap().path()).collect()
    }

    fn facts(&self, root: bool) -> String {
        let user = if root { "user=root\nuid=0" } else { "user=alice\nuid=1000" };
        let distro = if self.method == Installation::Apt { "ubuntu" } else { "fedora" };
        let installed = self.installed();
        let (version, commit, _) = release(installed);
        let source = fs::read_to_string(self.dir.path().join(self.source_path())).unwrap();
        let channel = [Channel::Stable, Channel::Snapshot].into_iter().find(|c| self.source(*c) == source).unwrap();
        let digest: String = Sha256::digest(source.as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
        let mut report = format!(
            "os=Linux\ndistro={distro}\narchitecture=x86_64\n{user}\nfetch=curl\npackaged=1\nrex=/usr/bin/rex\nversion=rex {version}\ncommit={commit}\nrepository_hash={digest}\nrepository_channel={}\nsystemd=1\n",
            channel.name()
        );
        for unit in UNITS {
            let active = fs::read_to_string(self.dir.path().join("state").join(unit)).unwrap();
            let enabled = if active == "active" { "enabled" } else { "disabled" };
            report.push_str(&format!("unit.{unit}={active},{enabled}\n"));
        }
        report
    }

    fn inventory(&self) -> String {
        let installed = self.package(self.installed());
        let source = fs::read_to_string(self.dir.path().join(self.source_path())).unwrap();
        let candidate = if source == self.source(Channel::Snapshot) { self.package(Channel::Snapshot) } else { installed.clone() };
        let mut report = format!("checked=1\ninstalled={installed}\ncandidate={candidate}\nsessions.asked=1\nuptime=50.0\n");
        if self.mode == Mode::Shared {
            report.push_str("began.rex.service=3000000\nsessions=rex:2\n");
        } else if self.mode == Mode::Login {
            report.push_str("began.rex-login-server.service=3000000\nsessions=alice:1\nsessions=bo:2\n");
        }
        report
    }

    async fn transaction(&mut self, command: &str, said: &mut (dyn FnMut(&str) + Send)) -> Ran {
        self.transactions += 1;
        let root = self.dir.path();
        let mut run = tokio::process::Command::new("/usr/bin/bwrap");
        run.env_clear().kill_on_drop(true).stdin(Stdio::null()).args([
            "--new-session",
            "--die-with-parent",
            "--unshare-user",
            "--uid",
            "0",
            "--gid",
            "0",
            "--unshare-net",
            "--unshare-pid",
            "--unshare-ipc",
            "--unshare-uts",
            "--cap-drop",
            "ALL",
            "--ro-bind",
            "/usr/lib",
            "/usr/lib",
            "--ro-bind-try",
            "/usr/lib64",
            "/usr/lib64",
            "--symlink",
            "usr/lib",
            "/lib",
            "--symlink",
            "usr/lib64",
            "/lib64",
            "--symlink",
            "usr/bin",
            "/bin",
            "--dev",
            "/dev",
            "--proc",
            "/proc",
            "--dir",
            "/run/systemd/system",
        ]);
        for (dir, target) in [("bin", "/usr/bin"), ("etc", "/etc"), ("state", "/state"), ("backups", "/var/backups/olo-rex")] {
            run.arg("--bind").arg(root.join(dir)).arg(target);
        }
        run.arg("--ro-bind").arg(root.join("tools")).arg("/tools");
        for tool in ["sh", "id", "cat", "cmp", "cp", "cut", "grep", "head", "timeout", "tr", "mkdir", "mktemp", "mv", "rm", "sed", "sha256sum", "basename", "dirname"] {
            let path = format!("/usr/bin/{tool}");
            run.args(["--ro-bind", &path, &path]);
        }
        run.args(["--clearenv", "--setenv", "PATH", "/tools:/usr/bin", "--setenv", "LC_ALL", "C", "--chdir", "/state", "--", "/bin/sh", "-c", command]);
        let got = tokio::time::timeout(Duration::from_secs(15), run.output()).await.expect("fixture deadline").expect("Bubblewrap");
        let stdout = String::from_utf8(got.stdout).unwrap();
        assert!(stdout.contains("olo-rex:backup"), "the private transaction did not start: {}", String::from_utf8_lossy(&got.stderr));
        for line in stdout.lines() {
            said(line);
        }
        Ran { status: got.status.code().map(|n| n as u32), output: stdout.clone(), stdout, ..Default::default() }
    }

    async fn plan(&mut self, channel: Channel) -> upgrade::Plan {
        let state = look(self, true).await.unwrap();
        assert!(state.accounts_trouble.is_some(), "the unknown accounts file should stay unreadable");
        state.update_plan(Some(channel)).unwrap()
    }
}

impl Runner for Packages {
    fn rex_scope(&self) -> Option<RexScope> {
        Some(if self.mode == Mode::Login { RexScope::User } else { RexScope::Shared })
    }

    async fn run(&mut self, root: bool, command: &str, said: &mut (dyn FnMut(&str) + Send)) -> Result<Ran, Failed> {
        let text = if command.contains(" olo-rex-update ") {
            assert!(root);
            return Ok(self.transaction(command, said).await);
        } else if command.contains("OLO_REX_MODE=") {
            String::new()
        } else if command.contains("uname -s") {
            self.facts(root)
        } else if command.contains("ActiveEnterTimestampMonotonic") {
            self.inventory()
        } else if command.contains("base64 < /etc/rex/accounts.jsonc") {
            STANDARD.encode(fs::read(self.dir.path().join(SETTINGS[0])).unwrap())
        } else if command.starts_with("curl ") {
            let channel = Channel::ALL.into_iter().find(|c| command.ends_with(c.name())).unwrap();
            feed(channel, 1, &"a".repeat(64))
        } else {
            panic!("unexpected fixture operation");
        };
        Ok(Ran { status: Some(0), output: text.clone(), stdout: text, ..Default::default() })
    }
}

#[tokio::test]
#[ignore = "runs the real update script with private package stand-ins under unprivileged Bubblewrap"]
async fn package_replacement_and_a_separate_confirmed_return_preserve_settings_and_units() {
    let cancel = AtomicBool::new(false);
    for (method, mode) in [(Installation::Apt, Mode::Shared), (Installation::Dnf, Mode::Login), (Installation::Apt, Mode::Waiting), (Installation::Dnf, Mode::Stopped)] {
        let mut host = Packages::new(method, mode);
        let plan = host.plan(Channel::Snapshot).await;
        assert_eq!((plan.shared_running, plan.login_running), (mode == Mode::Shared, mode == Mode::Login));
        if plan.shared_running {
            assert_eq!(plan.sessions, Some(2));
            assert!(upgrade::apply(&mut host, &plan, false, &cancel, &mut |_| {}).await.is_err());
        }
        assert!(upgrade::apply(&mut host, &plan, true, &AtomicBool::new(true), &mut |_| {}).await.is_err());
        assert_eq!(host.transactions, 0);
        assert!(host.backups().is_empty());
        let mut previous = fs::File::open(host.dir.path().join("bin/rex")).unwrap();
        let after = upgrade::apply(&mut host, &plan, true, &cancel, &mut |_| {}).await.unwrap();
        assert_eq!(after.upgrade.activation(), Activation::Unverified);
        assert_eq!(after.upgrade.commit, SNAPSHOT);
        let mut previous_contents = String::new();
        previous.read_to_string(&mut previous_contents).unwrap();
        assert_eq!(previous_contents, program(Channel::Stable));
        let backup = &host.backups()[0];
        host.settings_unchanged(backup);
        assert_eq!(fs::read_to_string(backup.join(host.source_path())).unwrap(), host.source(Channel::Stable));
        let record = fs::read_to_string(backup.join("previous")).unwrap();
        assert_eq!(record, format!("{}\nstable\n1.0.1\n{STABLE}\n", method.name()));
        assert_eq!(after.upgrade.channel, Some(Channel::Snapshot));
        assert_eq!(after.facts.shared.active, mode == Mode::Shared);
        assert_eq!(after.facts.login.active, mode == Mode::Login);
        assert_eq!(after.facts.shared_socket.active, matches!(mode, Mode::Shared | Mode::Waiting));
        assert_eq!(after.facts.login_socket.active, mode == Mode::Login);

        // No state migration occurs in this fixture. Returning to the
        // previous package still needs a new plan and explicit consent.
        host.prepare(Channel::Stable);
        let back = host.plan(Channel::Stable).await;
        assert!(back.downgrade);
        assert!(upgrade::apply(&mut host, &back, false, &cancel, &mut |_| {}).await.is_err());
        assert_eq!(host.transactions, 1);
        assert_eq!(host.installed(), Channel::Snapshot);
        let restored = upgrade::apply(&mut host, &back, true, &cancel, &mut |_| {}).await.unwrap();
        assert_eq!(host.transactions, 2);
        assert_eq!(restored.upgrade.commit, STABLE);
        assert_eq!(restored.upgrade.channel, Some(Channel::Stable));
        assert_eq!(host.backups().len(), 2);
        for backup in host.backups() {
            host.settings_unchanged(&backup);
        }
        assert_eq!(fs::read_to_string(host.dir.path().join("state/changes")).unwrap(), "upgrade\ndowngrade\n");
    }
}

#[tokio::test]
#[ignore = "runs an interrupted transaction in a private unprivileged Bubblewrap filesystem"]
async fn a_service_replacement_or_failure_keeps_the_original_source_and_recovery_copy() {
    for (failure, method, mode) in [
        ("swap", Installation::Apt, Mode::Shared),
        ("swap-login", Installation::Apt, Mode::Login),
        ("deny", Installation::Dnf, Mode::Shared),
        ("wrong-build", Installation::Apt, Mode::Shared),
        ("wrong-commit", Installation::Dnf, Mode::Login),
    ] {
        let mut host = Packages::new(method, mode);
        let plan = host.plan(Channel::Snapshot).await;
        let state = host.dir.path().join("state");
        match failure {
            "wrong-build" => executable(&state.join("replacement"), &program(Channel::Stable)),
            "wrong-commit" => executable(&state.join("replacement"), &program(Channel::Snapshot).replace(SNAPSHOT, STABLE)),
            _ => write(&state.join(failure), "1"),
        }
        let failed = upgrade::apply(&mut host, &plan, true, &AtomicBool::new(false), &mut |_| {}).await.unwrap_err();
        assert_eq!(host.transactions, 1);
        assert_eq!(host.backups().len(), 1);
        let backup = &host.backups()[0];
        assert!(failed.why.contains(backup.file_name().unwrap().to_str().unwrap()), "{failed}");
        host.settings_unchanged(backup);
        assert_eq!(fs::read_to_string(host.dir.path().join(host.source_path())).unwrap(), host.source(Channel::Stable));
        if failure == "wrong-commit" {
            // The package manager replaced the executable. Report the
            // uncertain result without silently installing a second package.
            assert_eq!(fs::read_to_string(host.dir.path().join("bin/rex")).unwrap(), program(Channel::Snapshot).replace(SNAPSHOT, STABLE));
            assert_eq!(fs::read_to_string(state.join("changes")).unwrap(), "upgrade\n");
        } else {
            assert_eq!(host.installed(), Channel::Stable);
        }
        match failure {
            "swap" | "swap-login" => assert!(!state.join("changes").exists(), "service changed after package refresh"),
            "deny" => assert!(failed.why.contains("exit 42"), "{failed}"),
            _ => assert!(failed.why.contains("verifying the installed program"), "{failed}"),
        }
    }
}

#[tokio::test]
#[ignore = "checks package ownership in a private unprivileged Bubblewrap filesystem"]
async fn an_update_on_the_configured_channel_rechecks_who_owns_rex() {
    for method in [Installation::Apt, Installation::Dnf] {
        for after_install in [false, true] {
            let mut host = Packages::new(method, Mode::Login);
            // This host already follows the new suite. The older installed
            // executable is the last release from its previous suite.
            let repo = host.dir.path().join(host.source_path());
            let source = host.source(Channel::Snapshot);
            write(&repo, &source);
            let plan = look(&mut host, true).await.unwrap().update_plan(None).unwrap();
            assert_eq!(plan.candidate.channel, Channel::Snapshot);
            let state = host.dir.path().join("state");
            if after_install {
                write(&state.join("change-owner"), "1");
            } else {
                write(&state.join("owner"), "other");
            }
            let failed = upgrade::apply(&mut host, &plan, true, &AtomicBool::new(false), &mut |_| {}).await.unwrap_err();
            let backups = host.backups();
            assert_eq!(backups.len(), 1);
            assert_eq!(host.transactions, 1);
            assert!(failed.why.contains(backups[0].file_name().unwrap().to_str().unwrap()), "{failed}");
            host.settings_unchanged(&backups[0]);
            assert_eq!(fs::read_to_string(&repo).unwrap(), source);
            if after_install {
                assert!(failed.why.contains("verifying the installed program"), "{failed}");
                assert_eq!(host.installed(), Channel::Snapshot);
                assert_eq!(fs::read_to_string(state.join("changes")).unwrap(), "upgrade\n");
            } else {
                assert_eq!(host.installed(), Channel::Stable);
                assert!(!state.join("changes").exists());
            }
        }
    }
}

#[tokio::test]
#[ignore = "checks package service changes in a private unprivileged Bubblewrap filesystem"]
async fn a_successful_package_that_changes_a_service_or_socket_still_needs_review() {
    for (method, mode, change) in [(Installation::Apt, Mode::Waiting, "stop-socket"), (Installation::Dnf, Mode::Stopped, "start-login")] {
        let mut host = Packages::new(method, mode);
        let plan = host.plan(Channel::Snapshot).await;
        let state = host.dir.path().join("state");
        write(&state.join(change), "1");
        let failed = upgrade::apply(&mut host, &plan, true, &AtomicBool::new(false), &mut |_| {}).await.unwrap_err();
        assert_eq!(host.transactions, 1);
        assert_eq!(fs::read_to_string(state.join("changes")).unwrap(), "upgrade\n");
        assert_eq!(host.installed(), Channel::Snapshot);
        let backups = host.backups();
        assert_eq!(backups.len(), 1);
        assert!(failed.why.contains("services and sockets") && failed.why.contains(backups[0].file_name().unwrap().to_str().unwrap()), "{failed}");
        host.settings_unchanged(&backups[0]);
        assert_eq!(fs::read_to_string(backups[0].join(host.source_path())).unwrap(), host.source(Channel::Stable));
    }
}

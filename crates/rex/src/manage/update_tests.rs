use super::*;
use crate::tune::RexScope;
use std::{fs, path::Path, sync::atomic::AtomicBool};
use upgrade::{Activation, Candidate, Channel, Installation};

#[cfg(target_os = "linux")]
mod packages;

#[test]
fn an_active_build_needs_a_consistent_server_and_negotiated_revision() {
    let mut state = upgrade::Upgrade { version: "1.1.0-snapshot.3930".into(), commit: SNAPSHOT.into(), ..Default::default() };
    for (maximum, selected, expected) in [
        (75, 19, Activation::Active),
        (75, 75, Activation::Active),
        (75, 0, Activation::Unverified),
        (0, 0, Activation::Unverified),
        (69, 69, Activation::Unverified),
        (75, 76, Activation::Unverified),
    ] {
        state.running = Some(upgrade::Runtime { version: state.version.clone(), commit: state.commit.clone(), maximum, selected });
        assert_eq!(state.activation(), expected, "maximum {maximum}, selected {selected}");
    }
}

#[tokio::test]
async fn the_update_warning_covers_both_services_when_they_run_together() {
    let mut host = Machine { shared: true, sessions: 3, ..Default::default() };
    let mut server = look(&mut host, true).await.unwrap();
    let action = Action::ChangeChannel(Channel::Snapshot);
    let shared = action.what_on(&server, None);
    server.facts.shared.active = false;
    server.facts.login.active = true;
    let login = action.what_on(&server, None);
    server.facts.shared.active = true;
    let both = action.what_on(&server, None);
    assert!(shared.contains("every program") && shared.contains("3"));
    assert!(login.contains("Each account"));
    assert!(both.contains(&shared) && both.contains(&login));
    assert!(host.receipt.is_empty());
}

#[tokio::test]
async fn a_replaced_service_with_the_same_work_requires_fresh_confirmation() {
    struct Replaced(Machine<'static>, u64);
    impl Runner for Replaced {
        fn rex_scope(&self) -> Option<RexScope> {
            self.0.rex_scope()
        }

        async fn run(&mut self, root: bool, command: &str, said: &mut (dyn FnMut(&str) + Send)) -> Result<Ran, Failed> {
            let mut result = self.0.run(root, command, said).await?;
            if command.contains("ActiveEnterTimestampMonotonic") && !command.contains(" olo-rex-update ") {
                let service = if self.0.shared { "rex.service" } else { "rex-login-server.service" };
                let report = format!("began.{service}={}\nuptime=90.01\n", self.1);
                result.output.push_str(&report);
                result.stdout.push_str(&report);
            }
            Ok(result)
        }
    }

    for shared in [false, true] {
        let mut host = Replaced(Machine { shared, sessions: 3, ..Default::default() }, 3_000_001);
        let plan = look(&mut host, true).await.unwrap().update_plan(Some(Channel::Snapshot)).unwrap();
        host.1 += 1;
        let err = upgrade::apply(&mut host, &plan, true, &AtomicBool::new(false), &mut |_| {}).await.unwrap_err();
        assert!(err.why.contains("confirm again"), "{err}");
        assert!(host.0.receipt.is_empty());
    }
}

#[tokio::test]
async fn independently_restarted_login_accounts_report_only_the_remaining_older_build() {
    let mut host = Machine::default();
    let plan = look(&mut host, true).await.unwrap().update_plan(Some(Channel::Snapshot)).unwrap();
    let mut updated = upgrade::apply(&mut host, &plan, true, &AtomicBool::new(false), &mut |_| {}).await.unwrap();
    let status = format!("sessions.asked=1\nsessions=alice:1\nsessions=bo:2\nrunning=bo:{{\"rex_version\":\"1.0.1\",\"commit\":\"{STABLE}\",\"api_revision\":31}}\n");
    updated.add(&status);
    assert_eq!(updated.upgrade.pending_accounts().collect::<Vec<_>>(), ["alice", "bo"]);
    let activated = |name| format!("running={name}:{{\"rex_version\":\"1.1.0-snapshot.3930\",\"commit\":\"{SNAPSHOT}\",\"api_revision\":75}}\n");
    updated.upgrade.accounts.clear();
    updated.add(&status);
    updated.add(&activated("alice"));
    assert_eq!(updated.upgrade.pending_accounts().collect::<Vec<_>>(), ["bo"]);
    assert_eq!(updated.upgrade.activation(), Activation::Unverified, "an inventory is not a live endpoint");
    updated.upgrade.accounts.clear();
    updated.add(&activated("alice"));
    updated.add(&activated("bo"));
    assert_eq!(updated.upgrade.pending_accounts().count(), 0);
    for commit in ["short".to_owned(), "x".repeat(40)] {
        updated.add(&format!("running=other:{{\"rex_version\":\"1.0.1\",\"commit\":\"{commit}\",\"api_revision\":31}}\n"));
        assert_eq!(updated.upgrade.accounts.len(), 2);
        let invalid = upgrade::Runtime { version: "1.0.1".into(), commit: commit.clone(), maximum: 31, selected: 31 };
        assert_eq!(invalid.activation_against("1.0.1", &commit), Activation::Unverified);
    }
    assert_eq!(host.receipt.len(), 1);
}

/// Record any write reaching the SSH boundary. Reads describe a managed
/// machine whose package and personal copy can disagree.
#[derive(Default)]
struct Host {
    changes: Vec<String>,
}

impl Runner for Host {
    fn rex_scope(&self) -> Option<RexScope> {
        Some(RexScope::User)
    }

    async fn run(&mut self, _: bool, command: &str, _: &mut (dyn FnMut(&str) + Send)) -> Result<Ran, Failed> {
        let answer = if command.contains("uname -s") {
            "os=Linux\ndistro=ubuntu\nuser=root\nuid=0\nrex=/usr/bin/rex\nversion=rex 1.0.1\npackaged=1\nbare=1\nfetch=curl\n"
        } else if command.contains("ActiveEnterTimestampMonotonic") {
            "installed=1.0.1\ncandidate=1.0.0\n"
        } else if command.contains("install.sh") || command.contains("apt-get install") {
            self.changes.push(command.into());
            ""
        } else {
            ""
        };
        Ok(Ran { status: Some(0), output: answer.into(), stdout: answer.into(), ..Ran::default() })
    }
}

#[tokio::test]
async fn an_older_package_is_not_an_update() {
    let server = look(&mut Host::default(), false).await.unwrap();
    assert!(server.newer.is_none());
}

#[tokio::test]
async fn an_update_does_not_override_a_second_copy_of_rex() {
    let mut host = Host::default();
    let server = look(&mut host, false).await.unwrap();
    assert!(server.upgrade.blocked.as_deref().unwrap().contains("More than one"));
    assert!(act(&mut host, &server, &Action::Update, &mut |_| {}).await.is_err());
    assert!(host.changes.is_empty());
}

const STABLE: &str = "fd6318a2a8b1aeb29f554dc25d55aaaa8febbdb0";
const PREVIEW: &str = "7d21151e83b8e4add3ca8c690a676058c9d47a90";
const SNAPSHOT: &str = "bd39af3f1a26671e1a3581c77360bbeca6900d0e";

fn feed(channel: Channel, size: usize, sha: &str) -> String {
    let (version, commit) = match channel {
        Channel::Stable => ("1.0.1", STABLE),
        Channel::Preview => ("1.1.0-preview.4", PREVIEW),
        Channel::Snapshot => ("1.1.0-snapshot.3930", SNAPSHOT),
    };
    let name = channel.name();
    serde_json::json!({
        "schemaVersion":1, "product":"rex", "channel":name, "version":version, "commit":commit,
        "artifacts":[{
            "os":"linux", "arch":"amd64", "filename":"rex-linux-amd64.tar.gz", "size":size, "sha256":sha,
            "downloadUrl":format!("https://blob.superlogical.com/download/rex/{name}/{commit}/rex-linux-amd64.tar.gz")
        }]
    })
    .to_string()
}

#[test]
fn verified_manifest_must_match_this_system_channel_and_source() {
    for (channel, revision) in [(Channel::Stable, 31), (Channel::Preview, 69), (Channel::Snapshot, 75)] {
        let body = feed(channel, 1300, &"1".repeat(64));
        let candidate = Candidate::read(channel, "x86_64", &body).unwrap();
        assert_eq!(candidate.api(), Some(revision));
        assert_eq!(candidate, Candidate::read(channel, "amd64", &body).unwrap());
        assert!(Candidate::read(channel, "aarch64", &body).is_none());
        assert!(Candidate::read(channel, "amd64", &body.replace("https:", "http:")).is_none());
        assert!(Candidate::read(channel, "amd64", &feed(channel, 1300, "1234")).is_none());
        assert!(Candidate::read(channel, "amd64", &feed(channel, 0, &"a".repeat(64))).is_none());
    }
    let stable = feed(Channel::Stable, 1300, &"1".repeat(64));
    assert!(Candidate::read(Channel::Preview, "amd64", &stable).is_none());
    let other = stable.replace(STABLE, &"a".repeat(40));
    assert_eq!(Candidate::read(Channel::Stable, "amd64", &other).unwrap().api(), None);
}

#[test]
fn ordering_uses_the_package_spelling_and_the_build_number() {
    assert!(upgrade::newer("1.1.0~alpha.9-1", "1.1.0~alpha.10-1"));
    assert!(upgrade::newer("1.1.0~alpha.3930", "1.1.0~preview.4"));
    assert!(upgrade::newer("1.1.0-preview.4", "1.1.0"));
    assert!(!upgrade::newer("1.1.0~preview.4-1", "1.1.0~alpha.3930-1"));
    assert!(!upgrade::newer("1.1.0~alpha.3930", "1.1.0-snapshot.3930"));
    assert!(!upgrade::newer("1.0.1", "unknown"));
}

/// A managed Linux host. Only the personal installation executes a
/// transaction, with a private home, tools and release archive.
#[derive(Default)]
struct Machine<'a> {
    home: Option<&'a Path>,
    rpm: bool,
    shared: bool,
    before: Option<Channel>,
    sessions: usize,
    changed: bool,
    deny: bool,
    lost: bool,
    stale: bool,
    receipt: Vec<String>,
    size: usize,
    sha: String,
}

impl Machine<'_> {
    fn package(&self) -> (Channel, &'static str, &'static str, String) {
        let channel = if self.changed && !self.stale { Channel::Snapshot } else { self.before.unwrap_or_default() };
        let (version, commit, package) = match channel {
            Channel::Stable => ("1.0.1", STABLE, "1.0.1"),
            Channel::Preview => ("1.1.0-preview.4", PREVIEW, "1.1.0~preview.4"),
            Channel::Snapshot => ("1.1.0-snapshot.3930", SNAPSHOT, "1.1.0~alpha.3930"),
        };
        (channel, version, commit, format!("{package}{}", if self.rpm { "-1" } else { "" }))
    }

    fn facts(&self, root: bool) -> String {
        let account = if root { "user=root\nuid=0" } else { "user=alice\nuid=1000" };
        let distro = if self.rpm { "fedora" } else { "ubuntu" };
        let mut result = format!("os=Linux\ndistro={distro}\narchitecture=x86_64\n{account}\nfetch=curl\n");
        if let Some(home) = self.home {
            let path = home.join(".local/bin/rex");
            if !root && path.exists() {
                let got = std::process::Command::new(&path).env_clear().arg("version").output().unwrap();
                assert!(got.status.success());
                let report = String::from_utf8(got.stdout).unwrap();
                let (version, commit) = report.trim().split_once("\ncommit: ").unwrap();
                result.push_str(&format!("personal=1\nrex={}\nversion={version}\ncommit={commit}\n", path.display()));
            }
        } else {
            let (channel, version, commit, _) = self.package();
            let active = if self.shared { "rex.service" } else { "rex-login-server.service" };
            result.push_str(&format!(
                "packaged=1\nrex=/usr/bin/rex\nversion=rex {version}\ncommit={commit}\nrepository_channel={}\nrepository_hash={}\nunit.{active}=active,enabled\nunit.rex.socket=active,enabled\n",
                channel.name(),
                "9".repeat(64)
            ));
        }
        result
    }
}

impl Runner for Machine<'_> {
    fn rex_scope(&self) -> Option<RexScope> {
        Some(if self.shared { RexScope::Shared } else { RexScope::User })
    }

    async fn run(&mut self, root: bool, command: &str, said: &mut (dyn FnMut(&str) + Send)) -> Result<Ran, Failed> {
        let mut status = Some(0);
        let answer = if command.contains(" olo-rex-update ") {
            self.receipt.push(command.into());
            if let Some(home) = self.home {
                assert!(!root && command.contains(" olo-rex-update --user "));
                let got = std::process::Command::new("/bin/sh").args(["-c", command]).env_clear().current_dir(home).env("HOME", home).env("PATH", home.join("tools")).output().unwrap();
                status = got.status.code().map(|n| n as u32);
                let lines = String::from_utf8(got.stdout).unwrap();
                for line in lines.lines() {
                    said(line);
                }
                lines
            } else {
                assert!(root);
                said("olo-rex:install");
                said("secret in package output");
                if self.lost {
                    return Err("secret from the connection".to_owned().into());
                } else if self.deny {
                    status = Some(17);
                } else {
                    self.changed = true;
                }
                String::new()
            }
        } else if command.contains("uname -s") {
            self.facts(root)
        } else if command.contains("ActiveEnterTimestampMonotonic") {
            let mut answer = format!("sessions.asked=1\nsessions=rex:{}\nrunning=alice:{{\"rex_version\":\"1.0.1\",\"commit\":\"{STABLE}\",\"api_revision\":31}}\n", self.sessions);
            if self.home.is_none() {
                let (_, _, _, installed) = self.package();
                answer.push_str(&format!("checked=1\ninstalled={installed}\ncandidate={installed}\n"));
            }
            answer
        } else if command.contains("https://blob.superlogical.com/api/releases/rex/") {
            let channel = Channel::ALL.into_iter().find(|c| command.ends_with(c.name())).unwrap();
            feed(channel, self.size.max(1), &if self.sha.is_empty() { "a".repeat(64) } else { self.sha.clone() })
        } else {
            String::new()
        };
        Ok(Ran { status, stdout: answer.clone(), output: answer, ..Ran::default() })
    }
}

#[tokio::test]
async fn a_published_release_waits_for_the_same_candidate_in_the_package_index() {
    struct Index {
        host: Machine<'static>,
        candidate: Option<u32>,
    }
    impl Runner for Index {
        fn rex_scope(&self) -> Option<RexScope> {
            self.host.rex_scope()
        }

        async fn run(&mut self, root: bool, command: &str, said: &mut (dyn FnMut(&str) + Send)) -> Result<Ran, Failed> {
            let mut reply = self.host.run(root, command, said).await?;
            if command.contains("uname -s") {
                let previous = upgrade::verified_build("1.1.0-snapshot.3927").unwrap().0;
                reply.stdout = reply.stdout.replace(SNAPSHOT, previous).replace("snapshot.3930", "snapshot.3927");
            } else if command.contains("ActiveEnterTimestampMonotonic") && !command.contains(" olo-rex-update ") {
                let package = |n| format!("1.1.0~alpha.{n}{}", if self.host.rpm { "-1" } else { "" });
                let next = self.candidate.map(package).unwrap_or_else(|| "(none)".into());
                reply.stdout = format!("checked=1\ninstalled={}\ncandidate={next}\n", package(3927));
            }
            reply.output.clone_from(&reply.stdout);
            Ok(reply)
        }
    }
    for rpm in [false, true] {
        let mut runner = Index { host: Machine { rpm, before: Some(Channel::Snapshot), ..Default::default() }, candidate: Some(3930) };
        let ready = look(&mut runner, true).await.unwrap();
        let plan = ready.update_plan(None).unwrap();
        assert!(ready.checked && ready.newer.is_some());
        assert_eq!(plan.candidate.commit, SNAPSHOT);
        for candidate in [Some(3927), None, Some(3926), Some(3929), Some(3931)] {
            runner.candidate = candidate;
            let state = look(&mut runner, true).await.unwrap();
            assert!(!state.checked && state.newer.is_none(), "rpm={rpm} candidate={candidate:?}");
            assert!(state.update_plan(None).is_err());
            assert!(state.update_plan(Some(Channel::Stable)).unwrap().downgrade);
            assert!(upgrade::apply(&mut runner, &plan, true, &AtomicBool::new(false), &mut |_| {}).await.is_err());
            assert!(runner.host.receipt.is_empty());
        }
    }
}

#[tokio::test]
async fn only_a_confirmed_package_can_replace_the_active_shared_server() {
    for rpm in [false, true] {
        let mut host = Machine { shared: true, sessions: 3, rpm, ..Default::default() };
        let server = look(&mut host, true).await.unwrap();
        assert!(server.update_plan(None).is_err());
        let action = Action::ChangeChannel(Channel::Snapshot);
        let plan = action.update_plan(&server).unwrap();
        assert_eq!(plan.method, if rpm { Installation::Dnf } else { Installation::Apt });
        assert_eq!(plan.sessions, Some(3));
        assert!(plan.shared_running && plan.impact().contains("every program"));
        assert!(act(&mut host, &server, &action, &mut |_| {}).await.is_err());
        let cancel = AtomicBool::new(false);
        host.sessions += 1;
        assert!(upgrade::apply(&mut host, &plan, true, &cancel, &mut |_| {}).await.is_err());
        host.sessions -= 1;
        host.sha = "f".repeat(64);
        assert!(upgrade::apply(&mut host, &plan, true, &cancel, &mut |_| {}).await.is_err());
        host.sha.clear();
        assert!(upgrade::apply(&mut host, &plan, true, &AtomicBool::new(true), &mut |_| {}).await.is_err());
        assert!(host.receipt.is_empty());
        let after = upgrade::apply(&mut host, &plan, true, &cancel, &mut |_| {}).await.unwrap();
        let command = host.receipt.pop().unwrap();
        assert!(host.receipt.is_empty());
        assert!(command.contains(if rpm { "DNF stable snapshot" } else { "APT stable snapshot" }));
        let package = if rpm { "1.1.0~alpha.3930-1" } else { "1.1.0~alpha.3930" };
        assert!(command.contains(&format!(" {} ", shell_word(package))));
        assert_eq!(after.upgrade.channel, Some(Channel::Snapshot));
        assert_eq!(after.upgrade.activation(), Activation::Unverified);
        assert_eq!(after.upgrade.accounts[0].1.maximum, 31);
        assert!(after.upgrade.recovery.as_deref().unwrap().starts_with("/var/backups/olo-rex/"));
    }
}

#[tokio::test]
async fn a_server_update_keeps_the_approved_route_account_and_service_scope() {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Change {
        Address,
        Account,
        Scope,
        Unmanaged,
    }

    struct Fixture {
        host: Machine<'static>,
        change: Option<Change>,
        after_submission: bool,
    }

    impl Fixture {
        fn changed(&self, what: Change) -> bool {
            self.change == Some(what) && self.host.changed == self.after_submission
        }
    }

    impl Runner for Fixture {
        fn management_address(&self) -> String {
            if self.changed(Change::Address) { "second.invalid".into() } else { "first.invalid".into() }
        }

        fn rex_scope(&self) -> Option<RexScope> {
            if self.changed(Change::Unmanaged) {
                None
            } else if self.changed(Change::Scope) {
                Some(RexScope::Shared)
            } else {
                Some(RexScope::User)
            }
        }

        async fn run(&mut self, root: bool, command: &str, said: &mut (dyn FnMut(&str) + Send)) -> Result<Ran, Failed> {
            assert!(self.host.home.is_none());
            let mut answer = self.host.run(root, command, said).await?;
            if !root && self.changed(Change::Account) && command.contains("uname -s") {
                answer.stdout = answer.stdout.replace("user=alice\n", "user=other\n");
                answer.output.clone_from(&answer.stdout);
            }
            Ok(answer)
        }
    }

    for change in [Change::Address, Change::Account, Change::Scope, Change::Unmanaged] {
        for after_submission in [false, true] {
            let mut fixture = Fixture { host: Machine::default(), change: None, after_submission };
            let plan = look(&mut fixture, true).await.unwrap().update_plan(Some(Channel::Snapshot)).unwrap();
            fixture.change = Some(change);
            let failure = upgrade::apply(&mut fixture, &plan, true, &AtomicBool::new(false), &mut |_| {}).await.unwrap_err();
            assert_eq!(fixture.host.receipt.len(), usize::from(after_submission), "{change:?}");
            assert_eq!(fixture.host.changed, after_submission, "{change:?}");
            if after_submission {
                assert!(failure.why.contains("confirmed installation") && failure.why.contains("/var/backups/olo-rex/"), "{change:?}: {failure}");
            } else if change == Change::Unmanaged {
                assert!(failure.why.contains("administrator"), "{failure}");
            } else {
                assert!(failure.why.contains("confirm again"), "{change:?}: {failure}");
            }
        }
    }
}

#[tokio::test]
async fn cancelling_an_update_before_submission_differs_from_closing_it_during_installation() {
    use std::sync::atomic::Ordering;

    for stage in [upgrade::CHECKING, "Preparing the update…", "Installing Rex…"] {
        let mut host = Machine { shared: true, sessions: 2, ..Default::default() };
        let plan = look(&mut host, true).await.unwrap().update_plan(Some(Channel::Snapshot)).unwrap();
        let cancel = AtomicBool::new(false);
        let result = upgrade::apply(&mut host, &plan, true, &cancel, &mut |line| {
            if line == stage {
                cancel.store(true, Ordering::Release);
            }
        })
        .await;
        assert!(cancel.load(Ordering::Acquire), "{stage}");
        if stage == "Installing Rex…" {
            let after = result.unwrap();
            assert_eq!(host.receipt.len(), 1);
            assert_eq!(after.upgrade.commit, SNAPSHOT);
            assert_eq!(after.upgrade.activation(), Activation::Unverified);
            assert!(after.upgrade.recovery.is_some());
        } else {
            assert_eq!(result.unwrap_err().why, upgrade::CANCELLED);
            assert!(!host.changed && host.receipt.is_empty());
        }
    }
}

#[tokio::test]
async fn preview_to_snapshot_is_a_downgrade_even_with_a_higher_api() {
    let mut host = Machine { before: Some(Channel::Preview), ..Default::default() };
    let server = look(&mut host, true).await.unwrap();
    let plan = server.update_plan(Some(Channel::Snapshot)).unwrap();
    assert!(!plan.shared_running && plan.login_running && plan.downgrade);
    assert!(plan.impact().contains("login service"));
    assert!(upgrade::apply(&mut host, &plan, false, &AtomicBool::new(false), &mut |_| {}).await.is_err());
    assert!(host.receipt.is_empty());
}

#[tokio::test]
async fn an_interrupted_or_unverified_package_transaction_never_retries() {
    for (deny, lost, expected) in [(true, false, "exit 17"), (false, true, "may still be running"), (false, false, "installed package, services and sockets")] {
        let mut host = Machine { deny, lost, stale: true, ..Default::default() };
        let plan = look(&mut host, true).await.unwrap().update_plan(Some(Channel::Snapshot)).unwrap();
        let mut messages = Vec::new();
        let failure = upgrade::apply(&mut host, &plan, true, &AtomicBool::new(false), &mut |line| messages.push(line.to_owned())).await.unwrap_err();
        assert!(failure.why.contains(expected) && failure.why.contains("/var/backups/olo-rex/"), "{failure}");
        assert!(!failure.why.contains("secret"));
        assert!(messages.iter().all(|line| !line.contains("secret")));
        assert_eq!(host.receipt.len(), 1);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn ssh_version_reader_rejects_partial_oversized_or_ambiguous_reports() {
    use std::os::unix::fs::PermissionsExt;

    let scratch = crate::script_dir();
    let binary = scratch.path().join("rex");
    let read = |body: &str| {
        fs::write(&binary, format!("#!/bin/sh\n[ \"$1\" = version ] || exit 9\n{body}\n")).unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
        let probe = concat!(include_str!("version.sh"), "\nrex_build \"$1\" || exit 1\nprintf '%s\\n%s\\n' \"$rex_release\" \"$rex_commit\"");
        std::process::Command::new("/bin/sh").env_clear().env("PATH", "/usr/bin:/bin").args(["-c", probe, "probe"]).arg(&binary).output().unwrap()
    };

    let report = format!("rex 1.0.1\ncommit: {STABLE}\n");
    let print = format!("printf '%s' '{report}'");
    let room = 65536 - report.len();
    let exact = read(&format!("{print}\nprintf '%{room}s' ''"));
    assert!(exact.status.success());
    assert_eq!(exact.stdout, format!("rex 1.0.1\n{STABLE}\n").as_bytes());
    for body in [
        format!("{print}\nprintf '%{}s' ''", room + 1),
        format!("{print}\nprintf '\\000'"),
        format!("{print}\necho 'commit: {STABLE}'"),
        format!("{print}\nexit 7"),
        print.replace(STABLE, "a"),
        print.replace(STABLE, &"x".repeat(40)),
    ] {
        let rejected = read(&body);
        assert!(!rejected.status.success());
        assert!(rejected.stdout.is_empty());
    }
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "runs the five-second managed host deadline"]
fn ssh_version_deadline_includes_waiting_for_the_program_to_exit() {
    let command = concat!(include_str!("version.sh"), "\nrex_report /bin/sh -c 'printf partial; exec 1>&-; exec /usr/bin/sleep 20'");
    let result = std::process::Command::new("/bin/sh").env_clear().env("PATH", "/usr/bin:/bin").args(["-c", command]).output().unwrap();
    assert!(!result.status.success());
    assert!(result.stdout.is_empty());
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn personal_install_and_update_verify_the_archive_without_starting_a_service() {
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn executable(path: &Path, program: &str) {
        fs::write(path, program).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    let scratch = crate::script_dir();
    let home = scratch.path();
    let tools = home.join("tools");
    fs::create_dir(&tools).unwrap();
    for name in ["sh", "mkdir", "cp", "mktemp", "sha256sum", "cut", "chmod", "tar", "gzip", "wc", "head", "timeout", "tr", "sed", "grep", "rm", "ln", "mv"] {
        symlink(format!("/usr/bin/{name}"), tools.join(name)).unwrap();
    }
    executable(&tools.join("id"), "#!/bin/sh\necho 1000\n");
    executable(
        &tools.join("curl"),
        r#"#!/bin/sh
while [ "$1" != -o ]; do [ "$#" -gt 0 ] || exit 1; shift; done
cp "$HOME/release" "$2"
"#,
    );
    let mut host = Machine { home: Some(home), ..Default::default() };
    let target = home.join(".local/bin/rex");
    let settings = home.join(".config/rex/settings");
    fs::create_dir_all(settings.parent().unwrap()).unwrap();
    fs::write(&settings, "leave this intact").unwrap();
    let stage = |host: &mut Machine<'_>, program: &str| {
        let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast()));
        let mut header = tar::Header::new_gnu();
        header.set_size(program.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        tar.append_data(&mut header, "rex", program.as_bytes()).unwrap();
        let archive = tar.into_inner().unwrap().finish().unwrap();
        host.size = archive.len();
        host.sha = Sha256::digest(&archive).iter().map(|byte| format!("{byte:02x}")).collect();
        archive
    };
    let cancel = AtomicBool::new(false);
    for (version, commit, switch) in [("1.0.1", STABLE, None), ("1.1.0-snapshot.3930", SNAPSHOT, Some(Channel::Snapshot))] {
        let previous = fs::read(&target).ok();
        let program = format!("#!/bin/sh\n[ \"$1\" = version ] || exit 1\necho 'rex {version}'\necho 'commit: {commit}'\n");
        // The declared size and hash match these archives. A plausible prefix
        // alone must never replace the installed executable.
        if previous.is_some() {
            for bad in ["printf '%65536s' ''", "printf 'commit: \\n'", "printf 'rex 1.0.1\\n'", "exit 9"] {
                let archive = stage(&mut host, &format!("{program}{bad}\n"));
                fs::write(home.join("release"), archive).unwrap();
                let plan = look(&mut host, true).await.unwrap().update_plan(switch).unwrap();
                let failure = upgrade::apply(&mut host, &plan, true, &cancel, &mut |_| {}).await.unwrap_err();
                assert!(failure.why.contains("verifying the download"), "{failure}");
                assert_eq!(fs::read(&target).ok(), previous);
                assert_eq!(fs::read_to_string(&settings).unwrap(), "leave this intact");
            }
        }
        let archive = stage(&mut host, &program);
        let before = look(&mut host, true).await.unwrap();
        let plan = before.update_plan(switch).unwrap();
        assert_eq!(plan.method, Installation::User);
        assert_eq!(plan.candidate.channel, switch.unwrap_or(Channel::Stable));

        fs::write(home.join("release"), vec![0; archive.len()]).unwrap();
        let failed = upgrade::apply(&mut host, &plan, true, &cancel, &mut |_| {}).await.unwrap_err();
        assert!(failed.why.contains("verifying the download"), "{failed}");
        assert_eq!(fs::read(&target).ok(), previous);
        fs::write(home.join("release"), &archive).unwrap();
        let mut after = upgrade::apply(&mut host, &plan, true, &cancel, &mut |_| {}).await.unwrap();
        let backup = home.join(after.upgrade.recovery.as_deref().unwrap().strip_prefix("~/").unwrap());
        assert_eq!(fs::read(backup.join("rex")).ok(), previous);
        assert_eq!(fs::read_to_string(backup.join("config/settings")).unwrap(), "leave this intact");
        assert_eq!(fs::read_to_string(&settings).unwrap(), "leave this intact");
        assert_eq!(fs::read_to_string(&target).unwrap(), program);
        assert_eq!(after.upgrade.version, version);
        let mut running = after.upgrade.accounts[0].1.clone();
        running.selected = 19;
        after.upgrade.running = Some(running);
        assert_eq!(after.upgrade.activation(), if previous.is_some() { Activation::Pending } else { Activation::Active });
    }
}

#[tokio::test]
async fn a_standalone_install_keeps_its_scope_and_channel() {
    let old = "0be549e9f9f2537082dd3f0bd0832907e12d4f89";
    for personal in [true, false] {
        struct Standalone {
            personal: bool,
            old: &'static str,
        }
        impl Runner for Standalone {
            fn rex_scope(&self) -> Option<RexScope> {
                Some(RexScope::User)
            }
            async fn run(&mut self, root: bool, command: &str, _: &mut (dyn FnMut(&str) + Send)) -> Result<Ran, Failed> {
                let mut output = String::new();
                if command.contains("uname -s") {
                    let account = if root { "user=root\nuid=0" } else { "user=alice\nuid=1000" };
                    output = format!("os=Linux\ndistro=ubuntu\narchitecture=amd64\n{account}\nfetch=curl\n");
                    if !root || !self.personal {
                        let path = if self.personal { "personal=1\nrex=/home/alice/.local/bin/rex" } else { "bare=1\nrex=/usr/local/bin/rex" };
                        output.push_str(&format!("{path}\nversion=rex 1.1.0-snapshot.3927\ncommit={}\n", self.old));
                    }
                } else if command.ends_with("api/releases/rex/snapshot") {
                    assert_eq!(root, !self.personal);
                    output = feed(Channel::Snapshot, 1000, &"1".repeat(64));
                }
                Ok(Ran { status: Some(0), stdout: output.clone(), output, ..Ran::default() })
            }
        }
        let mut runner = Standalone { personal, old };
        let server = look(&mut runner, true).await.unwrap();
        let plan = server.update_plan(None).unwrap();
        assert_eq!(plan.method, if personal { Installation::User } else { Installation::Tarball });
        assert_eq!(plan.candidate.channel, Channel::Snapshot);
        assert_eq!(plan.candidate.version, "1.1.0-snapshot.3930");
        assert_eq!(plan.candidate.api(), Some(75));
        assert!(!plan.downgrade && !plan.shared_running && !plan.login_running);
    }
}

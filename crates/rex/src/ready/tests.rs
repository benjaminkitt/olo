use super::*;

/// The look and each step's script, written to `OLO_REX_READY_OUT` for a
/// try on a host of a test's own (the rig's Fedora 44): `look.sh`,
/// `STEP.sh`, the identity A Person <person@example.org>.
#[test]
#[ignore = "writes the look and the steps' scripts for a try on a test host: OLO_REX_READY_OUT"]
fn the_scripts_for_a_test_host() {
    let Ok(out) = std::env::var("OLO_REX_READY_OUT") else { return };
    std::fs::write(format!("{out}/look.sh"), LOOK).unwrap();
    let who = ("A Person".to_owned(), "person@example.org".to_owned());
    for step in Step::ALL {
        std::fs::write(format!("{out}/{}.sh", step.id()), step.run(Some(&who), None).unwrap()).unwrap();
    }
}

/// A host with no git (a Fedora cloud image's): an administrator's
/// account there is said to be one (by its groups, sudo untried), and
/// the Git step installs git first, with sudo, by the system's own
/// package manager; where git is there nothing is installed.
#[test]
fn git_is_installed_with_sudo_where_the_host_has_none() {
    let fedora = Account::read("path yes\nhas-git no\nhas-curl yes\nadmin yes\n");
    assert!(!fedora.has_git && fedora.admin);
    assert!(!Account::read("has-git no\nadmin no\n").admin);
    assert!(LOOK.contains(r#"*" wheel "*|*" sudo "*|*" admin "*) echo "admin yes""#) && !LOOK.contains("sudo -n"), "the look never tries sudo");
    let who = ("A Person".to_owned(), "person@example.org".to_owned());
    let git = Step::Git.run(Some(&who), None).unwrap();
    let (install, set) = (git.find("if ! command -v git").unwrap(), git.find("git config --global user.name").unwrap());
    assert!(install < set, "{git}");
    assert!(git.contains("fedora) sudo -n dnf -y install git-core") && git.contains("apt-get -y -q install git"), "{git}");
    assert!(git.contains("needs sudo without a password"), "{git}");
}

#[test]
fn what_a_host_says_of_its_account_is_read() {
    let fresh = Account::read("path no\nclaude -\ncodex -\nagy -\nhas-git yes\ngit-name \ngit-email \nhas-curl yes\n");
    assert_eq!(fresh, Account { has_curl: true, has_git: true, ..Account::default() });
    let who = ("A Person".to_owned(), "person@example.org".to_owned());
    assert_eq!(fresh.left(Some(&who)), Step::ALL);
    // (Git's identity can't be given where this computer has none.)
    assert_eq!(fresh.left(None), [Step::Path, Step::Claude, Step::Codex, Step::Antigravity]);

    let ready = Account::read("path yes\nclaude 2.1.331 (Claude Code)\ncodex codex-cli 0.172.0\nagy 1.5.15\nhas-git yes\ngit-name A Person\ngit-email person@example.org\nhas-curl yes\n");
    assert_eq!((ready.claude.as_deref(), ready.codex.as_deref(), ready.antigravity.as_deref()), (Some("2.1.331"), Some("0.172.0"), Some("1.5.15")));
    assert_eq!(ready.has(Step::Git).as_deref(), Some("A Person <person@example.org>"));
    assert!(ready.left(Some(&who)).is_empty() && ready.path);
    // (A host whose git has another name is done: it isn't this computer's to change.)
    let other = Account::read("git-name Somebody Else\ngit-email else@example.org\nhas-git yes\n");
    assert!(other.done(Step::Git, Some(&who)));
    // (An agent that is there and says nothing of its version.)
    assert_eq!(Account::read("claude there\n").claude.as_deref(), Some("there"));
    // (A host that answers nothing: nothing is known to be there.)
    assert_eq!(Account::read(""), Account::default());
}

#[test]
fn the_steps_scripts_fetch_from_the_makers_and_quote_what_they_are_given() {
    let claude = Step::Claude.run(None, None).unwrap();
    assert!(claude.contains("curl -fsSL --retry 2 -o \"$f\" https://claude.ai/install.sh") && claude.contains("bash \"$f\" < /dev/null"));
    assert!(Step::Codex.run(None, None).unwrap().contains("https://chatgpt.com/codex/install.sh"));
    assert!(Step::Antigravity.run(None, None).unwrap().contains("https://antigravity.google/cli/install.sh"));
    // (From a folder of stand-ins, for Olo's tests.)
    assert!(Step::Codex.run(None, Some("http://127.0.0.1:27881/")).unwrap().contains(" http://127.0.0.1:27881/codex.sh\n"));
    // (Git's, with a name that a shell would take apart.)
    let who = ("Zoë O'Neil".to_owned(), "zoe@example.org".to_owned());
    let git = Step::Git.run(Some(&who), None).unwrap();
    assert!(git.contains("git config --global user.name 'Zoë O'\\''Neil'\n") && git.contains("git config --global user.email zoe@example.org\n"), "{git}");
    assert_eq!(Step::Git.run(None, None), None);
    for step in Step::ALL {
        assert_eq!(Step::of(step.id()), Some(step));
    }
}

#[test]
fn an_installers_line_is_said_plain() {
    assert_eq!(plain_line("\u{1b}[1;32m✔\u{1b}[0m Installed \u{1b}[2Kclaude 2.1.331  "), "✔ Installed claude 2.1.331");
    // (A bar drawn over itself: what it came to.)
    assert_eq!(plain_line("  10% ####\r  55% #########\r 100% ################"), "100% ################");
    assert_eq!(plain_line("Downloading…\r"), "Downloading…");
    assert_eq!(plain_line("\u{1b}[?25l\u{1b}[?25h"), "");
    assert_eq!(plain_line(""), "");
}

#[test]
fn this_computers_git_says_who_the_person_is() {
    let config = "[core]\n\teditor = vi\n[user]\n\tname = A Person\n\temail = \"person@example.org\" # mine\n[alias]\n\tname = not-this\n";
    assert_eq!(who_in(config), Some(("A Person".to_owned(), "person@example.org".to_owned())));
    assert_eq!(who_in("[User]\nemail=p@example.org\nname=P ; the short one\n"), Some(("P".to_owned(), "p@example.org".to_owned())));
    assert_eq!(who_in("[user]\n\tname = Only A Name\n"), None);
    assert_eq!(who_in(""), None);
}

/// Closing the SSH channel ends the setup script and its children.
#[tokio::test]
async fn a_script_let_go_of_ends_with_what_it_started() {
    use std::{process::Stdio, time::Duration};
    use tokio::{io::AsyncReadExt, process::Command, time::timeout};

    // The descendant waits on a separate pipe (fd 2). Closing stdin
    // cannot release it. It holds stdout open until it exits.
    let (read, _held_open) = std::io::pipe().unwrap();
    let script = "sh -c 'echo ready; read -r line <&2; echo survived' & wait";
    let mut child = Command::new("sh").arg("-c").arg(cancellable(script)).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(read).kill_on_drop(true).spawn().unwrap();
    let mut ready = [0; 6];
    timeout(Duration::from_secs(3), child.stdout.as_mut().unwrap().read_exact(&mut ready)).await.expect("the setup script's child did not start").unwrap();
    assert_eq!(&ready, b"ready\n");
    drop(child.stdin.take());
    let out = timeout(Duration::from_millis(1500), child.wait_with_output()).await.expect("the script or its child survived cancellation").unwrap();
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());

    // An open channel preserves the script's output and exit status.
    let mut kept = Command::new("sh").arg("-c").arg(cancellable("echo said; exit 3")).stdin(Stdio::piped()).stdout(Stdio::piped()).kill_on_drop(true).spawn().unwrap();
    let held = kept.stdin.take().unwrap();
    let out = timeout(Duration::from_secs(3), kept.wait_with_output()).await.expect("the setup script did not return its exit status").unwrap();
    drop(held);
    assert_eq!(out.status.code(), Some(3));
    assert_eq!(out.stdout, b"said\n");
}

/// The scripts against a real machine: a scratch home on this one
/// by default (`sh`), or whatever `OLO_READY_EXEC` says runs a
/// script given as its last argument (a container: `podman exec -i
/// NAME sh -c`). The path's step and git's, twice each (safe to run
/// again); the agents' installers only where `OLO_READY_AGENTS`
/// says to fetch them (hundreds of MB, from their makers').
#[test]
fn the_scripts_do_what_they_say_on_a_real_machine() {
    let scratch = crate::test_dir::new("ready-");
    let home = scratch.path().to_owned();
    let exec = std::env::var("OLO_READY_EXEC").ok();
    let run = |script: &str| -> (bool, String) {
        let mut command = match &exec {
            Some(exec) => {
                let mut words = exec.split_whitespace();
                let mut c = std::process::Command::new(words.next().unwrap());
                c.args(words);
                c
            }
            None => {
                let mut c = std::process::Command::new("sh");
                // Keep the developer's agents and Git identity out of the scratch account.
                c.arg("-c").current_dir(&home).env("HOME", &home).env("SHELL", "/bin/sh").env("PATH", "/usr/bin:/bin");
                c.env_remove("XDG_CONFIG_HOME").env_remove("GIT_CONFIG_GLOBAL").env("GIT_CONFIG_NOSYSTEM", "1");
                c
            }
        };
        let out = command.arg(script).output().unwrap();
        (out.status.success(), format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)))
    };
    let look = || Account::read(&run(LOOK).1);
    let who = ("Zoë O'Neil".to_owned(), "zoe@example.org".to_owned());

    let before = look();
    if exec.is_none() {
        assert!(before.has_git, "the local setup test needs Git in /usr/bin or /bin");
        assert!(!before.path && before.git.is_none(), "a scratch home: {before:?}");
    }
    for round in 0..2 {
        for step in [Step::Path, Step::Git] {
            let (ok, said) = run(&step.run(Some(&who), None).unwrap());
            assert!(ok, "{step:?}, round {round}: {said}");
        }
    }
    let after = look();
    assert!(after.path, "a sign-in's shell has ~/.local/bin: {after:?}");
    assert_eq!(after.git, Some(who.clone()));
    if exec.is_none() {
        // (Put once, however often it is run.)
        let profile = std::fs::read_to_string(home.join(".profile")).unwrap();
        assert_eq!(profile.matches("Olo: programs in ~/.local/bin").count(), 1, "{profile}");
    }
    if std::env::var_os("OLO_READY_AGENTS").is_some() {
        for step in [Step::Claude, Step::Codex, Step::Antigravity] {
            let (ok, said) = run(&step.run(None, None).unwrap());
            assert!(ok, "{step:?}: {}", said.lines().rev().take(12).collect::<Vec<_>>().join(" | "));
            assert!(look().done(step, None), "{step:?} is there after its installer: {:?}", look());
        }
        eprintln!("the agents there: {:?}", look());
    }
}

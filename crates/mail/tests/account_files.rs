//! A test can have its own Mail files while the desktop has connected accounts.

use olo_mail::{Account, Auth, Provider};
use std::process::Command;

#[test]
fn use_files_lists_only_the_fixture_accounts() {
    const CHILD: &str = "OLO_MAIL_ACCOUNT_LIST_CHILD";
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    if std::env::var_os(CHILD).is_some() {
        olo_mail::use_files(dir.join("mail.json"), dir.join("secrets"));
        let local = Account { provider: Provider::Gmail, address: "fixture@example.invalid".into() };
        olo_mail::save_accounts(std::slice::from_ref(&local)).unwrap();
        assert_eq!(olo_mail::accounts(), [local]);
        assert_eq!(olo_mail::watched(), [dir.join("mail.json"), dir.join("mail-imap.json")]);
        // Even a matching address must use the fixture's own saved password.
        for (provider, address) in [(Provider::Gmail, "google@example.invalid"), (Provider::Fastmail, "fastmail@example.invalid")] {
            let account = Account { provider, address: address.into() };
            olo_mail::keep_account_password(&account, "synthetic").unwrap();
            assert!(matches!(olo_mail::auth_of(&account), Ok(Auth::Password(value)) if value == "synthetic"));
        }
        return;
    }

    // Give the child a private desktop, first with default paths and then with
    // the same provider lists named in its environment.
    let config = dir.join(".config/olo");
    std::fs::create_dir_all(&config).unwrap();
    let google = config.join("google-accounts.json");
    let fastmail = config.join("fastmail-accounts.json");
    std::fs::write(&google, r#"[{"address":"google@example.invalid","services":["mail"],"scopes":["https://mail.google.com/"]}]"#).unwrap();
    std::fs::write(&fastmail, r#"[{"address":"fastmail@example.invalid","services":["mail"]}]"#).unwrap();
    for named in [false, true] {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", "use_files_lists_only_the_fixture_accounts"]).env_clear().env("HOME", dir).env("TMPDIR", dir).env(CHILD, "1");
        cmd.env("XDG_RUNTIME_DIR", dir).env("DBUS_SESSION_BUS_ADDRESS", format!("unix:path={}/absent", dir.display()));
        if named {
            cmd.env("OLO_MAIL_ACCOUNTS", dir.join("other.json")).env("OLO_GOOGLE_ACCOUNTS", &google).env("OLO_FASTMAIL_ACCOUNTS", &fastmail);
        }
        let out = cmd.output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success() && stdout.contains("1 passed"), "named={named}\n{stdout}\n{}", String::from_utf8_lossy(&out.stderr));
    }
}

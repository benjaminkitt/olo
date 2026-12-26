//! `pam_faillock` with a tally and settings of a test's own, never the
//! computer's: for the tests of Lock's password check and of the login
//! screen's.

use std::path::Path;

/// The `auth` rules of a login that asks for a password, has `check` (a
/// program that reads it on its input) say whether it is right, and locks
/// the account for ten minutes at the first wrong one. pam_faillock says so
/// before the next password is asked for, and refuses the right one too.
/// Its tally is a file named after the user in `dir`'s `tally`: the lock
/// ends when that is removed. None where pam_faillock isn't installed.
pub fn rules(dir: &Path, check: &Path) -> Option<Vec<String>> {
    let folders = ["/usr/lib/security", "/usr/lib64/security", "/lib/security", "/lib64/security", "/lib/x86_64-linux-gnu/security", "/lib/aarch64-linux-gnu/security"];
    if !folders.iter().any(|d| Path::new(d).join("pam_faillock.so").exists()) {
        eprintln!("pam_faillock isn't installed here: its lockout isn't checked");
        return None;
    }
    let (tally, conf) = (dir.join("tally"), dir.join("faillock.conf"));
    std::fs::create_dir(&tally).unwrap();
    std::fs::write(&conf, "").unwrap();
    let opts = format!("conf={} dir={} deny=1 unlock_time=600", conf.display(), tally.display());
    Some(vec![
        format!("auth required pam_faillock.so preauth {opts}"),
        // (A wrong password is PAM_AUTH_ERR, as pam_unix's.)
        format!("auth [success=2 default=ignore] pam_exec.so expose_authtok quiet {}", check.display()),
        format!("auth required pam_faillock.so authfail {opts}"),
        "auth requisite pam_deny.so".into(),
        format!("auth required pam_faillock.so authsucc {opts}"),
        "auth required pam_permit.so".into(),
    ])
}

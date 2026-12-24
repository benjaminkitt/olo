//! Remote Desktop before sign-in (design 4.11 of #152): enrolling the
//! person at the computer, the one part that needs an administrator.
//! `olo-doctor --remote-desktop-before-sign-in` asks for the password and
//! enrols them (Preferences runs it when “Allow connections before
//! sign-in” is ticked, and leaves the box unticked, saying nothing, when
//! it exits [`NOT_GIVEN`]); with `--status` it says who is enrolled.
//! Unticking needs no administrator: the person's service disables its
//! unit and removes its password's file.

use std::path::Path;

use crate::{fix::Step, helper};

/// The exit status when no administrator's password was given (the
/// prompt cancelled), as Preferences reads it.
pub const NOT_GIVEN: i32 = 3;

/// The account running this, by name and number.
fn me() -> (String, u32) {
    // SAFETY: getuid has no failure; getpwuid_r into a buffer of ours.
    unsafe {
        let uid = libc::getuid();
        let mut pw: libc::passwd = std::mem::zeroed();
        let mut out: *mut libc::passwd = std::ptr::null_mut();
        let mut buf = vec![0 as libc::c_char; 4096];
        let name = if libc::getpwuid_r(uid, &mut pw, buf.as_mut_ptr(), buf.len(), &mut out) == 0 && !out.is_null() {
            std::ffi::CStr::from_ptr(pw.pw_name).to_string_lossy().into_owned()
        } else {
            String::new()
        };
        (name, uid)
    }
}

/// `olo-doctor --remote-desktop-before-sign-in [--status]`; its exit
/// status.
pub fn from_the_command_line(args: &[String]) -> i32 {
    match args.first().map(String::as_str) {
        Some("--status") => {
            let who = olo_greet::remote::enrolled(Path::new("/"), true);
            println!("enrolled: {}", who.as_deref().unwrap_or("nobody"));
            0
        }
        None => {
            let (user, uid) = me();
            let steps = [Step::EnrolRemoteDesktop { root: "/".into(), user: user.clone(), uid }];
            match helper::run_as_root(&steps, &mut |text| println!("  {text}")) {
                Err(e) => {
                    eprintln!("olo-doctor: {e}");
                    return if e == helper::PASSWORD_NOT_GIVEN { NOT_GIVEN } else { 1 };
                }
                Ok(results) => {
                    if let Some(e) = results.into_iter().find_map(Result::err) {
                        eprintln!("olo-doctor: {e}");
                        return 1;
                    }
                }
            }
            println!("{user}'s Remote Desktop can answer before sign-in on this computer.");
            0
        }
        Some(word) => {
            eprintln!("olo-doctor: --remote-desktop-before-sign-in takes --status or nothing, not {word}");
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The step writes the file `olo-login` reads, in the form it reads
    /// (root's, so only an administrator changes it), and its undo puts
    /// back the person enrolled before. A path or a format the two
    /// disagree on fails it.
    #[test]
    fn enrolment_names_the_person_olo_login_hands_the_login_screen_to() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = tempfile::tempdir().unwrap();
        let path = olo_greet::remote::enrolled_path(root.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "alex\n").unwrap();
        let step = Step::EnrolRemoteDesktop { root: root.path().into(), user: "sam".into(), uid: 1001 };
        let ran = helper::run_steps_keeping(std::slice::from_ref(&step), &mut |_| {});
        assert!(ran.results.iter().all(Result::is_ok), "{:?}", ran.results);
        assert_eq!(olo_greet::remote::enrolled(root.path(), false).as_deref(), Some("sam"));
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o644);
        for r in helper::run_steps(&ran.undo) {
            r.unwrap();
        }
        assert_eq!(olo_greet::remote::enrolled(root.path(), false).as_deref(), Some("alex"));
        let bad = Step::EnrolRemoteDesktop { root: root.path().into(), user: "-rf".into(), uid: 1001 };
        assert!(helper::run_steps(&[bad]).iter().any(Result::is_err), "a name olo-login wouldn't read was written");
    }
}

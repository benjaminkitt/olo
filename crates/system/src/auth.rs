//! Checking a user's password through PAM, natively: libpam is loaded at
//! run time (only its runtime library is needed) and driven with a
//! conversation that answers the password prompt. Blocks (PAM sleeps on a
//! failure, two seconds by default): call it from a worker thread.
//!
//! The service is `olo-lock` if installed, else `password-auth`, a
//! password-only stack (fingerprints are read separately, over fprintd, so
//! a password never waits on the sensor), else `login`.

use std::{
    ffi::{CStr, CString, c_char, c_int, c_void},
    path::Path,
};

const PAM_SUCCESS: c_int = 0;
const PAM_BUF_ERR: c_int = 5;
const PAM_AUTH_ERR: c_int = 7;
const PAM_CONV_ERR: c_int = 19;
const PAM_PROMPT_ECHO_OFF: c_int = 1;
const PAM_PROMPT_ECHO_ON: c_int = 2;
const PAM_ERROR_MSG: c_int = 3;
const PAM_TEXT_INFO: c_int = 4;

#[repr(C)]
struct PamMessage {
    msg_style: c_int,
    msg: *const c_char,
}

#[repr(C)]
struct PamResponse {
    resp: *mut c_char,
    resp_retcode: c_int,
}

type ConvFn = unsafe extern "C" fn(c_int, *mut *const PamMessage, *mut *mut PamResponse, *mut c_void) -> c_int;

#[repr(C)]
struct PamConv {
    conv: ConvFn,
    appdata_ptr: *mut c_void,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthError {
    /// Wrong password (or account refused).
    Denied(String),
    /// Refused, and a PAM module of the stage that refused said something
    /// for the person (at most four messages of 200 characters, without
    /// control or direction marks).
    /// - `Said::Error`: its error message, why it refused (pam_nologin's
    ///   "System is going down", an account check's refusal): shown on
    ///   its own.
    /// - `Said::Notice`: a lockout's notices, as pam_faillock gives them
    ///   before the password is asked for ("The account is locked due to 3
    ///   failed logins. (10 minutes left to unlock)"), or with a wrong
    ///   password any given then ("Touch your device"): shown under the
    ///   program's own refusal, never instead of it, so a preamble can't
    ///   hide a wrong password and a lockout isn't taken for one. Another
    ///   refusal has PAM's own reason (`Denied`), which a preamble isn't.
    Told(Said, String),
    /// PAM couldn't be used at all.
    Unavailable(String),
}

/// What a module's words are ([`AuthError::Told`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Said {
    Error,
    Notice,
}

impl AuthError {
    /// What to show for a refusal: `refused` (the program's own words, in
    /// the person's language: "Incorrect password"), a module's error in
    /// its place, or its notices on the line under it.
    pub fn shown(&self, refused: &str) -> String {
        match self {
            AuthError::Told(Said::Error, said) => said.clone(),
            AuthError::Told(Said::Notice, said) => format!("{refused}\n{said}"),
            AuthError::Denied(_) | AuthError::Unavailable(_) => refused.to_owned(),
        }
    }
}

impl std::fmt::Display for AuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AuthError::Denied(m) | AuthError::Told(_, m) | AuthError::Unavailable(m) => f.write_str(m),
        }
    }
}

struct Answers<'a> {
    user: &'a CStr,
    password: &'a CStr,
    /// What the stage under way (`pam_authenticate`, then
    /// `pam_acct_mgmt`, each from nothing) had said for the person: its
    /// modules' error messages, and their notices (`PAM_TEXT_INFO`)
    /// given before the password was asked for. A notice after the
    /// password (a greeting, a password soon to expire) isn't why a
    /// check failed, and is left out.
    errors: std::cell::RefCell<Vec<String>>,
    notices: std::cell::RefCell<Vec<String>>,
    /// Stays set across the account check. A greeting after the password
    /// can come from either stage.
    asked: std::cell::Cell<bool>,
    /// The account is locked, as pam_faillock said before the password
    /// was asked for ([`says_locked`]).
    locked: std::cell::Cell<bool>,
}

unsafe extern "C" {
    /// A message in the language this process speaks, from glibc's
    /// catalogs (libintl is part of it).
    fn dgettext(domain: *const c_char, msgid: *const c_char) -> *mut c_char;
}

/// A message of PAM's in the language this process speaks: its modules look
/// it up in the same catalog.
fn in_pams_words(msgid: &CStr) -> String {
    // SAFETY: two terminated strings; the result is msgid or the catalog's
    // own string, which lives as long as the program.
    unsafe { CStr::from_ptr(dgettext(c"Linux-PAM".as_ptr(), msgid.as_ptr())) }.to_string_lossy().into_owned()
}

/// Whether `text` is PAM's own question for the password: "Password:", or as
/// PAM puts it in the language its modules speak here.
pub fn asks_password(text: &str) -> bool {
    let text = text.trim();
    text.trim_end_matches(':').eq_ignore_ascii_case("password") || text == in_pams_words(c"Password: ").trim()
}

/// Whether `text` is pam_faillock's word that the account is locked ("The
/// account is locked due to 3 failed logins.", or as an older release or
/// pam_tally2 put it), in the language its modules speak here. A stack that checks the password
/// after such a lockout refuses the right one too, and it is no wrong
/// password. (A lockout `silent` says nothing, and can't be told apart.)
/// The login screen's PAM (`olo-login`) asks this too.
pub fn says_locked(text: &str) -> bool {
    const LOCKED: [&CStr; 2] = [c"The account is locked due to %u failed logins.", c"Account locked due to %u failed logins"];
    let text = text.trim();
    LOCKED.iter().any(|msgid| {
        let format = in_pams_words(msgid);
        let Some((before, after)) = format.trim().split_once("%u") else { return false };
        text.strip_prefix(before).and_then(|t| t.strip_suffix(after)).is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    })
}

/// The most of a module's words kept: how many messages, and how long
/// each (a module's text is its own, of any length).
const MOST_SAID: usize = 4;
const MOST_CHARS: usize = 200;

/// Collapse whitespace and direction marks as we decode. Only the
/// part that fits needs a buffer, even for a long or malformed notice.
fn cleaned(text: &CStr) -> String {
    let chars = text.to_bytes().utf8_chunks().flat_map(|chunk| chunk.valid().chars().chain((!chunk.invalid().is_empty()).then_some(char::REPLACEMENT_CHARACTER)));
    let mut out = String::new();
    let mut space = false;
    let mut count = 0;
    for c in chars {
        if c.is_whitespace() || c.is_control() || matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}') {
            space = !out.is_empty();
            continue;
        }
        if count + usize::from(space) >= MOST_CHARS {
            if count == MOST_CHARS {
                out.pop();
            }
            out.push('…');
            break;
        }
        if space {
            out.push(' ');
            count += 1;
            space = false;
        }
        out.push(c);
        count += 1;
    }
    out
}

/// PAM frees the responses with free(), so they must come from malloc.
unsafe extern "C" fn converse(n: c_int, msgs: *mut *const PamMessage, resp: *mut *mut PamResponse, data: *mut c_void) -> c_int {
    if n <= 0 || msgs.is_null() || resp.is_null() || data.is_null() {
        return PAM_CONV_ERR;
    }
    // SAFETY: PAM hands us n messages and a slot for n responses; `data` is
    // the Answers we passed to pam_start, alive for the whole call.
    unsafe {
        let answers = &*(data as *const Answers);
        let out = libc::calloc(n as usize, std::mem::size_of::<PamResponse>()) as *mut PamResponse;
        if out.is_null() {
            return PAM_BUF_ERR;
        }
        for i in 0..n as usize {
            // Linux-PAM passes an array of pointers to messages.
            let m = *msgs.add(i);
            let reply = match (*m).msg_style {
                PAM_PROMPT_ECHO_OFF => {
                    answers.asked.set(true);
                    Some(answers.password)
                }
                PAM_PROMPT_ECHO_ON => Some(answers.user),
                // Words for the person that say why if refused.
                PAM_ERROR_MSG | PAM_TEXT_INFO if !(*m).msg.is_null() => {
                    if !answers.asked.get() && !answers.locked.get() && says_locked(&CStr::from_ptr((*m).msg).to_string_lossy()) {
                        answers.locked.set(true);
                        // (What came before it is no part of it.)
                        answers.notices.borrow_mut().clear();
                    }
                    let kept = match (*m).msg_style {
                        PAM_ERROR_MSG => Some(&answers.errors),
                        _ if !answers.asked.get() => Some(&answers.notices),
                        _ => None,
                    };
                    if let Some(kept) = kept
                        && kept.borrow().len() < MOST_SAID
                    {
                        let text = cleaned(CStr::from_ptr((*m).msg));
                        if !text.is_empty() {
                            kept.borrow_mut().push(text);
                        }
                    }
                    None
                }
                _ => None,
            };
            if let Some(text) = reply {
                (*out.add(i)).resp = libc::strdup(text.as_ptr());
            }
        }
        *resp = out;
    }
    PAM_SUCCESS
}

struct Pam {
    lib: libloading::Library,
}

type StartFn = unsafe extern "C" fn(*const c_char, *const c_char, *const PamConv, *mut *mut c_void) -> c_int;
type StartConfdirFn = unsafe extern "C" fn(*const c_char, *const c_char, *const PamConv, *const c_char, *mut *mut c_void) -> c_int;
type HandleFn = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
type StrErrorFn = unsafe extern "C" fn(*mut c_void, c_int) -> *const c_char;

impl Pam {
    fn load() -> Result<Pam, AuthError> {
        // SAFETY: loading the system's libpam runs no foreign initialisers
        // beyond its own.
        let lib = unsafe { libloading::Library::new("libpam.so.0") }.map_err(|e| AuthError::Unavailable(format!("libpam: {e}")))?;
        Ok(Pam { lib })
    }

    fn sym<T: Copy>(&self, name: &[u8]) -> Result<T, AuthError> {
        // SAFETY: each name is looked up with its documented C signature.
        unsafe { self.lib.get::<T>(name).map(|s| *s) }.map_err(|e| AuthError::Unavailable(format!("libpam: {e}")))
    }
}

pub fn service() -> &'static str {
    for s in ["olo-lock", "password-auth"] {
        if Path::new("/etc/pam.d").join(s).exists() || Path::new("/usr/lib/pam.d").join(s).exists() {
            return s;
        }
    }
    "login"
}

/// Check `password` for `user`. Ok means PAM authenticated the user and
/// their account is usable.
pub fn check_password(user: &str, password: &str) -> Result<(), AuthError> {
    try_password(user, password).map_err(|r| r.error)
}

/// A password check that refused ([`try_password`]): why, and whether
/// the password itself was wrong.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub error: AuthError,
    /// The password was asked for and PAM found it wrong
    /// (`pam_authenticate` failing with `PAM_AUTH_ERR`). Not an account
    /// refused after the right password, nor a lockout or a refusal
    /// before the password was asked for, nor PAM unusable: Remote
    /// Desktop counts only wrong passwords against a device.
    pub wrong_password: bool,
}

/// [`check_password`], saying whether a refusal was a wrong password.
pub fn try_password(user: &str, password: &str) -> Result<(), Refusal> {
    // Debug builds only: a private PAM service for automated lock-screen
    // tests (OLO_PAM_CONFDIR holding OLO_PAM_SERVICE).
    #[cfg(debug_assertions)]
    if let (Some(dir), Ok(svc)) = (std::env::var_os("OLO_PAM_CONFDIR"), std::env::var("OLO_PAM_SERVICE")) {
        return attempt(&svc, Some(Path::new(&dir)), user, password);
    }
    attempt(service(), None, user, password)
}

#[cfg(test)]
fn check(service: &str, confdir: Option<&Path>, user: &str, password: &str) -> Result<(), AuthError> {
    attempt(service, confdir, user, password).map_err(|r| r.error)
}

/// With `confdir`, the service is read from there instead of /etc/pam.d
/// (`pam_start_confdir`, for tests).
fn attempt(service: &str, confdir: Option<&Path>, user: &str, password: &str) -> Result<(), Refusal> {
    let not_wrong = |error: AuthError| Refusal { error, wrong_password: false };
    let pam = Pam::load().map_err(not_wrong)?;
    let authenticate: HandleFn = pam.sym(b"pam_authenticate\0").map_err(not_wrong)?;
    let acct_mgmt: HandleFn = pam.sym(b"pam_acct_mgmt\0").map_err(not_wrong)?;
    let end: HandleFn = pam.sym(b"pam_end\0").map_err(not_wrong)?;
    let strerror: StrErrorFn = pam.sym(b"pam_strerror\0").map_err(not_wrong)?;

    // (A password with a NUL in it is no one's.)
    let bad = |wrong_password| move |_| Refusal { error: AuthError::Denied("Invalid characters".into()), wrong_password };
    let (c_user, c_pass, c_service) = (CString::new(user).map_err(bad(false))?, CString::new(password).map_err(bad(true))?, CString::new(service).map_err(bad(false))?);
    let answers = Answers { user: &c_user, password: &c_pass, errors: Default::default(), notices: Default::default(), asked: Default::default(), locked: Default::default() };
    let conv = PamConv { conv: converse, appdata_ptr: &answers as *const Answers as *mut c_void };
    let mut handle: *mut c_void = std::ptr::null_mut();
    // SAFETY: the strings, conversation and answers outlive the handle,
    // which pam_end releases on every path.
    unsafe {
        let r = match confdir {
            None => pam.sym::<StartFn>(b"pam_start\0").map_err(not_wrong)?(c_service.as_ptr(), c_user.as_ptr(), &conv, &mut handle),
            Some(dir) => {
                let dir = CString::new(dir.as_os_str().as_encoded_bytes()).map_err(bad(false))?;
                pam.sym::<StartConfdirFn>(b"pam_start_confdir\0").map_err(not_wrong)?(c_service.as_ptr(), c_user.as_ptr(), &conv, dir.as_ptr(), &mut handle)
            }
        };
        if r != PAM_SUCCESS || handle.is_null() {
            return Err(not_wrong(AuthError::Unavailable(format!("pam_start failed ({r})"))));
        }
        let mut r = authenticate(handle, 0);
        let wrong_password = r == PAM_AUTH_ERR && answers.asked.get() && !answers.locked.get();
        if r == PAM_SUCCESS {
            // Only the account check can explain an account refusal.
            answers.errors.borrow_mut().clear();
            answers.notices.borrow_mut().clear();
            answers.locked.set(false);
            r = acct_mgmt(handle, 0);
        }
        let message = if r == PAM_SUCCESS {
            String::new()
        } else {
            let p = strerror(handle, r);
            if p.is_null() { format!("error {r}") } else { CStr::from_ptr(p).to_string_lossy().into_owned() }
        };
        end(handle, r);
        if r == PAM_SUCCESS {
            return Ok(());
        }
        // The refusing stage's error first. Its notices only where it gave
        // none, and they are a lockout's or the password was wrong: a
        // preamble doesn't say why anything else was refused.
        let (errors, notices) = (answers.errors.borrow().join(" "), answers.notices.borrow().join(" "));
        let error = if !errors.is_empty() {
            AuthError::Told(Said::Error, errors)
        } else if !notices.is_empty() && (wrong_password || answers.locked.get()) {
            AuthError::Told(Said::Notice, notices)
        } else {
            AuthError::Denied(message)
        };
        Err(Refusal { error, wrong_password })
    }
}

/// The user running this process. (Its own copy of the entry, whatever
/// thread asks: [`crate::accounts::passwd`].)
pub fn current_user() -> Option<String> {
    // SAFETY: getuid has no preconditions.
    crate::accounts::passwd(crate::accounts::Key::Uid(unsafe { libc::getuid() }))?.name
}

/// The user's full name from the GECOS field, if set. (Its own copy of
/// the entry, whatever thread asks: [`crate::accounts::passwd`].)
pub fn full_name(user: &str) -> Option<String> {
    let c = CString::new(user).ok()?;
    let gecos = crate::accounts::passwd(crate::accounts::Key::Name(&c))?.gecos?;
    let name = gecos.split(',').next().unwrap_or("").trim().to_owned();
    (!name.is_empty()).then_some(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A wrong password is refused (and PAM's delay is paid once).
    #[test]
    #[ignore]
    fn live_wrong_password() {
        let user = current_user().unwrap();
        let r = check_password(&user, "definitely not the password");
        eprintln!("service {}: {r:?}", service());
        // (A lockout of the host's pam_faillock says so.)
        assert!(matches!(r, Err(AuthError::Denied(_) | AuthError::Told(..))));
    }

    /// The whole conversation, against private services: one that checks
    /// the password the module was asked for, one that refuses.
    #[test]
    fn conversation_with_private_services() {
        let scratch = crate::test_dir::new("pam-");
        let dir = scratch.path();
        std::fs::write(dir.join("allow"), "auth required pam_permit.so\naccount required pam_permit.so\n").unwrap();
        std::fs::write(dir.join("deny"), "auth required pam_deny.so\naccount required pam_permit.so\n").unwrap();
        // pam_exec asks for the password through our conversation and
        // pipes it to a script that knows the right one.
        let script = dir.join("check.sh");
        std::fs::write(&script, "#!/bin/sh\nread -r p\n[ \"$p\" = \"open sesame\" ]\n").unwrap();
        std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        std::fs::write(dir.join("exec"), format!("auth required pam_exec.so expose_authtok quiet {}\naccount required pam_permit.so\n", script.display())).unwrap();
        let user = current_user().unwrap();
        assert_eq!(check("allow", Some(dir), &user, "pw"), Ok(()));
        assert!(matches!(check("deny", Some(dir), &user, "pw"), Err(AuthError::Denied(_))));
        assert!(matches!(check("allow", Some(dir), &user, "nul\0inside"), Err(AuthError::Denied(_))));
        assert_eq!(check("exec", Some(dir), &user, "open sesame"), Ok(()));
        assert!(matches!(check("exec", Some(dir), &user, "open sesame!"), Err(AuthError::Denied(_))));
        // Notices and errors from modules, as pam_exec prints them
        // (`stdout`: notices, PAM_TEXT_INFO) and pam_nologin says its
        // file (an error, PAM_ERROR_MSG): a preamble before the password,
        // a refusal's error, an account refused after a password checked.
        let notice = |name: &str, text: &str, then_fail: bool| {
            let path = dir.join(format!("{name}.sh"));
            std::fs::write(&path, format!("#!/bin/sh\nprintf '%s\\n' '{text}'\nexit {}\n", u8::from(then_fail))).unwrap();
            std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
            path
        };
        let touch = notice("touch", "Touch your device", false);
        let nologin = dir.join("nologin");
        std::fs::write(&nologin, "Not today.\n").unwrap();
        let service = |name: &str, lines: &[String]| std::fs::write(dir.join(name), lines.join("\n") + "\n").unwrap();
        let preamble = format!("auth optional pam_exec.so stdout quiet {}", touch.display());
        let password = format!("auth required pam_exec.so expose_authtok quiet {}", script.display());
        let permit = "account required pam_permit.so".to_owned();
        // (A wrong password is PAM_AUTH_ERR, as pam_unix's.)
        let stack = [format!("auth [success=done default=ignore] pam_exec.so expose_authtok quiet {}", script.display()), "auth required pam_deny.so".to_owned()];
        service("preamble", &[vec![preamble.clone()], stack.to_vec(), vec![permit.clone()]].concat());
        // A preamble and a wrong password: the refusal stays, the notice
        // under it.
        let refused = check("preamble", Some(dir), &user, "wrong").unwrap_err();
        assert_eq!(refused, AuthError::Told(Said::Notice, "Touch your device".into()));
        assert_eq!(refused.shown("Incorrect password"), "Incorrect password\nTouch your device");
        // Refused for something else, a preamble is no reason, and PAM's
        // words are.
        service("banner", &[preamble.clone(), "auth requisite pam_deny.so".into(), permit.clone()]);
        assert!(matches!(check("banner", Some(dir), &user, "open sesame"), Err(AuthError::Denied(_))), "a preamble said why");
        // The right password with notices: let in.
        assert_eq!(check("preamble", Some(dir), &user, "open sesame"), Ok(()));
        // A preamble, then a module's error: the error, alone.
        service("error", &[preamble.clone(), format!("auth requisite pam_nologin.so file={}", nologin.display()), password.clone(), permit.clone()]);
        assert_eq!(check("error", Some(dir), &user, "open sesame"), Err(AuthError::Told(Said::Error, "Not today.".into())));
        // The password checked with a notice, the account then refused:
        // only the account's error.
        service("account", &[preamble.clone(), password.clone(), format!("account required pam_nologin.so file={}", nologin.display())]);
        assert_eq!(check("account", Some(dir), &user, "open sesame"), Err(AuthError::Told(Said::Error, "Not today.".into())));
        // A silent account refusal must also clear the earlier notice.
        let deny = "account required pam_deny.so".to_owned();
        service("silent", &[preamble.clone(), password.clone(), deny.clone()]);
        assert!(matches!(check("silent", Some(dir), &user, "open sesame"), Err(AuthError::Denied(_))));
        // Nor is a notice of the account check, wherever it comes.
        let later = notice("later", "Try again later.", false);
        let account = format!("account optional pam_exec.so stdout quiet {}", later.display());
        service("without-prompt", &["auth required pam_permit.so".into(), account.clone(), deny.clone()]);
        assert!(matches!(check("without-prompt", Some(dir), &user, "pw"), Err(AuthError::Denied(_))));
        service("with-prompt", &[password.clone(), account, deny]);
        assert!(matches!(check("with-prompt", Some(dir), &user, "open sesame"), Err(AuthError::Denied(_))));
        // A notice after the password (a greeting) is no reason.
        let after = dir.join("after.sh");
        std::fs::write(&after, "#!/bin/sh\nread -r p\necho 'Welcome back.'\nexit 1\n").unwrap();
        std::fs::set_permissions(&after, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        service("after", &[format!("auth requisite pam_exec.so expose_authtok stdout quiet {}", after.display()), permit.clone()]);
        assert!(matches!(check("after", Some(dir), &user, "open sesame"), Err(AuthError::Denied(_))), "a notice after the password isn't a reason");
        // Only a password asked for and found wrong is a wrong password
        // (Remote Desktop counts those against a device): as a real stack
        // checks one, a refusal before the password is asked for, or of
        // the account after the right one, is not.
        let wrong = |service: &str, password: &str| attempt(service, Some(dir), &user, password).err().map(|r| r.wrong_password);
        service("stack", &[stack.to_vec(), vec![permit.clone()]].concat());
        assert_eq!((wrong("stack", "open sesame!"), wrong("stack", "open sesame")), (Some(true), None));
        assert_eq!(wrong("deny", "pw"), Some(false), "refused before the password was asked for");
        assert_eq!(wrong("error", "open sesame"), Some(false), "refused before the password was asked for");
        assert_eq!(wrong("account", "open sesame"), Some(false), "the account refused");
        assert_eq!(wrong("silent", "open sesame"), Some(false), "the account refused");
        // A module's text cleaned: no control or direction marks, cut short.
        let long = format!("Locked\u{061c}until\u{202e}noon {}", "x".repeat(400));
        std::fs::write(&nologin, long).unwrap();
        let Err(AuthError::Told(Said::Error, said)) = check("error", Some(dir), &user, "pw") else { panic!("the error wasn't kept") };
        assert!(said.starts_with("Locked until noon ") && said.ends_with('…') && said.chars().count() == MOST_CHARS);
        // pam_faillock itself: a wrong password is wrong, and locks the
        // account; the next try, the right password too, is refused with
        // its notices, in whatever language it speaks.
        if let Some(rules) = crate::test_faillock::rules(dir, &script) {
            service("lockout", &[vec![preamble.clone()], rules, vec![permit.clone()]].concat());
            assert_eq!(wrong("lockout", "wrong"), Some(true), "a wrong password is only wrong");
            assert!(
                matches!(check("lockout", Some(dir), &user, "open sesame"), Err(AuthError::Told(Said::Notice, ref said)) if !said.is_empty() && !said.contains("Touch")),
                "the lockout said, and nothing else"
            );
            // Locked out, the right password refused is no wrong password
            // (a device's count went up for it).
            assert_eq!(wrong("lockout", "open sesame"), Some(false), "the lockout counted as a wrong password");
        }
    }

    #[test]
    fn users() {
        assert!(current_user().is_some());
    }
}

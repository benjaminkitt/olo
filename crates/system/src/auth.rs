//! Checking a user's password through PAM, natively: libpam is loaded at
//! run time (only its runtime library is needed) and driven with a
//! conversation that gives the password where it is asked for, and puts any
//! other question to the person ([`check_asking`]). Blocks (PAM sleeps on a
//! failure, two seconds by default): call it from a worker thread.
//!
//! The service is `olo-lock` if installed, else `password-auth`, a
//! password-only stack (fingerprints are read separately, over fprintd, so
//! a password never waits on the sensor), else `login`.

use std::{
    cell::{Cell, RefCell},
    ffi::{CStr, CString, c_char, c_int, c_void},
    path::Path,
};

use zeroize::Zeroizing;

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
    /// PAM asks for more than the password (this, in its module's words
    /// without the colon after them), and whoever checked it had nobody to
    /// ask. It says nothing of the password.
    Asks(String),
    /// PAM couldn't be used at all.
    Unavailable(String),
}

/// What [`AuthError::Asks`] says before and after PAM's question.
const ASKS: [&str; 2] = ["Your password can’t be checked here, because this computer also asks “", "”."];

/// PAM's question, from what another program said of an
/// [`AuthError::Asks`], for a window that says it in the person's language.
pub fn also_asked(said: &str) -> Option<&str> {
    said.strip_prefix(ASKS[0])?.strip_suffix(ASKS[1])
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
            AuthError::Denied(_) | AuthError::Asks(_) | AuthError::Unavailable(_) => refused.to_owned(),
        }
    }
}

impl std::fmt::Display for AuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AuthError::Denied(m) | AuthError::Told(_, m) | AuthError::Unavailable(m) => f.write_str(m),
            AuthError::Asks(question) => write!(f, "{}{question}{}", ASKS[0], ASKS[1]),
        }
    }
}

/// What the person typed for a login to begin with, and what for.
#[derive(Clone, Copy)]
pub enum Typed<'a> {
    /// Their password. It answers PAM's first hidden question, whatever its
    /// words, and any later one in PAM's own words for the password.
    Password(&'a str),
    /// The answer to `question`, which was the first hidden one of the last
    /// login ([`Refusal::first`]). It answers no other.
    Answer { question: &'a str, text: &'a str },
}

/// A question of PAM's for the person ([`Person::answer`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Question {
    /// Its words, a line each. Empty: it is for the password, which PAM
    /// hasn't been given yet.
    pub text: String,
    /// The answer is shown as it is typed.
    pub shown: bool,
    /// What PAM said since the last answer, and whether that is an error.
    pub said: Option<(String, bool)>,
}

/// The person logging in, whom PAM may ask for more than their password.
pub trait Person {
    /// Their answer. None gives up on the login.
    fn answer(&mut self, question: Question) -> Option<Zeroizing<String>>;
    /// What PAM says while they wait for it, once something was answered
    /// ("Approve the request on your phone"), and whether it is an error.
    fn told(&mut self, text: &str, error: bool);
}

/// Nobody is there to ask.
struct Nobody;

impl Person for Nobody {
    fn answer(&mut self, _: Question) -> Option<Zeroizing<String>> {
        None
    }

    fn told(&mut self, _: &str, _: bool) {}
}

struct Answers<'a> {
    typed: Typed<'a>,
    person: RefCell<&'a mut dyn Person>,
    /// The password, once it has been typed.
    password: RefCell<Option<Zeroizing<String>>>,
    /// It has answered a question that names it. (Until then it is what was
    /// typed for the first hidden one, which may have been for a code.)
    named: Cell<bool>,
    /// The first hidden question ([`Refusal::first`]).
    first: RefCell<Option<String>>,
    /// The question that got no answer, which ended the login.
    unanswered: RefCell<Option<String>>,
    /// What was said since the last answer, as [`Question::said`].
    said: RefCell<Option<(String, bool)>>,
    /// What the stage under way (`pam_authenticate`, then
    /// `pam_acct_mgmt`, each from nothing) had said for the person: its
    /// modules' error messages, and their notices (`PAM_TEXT_INFO`)
    /// given before the password was asked for. A notice after the
    /// password (a greeting, a password soon to expire) isn't why a
    /// check failed, and is left out.
    errors: RefCell<Vec<String>>,
    notices: RefCell<Vec<String>>,
    /// Something hidden was asked for: the password, or another secret.
    /// Stays set across the account check. A greeting after the password
    /// can come from either stage.
    asked: Cell<bool>,
    /// Something was answered, something hidden was, and a question that
    /// isn't the password's was ([`Refusal::questioned`]).
    answered: Cell<bool>,
    hidden: Cell<bool>,
    questioned: Cell<bool>,
    /// The account is locked, as pam_faillock said before the password
    /// was asked for ([`says_locked`]).
    locked: Cell<bool>,
}

impl Answers<'_> {
    /// The answer to a question of PAM's, for PAM to free. Else what PAM is
    /// told: that nobody answers it, which ends the login, or that there is no
    /// memory for the answer.
    fn to(&self, words: &str, shown: bool) -> Result<*mut c_char, c_int> {
        let lines: Vec<&str> = words.lines().map(str::trim).filter(|line| !line.is_empty()).collect();
        let text = lines.join("\n");
        let password = !shown && (text.is_empty() || asks_password(&text));
        let named = password || !shown && names_password(&text);
        let first = !shown && !self.asked.replace(true);
        if first && !named {
            *self.first.borrow_mut() = Some(text.clone());
        }
        let typed = match self.typed {
            Typed::Password(_) if first || password => self.password.borrow().clone(),
            Typed::Answer { question, text: typed } if first && question == text => Some(Zeroizing::new(typed.to_owned())),
            _ if password => self.password.borrow().clone(),
            _ => None,
        };
        let is_password = password || first && matches!(self.typed, Typed::Password(_));
        let said = self.said.take();
        let answer = typed.or_else(|| {
            let text = if password { String::new() } else { text.clone() };
            self.person.borrow_mut().answer(Question { text, shown, said }).filter(|answer| !answer.contains('\0'))
        });
        let Some(answer) = answer else {
            self.unanswered.borrow_mut().get_or_insert(text);
            return Err(PAM_CONV_ERR);
        };
        // SAFETY: the answer's own bytes, copied with an end after them.
        let given = unsafe { libc::strndup(answer.as_ptr().cast(), answer.len()) };
        if given.is_null() {
            return Err(PAM_BUF_ERR);
        }
        self.answered.set(true);
        self.hidden.set(self.hidden.get() || !shown);
        self.questioned.set(self.questioned.get() || !is_password);
        if named && !self.named.replace(true) {
            *self.password.borrow_mut() = Some(answer);
        }
        Ok(given)
    }

    /// A module said `text`. Before anything is answered its messages belong
    /// together (a lockout's two). After, the last one is what it is doing.
    fn hear(&self, text: &str, error: bool) {
        let mut said = self.said.borrow_mut();
        *said = Some(match said.take() {
            Some((before, was)) if was == error && !self.answered.get() => (format!("{before} {text}"), error),
            _ => (text.to_owned(), error),
        });
        if self.answered.get() {
            self.person.borrow_mut().told(text, error);
        }
    }
}

unsafe extern "C" {
    /// A message in the language this process speaks, from glibc's
    /// catalogs (libintl is part of it).
    fn dgettext(domain: *const c_char, msgid: *const c_char) -> *mut c_char;
    /// The same for a message whose words depend on a number.
    fn dngettext(domain: *const c_char, one: *const c_char, more: *const c_char, n: libc::c_ulong) -> *mut c_char;
}

/// PAM's catalog, and that of sssd's module (pam_sss).
const PAM: &CStr = c"Linux-PAM";
const SSSD: &CStr = c"sssd";

/// PAM's words come in the computer's language, which the program's
/// environment names: its modules translate nothing until the program they
/// run in has set its locale. (With none set or installed they stay in
/// English. Numbers are written as they were.)
///
/// # Safety
/// No other thread may be running: it could be reading the locale.
pub unsafe fn speak_the_computers_language() {
    for category in [libc::LC_CTYPE, libc::LC_MESSAGES] {
        // SAFETY: a terminated string, and one thread (the caller's word).
        unsafe { libc::setlocale(category, c"".as_ptr()) };
    }
}

/// A message of a PAM module's in the language this process speaks: the
/// module looks it up in the same catalog.
fn in_words_of(catalog: &CStr, msgid: &CStr) -> String {
    // SAFETY: two terminated strings; the result is msgid or the catalog's
    // own string, which lives as long as the program.
    unsafe { CStr::from_ptr(dgettext(catalog.as_ptr(), msgid.as_ptr())) }.to_string_lossy().into_owned()
}

fn in_pams_words(msgid: &CStr) -> String {
    in_words_of(PAM, msgid)
}

/// Whether `text` is PAM's own question for the password: "Password:", or as
/// PAM puts it in the language its modules speak here.
pub fn asks_password(text: &str) -> bool {
    let text = text.trim();
    text.trim_end_matches(':').eq_ignore_ascii_case("password") || text == in_pams_words(c"Password: ").trim()
}

/// "One-time" in the other languages Olo speaks, as much of it as its forms
/// have in common: "Mot de passe à usage unique :" asks for a code.
const ONE_TIME: &[&str] = &["usage unique", "solo uso", "uso único", "uso unico", "monouso", "eenmalig", "einmal-", "einmalig", "одноразов", "일회용", "ワンタイム", "一次性", "वन-टाइम", "वन टाइम"];

/// Whether a hidden question is for the password, in whatever words the
/// module has for it: PAM's own, others with the word for a password in them
/// ("LDAP Password:"), pam_sss's for the first of two factors, or none. Any
/// other ("Verification code:") is for something else, which the password
/// must not answer: a security token locks itself after a few wrong PINs.
pub fn names_password(question: &str) -> bool {
    // ("One-time" may be written with a hyphen that doesn't break the line, or
    // with a dash.)
    let hyphen = |c| matches!(c, '\u{2010}'..='\u{2015}' | '\u{2212}' | '\u{fe63}' | '\u{ff0d}');
    let bare = |text: &str| text.trim().trim_end_matches([':', '：']).trim_end().to_lowercase().replace(hyphen, "-");
    let question = bare(question);
    let its = |catalog, msgid| bare(&in_words_of(catalog, msgid));
    // (As a word of its own: German's "Einmalpasswort" is a code.)
    let has = |word: &str| {
        let apart = |c: Option<char>| c.is_none_or(|c| !c.is_alphanumeric());
        question.match_indices(word).any(|(at, _)| apart(question[..at].chars().next_back()) && apart(question[at + word.len()..].chars().next()))
    };
    // (pam_oath: "One-time password (OATH) for `sam':". pam_sss, for both in
    // one answer: "Password + Token value:".)
    let one_time = ["one-time", "one time", "otp", "token"].into_iter().any(has) || ONE_TIME.iter().any(|word| question.contains(word));
    question.is_empty() || question == its(SSSD, c"First Factor: ") || !one_time && (has("password") || has(&its(PAM, c"Password: ")) || has(&its(SSSD, c"Password: ")))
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

/// Whether `text` is what pam_faillock says after [`says_locked`]: when the
/// lock ends ("(10 minutes left to unlock)"), in the language its modules
/// speak here. Any other notice that follows isn't about the lock.
pub fn says_when_unlocked(text: &str) -> bool {
    let text = text.trim();
    // (Some languages have no number in "one minute".)
    let number: String = text.chars().skip_while(|c| !c.is_ascii_digit()).take_while(char::is_ascii_digit).collect();
    let Ok(minutes) = (if number.is_empty() { Ok(1) } else { number.parse::<libc::c_ulong>() }) else { return false };
    // SAFETY: as in `in_words_of`.
    let format = unsafe { CStr::from_ptr(dngettext(PAM.as_ptr(), c"(%d minute left to unlock)".as_ptr(), c"(%d minutes left to unlock)".as_ptr(), minutes)) };
    format.to_string_lossy().trim().replacen("%d", &number, 1) == text
}

/// The most of a module's words kept: how many messages, and how long
/// each (a module's text is its own, of any length).
const MOST_SAID: usize = 4;
const MOST_CHARS: usize = 200;

/// Collapse whitespace and direction marks as we decode. Only the
/// part that fits needs a buffer, even for a long or malformed notice.
fn cleaned(text: &[u8]) -> String {
    let chars = text.utf8_chunks().flat_map(|chunk| chunk.valid().chars().chain((!chunk.invalid().is_empty()).then_some(char::REPLACEMENT_CHARACTER)));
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
            out.truncate(out.trim_end().len());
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

/// PAM's question as [`AuthError::Asks`] quotes it: [`cleaned`], and without
/// the colon after it.
fn quoted(question: &str) -> String {
    let mut question = cleaned(question.as_bytes());
    question.truncate(question.trim_end_matches([':', '：', ' ']).len());
    question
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
            // Linux-PAM passes an array of pointers to messages. (A module
            // may have left one out.)
            let Some(m) = (*msgs.add(i)).as_ref() else {
                free_responses(out, i);
                return PAM_CONV_ERR;
            };
            let said = if m.msg.is_null() { c"" } else { CStr::from_ptr(m.msg) };
            match m.msg_style {
                style @ (PAM_PROMPT_ECHO_OFF | PAM_PROMPT_ECHO_ON) => match answers.to(&said.to_string_lossy(), style == PAM_PROMPT_ECHO_ON) {
                    Ok(answer) => (*out.add(i)).resp = answer,
                    Err(why) => {
                        free_responses(out, i);
                        return why;
                    }
                },
                // Words for the person that say why if refused.
                style @ (PAM_ERROR_MSG | PAM_TEXT_INFO) => {
                    let words = cleaned(said.to_bytes());
                    // (Some modules send empty messages.)
                    if words.is_empty() {
                        continue;
                    }
                    answers.hear(&words, style == PAM_ERROR_MSG);
                    let text = said.to_string_lossy();
                    let before = !answers.asked.get();
                    let locks = before && says_locked(&text);
                    if locks && !answers.locked.replace(true) {
                        // (What came before it is no part of it.)
                        answers.notices.borrow_mut().clear();
                    }
                    let kept = match style {
                        PAM_ERROR_MSG => Some(&answers.errors),
                        // (Nor is what comes after, but for when it ends.)
                        _ if before && (locks || !answers.locked.get() || says_when_unlocked(&text)) => Some(&answers.notices),
                        _ => None,
                    };
                    if let Some(kept) = kept
                        && kept.borrow().len() < MOST_SAID
                    {
                        kept.borrow_mut().push(words);
                    }
                }
                _ => {}
            }
        }
        *resp = out;
    }
    PAM_SUCCESS
}

/// The answers of the first `n` responses wiped and freed, and the array (a
/// login given up).
unsafe fn free_responses(out: *mut PamResponse, n: usize) {
    // SAFETY: the caller's: `out` from calloc, its first `n` filled or null.
    unsafe {
        for i in 0..n {
            let answer = (*out.add(i)).resp;
            if !answer.is_null() {
                libc::explicit_bzero(answer.cast(), libc::strlen(answer));
                libc::free(answer.cast());
            }
        }
        libc::free(out.cast());
    }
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
    try_password(user, password).map_err(Refusal::unasked)
}

/// A password check that refused ([`try_password`]): why, and whether
/// the password itself was wrong.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub error: AuthError,
    /// The password was asked for and PAM found it wrong
    /// (`pam_authenticate` failing with `PAM_AUTH_ERR`), or another hidden
    /// answer. Not an account refused after the right password, nor a
    /// lockout or a refusal before anything hidden was asked for, nor PAM
    /// unusable: Remote Desktop counts only wrong passwords against a
    /// device.
    pub wrong_password: bool,
    /// The first hidden question, where it names something else than the
    /// password ("Verification code:"). A password typed for a login was
    /// given to it, and that may be why PAM refused: the next login is to
    /// begin with this question's answer ([`Typed::Answer`]).
    pub first: Option<String>,
    /// The person answered more than the password. PAM doesn't say which
    /// answer was wrong.
    pub questioned: bool,
}

impl Refusal {
    /// Why, where nobody could be asked. A password that went to a question
    /// for something else may be right: PAM asks for more than that.
    fn unasked(self) -> AuthError {
        match (self.error, self.first) {
            (AuthError::Denied(_) | AuthError::Told(Said::Notice, _), Some(question)) if self.wrong_password => AuthError::Asks(quoted(&question)),
            (error, _) => error,
        }
    }
}

impl From<AuthError> for Refusal {
    /// A refusal that says nothing of what was typed.
    fn from(error: AuthError) -> Refusal {
        Refusal { error, wrong_password: false, first: None, questioned: false }
    }
}

/// [`check_password`], saying whether a refusal was a wrong password.
pub fn try_password(user: &str, password: &str) -> Result<(), Refusal> {
    check_asking(user, Typed::Password(password), &mut Nobody).map(|_| ())
}

/// Checks what `user` typed, and puts to `person` what else PAM asks. The
/// password, if PAM was given it: theirs, as PAM has let them in.
pub fn check_asking(user: &str, typed: Typed, person: &mut dyn Person) -> Result<Option<Zeroizing<String>>, Refusal> {
    // Debug builds only: a private PAM service for automated lock-screen
    // tests (OLO_PAM_CONFDIR holding OLO_PAM_SERVICE).
    #[cfg(debug_assertions)]
    if let (Some(dir), Ok(svc)) = (std::env::var_os("OLO_PAM_CONFDIR"), std::env::var("OLO_PAM_SERVICE")) {
        return attempt(&svc, Some(Path::new(&dir)), user, typed, person);
    }
    attempt(service(), None, user, typed, person)
}

#[cfg(test)]
fn check(service: &str, confdir: Option<&Path>, user: &str, password: &str) -> Result<(), AuthError> {
    attempt(service, confdir, user, Typed::Password(password), &mut Nobody).map(|_| ()).map_err(Refusal::unasked)
}

/// With `confdir`, the service is read from there instead of /etc/pam.d
/// (`pam_start_confdir`, for tests).
fn attempt(service: &str, confdir: Option<&Path>, user: &str, typed: Typed, person: &mut dyn Person) -> Result<Option<Zeroizing<String>>, Refusal> {
    let pam = Pam::load()?;
    let authenticate: HandleFn = pam.sym(b"pam_authenticate\0")?;
    let acct_mgmt: HandleFn = pam.sym(b"pam_acct_mgmt\0")?;
    let end: HandleFn = pam.sym(b"pam_end\0")?;
    let strerror: StrErrorFn = pam.sym(b"pam_strerror\0")?;

    let bad = |_| AuthError::Denied("Invalid characters".into());
    let (c_user, c_service) = (CString::new(user).map_err(bad)?, CString::new(service).map_err(bad)?);
    let (Typed::Password(text) | Typed::Answer { text, .. }) = typed;
    if text.contains('\0') {
        // (No one's password has a NUL in it.)
        return Err(Refusal { wrong_password: true, ..AuthError::Denied("Invalid characters".into()).into() });
    }
    let answers = Answers {
        typed,
        person: RefCell::new(person),
        password: RefCell::new(matches!(typed, Typed::Password(_)).then(|| Zeroizing::new(text.to_owned()))),
        named: Default::default(),
        first: Default::default(),
        unanswered: Default::default(),
        said: Default::default(),
        errors: Default::default(),
        notices: Default::default(),
        asked: Default::default(),
        answered: Default::default(),
        hidden: Default::default(),
        questioned: Default::default(),
        locked: Default::default(),
    };
    let conv = PamConv { conv: converse, appdata_ptr: &answers as *const Answers as *mut c_void };
    let mut handle: *mut c_void = std::ptr::null_mut();
    // SAFETY: the strings, conversation and answers outlive the handle,
    // which pam_end releases on every path.
    unsafe {
        let r = match confdir {
            None => pam.sym::<StartFn>(b"pam_start\0")?(c_service.as_ptr(), c_user.as_ptr(), &conv, &mut handle),
            Some(dir) => {
                let dir = CString::new(dir.as_os_str().as_encoded_bytes()).map_err(bad)?;
                pam.sym::<StartConfdirFn>(b"pam_start_confdir\0")?(c_service.as_ptr(), c_user.as_ptr(), &conv, dir.as_ptr(), &mut handle)
            }
        };
        if r != PAM_SUCCESS || handle.is_null() {
            return Err(AuthError::Unavailable(format!("pam_start failed ({r})")).into());
        }
        let mut r = authenticate(handle, 0);
        let wrong_password = r == PAM_AUTH_ERR && answers.hidden.get() && !answers.locked.get();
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
            return Ok(answers.password.take().filter(|_| answers.asked.get()));
        }
        if let Some(question) = answers.unanswered.take() {
            return Err(AuthError::Asks(quoted(&question)).into());
        }
        // The refusing stage's error first. Its notices only where it gave
        // none, and they are a lockout's or the password was wrong: a
        // preamble doesn't say why anything else was refused. (Nor a login
        // that asked for more, where that may be what was wrong.)
        let (errors, notices) = (answers.errors.borrow().join(" "), answers.notices.borrow().join(" "));
        let error = if !errors.is_empty() {
            AuthError::Told(Said::Error, errors)
        } else if !notices.is_empty() && (wrong_password && !answers.questioned.get() || answers.locked.get()) {
            AuthError::Told(Said::Notice, notices)
        } else {
            AuthError::Denied(message)
        };
        Err(Refusal { error, wrong_password, first: answers.first.take(), questioned: answers.questioned.get() })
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
        if !crate::test_isolated::here(conversation_with_private_services) {
            return;
        }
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
        let wrong = |service: &str, password: &str| attempt(service, Some(dir), &user, Typed::Password(password), &mut Nobody).err().map(|r| r.wrong_password);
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
            // (A banner between the lockout and the question is no part of it:
            // Lock gave it as the reason.)
            let banner = notice("welcome", "Welcome to Example Corp.", false);
            let banner = format!("auth optional pam_exec.so stdout quiet {}", banner.display());
            service("lockout", &[&[preamble.clone(), rules[0].clone(), banner], &rules[1..], std::slice::from_ref(&permit)].concat());
            assert_eq!(wrong("lockout", "wrong"), Some(true), "a wrong password is only wrong");
            assert!(
                matches!(check("lockout", Some(dir), &user, "open sesame"), Err(AuthError::Told(Said::Notice, ref said)) if says_locked(said.split(" (").next().unwrap()) && said.ends_with(')')),
                "the lockout said, and nothing else"
            );
            // Locked out, the right password refused is no wrong password
            // (a device's count went up for it).
            assert_eq!(wrong("lockout", "open sesame"), Some(false), "the lockout counted as a wrong password");
            // With silent set, the same private tally produces no
            // lockout notice. Count the refusal like any other one
            // after a password prompt, without disclosing the lock.
            let mut quiet = rules;
            quiet[0].push_str(" silent");
            quiet.push(permit);
            service("quiet-lockout", &quiet);
            let refused = attempt("quiet-lockout", Some(dir), &user, Typed::Password("open sesame"), &mut Nobody).unwrap_err();
            assert!(refused.wrong_password);
            assert_eq!(refused.error.shown("Incorrect password"), "Incorrect password");
        }
    }

    /// Someone who gives these answers, each to its question.
    struct Answering(Vec<(&'static str, &'static str)>);

    impl Person for Answering {
        fn answer(&mut self, question: Question) -> Option<Zeroizing<String>> {
            assert!(!self.0.is_empty(), "asked again: {question:?}");
            let (asked, answer) = self.0.remove(0);
            assert_eq!(question.text, asked);
            assert_eq!(question.shown, asked == "Which role?");
            Some(Zeroizing::new(answer.to_owned()))
        }

        fn told(&mut self, _: &str, _: bool) {}
    }

    /// The password answered every hidden question (a code's, a token's
    /// PIN), and the user's name every other, so nobody with a second factor
    /// could unlock. Each is now asked of the person, wherever it comes, and
    /// a login that begins with a code can be begun with one.
    #[test]
    fn each_question_gets_its_own_answer() {
        if !crate::test_isolated::here(each_question_gets_its_own_answer) {
            return;
        }
        const RIGHT: &str = "open sesame";
        let scratch = crate::test_dir::new("pam-asks-");
        let dir = scratch.path();
        // (Cargo's `examples` folder is beside one of those this program is in.)
        let program = std::env::current_exe().unwrap();
        let module = program.ancestors().map(|folder| folder.join("examples/libpam_asks_system.so")).find(|module| module.exists());
        let module = module.expect("Run `jato dev test -p olo-system` to build the PAM test module with the tests.");
        let script = dir.join("check.sh");
        std::fs::write(&script, format!("#!/bin/sh\nread -r p\n[ \"$p\" = \"{RIGHT}\" ]\n")).unwrap();
        std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let password = format!("auth requisite pam_exec.so expose_authtok quiet {}", script.display());
        let asks = |arguments: &str| format!("auth requisite {} {arguments}", module.display());
        let service = |name: &str, lines: &[&str]| std::fs::write(dir.join(name), lines.join("\n") + "\naccount required pam_permit.so\n").unwrap();
        service("code", &[&password, &asks("hidden want=1234")]);
        service("role", &[&asks("want=staff"), &password]);
        service("factors", &[&asks(&format!("factors [want={RIGHT}/1234]"))]);
        service("code-first", &[&asks("hidden want=1234"), &password]);
        service("code-factors", &[&asks("hidden want=1234"), &asks(&format!("factors [want={RIGHT}/1234]"))]);
        service("unasked", &["auth required pam_permit.so"]);
        let user = current_user().unwrap();
        let login = |service: &str, typed: Typed, answers: &[(&'static str, &'static str)]| {
            let mut person = Answering(answers.to_vec());
            let came = attempt(service, Some(dir), &user, typed, &mut person);
            assert!(person.0.is_empty(), "{service} never asked {:?}", person.0);
            came
        };
        let (right, code) = (Typed::Password(RIGHT), "Verification code:");
        let second = "Second Factor (optional):";
        let begun = Typed::Answer { question: code, text: "1234" };
        // (The password comes back whatever it was typed for: it opens the
        // vault of Passwords.)
        for (service, typed, answers) in [("code", right, [(code, "1234")]), ("role", right, [("Which role?", "staff")]), ("factors", right, [(second, "1234")]), ("code-first", begun, [("", RIGHT)])]
        {
            assert_eq!(login(service, typed, &answers), Ok(Some(Zeroizing::new(RIGHT.to_owned()))), "{service}");
        }
        assert_eq!(login("code-factors", begun, &[("First Factor:", RIGHT), (second, "1234")]), Ok(Some(Zeroizing::new(RIGHT.to_owned()))));
        assert_eq!(login("unasked", right, &[]), Ok(None), "PAM never had it, so nobody knows whether it is theirs");
        // Refused: whether that is a wrong password (or as good as one, for
        // the device it came from), and what the next login begins with.
        let refused = |service: &str, typed: Typed, answers: &[(&'static str, &'static str)]| {
            let refusal = login(service, typed, answers).unwrap_err();
            (refusal.wrong_password, refusal.questioned, refusal.first)
        };
        assert_eq!(refused("code-first", right, &[]), (true, false, Some(code.into())));
        assert_eq!(refused("factors", Typed::Password("wrong"), &[(second, "1234")]), (true, true, None), "a password in other words is one");
        assert_eq!(refused("code", right, &[(code, "4321")]), (true, true, None));
        assert_eq!(refused("role", right, &[("Which role?", "guest")]), (false, true, None), "nothing hidden was answered");
        // (pam_oath's words with the hyphen that doesn't break a line,
        // pam_sss's where one answer is to hold both, and a code in Italian,
        // whose word for a password is English's.)
        for asked in ["One\u{2011}time password (OATH) for `sam':", "Password + Token value:", "Password monouso:"] {
            service("worded", &[&asks(&format!("hidden [asks={asked}] want=1234"))]);
            assert_eq!(refused("worded", right, &[]), (true, false, Some(asked.into())), "taken for the password's question");
        }
        // Where there is nobody to ask, that is what is said, though the
        // password was given to the code's question and refused. A module's
        // words are quoted as its notices are.
        for service in ["code", "code-first"] {
            assert_eq!(check(service, Some(dir), &user, RIGHT), Err(AuthError::Asks("Verification code".into())), "{service}");
        }
        service("long", &[&password, &asks(&format!("hidden [asks=Tokens\u{202e} for\u{7} {}:]", "x ".repeat(200)))]);
        let Err(AuthError::Asks(quoted)) = check("long", Some(dir), &user, RIGHT) else { panic!("it doesn't ask") };
        assert!(quoted.starts_with("Tokens for x x ") && quoted.ends_with(" x…") && quoted.chars().count() < MOST_CHARS, "{quoted:?}");
    }

    #[test]
    fn users() {
        assert!(current_user().is_some());
    }
}

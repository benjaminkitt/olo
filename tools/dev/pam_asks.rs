//! A PAM module for login tests. It asks a question during authentication,
//! an expired password change or session startup. Each package that
//! tests with it builds the module as an example under its own name.
//!
//! It asks "Which role? ", shown as it is typed. Its arguments:
//! * `hidden`: "Verification code: " in its place, not shown.
//! * `asks=WORDS`: these words in place of either.
//! * `factors`: the password and a code, in one call, as pam_sss asks for
//!   two factors. They count as one answer, with a `/` between.
//! * `want=ANSWER`: any other answer is refused. (Without it, only none.)

use std::ffi::{CStr, CString, c_char, c_int, c_void};

const PAM_SUCCESS: c_int = 0;
const PAM_AUTH_ERR: c_int = 7;
const PAM_SESSION_ERR: c_int = 14;
const PAM_AUTHTOK_ERR: c_int = 20;
const PAM_CHANGE_EXPIRED_AUTHTOK: c_int = 0x0020;
const PAM_UPDATE_AUTHTOK: c_int = 0x2000;
const PAM_PRELIM_CHECK: c_int = 0x4000;
const PAM_CONV: c_int = 5;
const PAM_PROMPT_ECHO_OFF: c_int = 1;
const PAM_PROMPT_ECHO_ON: c_int = 2;

#[repr(C)]
struct Message {
    style: c_int,
    text: *const c_char,
}

#[repr(C)]
struct Response {
    text: *mut c_char,
    code: c_int,
}

#[repr(C)]
struct Conv {
    ask: unsafe extern "C" fn(c_int, *mut *const Message, *mut *mut Response, *mut c_void) -> c_int,
    data: *mut c_void,
}

// (libpam by its file name, as `crates/pam-keyring` links it.)
#[link(name = "libpam.so.0", kind = "dylib", modifiers = "+verbatim")]
unsafe extern "C" {
    fn pam_get_item(pamh: *const c_void, item: c_int, value: *mut *const c_void) -> c_int;
}

/// Whether the login answered as the arguments want.
///
/// # Safety
/// PAM's own handle and the arguments it called the module with.
unsafe fn answered(pamh: *mut c_void, argc: c_int, argv: *const *const c_char) -> bool {
    // SAFETY: as above.
    let args: Vec<_> = (0..argc as usize).map(|i| unsafe { CStr::from_ptr(*argv.add(i)) }.to_string_lossy()).collect();
    let words = args.iter().find_map(|a| a.strip_prefix("asks=")).and_then(|words| CString::new(words).ok());
    let questions = match () {
        () if args.iter().any(|a| a == "factors") => vec![(PAM_PROMPT_ECHO_OFF, c"First Factor: "), (PAM_PROMPT_ECHO_OFF, c"Second Factor (optional): ")],
        () if args.iter().any(|a| a == "hidden") => vec![(PAM_PROMPT_ECHO_OFF, words.as_deref().unwrap_or(c"Verification code: "))],
        () => vec![(PAM_PROMPT_ECHO_ON, words.as_deref().unwrap_or(c"Which role? "))],
    };
    let messages: Vec<Message> = questions.iter().map(|(style, text)| Message { style: *style, text: text.as_ptr() }).collect();
    let mut each: Vec<*const Message> = messages.iter().map(|m| m as *const Message).collect();
    let (mut conv, mut said) = (std::ptr::null(), std::ptr::null_mut::<Response>());
    // SAFETY: PAM's handle and its conversation, with as many messages as it
    // is told of. The answers and their array are ours to free.
    unsafe {
        if pam_get_item(pamh, PAM_CONV, &mut conv) != PAM_SUCCESS || conv.is_null() {
            return false;
        }
        let conv = &*conv.cast::<Conv>();
        if (conv.ask)(each.len() as c_int, each.as_mut_ptr(), &mut said, conv.data) != PAM_SUCCESS || said.is_null() {
            return false;
        }
        let mut answers = Vec::new();
        for i in 0..each.len() {
            let text = (*said.add(i)).text;
            answers.push(if text.is_null() { String::new() } else { CStr::from_ptr(text).to_string_lossy().into_owned() });
            libc::free(text.cast());
        }
        libc::free(said.cast());
        args.iter().find_map(|a| a.strip_prefix("want=")).is_none_or(|want| want == answers.join("/"))
    }
}

/// # Safety
/// Called by PAM with its handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pam_sm_authenticate(pamh: *mut c_void, _flags: c_int, argc: c_int, argv: *const *const c_char) -> c_int {
    // SAFETY: PAM's call.
    if unsafe { answered(pamh, argc, argv) } { PAM_SUCCESS } else { PAM_AUTH_ERR }
}

/// # Safety
/// Called by PAM with its handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pam_sm_setcred(_pamh: *mut c_void, _flags: c_int, _argc: c_int, _argv: *const *const c_char) -> c_int {
    PAM_SUCCESS
}

/// # Safety
/// Called by PAM with its handle. The fixture accepts only an expired
/// password change and checks the answer when PAM asks for the update.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pam_sm_chauthtok(pamh: *mut c_void, flags: c_int, argc: c_int, argv: *const *const c_char) -> c_int {
    if flags & PAM_CHANGE_EXPIRED_AUTHTOK == 0 {
        return PAM_AUTHTOK_ERR;
    }
    if flags & PAM_PRELIM_CHECK != 0 {
        return PAM_SUCCESS;
    }
    // SAFETY: PAM's call.
    if flags & PAM_UPDATE_AUTHTOK != 0 && unsafe { answered(pamh, argc, argv) } { PAM_SUCCESS } else { PAM_AUTHTOK_ERR }
}

/// # Safety
/// Called by PAM with its handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pam_sm_open_session(pamh: *mut c_void, _flags: c_int, argc: c_int, argv: *const *const c_char) -> c_int {
    // SAFETY: PAM's call.
    if unsafe { answered(pamh, argc, argv) } { PAM_SUCCESS } else { PAM_SESSION_ERR }
}

/// # Safety
/// Called by PAM with its handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pam_sm_close_session(_pamh: *mut c_void, _flags: c_int, _argc: c_int, _argv: *const *const c_char) -> c_int {
    PAM_SUCCESS
}

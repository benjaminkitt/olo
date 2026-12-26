//! A PAM module for `tests/remote.rs`, which asks for a line of text shown
//! as it is typed, or hidden with the argument `hidden`, both to let someone
//! in (`auth`) and to open their session (`session`). It refuses where it
//! gets none. None of the modules that come with PAM asks in a session on
//! every computer.

use std::ffi::{CStr, c_char, c_int, c_void};

const PAM_SUCCESS: c_int = 0;
const PAM_AUTH_ERR: c_int = 7;
const PAM_SESSION_ERR: c_int = 14;
const PAM_PROMPT_ECHO_OFF: c_int = 1;
const PAM_PROMPT_ECHO_ON: c_int = 2;

// (libpam by its file name, as `crates/pam-keyring` links it.)
#[link(name = "libpam.so.0", kind = "dylib", modifiers = "+verbatim")]
unsafe extern "C" {
    fn pam_prompt(pamh: *mut c_void, style: c_int, response: *mut *mut c_char, fmt: *const c_char, ...) -> c_int;
}

/// Whether the login answered.
///
/// # Safety
/// PAM's own handle and the arguments it called the module with.
unsafe fn answered(pamh: *mut c_void, argc: c_int, argv: *const *const c_char) -> bool {
    let mut said: *mut c_char = std::ptr::null_mut();
    // SAFETY: as above, a slot for the answer, and a format with nothing to
    // fill in. The answer is ours to free.
    unsafe {
        let hidden = argc > 0 && CStr::from_ptr(*argv) == c"hidden";
        let (style, question) = if hidden { (PAM_PROMPT_ECHO_OFF, c"Verification code: ") } else { (PAM_PROMPT_ECHO_ON, c"Which role? ") };
        let asked = pam_prompt(pamh, style, &mut said, question.as_ptr());
        libc::free(said.cast());
        asked == PAM_SUCCESS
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

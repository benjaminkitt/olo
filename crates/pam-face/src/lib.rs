//! `pam_olo_face.so`: face unlock in PAM. In sudo's and polkit's stacks
//! as `auth sufficient pam_olo_face.so` before the password: it asks
//! olo-faced (`org.olo.Face1`, the system bus) to look for the user's
//! face, saying "Looking for your face…" through the conversation, and
//! succeeds if it's them. Anything else (no service, nobody enrolled,
//! no camera, not them, a remote login) lets the stack go on to the
//! password: it never fails a login, only spares the typing. It looks
//! for at most 3 seconds (2 when no face shows at all), and not at all
//! when there's no one enrolled or no camera (the service says so at
//! once).
//!
//! Module arguments: `bus=ADDRESS` (tests: a private bus).

mod worker;

use std::ffi::{CStr, CString, c_char, c_int, c_void};

const PAM_SUCCESS: c_int = 0;
const PAM_AUTH_ERR: c_int = 7;
const PAM_AUTHINFO_UNAVAIL: c_int = 9;
const PAM_IGNORE: c_int = 25;
const PAM_CONV: c_int = 5;
const PAM_RHOST: c_int = 4;
const PAM_TEXT_INFO: c_int = 4;

#[repr(C)]
struct PamMessage {
    style: c_int,
    msg: *const c_char,
}

#[repr(C)]
struct PamResponse {
    resp: *mut c_char,
    retcode: c_int,
}

#[repr(C)]
struct PamConv {
    conv: Option<unsafe extern "C" fn(c_int, *mut *const PamMessage, *mut *mut PamResponse, *mut c_void) -> c_int>,
    appdata: *mut c_void,
}

// libpam by its file name (as PAM's own modules need it: a host that
// opened libpam privately, a test's, still gives them to the module),
// no development link needed to build.
#[link(name = "libpam.so.0", kind = "dylib", modifiers = "+verbatim")]
unsafe extern "C" {
    fn pam_get_user(pamh: *mut c_void, user: *mut *const c_char, prompt: *const c_char) -> c_int;
    fn pam_get_item(pamh: *const c_void, item: c_int, out: *mut *const c_void) -> c_int;
}

/// Say `text` through the application's conversation (sudo prints it,
/// polkit's agent shows it).
unsafe fn say(pamh: *mut c_void, text: &str) {
    let mut item: *const c_void = std::ptr::null();
    if unsafe { pam_get_item(pamh, PAM_CONV, &mut item) } != PAM_SUCCESS || item.is_null() {
        return;
    }
    let conv = unsafe { &*(item as *const PamConv) };
    let Some(f) = conv.conv else { return };
    let Ok(c) = CString::new(text) else { return };
    let msg = PamMessage { style: PAM_TEXT_INFO, msg: c.as_ptr() };
    let mut msgs = [&msg as *const PamMessage];
    let mut resp: *mut PamResponse = std::ptr::null_mut();
    unsafe { f(1, msgs.as_mut_ptr(), &mut resp, conv.appdata) };
    if !resp.is_null() {
        // The application's answer to an info message: freed as PAM does.
        unsafe {
            if !(*resp).resp.is_null() {
                libc_free((*resp).resp as *mut c_void);
            }
            libc_free(resp as *mut c_void);
        }
    }
}

unsafe extern "C" {
    #[link_name = "free"]
    fn libc_free(p: *mut c_void);
}

/// # Safety
/// PAM calls it with its handle and the module's arguments.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pam_sm_authenticate(pamh: *mut c_void, _flags: c_int, argc: c_int, argv: *const *const c_char) -> c_int {
    let args: Vec<String> = (0..argc.max(0) as usize).filter_map(|i| unsafe { argv.add(i).as_ref() }).filter_map(|p| unsafe { CStr::from_ptr(*p) }.to_str().ok().map(str::to_owned)).collect();
    let bus = args.iter().find_map(|a| a.strip_prefix("bus=")).map(str::to_owned);
    // Approved without asking (Olo's Terminal, its sudo started saying
    // so): look for no one, the camera left off, on to the password,
    // which is given at once (Ben, 2026-11-20: "it still starts the ir
    // camera etc. for a few seconds before it stops and approves").
    // Stepping aside only ever leads to the password: nobody gains by
    // setting it.
    if std::env::var_os("OLO_SUDO_APPROVED").is_some() {
        return PAM_IGNORE;
    }
    // Only someone at this computer.
    let mut rhost: *const c_void = std::ptr::null();
    if unsafe { pam_get_item(pamh, PAM_RHOST, &mut rhost) } == PAM_SUCCESS && !rhost.is_null() && !unsafe { CStr::from_ptr(rhost as *const c_char) }.to_bytes().is_empty() {
        return PAM_IGNORE;
    }
    if std::env::var_os("SSH_CONNECTION").is_some() {
        return PAM_IGNORE;
    }
    let mut user: *const c_char = std::ptr::null();
    if unsafe { pam_get_user(pamh, &mut user, std::ptr::null()) } != PAM_SUCCESS || user.is_null() {
        return PAM_AUTHINFO_UNAVAIL;
    }
    let Ok(user) = unsafe { CStr::from_ptr(user) }.to_str().map(str::to_owned) else { return PAM_AUTHINFO_UNAVAIL };
    let Ok(request) = worker::start(bus, user) else { return PAM_AUTHINFO_UNAVAIL };
    match request.wait(|| unsafe { say(pamh, "Looking for your face…") }).as_deref() {
        Some("match") => PAM_SUCCESS,
        Some("no-match" | "flat") => PAM_AUTH_ERR,
        _ => PAM_AUTHINFO_UNAVAIL,
    }
}

/// # Safety
/// PAM calls it; nothing to set.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pam_sm_setcred(_pamh: *mut c_void, _flags: c_int, _argc: c_int, _argv: *const *const c_char) -> c_int {
    PAM_SUCCESS
}

#[cfg(test)]
mod approved_tests {
    use super::*;

    /// Approved without asking: the module looks for no one (it asks
    /// nothing of PAM nor of the face service, the camera left off) and
    /// steps aside for the password.
    #[test]
    fn steps_aside_when_approved() {
        // SAFETY: this test alone in its process sets it.
        unsafe { std::env::set_var("OLO_SUDO_APPROVED", "1") };
        // (No PAM handle: one used would be a crash.)
        let said = unsafe { pam_sm_authenticate(std::ptr::null_mut(), 0, 0, std::ptr::null()) };
        unsafe { std::env::remove_var("OLO_SUDO_APPROVED") };
        assert_eq!(said, PAM_IGNORE);
    }
}

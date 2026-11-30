//! `pam_mechanix_pin.so`: the PIN, for PAM. It holds nothing and checks
//! nothing itself: `mechanix-pin-helper` does (see `mechanix_pin`).
//!
//! `auth`: with no PIN set it ends unavailable (`PAM_AUTHINFO_UNAVAIL`)
//! before asking anything, and while a wait runs it ends with
//! `PAM_MAXTRIES`, also before asking. Otherwise it asks for the PIN
//! (`pam_get_authtok`, so a module before it may have asked already) and
//! has the helper check it. A helper that is missing, not set up, or
//! answers oddly is unavailable too: nothing but the helper's yes is a
//! success. It says nothing in the conversation and asks for no failure
//! delay: the helper's attempts are the throttle.
#![allow(unsafe_code)]

use std::ffi::{CStr, c_char, c_int};
use std::io::Write;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::process::{Command, Stdio};

use mechanix_pin::{Exit, HELPER, Status};
use zeroize::Zeroizing;

#[repr(C)]
pub struct PamHandle {
    _private: [u8; 0],
}

#[link(name = "pam")]
unsafe extern "C" {
    fn pam_get_user(pamh: *mut PamHandle, user: *mut *const c_char, prompt: *const c_char)
    -> c_int;
    fn pam_get_authtok(
        pamh: *mut PamHandle,
        item: c_int,
        authtok: *mut *const c_char,
        prompt: *const c_char,
    ) -> c_int;
}

const PAM_SUCCESS: c_int = 0;
const PAM_AUTHTOK: c_int = 6;
const PAM_AUTH_ERR: c_int = 7;
const PAM_AUTHINFO_UNAVAIL: c_int = 9;
const PAM_MAXTRIES: c_int = 11;

/// Run `path` with `args`, `input` on its stdin: how it exited, and what
/// it printed. `None` if it couldn't run, died by a signal or exited with
/// a code that isn't an [`Exit`].
fn run(path: &str, args: &[&str], input: &[u8]) -> Option<(Exit, String)> {
    let mut child = Command::new(path)
        .args(args)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    // A helper that refused early may have closed it: its exit says.
    let _ = child.stdin.take()?.write_all(input);
    let out = child.wait_with_output().ok()?;
    let exit = Exit::from_code(out.status.code()?)?;
    Some((exit, String::from_utf8_lossy(&out.stdout).into_owned()))
}

/// # Safety
///
/// `pamh` is the live handle libpam passed.
unsafe fn authenticate(pamh: *mut PamHandle) -> c_int {
    let mut user: *const c_char = std::ptr::null();
    // SAFETY: `pamh` is live; `user` is libpam's, valid until `pam_end`.
    if unsafe { pam_get_user(pamh, &raw mut user, std::ptr::null()) } != PAM_SUCCESS
        || user.is_null()
    {
        return PAM_AUTHINFO_UNAVAIL;
    }
    // SAFETY: NUL-terminated, libpam's.
    let Ok(user) = unsafe { CStr::from_ptr(user) }.to_str() else {
        return PAM_AUTHINFO_UNAVAIL;
    };
    let user = user.to_owned();

    // Before asking: no PIN, or a wait running, ends it here.
    let status = match run(HELPER, &["status", &user], &[]) {
        Some((Exit::Ok, line)) => Status::parse(&line),
        _ => None,
    };
    match status {
        Some(s) if s.set && s.waiting() => return PAM_MAXTRIES,
        Some(s) if s.set => {}
        _ => return PAM_AUTHINFO_UNAVAIL,
    }

    let mut tok: *const c_char = std::ptr::null();
    // SAFETY: as above; the token is libpam's, valid until it changes.
    let rc = unsafe { pam_get_authtok(pamh, PAM_AUTHTOK, &raw mut tok, c"PIN".as_ptr()) };
    if rc != PAM_SUCCESS || tok.is_null() {
        return if rc == PAM_SUCCESS { PAM_AUTH_ERR } else { rc };
    }
    // SAFETY: NUL-terminated, libpam's.
    let pin = Zeroizing::new(unsafe { CStr::from_ptr(tok) }.to_bytes().to_vec());
    match run(HELPER, &["verify", &user], &pin) {
        Some((Exit::Ok, _)) => PAM_SUCCESS,
        Some((Exit::Wrong, _)) => PAM_AUTH_ERR,
        Some((Exit::Wait, _)) => PAM_MAXTRIES,
        _ => PAM_AUTHINFO_UNAVAIL,
    }
}

/// # Safety
///
/// Called by libpam with its handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pam_sm_authenticate(
    pamh: *mut PamHandle,
    _flags: c_int,
    _argc: c_int,
    _argv: *const *const c_char,
) -> c_int {
    // A panic must never unwind into libpam, nor be anything but a no.
    // SAFETY: as the caller promises.
    catch_unwind(AssertUnwindSafe(|| unsafe { authenticate(pamh) })).unwrap_or(PAM_AUTHINFO_UNAVAIL)
}

/// No credentials to set.
///
/// # Safety
///
/// Called by libpam; touches nothing.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pam_sm_setcred(
    _pamh: *mut PamHandle,
    _flags: c_int,
    _argc: c_int,
    _argv: *const *const c_char,
) -> c_int {
    PAM_SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_known_exit_is_an_answer() {
        assert!(run("/nonexistent/helper", &["status"], &[]).is_none());
        // Killed mid-check, or a code no helper gives: no answer.
        assert!(run("/bin/sh", &["-c", "kill -9 $$"], &[]).is_none());
        assert!(run("/bin/sh", &["-c", "exit 101"], &[]).is_none());
        let (exit, out) = run("/bin/sh", &["-c", "echo hi; exit 1"], &[]).unwrap();
        assert_eq!((exit, out.as_str()), (Exit::Wrong, "hi\n"));
    }
}

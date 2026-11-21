//! `pam_lapas.so`: PAM session module of the LAPAS guest, the counterpart of the guest agent's
//! `io.lapas.Homes` varlink service (see the agent's `home` module).
//!
//! Like systemd-homed's `pam_systemd_home`, opening a session asks the agent to mount the player's
//! home and receives a reference: the write end of a FIFO the agent watches. The reference is kept in
//! the PAM handle, i.e. in the login process (sshd, login, the display manager), until the session is
//! closed; if that process dies, the kernel closes it. Once no reference is left, the agent unmounts
//! the home. Local users (in `/etc/passwd`, like root) are skipped without asking the agent, so they
//! can still log in while it is broken; users the agent doesn't know are ignored too.
//!
//! This runs inside other programs: no output on stderr (errors go to syslog), no threads, no async
//! runtime. Panics are caught by pam-bindings' entry points.

mod agent;

use std::{
	ffi::{CStr, CString},
	path::Path,
};

use pam::{
	constants::{PamFlag, PamResultCode},
	module::{PamHandle, PamHooks},
	pam_hooks,
};

// ###############################################################
// # CONSTANTS

/// Key of the reference in the PAM handle.
const REFERENCE: &str = "lapas-home-reference";

// ###############################################################

struct Lapas;
pam_hooks!(Lapas);

impl PamHooks for Lapas {
	fn sm_open_session(pamh: &mut PamHandle, _args: Vec<&CStr>, _flags: PamFlag) -> PamResultCode {
		let user = match pamh.get_user(None) {
			Ok(user) => user,
			Err(e) => return e,
		};
		if is_local_user(&user) {
			return PamResultCode::PAM_IGNORE;
		}
		match agent::acquire_home(Path::new(agent::SOCKET), &user) {
			Ok(Some(reference)) => match pamh.set_data(REFERENCE, Box::new(reference)) {
				Ok(()) => PamResultCode::PAM_SUCCESS,
				Err(e) => {
					log_error(&format!("storing the home reference of {user} failed: {e:?}"));
					e
				},
			},
			Ok(None) => PamResultCode::PAM_IGNORE,
			Err(e) => {
				log_error(&format!("acquiring the home of {user} failed: {e}"));
				PamResultCode::PAM_SESSION_ERR
			},
		}
	}

	fn sm_close_session(pamh: &mut PamHandle, _args: Vec<&CStr>, _flags: PamFlag) -> PamResultCode {
		// drop the reference now instead of at pam_end (like pam_systemd_home): replacing the data
		// runs the cleanup of the old one, which closes it
		let _ = pamh.set_data(REFERENCE, Box::new(()));
		PamResultCode::PAM_SUCCESS
	}
}

/// Whether `user` is a local user (players come from the agent's userdb service, not `/etc/passwd`).
fn is_local_user(user: &str) -> bool {
	let passwd = std::fs::read_to_string("/etc/passwd").unwrap_or_default();
	passwd.lines().any(|line| line.split(':').next() == Some(user))
}

/// Log `message` to syslog (authpriv), since the login program's stderr is not ours.
fn log_error(message: &str) {
	let message = CString::new(message.replace('\0', "")).unwrap_or_default();
	// SAFETY: both strings are NUL terminated, and the format consumes exactly one string argument
	unsafe { libc::syslog(libc::LOG_AUTHPRIV | libc::LOG_ERR, c"pam_lapas: %s".as_ptr(), message.as_ptr()) };
}

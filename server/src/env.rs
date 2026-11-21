//! Environment checks: privileges and external tools.

use std::{
	ffi::OsStr,
	path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use tokio::process::Command;

// ###############################################################
// # CONSTANTS

/// Directories searched in addition to `$PATH` (sbin is often missing for normal users).
const EXTRA_PATHS: &[&str] = &["/usr/sbin", "/sbin", "/usr/bin", "/bin"];

// ###############################################################

/// Whether we run with root privileges (effective uid 0).
pub fn is_root() -> bool {
	rustix::process::geteuid().is_root()
}

/// Fail unless running as root; `what` names the action in the error.
pub fn require_root(what: &str) -> Result<()> {
	ensure!(is_root(), "{what} has to be run as root");
	Ok(())
}

/// Locate an executable in `$PATH` or the usual sbin directories.
/// A name containing a `/` is taken as path as is.
pub fn find_tool(name: impl AsRef<OsStr>) -> Option<PathBuf> {
	let name = Path::new(name.as_ref());
	if name.as_os_str().as_encoded_bytes().contains(&b'/') {
		return Some(name.to_owned());
	}
	let path = std::env::var_os("PATH").unwrap_or_default();
	std::env::split_paths(&path)
		.chain(EXTRA_PATHS.iter().map(PathBuf::from))
		.map(|dir| dir.join(name))
		.find(|p| rustix::fs::access(p, rustix::fs::Access::EXEC_OK).is_ok())
}

/// The tool resolved by [`find_tool`], failing early if it is missing.
fn resolve(program: &OsStr) -> Result<PathBuf> {
	find_tool(program).with_context(|| format!("{} not found", program.display()))
}

/// A command for a tool resolved by [`find_tool`], so sbin tools work without sbin in `$PATH`.
pub fn command(program: impl AsRef<OsStr>) -> Result<Command> {
	Ok(Command::new(resolve(program.as_ref())?))
}

/// A command that runs with root privileges: directly when we are root, via `sudo` otherwise
/// (development mode). Environment variables have to be passed here, as sudo resets the environment.
pub fn privileged_command<S: AsRef<OsStr>>(
	program: impl AsRef<OsStr>, args: impl IntoIterator<Item = S>, env: &[(&str, &str)],
) -> Result<Command> {
	let program = resolve(program.as_ref())?;
	let mut cmd;
	if is_root() {
		cmd = Command::new(program);
		cmd.envs(env.iter().copied());
	} else {
		cmd = Command::new("sudo");
		cmd.args(["--", "env"])
			.args(env.iter().map(|(k, v)| format!("{k}={v}")))
			.arg(program);
	}
	cmd.args(args);
	Ok(cmd)
}

/// Fail with a list of all tools that are missing.
pub fn require_tools(names: &[&str]) -> Result<()> {
	let missing: Vec<_> = names.iter().copied().filter(|n| find_tool(n).is_none()).collect();
	if !missing.is_empty() {
		bail!("required tools not found: {}", missing.join(", "));
	}
	Ok(())
}

//! Environment check: the external tools lapasUmuManager runs. A missing one would otherwise
//! only surface as a bare "No such file or directory" when it is started.

use std::{env, os::unix::fs::PermissionsExt};

use anyhow::{Result, bail};

// ###############################################################
// # CONSTANTS

/// The transient unit, the overlay, the bottle's hooks, and umu-run (a Python zipapp).
const TOOLS: &[&str] = &["systemd-run", "fuse-overlayfs", "fusermount3", "bash", "python3"];

// ###############################################################

/// Fail with a list of all tools that are not executable from `$PATH`.
pub fn check_tools() -> Result<()> {
	let path = env::var_os("PATH").unwrap_or_default();
	let missing: Vec<_> = TOOLS
		.iter()
		.copied()
		.filter(|tool| {
			!env::split_paths(&path).any(|dir| {
				dir.join(tool)
					.metadata()
					.is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
			})
		})
		.collect();
	if !missing.is_empty() {
		bail!("required tools not found: {}", missing.join(", "));
	}
	Ok(())
}

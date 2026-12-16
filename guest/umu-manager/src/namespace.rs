//! The session's namespaces, replacing a systemd unit: `start` enters a new user namespace and
//! starts `session run` as PID 1 of a new PID namespace, with a mount namespace of its own.
//! Everything in it (Wine, hooks, fuse-overlayfs) dies with PID 1, and its mounts (the session's
//! tmpfs and overlay) vanish with it.
//!
//! The user namespace maps only the user's own uid and gid (the only mapping an unprivileged
//! process may set up), so other users' files show as `nobody` inside, with unchanged access.
//! It gives PID 1 the right to mount, which it hands on to fuse-overlayfs only, then drops.

use std::{fs, io, path::Path};

use anyhow::{Context, Result};
use rustix::{
	mount::{MountFlags, MountPropagationFlags, mount, mount_change},
	process::{Pid, Signal, WaitOptions, getgid, getuid, kill_process, set_parent_process_death_signal, setsid, wait},
	thread::{
		CapabilitySet, CapabilitySets, UnshareFlags, clear_ambient_capability_set, configure_capability_in_ambient_set, set_capabilities,
		unshare_unsafe,
	},
};

// ###############################################################
// # CONSTANTS

/// The process name of fuse-overlayfs, which has to outlive everything else in the session.
const OVERLAY_DAEMON: &str = "fuse-overlayfs";

// ###############################################################
// # In start (outside the namespaces)

/// Moves this process into a new user namespace, mapping only the user's own uid and gid, and
/// makes its next child the PID 1 of a new PID namespace. Only works while the process is
/// single-threaded; afterwards it cannot create threads anymore.
pub fn enter() -> Result<()> {
	let (uid, gid) = (getuid().as_raw(), getgid().as_raw());
	// SAFETY: no file descriptor table is unshared, so no thread can lose its descriptors
	unsafe { unshare_unsafe(UnshareFlags::NEWUSER | UnshareFlags::NEWPID) }.context("Creating the session's namespaces")?;
	fs::write("/proc/self/setgroups", "deny")?;
	fs::write("/proc/self/uid_map", format!("{uid} {uid} 1"))?;
	fs::write("/proc/self/gid_map", format!("{gid} {gid} 1"))?;
	Ok(())
}

/// Prepares the child that becomes PID 1 (run between fork and exec): its own mount namespace, which
/// vanishes with the session; its own session, so the terminal's Ctrl+C only reaches `start`;
/// killed when `start` dies; keeps the right to mount across exec.
pub fn prepare_init() -> io::Result<()> {
	// SAFETY: no file descriptor table is unshared
	unsafe { unshare_unsafe(UnshareFlags::NEWNS) }?;
	setsid()?;
	set_parent_process_death_signal(Some(Signal::KILL))?;
	let admin = CapabilitySet::SYS_ADMIN;
	set_capabilities(None, CapabilitySets {
		effective: admin,
		permitted: admin,
		inheritable: admin,
	})?;
	Ok(configure_capability_in_ambient_set(admin, true)?)
}

// ###############################################################
// # In session run (PID 1)

/// Keeps the session's mounts private and mounts /proc for the new PID namespace.
pub fn mount_proc() -> Result<()> {
	mount_change("/", MountPropagationFlags::PRIVATE | MountPropagationFlags::REC).context("Making the mounts private")?;
	mount(
		"proc",
		"/proc",
		"proc",
		MountFlags::NOSUID | MountFlags::NODEV | MountFlags::NOEXEC,
		None,
	)
	.context("Mounting /proc")
}

/// Mounts a private tmpfs (at most half the RAM) on `folder`.
pub fn mount_tmpfs(folder: &Path) -> Result<()> {
	mount(
		"tmpfs",
		folder,
		"tmpfs",
		MountFlags::NOSUID | MountFlags::NODEV,
		c"size=50%,mode=0700",
	)
	.with_context(|| format!("Mounting a tmpfs on {}", folder.display()))
}

/// Drops all capabilities, so nothing started from here on (hooks, Wine) can mount.
pub fn drop_capabilities() -> Result<()> {
	clear_ambient_capability_set()?;
	let none = CapabilitySet::empty();
	set_capabilities(None, CapabilitySets {
		effective: none,
		permitted: none,
		inheritable: none,
	})
	.context("Dropping the capabilities")
}

/// The processes of the namespace besides PID 1 and fuse-overlayfs.
fn other_processes() -> Vec<Pid> {
	let Ok(entries) = fs::read_dir("/proc") else {
		return Vec::new();
	};
	entries
		.flatten()
		.filter_map(|entry| entry.file_name().to_str()?.parse().ok().and_then(Pid::from_raw))
		.filter(|pid| *pid != Pid::INIT)
		.filter(|pid| fs::read_to_string(format!("/proc/{}/comm", Pid::as_raw(Some(*pid)))).is_ok_and(|comm| comm.trim() != OVERLAY_DAEMON))
		.collect()
}

/// Asks every process of the namespace but fuse-overlayfs to terminate.
pub fn terminate_others() {
	for pid in other_processes() {
		let _ = kill_process(pid, Signal::TERM);
	}
}

/// Waits until no process is left in the namespace besides PID 1 and fuse-overlayfs, reaping
/// them: Wine's processes outlive umu-run (the wineserver writes the registry files when it exits,
/// a few seconds after the application), and as PID 1 all orphans become our children.
pub fn wait_for_others() {
	loop {
		while let Ok(Some(_)) = wait(WaitOptions::NOHANG) {}
		if other_processes().is_empty() {
			return;
		}
		std::thread::sleep(std::time::Duration::from_millis(100));
	}
}

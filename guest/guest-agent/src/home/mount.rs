//! Assembling and taking apart a player's home:
//! - the player's home disk (NBD export `home/<user>.img`) is attached with nbd-client and mounted;
//!   on the first mount its upper layer is cleaned by the user-layer `.keep` rules
//! - the base home is bind-mounted read-only and idmapped, so the base user's files belong to the player
//! - an overlay of both (lower: base, upper: home disk) is mounted at `/home/<user>`

use std::{
	ffi::CString,
	fs::{self, File},
	os::{fd::AsFd, unix::process::CommandExt},
	path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use keeprules::Layer;
use rustix::{
	fs::{CWD, Gid, Uid, chown},
	mount::*,
	thread::{UnshareFlags, unshare_unsafe},
};

use crate::boot::Boot;

// ###############################################################
// # CONSTANTS

/// Home of the base user `lapas`, the lower layer of every player's home.
const BASE_HOME: &str = "/mnt/homeBase";
const BASE_UID: u32 = 1000;
/// Group of all players and of the base user.
const GID: u32 = 1000;
/// Mount points and state per player.
pub const STATE: &str = "/run/lapas/homes";
const NBD_CLIENT: &str = "/usr/sbin/nbd-client";

// ###############################################################

/// Paths of a player's home.
struct Paths {
	/// The overlay: what the player sees.
	home: PathBuf,
	/// Mount point of the home disk.
	disk: PathBuf,
	/// Mount point of the idmapped base home.
	base: PathBuf,
	/// Folder of `disk` and `base`.
	dir: PathBuf,
}

impl Paths {
	fn for_user(user: &str) -> Self {
		let dir = Path::new(STATE).join(user);
		Self {
			home: PathBuf::from(format!("/home/{user}")),
			disk: dir.join("disk"),
			base: dir.join("base"),
			dir,
		}
	}
}

// ###############################################################

/// Assemble the home of player `user` (uid `uid`), unless it is mounted already.
pub async fn mount_home(boot: &Boot, user: &str, uid: u32) -> Result<()> {
	let Paths { home, disk, base, .. } = Paths::for_user(user);
	if is_mounted(&home)? {
		return Ok(());
	}
	for path in [&disk, &base, &home] {
		fs::create_dir_all(path)?;
	}
	if !is_mounted(&disk)? {
		let device = attach_home_disk(boot, user).await?;
		mount(&device, &disk, "ext4", MountFlags::NOSUID | MountFlags::NODEV, None).with_context(|| format!("mounting {device}"))?;
		for layer in ["upper", "work"] {
			let path = disk.join(layer);
			fs::create_dir_all(&path)?;
			chown(&path, Some(Uid::from_raw(uid)), Some(Gid::from_raw(GID)))?;
		}
		fs::set_permissions(disk.join("upper"), std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
		// once per mount of the home disk
		let upper = disk.join("upper");
		tokio::task::spawn_blocking(move || crate::keep(&Path::new(BASE_HOME).join(".keep"), &upper, Layer::User)).await??;
	}
	if !is_mounted(&base)? {
		idmapped_bind(Path::new(BASE_HOME), &base, uid).context("idmapped bind mount of the base home")?;
	}
	let options = format!(
		"lowerdir={},upperdir={},workdir={}",
		base.display(),
		disk.join("upper").display(),
		disk.join("work").display()
	);
	let options = CString::new(options)?;
	mount(
		"overlay",
		&home,
		"overlay",
		MountFlags::NOSUID | MountFlags::NODEV,
		options.as_c_str(),
	)
	.context("mounting the overlay")?;
	tracing::info!(user, "home mounted");
	Ok(())
}

/// Take the home of `user` apart and disconnect its home disk. Fails (e.g. busy) without touching
/// what is still in use; parts unmounted already stay unmounted.
pub async fn unmount_home(user: &str) -> Result<()> {
	let Paths { home, disk, base, dir } = Paths::for_user(user);
	let device = mount_source(&disk)?;
	for path in [&home, &base, &disk] {
		if is_mounted(path)? {
			unmount(path, UnmountFlags::empty()).with_context(|| format!("unmounting {}", path.display()))?;
		}
	}
	if let Some(device) = device {
		let output = tokio::process::Command::new(NBD_CLIENT)
			.args(["-d", &device])
			.output()
			.await
			.context("running nbd-client")?;
		ensure!(output.status.success(), "disconnecting {device}: {}", String::from_utf8_lossy(&output.stderr).trim());
	}
	for path in [&disk, &base, &dir, &home] {
		let _ = fs::remove_dir(path);
	}
	tracing::info!(user, "home unmounted");
	Ok(())
}

/// Players whose home (or part of it) is mounted.
pub fn mounted_homes() -> Result<Vec<String>> {
	let Ok(entries) = fs::read_dir(STATE) else { return Ok(Vec::new()) };
	let mut users = Vec::new();
	for entry in entries {
		let entry = entry?;
		if !entry.file_type()?.is_dir() {
			continue;
		}
		let Some(user) = entry.file_name().to_str().map(str::to_owned) else { continue };
		let paths = Paths::for_user(&user);
		if is_mounted(&paths.home)? || is_mounted(&paths.disk)? || is_mounted(&paths.base)? {
			users.push(user);
		}
	}
	Ok(users)
}

/// Connect the player's home disk to a free NBD device (nbd0 is the root disk).
async fn attach_home_disk(boot: &Boot, user: &str) -> Result<String> {
	for n in 1.. {
		let device = format!("/dev/nbd{n}");
		if !Path::new(&device).exists() {
			break;
		}
		let size = fs::read_to_string(format!("/sys/block/nbd{n}/size")).unwrap_or_default();
		if size.trim() != "0" {
			continue;
		}
		let export = format!("home/{user}.img");
		let output = tokio::process::Command::new(NBD_CLIENT)
			// reconnect after a dropped connection (e.g. a server restart), like dracut does for the root disk
			.args(["-persist", "-N", &export, &boot.api.ip().to_string(), &device])
			.output()
			.await
			.context("running nbd-client")?;
		ensure!(output.status.success(), "attaching {export}: {}", String::from_utf8_lossy(&output.stderr).trim());
		return Ok(device);
	}
	bail!("no free NBD device")
}

/// Bind-mount `src` read-only at `dst`, with files of the base user appearing as owned by `uid`.
fn idmapped_bind(src: &Path, dst: &Path, uid: u32) -> Result<()> {
	// the idmapping comes from a user namespace: held by a helper process for the duration of the setup
	let mut command = std::process::Command::new("/usr/bin/sleep");
	command.arg("infinity");
	// SAFETY: unshare is async-signal-safe, and the forked child is single threaded (NEWUSER requires that)
	unsafe { command.pre_exec(|| Ok(unshare_unsafe(UnshareFlags::NEWUSER)?)) };
	let mut helper = command.spawn().context("starting the user namespace helper")?;
	let result = (|| -> Result<()> {
		let pid = helper.id();
		fs::write(format!("/proc/{pid}/uid_map"), format!("{BASE_UID} {uid} 1\n"))?;
		fs::write(format!("/proc/{pid}/gid_map"), format!("{GID} {GID} 1\n"))?;
		let userns = File::open(format!("/proc/{pid}/ns/user"))?;
		let tree = open_tree(CWD, src, OpenTreeFlags::OPEN_TREE_CLONE | OpenTreeFlags::OPEN_TREE_CLOEXEC)?;
		let attr = MountAttr::new(
			MountAttrFlags::MOUNT_ATTR_RDONLY,
			MountAttrFlags::empty(),
			MountPropagationFlags::empty(),
		)
		.set_param_flag(MountAttrParamFlags::IdMap(userns.as_fd()));
		mount_setattr(&tree, "", MountSetAttrFlags::AT_EMPTY_PATH, attr)?;
		move_mount(&tree, "", CWD, dst, MoveMountFlags::MOVE_MOUNT_F_EMPTY_PATH)?;
		Ok(())
	})();
	let _ = helper.kill();
	let _ = helper.wait();
	result
}

/// Whether something is mounted at `path`.
fn is_mounted(path: &Path) -> Result<bool> {
	Ok(mountinfo_line(path)?.is_some())
}

/// The source (e.g. the device) of the mount at `path`.
fn mount_source(path: &Path) -> Result<Option<String>> {
	Ok(mountinfo_line(path)?.and_then(|line| {
		// mountinfo: `... <mount point> ... - <fs type> <source> <options>`
		let (_, fs) = line.split_once(" - ")?;
		fs.split(' ').nth(1).map(str::to_owned)
	}))
}

/// The mountinfo line of the (topmost) mount at `path`.
fn mountinfo_line(path: &Path) -> Result<Option<String>> {
	let path = path.to_string_lossy();
	let mountinfo = fs::read_to_string("/proc/self/mountinfo")?;
	Ok(mountinfo.lines().rfind(|l| l.split(' ').nth(4) == Some(&path)).map(str::to_owned))
}

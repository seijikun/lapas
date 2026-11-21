//! Child-side isolation: private mount namespace, loop device, mount, pseudo filesystems, chroot.

use std::{fs::File, path::Path};

use rustix::{
	fd::AsFd,
	io::Errno,
	loop_device::{LoopConfig, LoopFlags, ioctl_loop_configure, ioctl_loop_ctl_get_free},
	mount::{MountFlags, MountPropagationFlags, mount, mount_bind_recursive, mount_change},
	process::{chdir, chroot},
	thread::{UnshareFlags, unshare_unsafe},
};

use crate::Error;

// ###############################################################
// # CONSTANTS

/// Mount point of the image, relative to the working directory.
const MOUNT_DIR: &str = "mnt";

// ###############################################################

/// Mount `image` at `./mnt` in a private mount namespace and chroot into it.
/// Must be called before any other thread exists: unshare and chroot only affect the calling thread.
pub fn enter(image: &Path) -> Result<(), Error> {
	let ctx = |what: &str| {
		let what = what.to_owned();
		move |e: Errno| Error::Sandbox(format!("{what}: {e}"))
	};
	// SAFETY: single threaded at this point (documented precondition).
	unsafe { unshare_unsafe(UnshareFlags::NEWNS) }.map_err(ctx("unshare(CLONE_NEWNS)"))?;
	mount_change("/", MountPropagationFlags::PRIVATE | MountPropagationFlags::REC).map_err(ctx("making / private"))?;

	let (loop_path, loop_dev) = attach_loop(image)?;
	std::fs::create_dir_all(MOUNT_DIR).map_err(|e| Error::Sandbox(format!("creating {MOUNT_DIR}: {e}")))?;
	mount(&loop_path, MOUNT_DIR, "ext4", MountFlags::empty(), None).map_err(ctx("mounting image"))?;
	// The mount holds a reference now; with AUTOCLEAR the loop device detaches itself once the
	// mount (and with it this process' mount namespace) is gone.
	drop(loop_dev);

	// Pseudo filesystems for processes started via exec. Skipped where the image lacks the directory.
	for dir in ["dev", "proc", "sys"] {
		let target = Path::new(MOUNT_DIR).join(dir);
		if target.is_dir() {
			mount_bind_recursive(format!("/{dir}").as_str(), &target).map_err(ctx(&format!("binding /{dir}")))?;
		}
	}
	let run = Path::new(MOUNT_DIR).join("run");
	if run.is_dir() {
		mount("tmpfs", &run, "tmpfs", MountFlags::NOSUID | MountFlags::NODEV, Some(c"mode=755")).map_err(ctx("mounting /run"))?;
	}

	chdir(MOUNT_DIR).map_err(ctx("chdir"))?;
	chroot(".").map_err(ctx("chroot"))?;
	chdir("/").map_err(ctx("chdir /"))?;
	Ok(())
}

fn attach_loop(image: &Path) -> Result<(String, File), Error> {
	let image = open_rw(image)?;
	let control = open_rw(Path::new("/dev/loop-control"))?;
	let mut config = LoopConfig::new(image.as_fd());
	config.info.lo_flags |= LoopFlags::AUTOCLEAR;
	// Another process may grab the free device between GET_FREE and CONFIGURE: retry on EBUSY.
	loop {
		let n = ioctl_loop_ctl_get_free(&control).map_err(|e| Error::Sandbox(format!("LOOP_CTL_GET_FREE: {e}")))?;
		let path = format!("/dev/loop{n}");
		let dev = open_rw(Path::new(&path))?;
		match ioctl_loop_configure(&dev, &config) {
			Ok(()) => return Ok((path, dev)),
			Err(Errno::BUSY) => continue,
			Err(e) => return Err(Error::Sandbox(format!("LOOP_CONFIGURE on {path}: {e}"))),
		}
	}
}

fn open_rw(path: &Path) -> Result<File, Error> {
	File::options()
		.read(true)
		.write(true)
		.open(path)
		.map_err(|e| Error::Sandbox(format!("opening {}: {e}", path.display())))
}

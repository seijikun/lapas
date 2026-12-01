//! Guestdisk finalization: everything lapas needs inside an image before it is published.

use std::path::Path;

use anyhow::{Context, Result};
use chrootd::{Chroot, ExecSpec};

use crate::{datadir::DataDir, env};

// ###############################################################
// # CONSTANTS

/// `res/guest` with ownership and modes from `res/guest.xml` (see build.rs): what replaces existing
/// files, including all folders.
static GUEST_BUNDLE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/guest.tar"));
/// The files of `res/guest` marked `overwrite="false"`: only created if missing, so admins may edit them.
static GUEST_BUNDLE_INITIAL: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/guest-initial.tar"));

/// Root of everything the TFTP server serves: grub2-mknetdir puts grub into `/boot/grub2/<platform>/`
/// (like a local install), the signed shim/grub/MokManager lie next to `grub2/`.
pub const NETBOOT_DIR: &str = "/boot";
/// What finalization recreates in [`NETBOOT_DIR`] next to `grub2/`; the rest of /boot (kernels,
/// initrds) is the distro's. `grub2/` itself is kept: grub2-mknetdir replaces only the files it
/// generates (modules, core images), so files of others (e.g. themes, the grub.cfg hooks) stay.
const NETBOOT_FILES: [&str; 3] = ["/boot/shim.efi", "/boot/grub.efi", "/boot/MokManager.efi"];
/// The guest agent, bundled from the guest crate (see build.rs).
const AGENT: &str = "/usr/lib/lapas/lapas-guest-agent";
const SIGNED_EFI: [&str; 3] = ["/usr/share/efi/x86_64/shim.efi", "/usr/share/efi/x86_64/grub.efi", "/usr/share/efi/x86_64/MokManager.efi"];

// ###############################################################

/// Start a chroot daemon on `image`. Keep the scratch folder alive as long as the daemon runs.
pub async fn spawn_chroot(dir: &DataDir, image: &Path) -> Result<(Chroot, tempfile::TempDir)> {
	let scratch = tempfile::Builder::new().prefix("chrootd-").tempdir_in(dir.tmp())?;
	let mut cmd = env::privileged_command(std::env::current_exe()?, [Path::new("chrootd"), image], &[])?;
	cmd.current_dir(scratch.path());
	let chroot = Chroot::spawn(cmd).await.context("starting chroot daemon")?;
	Ok((chroot, scratch))
}

/// Prepare `image` for publishing: netboot files, bundled guest files, base home `.keep` rules and initrds.
pub async fn finalize(dir: &DataDir, image: &Path) -> Result<()> {
	let (chroot, _scratch) = spawn_chroot(dir, image).await?;

	tracing::info!("preparing netboot files");
	chroot
		.run(
			ExecSpec::new("rm").args(["-rf"].into_iter().chain(NETBOOT_FILES)),
			tokio::io::empty(),
		)
		.await?;
	chroot
		.run(
			ExecSpec::new("grub2-mknetdir").args([&format!("--net-directory={NETBOOT_DIR}"), "--subdir=grub2"]),
			tokio::io::empty(),
		)
		.await?;
	chroot
		.run(
			ExecSpec::new("cp").args(SIGNED_EFI.into_iter().chain([NETBOOT_DIR])),
			tokio::io::empty(),
		)
		.await?;

	// after the netboot files, so the bundle may add files to grub2/; before everything
	// that uses the bundle (guest agent, .keep rules, dracut module). The replaced files first: they
	// bring the folders.
	tracing::info!("extracting bundled guest files");
	chroot
		.run(
			ExecSpec::new("tar").args(["-x", "-p", "--numeric-owner", "--overwrite", "-C", "/"]),
			GUEST_BUNDLE,
		)
		.await?;
	chroot
		.run(
			ExecSpec::new("tar").args(["-x", "-p", "--numeric-owner", "--skip-old-files", "-C", "/"]),
			GUEST_BUNDLE_INITIAL,
		)
		.await?;

	// shared by all players: only what the base layer rules keep
	tracing::info!("applying the base home's .keep rules");
	chroot
		.run(
			ExecSpec::new(AGENT).args(["keep", "base", "/mnt/homeBase/.keep", "/mnt/homeBase"]),
			tokio::io::empty(),
		)
		.await?;

	// the initrd contains bundled files (dracut config and the lapas module)
	tracing::info!("rebuilding initrds");
	chroot
		.run(
			ExecSpec::new("dracut").args(["--quiet", "--force", "--regenerate-all"]),
			tokio::io::empty(),
		)
		.await?;

	// every booting client generates its own machine-id (admin sessions would otherwise persist one)
	chroot.write("/etc/machine-id", "").await?;

	chroot.close().await?;
	Ok(())
}

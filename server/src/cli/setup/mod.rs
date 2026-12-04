//! `lapas setup`: create a data folder including the initial guestdisk (revision 1).

mod download;
mod prompts;

use std::{
	ffi::OsStr,
	os::unix::fs::PermissionsExt,
	path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};

use crate::{
	api::API_SOCKET,
	datadir::DataDir,
	env,
	image::{GUEST_FS_UUID, ImageStore},
};

// ###############################################################
// # CONSTANTS

static INSTALL_SCRIPT: &str = include_str!("../../../../res/install.sh");
const SERVICE_FILE: &str = "/etc/systemd/system/lapas.service";
/// Where the service's binary is installed: wherever setup ran from (e.g. a `mnt_t` path under SELinux)
/// may not be executable by systemd, a file created here gets the system's binary label.
const SERVICE_EXE: &str = "/usr/local/bin/lapas";

// ###############################################################

/// `lapas setup`: ask for the configuration, install the guest OS and create the data folder in `folder`.
pub async fn run(folder: PathBuf) -> Result<()> {
	env::require_tools(&["mkfs.ext4", "unshare", "mount", "umount", "chroot", "tar", "xz", "systemd-firstboot", "ip", "nft"])?;
	if !env::is_root() {
		env::require_tools(&["sudo"])?;
		tracing::warn!("not running as root (development mode): privileged steps use sudo, no systemd service is installed");
	}
	ensure!(
		tokio::net::UnixStream::connect(API_SOCKET).await.is_err(),
		"a lapas server is running ({API_SOCKET} is accepting connections)"
	);
	std::fs::create_dir_all(&folder).with_context(|| format!("creating {}", folder.display()))?;
	let dir = DataDir::new(folder.canonicalize()?);
	ensure!(!dir.config().exists(), "{} already contains a lapas.toml", dir.root().display());
	ensure!(
		fsutil::supports_reflink(dir.root())?,
		"{} is not on a filesystem supporting reflink copies (e.g. btrfs, xfs)",
		dir.root().display()
	);

	let answers = tokio::task::spawn_blocking(prompts::ask).await??;
	let not_empty = std::fs::read_dir(dir.root())?.next().is_some();
	if not_empty {
		if !prompts::confirm(&format!("{} is not empty. Delete its content?", dir.root().display()))? {
			bail!("aborted");
		}
		for entry in std::fs::read_dir(dir.root())? {
			let path = entry?.path();
			let result = if path.is_dir() && !path.is_symlink() {
				std::fs::remove_dir_all(&path)
			} else {
				std::fs::remove_file(&path)
			};
			result.with_context(|| format!("deleting {}", path.display()))?;
		}
	}

	dir.create_structure()?;
	let store = ImageStore::new(dir.clone());
	let image = store.create_empty_pending(answers.config.guest.disk_size)?;
	let work = tempfile::Builder::new().prefix("setup-").tempdir_in(dir.tmp())?;
	let script = work.path().join("install.sh");
	std::fs::write(&script, INSTALL_SCRIPT)?;
	std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
	let rootfs = download::rootfs(work.path()).await?;

	tracing::info!("installing the guest OS, this takes a while");
	let rootfs = rootfs.to_string_lossy();
	let env = [
		("LAPAS_GUEST_ROOTFS", rootfs.as_ref()),
		("LAPAS_GUEST_FS_UUID", GUEST_FS_UUID),
		("LAPAS_GUEST_ROOT_PASSWORD", answers.config.guest.root_password.as_str()),
		("LAPAS_GUEST_KEYMAP", answers.keymap.as_str()),
		("LAPAS_GUEST_X11_LAYOUT", answers.x11_layout.as_str()),
		("LAPAS_GUEST_LOCALE", answers.locale.as_str()),
		("LAPAS_GUEST_TIMEZONE", answers.timezone.as_str()),
	];
	let args: [&OsStr; 5] = ["--mount".as_ref(), "--propagation".as_ref(), "private".as_ref(), script.as_ref(), image.as_ref()];
	let status = env::privileged_command("unshare", args, &env)?
		.current_dir(work.path())
		.status()
		.await?;
	ensure!(status.success(), "install.sh failed ({status})");

	let rev = store.commit_pending().await?;
	answers.config.save(&dir.config())?;
	tracing::info!(revision = rev, config = %dir.config().display(), "data folder created");

	if env::is_root() {
		// last step: the service runs the installed copy, the original would only invite running a stale binary
		if let Some(original) = install_service(&dir).await? {
			match std::fs::remove_file(&original) {
				Ok(()) => tracing::info!(path = %original.display(), "removed the original binary, use {SERVICE_EXE} from now on"),
				Err(e) => tracing::warn!(path = %original.display(), "could not remove the original binary: {e}"),
			}
		}
	}
	Ok(())
}

/// Install the running binary to [`SERVICE_EXE`], then write and enable a systemd unit that runs `lapas serve` in `dir`.
/// Returns the path the binary was copied from, if it didn't already run from [`SERVICE_EXE`].
async fn install_service(dir: &DataDir) -> Result<Option<PathBuf>> {
	let exe = Path::new(SERVICE_EXE);
	let current = std::env::current_exe()?.canonicalize()?;
	let copied = current != exe;
	if copied {
		// copy next to the target and rename over it: replacing a running binary in place fails with ETXTBSY
		let tmp = exe.with_extension("new");
		std::fs::copy(&current, &tmp).with_context(|| format!("copying {} to {}", current.display(), tmp.display()))?;
		std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
		std::fs::rename(&tmp, exe).with_context(|| format!("installing {SERVICE_EXE}"))?;
		tracing::info!(from = %current.display(), "installed {SERVICE_EXE}");
	}
	let unit = format!(
		"[Unit]\nDescription=LAPAS LAN party server\nAfter=network-online.target\nWants=network-online.target\n\n\
		 [Service]\nType=simple\nWorkingDirectory={}\nExecStart={} serve\nRestart=on-failure\n\n\
		 [Install]\nWantedBy=multi-user.target\n",
		dir.root().display(),
		exe.display()
	);
	std::fs::write(SERVICE_FILE, unit).with_context(|| format!("writing {SERVICE_FILE}"))?;
	for args in [&["daemon-reload"][..], &["enable", "lapas.service"]] {
		let status = env::command("systemctl")?.args(args).status().await?;
		ensure!(status.success(), "systemctl {} failed", args.join(" "));
	}
	tracing::info!("installed and enabled lapas.service; start it with `systemctl start lapas`");
	Ok(copied.then_some(current))
}

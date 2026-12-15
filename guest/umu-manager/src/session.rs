//! Starting an application. Each start gets a throw-away copy of the bottle's prefix: a fuse-overlayfs
//! with the bottle's prefix as the read-only lower layer, its files shown as the user's own,
//! and an upper layer on the user's runtime tmpfs. Nothing the application writes survives it.
//! Everything runs as the user, no root involved:
//!
//!   start        systemd-run --user: a transient unit of the user's systemd, named after the
//!                bottle. systemd refuses a second unit of the same name, so each user runs a
//!                bottle only once at a time. Its runtime directory is the session's folder. The
//!                application gets the user manager's environment (display, session bus, ...:
//!                imported by the desktop session at login), not the caller's.
//!   session run  (in the unit) mounts the overlay, runs umu-run, unmounts the overlay again
//!
//! With `--persist` (base user only), the application runs directly in the bottle's prefix instead:
//! no overlay, no hooks, no persisted files or registry keys, like winecfg and exec.

use std::{
	env,
	ffi::OsString,
	fs,
	path::{Path, PathBuf},
	process::{Command, ExitStatus},
};

use anyhow::{Context, Result, bail};
use rustix::{
	io::Errno,
	process::{WaitOptions, getgid, getpid, getuid, set_child_subreaper, wait},
};

use crate::{
	hooks::{self, Stage},
	persist,
	repo::{Bottle, Repo, Shortcut},
	ui, umu,
};

// ###############################################################

/// One run of a bottle's shortcut by the user: its folder, the overlay mounted in it, and the
/// game run on top of it.
///
/// Folder layout (the unit's runtime directory, on the user's runtime tmpfs):
///   prefix/           the mounted overlay: the prefix the application runs in
///   overlay/upper/    the overlay's writable layer: everything the application changes
///   overlay/work/     fuse-overlayfs' work folder
pub struct Session<'a> {
	repo: &'a Repo,
	bottle: Bottle,
	shortcut: Shortcut,
	folder: PathBuf,
	/// Run directly in the bottle's prefix, keeping every change (base user only).
	persist: bool,
}

impl<'a> Session<'a> {
	/// The session of a bottle's shortcut, with the folder its unit gets in the user's runtime
	/// directory. With `persist`, it runs in the bottle's prefix itself: only for the base user.
	pub fn setup(repo: &'a Repo, bottle: &str, shortcut: &str, persist: bool) -> Result<Session<'a>> {
		if persist {
			repo.require_base_user()?;
		}
		let bottle = repo.bottle(bottle)?;
		let shortcut = bottle.shortcut(shortcut)?;
		let runtime = env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is not set")?;
		let folder = Path::new(&runtime).join(Self::unit_name(&bottle.name));
		Ok(Session {
			repo,
			bottle,
			shortcut,
			folder,
			persist,
		})
	}

	/// The systemd unit name of a bottle's sessions, unique per bottle (and user).
	fn unit_name(bottle: &str) -> String {
		format!("lapas-umu-{bottle}")
	}

	/// The mounted overlay: the session's copy of the bottle's prefix, which the application runs in.
	fn prefix_path(&self) -> PathBuf {
		self.folder.join("prefix")
	}

	/// The overlay's writable layer.
	fn overlay_upper_path(&self) -> PathBuf {
		self.folder.join("overlay/upper")
	}

	/// fuse-overlayfs' work folder.
	fn overlay_work_path(&self) -> PathBuf {
		self.folder.join("overlay/work")
	}

	/// Starts the session as a transient unit of the user's systemd and waits for it, with a
	/// progress window. The unit runs `session run`, which calls [`Session::run`].
	pub fn start(&self) -> Result<ExitStatus> {
		let unit = Self::unit_name(&self.bottle.name);
		// Unmounts a leftover overlay when the unit is killed (quietly: usually already
		// unmounted). systemd-run does not expand %t in properties, hence the full path.
		let unmount = format!("-/usr/bin/fusermount3 -uzq {}", self.prefix_path().display());
		let mut command = Command::new("systemd-run");
		command
			.args(["--user", "--quiet", "--collect", "--wait", "--pipe"])
			.arg(format!("--unit={unit}"))
			.arg(format!(
				"--description=lapasUmuManager: {} ({})",
				self.bottle.name, self.shortcut.name
			))
			.arg(format!("--property=RuntimeDirectory={unit}"))
			.arg(format!("--property=ExecStopPost={unmount}"))
			.arg("--")
			.arg(env::current_exe()?)
			.args(["session", "run", &self.bottle.name, &self.shortcut.name])
			.args(self.persist.then_some("--persist"));
		ui::run_with_progress(&mut command, &self.shortcut.settings.name)
	}

	/// Creates the folders and mounts the overlay: the bottle's prefix as lower layer, the base
	/// user's files shown as the user's own.
	fn mount(&self) -> Result<()> {
		for folder in [self.prefix_path(), self.overlay_upper_path(), self.overlay_work_path()] {
			fs::create_dir_all(&folder).with_context(|| format!("{}", folder.display()))?;
		}
		let (uid, gid) = (getuid().as_raw(), getgid().as_raw());
		let options = format!(
			"lowerdir={},upperdir={},workdir={},squash_to_uid={uid},squash_to_gid={gid}",
			self.bottle.prefix_path().display(),
			self.overlay_upper_path().display(),
			self.overlay_work_path().display()
		);
		if !Command::new("fuse-overlayfs")
			.args(["-o", &options])
			.arg(self.prefix_path())
			.status()?
			.success()
		{
			bail!("fuse-overlayfs failed to mount {}", self.prefix_path().display());
		}
		Ok(())
	}

	/// Unmounts the overlay. A failure is only reported: the unit's stop unmounts again.
	fn unmount(&self) {
		let unmounted = Command::new("fusermount3").arg("-u").arg(self.prefix_path()).status();
		if !unmounted.is_ok_and(|status| status.success()) {
			eprintln!("Could not unmount {}", self.prefix_path().display());
		}
	}

	// ###########################################################################################
	// # APPLICATION EXECUTION (run inside systemd-run)

	/// Runs the session inside its unit: creates the folders, mounts the overlay, runs the application,
	/// unmounts again. With `persist`, only runs the application in the bottle's prefix.
	pub fn run(&self) -> Result<ExitStatus> {
		if env::var_os("RUNTIME_DIRECTORY").is_none_or(|folder| Path::new(&folder) != self.folder) {
			bail!("session only runs in its systemd unit");
		}
		match self.persist {
			true => self.run_application(&self.bottle.prefix_path()),
			false => {
				self.mount()?;
				let status = self.run_persisted();
				self.unmount();
				status
			},
		}
	}

	/// With the overlay mounted: restores the persisted files and registry keys, runs the application,
	/// saves both again, with the bottle's hooks in between. For the base user, also prints
	/// what the application changed, to help fill the persist lists.
	fn run_persisted(&self) -> Result<ExitStatus> {
		let settings = self.bottle.settings()?;
		let paths = persist::files::relative_paths(&settings.persist)?;
		let keys = persist::registry::listed_keys(&settings.persist_registry)?;
		let data = persist::files::data_folder(&self.bottle.name)?;
		let registry = persist::registry::registry_folder(&self.bottle.name)?;
		fs::create_dir_all(&data).with_context(|| format!("{}", data.display()))?;
		self.run_hook(Stage::PreRestore, None)?;
		persist::files::restore(&data, &self.prefix_path())?;
		persist::registry::restore(&registry, &self.prefix_path(), &keys)?;
		self.run_hook(Stage::PreStart, None)?;
		let status = self.run_application(&self.prefix_path())?;
		self.run_hook(Stage::PostExit, Some(status))?;
		persist::files::save(&self.prefix_path(), &data, &paths)?;
		persist::registry::save(&self.prefix_path(), &registry, &keys)?;
		self.run_hook(Stage::PostSave, Some(status))?;
		if self.repo.is_base_user() {
			persist::files::print_changes(&self.overlay_upper_path())?;
			persist::registry::print_changes(&self.bottle.prefix_path(), &self.prefix_path())?;
		}
		Ok(status)
	}

	/// Runs a stage of the bottle's hooks.sh with the session's paths in its environment (and,
	/// after the run, the application's exit code).
	fn run_hook(&self, stage: Stage, status: Option<ExitStatus>) -> Result<()> {
		let user = persist::user_folder(&self.bottle.name)?;
		let proton = self.repo.proton_path(&self.bottle.settings()?.proton);
		let mut env: Vec<(&str, OsString)> = vec![
			("LAPAS_BOTTLE", self.bottle.name.clone().into()),
			("LAPAS_SHORTCUT", self.shortcut.name.clone().into()),
			("LAPAS_UNIT", Self::unit_name(&self.bottle.name).into()),
			("LAPAS_BOTTLE_PATH", self.bottle.path.clone().into()),
			("LAPAS_BOTTLE_PREFIX", self.bottle.prefix_path().into()),
			("LAPAS_PREFIX", self.prefix_path().into()),
			("LAPAS_SESSION_PATH", self.folder.clone().into()),
			("LAPAS_OVERLAY_UPPER", self.overlay_upper_path().into()),
			("LAPAS_OVERLAY_WORK", self.overlay_work_path().into()),
			("LAPAS_PERSIST_DATA", persist::files::data_folder(&self.bottle.name)?.into()),
			(
				"LAPAS_PERSIST_REGISTRY",
				persist::registry::registry_folder(&self.bottle.name)?.into(),
			),
			("LAPAS_USER_PATH", user.into()),
			("LAPAS_PROTON", proton.into()),
			("LAPAS_IS_BASE_USER", if self.repo.is_base_user() { "1" } else { "0" }.into()),
		];
		if let Some(status) = status {
			env.push(("LAPAS_EXIT_CODE", status.code().unwrap_or(1).to_string().into()));
		}
		hooks::run(&self.bottle.hooks_path(), &self.bottle.path, stage, env)
	}

	/// Runs the shortcut's binary with umu-run in `prefix` (the overlay, or the bottle's own prefix)
	/// and waits until it and all of Wine have exited, so the prefix's files (registry included)
	/// are complete.
	fn run_application(&self, prefix: &Path) -> Result<ExitStatus> {
		umu::ensure()?;
		let settings = &self.shortcut.settings;
		let binary = prefix.join(&settings.binary);
		// Wine's processes outliving umu-run (the wineserver detaches itself) become children of
		// this process, so wait_for_children can wait for them.
		set_child_subreaper(Some(getpid())).context("Becoming the subreaper of Wine's processes")?;
		let status = umu::command(self.repo, &self.bottle, prefix, &binary.to_string_lossy(), &settings.args)?
			.current_dir(prefix.join(&settings.working_directory))
			.status()
			.context("Starting umu-run")?;
		wait_for_children()?;
		Ok(status)
	}
}

/// Waits until every child of this process has exited. As the subreaper of Wine's processes
/// (see run_application), these are all of Wine's processes that outlived umu-run: the
/// wineserver writes the registry files when it exits, a few seconds after the application.
fn wait_for_children() -> Result<()> {
	loop {
		match wait(WaitOptions::empty()) {
			Ok(_) | Err(Errno::INTR) => {},
			Err(Errno::CHILD) => return Ok(()),
			Err(err) => return Err(err).context("Waiting for Wine's processes"),
		}
	}
}

// ###############################################################

/// Whether an application of the bottle is running right now, for any user: a fuse-overlayfs process
/// has the bottle's prefix as its lower layer.
pub fn is_running(bottle: &Bottle) -> bool {
	let lower = format!("lowerdir={},", bottle.prefix_path().display());
	let Ok(processes) = fs::read_dir("/proc") else {
		return false;
	};
	processes.flatten().any(|entry| {
		fs::read(entry.path().join("cmdline")).is_ok_and(|cmdline| {
			let cmdline = String::from_utf8_lossy(&cmdline);
			let mut args = cmdline.split('\0');
			args.next().is_some_and(|program| program.ends_with("fuse-overlayfs")) && args.any(|arg| arg.contains(&lower))
		})
	})
}

//! Starting an application. Each start gets a throw-away copy of the bottle's prefix: a fuse-overlayfs
//! with the bottle's prefix as the read-only lower layer, its files shown as the user's own,
//! and an upper layer on a private tmpfs. Nothing the application writes survives it.
//! Everything runs as the user, no root involved:
//!
//!   start        takes the bottle's lock (one session per bottle and user), enters new
//!                namespaces (see the namespace module) and starts `session run` as their PID 1,
//!                with a progress window. Ctrl+C, SIGTERM and SIGHUP are passed on to it.
//!   session run  (PID 1) mounts the tmpfs and the overlay, runs the hooks, the application and the
//!                persistence. Stopped by a signal, it terminates the application, then still saves.
//!                When it ends, everything left in the namespace is killed and the mounts vanish.
//!
//! With `--persist` (base user only), the application runs directly in the bottle's prefix instead:
//! no overlay, no hooks, no persisted files or registry keys, like winecfg and exec.

use std::{
	env,
	ffi::OsString,
	fs::{self, File},
	os::unix::process::CommandExt,
	path::{Path, PathBuf},
	process::{Command, ExitStatus},
	sync::atomic::{AtomicBool, Ordering},
	thread,
};

use anyhow::{Context, Result, anyhow, bail};
use rustix::{
	fs::{FlockOperation, flock},
	mount::mount_bind,
	process::{Pid, getgid, getpid, getuid},
};
use signal_hook::iterator::Signals;

use crate::{
	hooks::{self, Stage},
	namespace, persist,
	repo::{Bottle, Repo, Shortcut},
	ui, umu,
};

// ###############################################################
// # CONSTANTS

/// Set in session run when a stop signal arrived: the application is not started anymore.
static STOPPING: AtomicBool = AtomicBool::new(false);

// ###############################################################

/// One run of a bottle's shortcut by the user: its folder, the overlay mounted in it, and the
/// game run on top of it.
///
/// Folder layout ($XDG_RUNTIME_DIR/lapas-umu-<bottle>/, with a private tmpfs mounted on it):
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
	/// The session of a bottle's shortcut, with its folder in the user's runtime directory. With `persist`, it runs in the bottle's prefix itself: only for the base user.
	pub fn setup(repo: &'a Repo, bottle: &str, shortcut: &str, persist: bool) -> Result<Session<'a>> {
		if persist {
			repo.require_base_user()?;
		}
		let bottle = repo.bottle(bottle)?;
		let shortcut = bottle.shortcut(shortcut)?;
		let runtime = env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is not set")?;
		let folder = Path::new(&runtime).join(format!("lapas-umu-{}", bottle.name));
		Ok(Session {
			repo,
			bottle,
			shortcut,
			folder,
			persist,
		})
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

	/// Starts the session: takes the bottle's lock, enters the namespaces and runs `session run`
	/// as their PID 1 with a progress window, passing stop signals on to it.
	pub fn start(&self) -> Result<ExitStatus> {
		let _lock = self.lock()?;
		// Opened first: everything start starts after entering the namespaces lands in the session's
		// PID namespace, and would count as part of the session there
		let progress = ui::Progress::spawn(&self.shortcut.settings.name);
		namespace::enter()?;
		let mut command = Command::new(env::current_exe()?);
		command
			.args(["session", "run", &self.bottle.name, &self.shortcut.name])
			.args(self.persist.then_some("--persist"));
		// SAFETY: prepare_init only makes system calls, no allocations or locks
		unsafe { command.pre_exec(namespace::prepare_init) };
		let status = progress.run(&mut command).context("Starting the session");
		let _ = fs::remove_dir(&self.folder);
		status
	}

	/// Locks the bottle for this user while the returned file stays open: a second start fails.
	fn lock(&self) -> Result<File> {
		let path = self.folder.with_file_name(format!("lapas-umu-{}.lock", self.bottle.name));
		let file = File::create(&path).with_context(|| format!("{}", path.display()))?;
		flock(&file, FlockOperation::NonBlockingLockExclusive).map_err(|_| anyhow!("{} is already running", self.bottle.name))?;
		Ok(file)
	}

	/// Mounts the session's tmpfs on its folder and the session's prefix in it: with `persist` the
	/// bottle's prefix itself (bind mount), otherwise the overlay with the bottle's prefix as lower
	/// layer, the base user's files shown as the user's own.
	fn mount(&self) -> Result<()> {
		fs::create_dir_all(&self.folder).with_context(|| format!("{}", self.folder.display()))?;
		namespace::mount_tmpfs(&self.folder)?;
		match self.persist {
			true => {
				fs::create_dir(self.prefix_path())?;
				mount_bind(self.bottle.prefix_path(), self.prefix_path())?;
			},
			false => {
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
			},
		}
		Ok(())
	}

	// ###########################################################################################
	// # APPLICATION EXECUTION (session run, PID 1 of the session's namespaces)

	/// Runs the session as PID 1 of its namespaces: mounts, drops the right to mount again, then
	/// runs the application (in the overlay with persistence and hooks, or with `persist` directly
	/// in the bottle's prefix). Stop signals terminate the application; the run goes on from there.
	pub fn run(&self) -> Result<ExitStatus> {
		if getpid() != Pid::INIT {
			bail!("session run only runs as PID 1 of the namespaces of start");
		}
		namespace::mount_proc()?;
		self.mount()?;
		namespace::drop_capabilities()?;
		setup_stop_signal_handler(|| {
			STOPPING.store(true, Ordering::SeqCst);
			namespace::terminate_others();
		})?;
		match self.persist {
			true => self.run_application(&self.prefix_path()),
			false => self.run_persisted(),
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
			persist::files::print_changes(&self.overlay_upper_path(), &paths)?;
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
		if STOPPING.load(Ordering::SeqCst) {
			bail!("Stopped before the application started");
		}
		umu::ensure(self.repo)?;
		let settings = &self.shortcut.settings;
		let binary = prefix.join(&settings.binary);
		let status = umu::command(self.repo, &self.bottle, prefix, &binary.to_string_lossy(), &settings.args)?
			.current_dir(prefix.join(&settings.working_directory))
			.status()
			.context("Starting umu-run")?;
		namespace::wait_for_others();
		umu::fix_runtime_permissions(self.repo)?;
		Ok(status)
	}
}

/// Registers `on_stop` to be called (in a thread of its own) for every Ctrl+C, SIGTERM and SIGHUP,
/// instead of dying. Returns right away.
fn setup_stop_signal_handler(on_stop: impl Fn() + Send + 'static) -> Result<()> {
	let mut signals = Signals::new(ui::STOP_SIGNALS).context("Handling stop signals")?;
	thread::spawn(move || signals.forever().for_each(|_| on_stop()));
	Ok(())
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

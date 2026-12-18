//! The repository in /games/umuManager: bottles and Protons. It belongs to the base user, who
//! is the only one changing it. Everyone else only reads it.

use std::{
	collections::BTreeMap,
	fs,
	os::unix::fs::MetadataExt,
	path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use rustix::process::geteuid;
use serde::{Deserialize, Serialize};

use crate::io::subfolders;

// ###############################################################
// # CONSTANTS

pub const REPO_PATH: &str = "/games/umuManager";

const DEFAULT_SHORTCUT: &str = r#"[shortcut]
name = "Name of Desktop Launcher"
visible = true
keywords = []
comment = "Comment shown in Desktop Launcher"
binary = "drive_c/.../game.exe"
working_directory = "drive_c/..."
args = []
"#;

const DEFAULT_HOOKS: &str = r#"# Hooks of this bottle, run in each session as the user (see README: Hooks).
# Only function definitions belong here. A non-zero return of a pre_* function vetoes the start.
# Helpers: lapas_screen_width, lapas_screen_height, lapas_fill_template, lapas_random_key,
# lapas_goldberg_config, lapas_reg_set (see README: Hooks).

function pre_restore() {
	lapas_goldberg_config
}
# function pre_start() {}
# function post_exit() {}
# function post_save() {}
"#;

// ###############################################################

/// The application repository in /games/umuManager, giving access to its bottles and Protons.
pub struct Repo {
	pub path: PathBuf,
}

impl Repo {
	/// Opens the repository, completing its folder layout when called by the base user.
	pub fn open() -> Result<Repo> {
		let repo = Repo {
			path: PathBuf::from(REPO_PATH),
		};
		if !repo.path.is_dir() {
			bail!("{REPO_PATH} does not exist");
		}
		// The base user keeps the layout complete
		if repo.is_base_user() {
			fs::create_dir_all(repo.bottles_path())?;
			fs::create_dir_all(repo.protons_path())?;
			fs::create_dir_all(repo.runtime_path())?;
		}
		Ok(repo)
	}

	/// Whether the calling user is the base user (the repository's owner), who may change it.
	pub fn is_base_user(&self) -> bool {
		fs::metadata(&self.path).is_ok_and(|meta| meta.uid() == geteuid().as_raw())
	}

	/// Fails unless the calling user is the base user, guarding commands that change the repository.
	pub fn require_base_user(&self) -> Result<()> {
		if !self.is_base_user() {
			bail!("Only the owner of {REPO_PATH} (the base user) can do this");
		}
		Ok(())
	}

	/// The folder holding all bottles.
	fn bottles_path(&self) -> PathBuf {
		self.path.join("bottles")
	}

	/// The folder holding all unpacked Proton builds.
	pub fn protons_path(&self) -> PathBuf {
		self.path.join("protons")
	}

	/// The shared umu folders (UMU_FOLDERS_PATH): umu-launcher and the Steam Linux Runtime in umu/.
	pub fn runtime_path(&self) -> PathBuf {
		self.path.join("runtime")
	}

	/// The umu folder in the runtime folder (umu-run and the runtimes).
	pub fn runtime_umu_folder(&self) -> PathBuf {
		self.runtime_path().join("umu")
	}

	/// The downloaded umu-run.
	pub fn umu_run_path(&self) -> PathBuf {
		self.runtime_umu_folder().join("umu-run")
	}

	/// The folder of the Proton build with the given name.
	pub fn proton_path(&self, name: &str) -> PathBuf {
		self.protons_path().join(name)
	}

	/// All bottles with valid names, sorted by name.
	pub fn bottles(&self) -> Result<Vec<Bottle>> {
		Ok(subfolders(&self.bottles_path())?
			.into_iter()
			.filter(|name| valid_bottle_name(name))
			.map(|name| self.bottle_at(&name))
			.collect())
	}

	/// The bottle with the given name, failing for invalid or unknown names.
	pub fn bottle(&self, name: &str) -> Result<Bottle> {
		if !valid_bottle_name(name) {
			bail!("Invalid bottle name: {name}");
		}
		let bottle = self.bottle_at(name);
		if !bottle.path.is_dir() {
			bail!("Unknown bottle name: {name}");
		}
		Ok(bottle)
	}

	/// The bottle of that name, whether it exists or not.
	fn bottle_at(&self, name: &str) -> Bottle {
		Bottle {
			name: name.to_string(),
			path: self.bottles_path().join(name),
		}
	}

	/// The names of all installed Proton builds, sorted.
	pub fn protons(&self) -> Result<Vec<String>> {
		subfolders(&self.protons_path())
	}

	/// A new bottle: an empty prefix, a bottle.conf naming the first Proton, a template shortcut.
	pub fn create_bottle(&self, name: &str) -> Result<Bottle> {
		if !valid_bottle_name(name) {
			bail!("Invalid bottle name: {name} (allowed: letters, digits, '_', '-', '.')");
		}
		let Some(proton) = self.protons()?.into_iter().next() else {
			bail!("Setup at least one proton environment first");
		};
		let bottle = self.bottle_at(name);
		if bottle.path.exists() {
			bail!("Bottle already exists: {name}");
		}
		fs::create_dir_all(bottle.prefix_path())?;
		let settings = BottleFile {
			bottle: BottleSettings {
				proton,
				..Default::default()
			},
		};
		fs::write(bottle.path.join("bottle.conf"), toml::to_string(&settings)?)?;
		fs::write(bottle.path.join("game.shortcut"), DEFAULT_SHORTCUT)?;
		fs::write(bottle.hooks_path(), DEFAULT_HOOKS)?;
		Ok(bottle)
	}

	/// Delete a bottle, unless an application of it is running right now.
	pub fn delete_bottle(&self, name: &str) -> Result<()> {
		let bottle = self.bottle(name)?;
		if crate::session::is_running(&bottle) {
			bail!("{name} is running right now");
		}
		fs::remove_dir_all(&bottle.path).with_context(|| format!("{}", bottle.path.display()))
	}
}

/// Bottle names end up in folder and file names: letters, digits, '_', '-', '.'
pub fn valid_bottle_name(name: &str) -> bool {
	!name.is_empty() && !name.starts_with(['.', '-']) && name.chars().all(|c| c.is_ascii_alphanumeric() || "_-.".contains(c))
}

/// Whether a shortcut name is safe to use as a file name inside the bottle folder.
fn valid_shortcut_name(name: &str) -> bool {
	!name.is_empty() && !name.starts_with('.') && !name.contains(['/', '\0'])
}

/// Reads and parses a TOML file, naming the file in errors.
fn read_toml<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T> {
	let text = fs::read_to_string(path).with_context(|| format!("{}", path.display()))?;
	toml::from_str(&text).with_context(|| format!("{}", path.display()))
}

// ###############################################################

/// The layout of bottle.conf: a single [bottle] table.
#[derive(Deserialize, Serialize)]
struct BottleFile {
	bottle: BottleSettings,
}

/// A bottle's settings from bottle.conf: its Proton, the files users keep, extra environment variables.
#[derive(Default, Deserialize, Serialize)]
pub struct BottleSettings {
	pub proton: String,
	/// Files and folders (relative to the prefix) saved per user after a run and restored before the next one.
	#[serde(default)]
	pub persist: Vec<String>,
	/// Registry keys (e.g. `HKCU\Software\App`, with subkeys) saved per user after a run and restored before the next one.
	#[serde(default)]
	pub persist_registry: Vec<String>,
	#[serde(default)]
	pub launcher_env: BTreeMap<String, String>,
}

/// A bottle: one application's folder with its settings, shortcuts and Wine prefix.
pub struct Bottle {
	pub name: String,
	pub path: PathBuf,
}

impl Bottle {
	/// The bottle's Wine prefix folder.
	pub fn prefix_path(&self) -> PathBuf {
		self.path.join("prefix")
	}

	/// The bottle's hooks.sh (optional), see the hooks module.
	pub fn hooks_path(&self) -> PathBuf {
		self.path.join("hooks.sh")
	}

	/// Reads the bottle's bottle.conf.
	pub fn settings(&self) -> Result<BottleSettings> {
		Ok(read_toml::<BottleFile>(&self.path.join("bottle.conf"))?.bottle)
	}

	/// All of the bottle's shortcuts, sorted by name.
	pub fn shortcuts(&self) -> Result<Vec<Shortcut>> {
		let mut names: Vec<String> = fs::read_dir(&self.path)?
			.filter_map(|entry| entry.ok())
			.filter_map(|entry| entry.file_name().into_string().ok())
			.filter_map(|file| file.strip_suffix(".shortcut").map(str::to_string))
			.filter(|name| valid_shortcut_name(name))
			.collect();
		names.sort();
		names.iter().map(|name| self.shortcut(name)).collect()
	}

	/// The shortcut with the given name, failing for invalid or unknown names.
	pub fn shortcut(&self, name: &str) -> Result<Shortcut> {
		let path = self.path.join(format!("{name}.shortcut"));
		if !valid_shortcut_name(name) || !path.is_file() {
			bail!("Unknown shortcut: {name}");
		}
		let settings = read_toml::<ShortcutFile>(&path)?.shortcut;
		Ok(Shortcut {
			name: name.to_string(),
			path,
			settings,
		})
	}
}

// ###############################################################

/// The layout of a .shortcut file: a single [shortcut] table.
#[derive(Deserialize)]
struct ShortcutFile {
	shortcut: ShortcutSettings,
}

/// A shortcut's settings: launcher name and text, and the program it starts.
#[derive(Deserialize)]
pub struct ShortcutSettings {
	pub name: String,
	#[serde(default = "default_true")]
	pub visible: bool,
	#[serde(default)]
	pub keywords: Vec<String>,
	#[serde(default)]
	pub comment: String,
	pub binary: String,
	/// Relative to the prefix. Required: most applications fail without the right one.
	pub working_directory: String,
	#[serde(default)]
	pub args: Vec<String>,
}

/// Serde default for settings that are on unless set otherwise.
fn default_true() -> bool {
	true
}

/// A shortcut: one startable program of a bottle, defined by its .shortcut file.
pub struct Shortcut {
	pub name: String,
	pub path: PathBuf,
	pub settings: ShortcutSettings,
}

impl Shortcut {
	/// The icon has the shortcut's file name with one of these extensions.
	pub fn icon(&self) -> Option<PathBuf> {
		["svg", "png", "xpm", "tga", "jpg", "ico"]
			.iter()
			.map(|ext| self.path.with_extension(ext))
			.find(|path| path.is_file())
	}
}

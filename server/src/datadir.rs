//! Layout of the managed data folder (see DESIGN.md `Data Folder`).

use std::path::{Path, PathBuf};

use anyhow::{Result, ensure};

use crate::config::CONFIG_FILE;

// ###############################################################
// # CONSTANTS

/// The image players boot (a revision's `.keep`-cleaned copy of its source image).
pub const GUESTDISK_IMG: &str = "guestdisk.img";
/// The development image a revision was made from, and the pending image: admin sessions work on it.
pub const SOURCE_IMG: &str = "source.img";
/// Metadata of a revision, or of the pending image (see `image::RevisionMeta`).
pub const REVISION_META: &str = "metadata.json";
pub const HOME_IMG: &str = "home.img";
pub const USER_META: &str = "user.json";

// ###############################################################

pub type Revision = u64;

/// Paths inside the data folder.
#[derive(Debug, Clone)]
pub struct DataDir {
	root: PathBuf,
}

impl DataDir {
	/// A data folder at `root` (not checked).
	pub fn new(root: impl Into<PathBuf>) -> Self {
		Self { root: root.into() }
	}

	/// Open the data folder in the current working directory, refusing if it isn't one.
	pub fn open_cwd() -> Result<Self> {
		let this = Self::new(std::env::current_dir()?);
		ensure!(this.config().is_file(), "{} is not a lapas data folder (no {CONFIG_FILE})", this.root.display());
		Ok(this)
	}

	/// Create all managed folders that don't exist yet.
	pub fn create_structure(&self) -> Result<()> {
		for dir in [self.state(), self.overlays(), self.images(), self.users(), self.tmp()] {
			std::fs::create_dir_all(dir)?;
		}
		Ok(())
	}

	/// Empty `tmp/`: it only holds scratch space of earlier runs.
	pub fn clear_tmp(&self) -> Result<()> {
		for entry in std::fs::read_dir(self.tmp())? {
			let path = entry?.path();
			let _ = if path.is_dir() { std::fs::remove_dir_all(&path) } else { std::fs::remove_file(&path) };
		}
		Ok(())
	}

	/// The data folder itself.
	pub fn root(&self) -> &Path {
		&self.root
	}
	/// The configuration file.
	pub fn config(&self) -> PathBuf {
		self.root.join(CONFIG_FILE)
	}
	/// Server state that has to survive restarts.
	pub fn state(&self) -> PathBuf {
		self.root.join("state")
	}
	/// The persistent DHCP lease table.
	pub fn leases(&self) -> PathBuf {
		self.state().join("leases.json")
	}
	/// The requested internet forwarding state, restored on startup.
	pub fn forwarding(&self) -> PathBuf {
		self.state().join("forwarding.json")
	}
	/// Client write-overlays. Lives in `state/` because overlays must survive server restarts.
	pub fn overlays(&self) -> PathBuf {
		self.state().join("overlays")
	}
	/// The write-overlay of client `mac` on revision `rev`.
	pub fn overlay(&self, rev: Revision, mac: &str) -> PathBuf {
		self.overlays().join(rev.to_string()).join(format!("{mac}.woi"))
	}
	/// Published revisions and the pending image.
	pub fn images(&self) -> PathBuf {
		self.root.join("images")
	}
	/// Folder of the published revision `rev`.
	pub fn revision(&self, rev: Revision) -> PathBuf {
		self.images().join(rev.to_string())
	}
	/// Folder of the pending (writable) image.
	pub fn pending(&self) -> PathBuf {
		self.images().join("pending")
	}
	/// One folder per player.
	pub fn users(&self) -> PathBuf {
		self.root.join("users")
	}
	/// File holding the uid of the next player.
	pub fn next_uid(&self) -> PathBuf {
		self.users().join(".next-uid")
	}
	/// Folder of the player `name`.
	pub fn user(&self, name: &str) -> PathBuf {
		self.users().join(name)
	}
	/// Scratch space, emptied on server start.
	pub fn tmp(&self) -> PathBuf {
		self.root.join("tmp")
	}
}

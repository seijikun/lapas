//! Persistence: what a user keeps of a bottle between its runs, in their folder
//! ~/.umuManager/<bottle>/. Each run starts from the bottle's prefix again (see the session);
//! the persist lists of bottle.conf choose what is carried over:
//!
//!   files     `persist`: files and folders of the prefix, in data/
//!   registry  `persist_registry`: registry keys, in registry/

pub mod files;
pub mod registry;

// ###############################################################

use std::{
	fs,
	path::{Path, PathBuf},
};

use anyhow::{Context, Result};

// ###############################################################

/// The user's folder of a bottle, holding everything kept between its runs:
/// ~/.umuManager/<bottle>/.
pub fn user_folder(bottle: &str) -> Result<PathBuf> {
	let home = std::env::var_os("HOME").context("HOME is not set")?;
	Ok(Path::new(&home).join(".umuManager").join(bottle))
}

/// Empties a folder (creating it if missing), before saving into it again.
fn clear_folder(folder: &Path) -> Result<()> {
	if folder.exists() {
		fs::remove_dir_all(folder).with_context(|| format!("Clearing {}", folder.display()))?;
	}
	Ok(fs::create_dir_all(folder)?)
}

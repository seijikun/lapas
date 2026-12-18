//! Filesystem helpers shared by the modules.

use std::{fs, path::Path};

use anyhow::{Context, Result};

// ###############################################################

/// The sorted names of the visible subfolders of a folder.
pub fn subfolders(path: &Path) -> Result<Vec<String>> {
	let mut names: Vec<String> = fs::read_dir(path)
		.with_context(|| format!("{}", path.display()))?
		.filter_map(|entry| entry.ok())
		.filter(|entry| entry.path().is_dir())
		.filter_map(|entry| entry.file_name().into_string().ok())
		.filter(|name| !name.starts_with('.'))
		.collect();
	names.sort();
	Ok(names)
}

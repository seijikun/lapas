//! File persistence: the files and folders of a bottle's `persist` list survive a run. After the run
//! they are copied from the overlaid prefix into the user's (then cleared) data folder
//! (~/.umuManager/<bottle>/data/, mirroring the prefix). Before the next run, the whole data
//! folder is copied back into the overlay.

use std::{
	env, fs,
	io::{self, IsTerminal},
	os::unix::fs::symlink,
	path::{Component, Path, PathBuf},
};

use anyhow::{Context, Result, bail};

use super::{clear_folder, user_folder};

// ###############################################################
// # CONSTANTS

/// Paths (relative to the prefix) left out of the change listing, with everything below them:
/// what Wine and Proton change on every start, never application data.
const UNLISTED_CHANGES: &[&str] = &["drive_c/windows", "dosdevices", "pfx", "pfx.log", ".update-timestamp", "version"];

// ###############################################################

/// The user's data folder of a bottle, the persisted files mirroring the prefix:
/// ~/.umuManager/<bottle>/data/.
pub fn data_folder(bottle: &str) -> Result<PathBuf> {
	Ok(user_folder(bottle)?.join("data"))
}

/// The persist list as paths, refusing absolute ones and ones leaving the prefix (`..`).
pub fn relative_paths(list: &[String]) -> Result<Vec<PathBuf>> {
	list.iter()
		.map(|entry| {
			let path = PathBuf::from(entry);
			if path.as_os_str().is_empty() || !path.components().all(|component| matches!(component, Component::Normal(_))) {
				bail!("persist: not a plain path relative to the prefix: {entry}");
			}
			Ok(path)
		})
		.collect()
}

/// Copies the whole data folder (if there is one) into the prefix, over what is there.
pub fn restore(data: &Path, prefix: &Path) -> Result<()> {
	if !data.is_dir() {
		return Ok(());
	}
	copy_recursive(data, prefix).with_context(|| format!("Restoring {}", data.display()))
}

/// Clears the data folder completely, then copies the persisted paths that exist in the prefix
/// into it.
pub fn save(prefix: &Path, data: &Path, paths: &[PathBuf]) -> Result<()> {
	clear_folder(data)?;
	for path in paths {
		let source = prefix.join(path);
		if fs::symlink_metadata(&source).is_ok() {
			copy_recursive(&source, &data.join(path)).with_context(|| format!("Saving {}", path.display()))?;
		}
	}
	Ok(())
}

/// Copies a file, symlink or folder (recursively) to `target`, creating its parent folders and
/// replacing files in the way.
fn copy_recursive(source: &Path, target: &Path) -> io::Result<()> {
	if let Some(parent) = target.parent() {
		fs::create_dir_all(parent)?;
	}
	let kind = fs::symlink_metadata(source)?.file_type();
	match fs::symlink_metadata(target) {
		Ok(meta) if !meta.is_dir() => fs::remove_file(target)?,
		Ok(_) if !kind.is_dir() => fs::remove_dir_all(target)?,
		_ => {},
	}
	if kind.is_dir() {
		fs::create_dir_all(target)?;
		fs::read_dir(source)?.try_for_each(|entry| {
			let entry = entry?;
			copy_recursive(&entry.path(), &target.join(entry.file_name()))
		})
	} else if kind.is_symlink() {
		symlink(fs::read_link(source)?, target)
	} else {
		fs::copy(source, target).map(|_| ())
	}
}

/// Prints every path in the overlay's upper layer, relative to the prefix: what the application changed.
/// fuse-overlayfs' whiteouts (.wh.<name>) are shown as the deleted <name>. On a terminal, the paths
/// that `persisted` (the bottle's persist list) covers are green: listed, or below a listed one.
pub fn print_changes(upper: &Path, persisted: &[PathBuf]) -> Result<()> {
	let mut changes = Vec::new();
	collect_changed_paths(upper, Path::new(""), &mut changes)?;
	changes.sort();
	let color = io::stdout().is_terminal() && env::var_os("NO_COLOR").is_none();
	println!(
		"Changed in the prefix (relative paths, for the bottle's persist list{}):",
		if color { "; green: persisted" } else { "" }
	);
	for (line, path) in changes {
		match color && persisted.iter().any(|entry| path.starts_with(entry)) {
			true => println!("  \x1b[32m{line}\x1b[0m"),
			false => println!("  {line}"),
		}
	}
	Ok(())
}

/// Collects the paths below `folder` (named relative to `relative`) into `changes`, leaving out the
/// [`UNLISTED_CHANGES`]: each as the line to print and the path relative to the prefix.
fn collect_changed_paths(folder: &Path, relative: &Path, changes: &mut Vec<(String, PathBuf)>) -> io::Result<()> {
	for entry in fs::read_dir(folder)? {
		let entry = entry?;
		let name = entry.file_name().to_string_lossy().into_owned();
		let (path, deleted) = match name.strip_prefix(".wh.") {
			Some(deleted) => (relative.join(deleted), true),
			None => (relative.join(&name), false),
		};
		if name == ".wh..wh..opq" || is_unlisted(&path) {
			continue;
		}
		if deleted {
			changes.push((format!("{}  (deleted)", path.display()), path));
		} else if entry.file_type()?.is_dir() {
			collect_changed_paths(&entry.path(), &path, changes)?;
			changes.push((format!("{}/", path.display()), path));
		} else {
			changes.push((path.display().to_string(), path));
		}
	}
	Ok(())
}

/// Whether a path (relative to the prefix) is one of the [`UNLISTED_CHANGES`] or below one.
/// The registry files (system.reg, user.reg, ...) in the prefix's root are left out too: the
/// registry diff shows their changes, the persist_registry list persists them.
fn is_unlisted(path: &Path) -> bool {
	let is_registry_file = path.parent() == Some(Path::new("")) && path.to_string_lossy().ends_with(".reg");
	is_registry_file || UNLISTED_CHANGES.iter().any(|unlisted| path.starts_with(unlisted))
}

//! Registry persistence: the keys of a bottle's `persist_registry` list (with their subkeys)
//! survive a run. After the run they are taken from the overlay's Wine registry files into
//! the user's registry folder (~/.umuManager/<bottle>/registry/, one .reg file per hive, in
//! Wine's own format); before the next run they replace the same keys in the overlay's files.
//! The files are handled by the `wineregistry` crate (crates/wineregistry).

use std::{
	collections::BTreeSet,
	path::{Path, PathBuf},
	time::SystemTime,
};

use anyhow::{Context, Result};
use wineregistry::{HIVES, Key, KeyPath, RegFile};

use super::{clear_folder, user_folder};

// ###############################################################

/// The user's registry folder of a bottle, the persisted registry keys (one .reg file per
/// hive): ~/.umuManager/<bottle>/registry/.
pub fn registry_folder(bottle: &str) -> Result<PathBuf> {
	Ok(user_folder(bottle)?.join("registry"))
}

/// Resolves the persist_registry list (e.g. `HKCU\Software\App`), refusing unknown hives.
pub fn listed_keys(list: &[String]) -> Result<Vec<KeyPath>> {
	list.iter()
		.map(|entry| {
			KeyPath::parse(entry).with_context(|| format!("persist_registry: not a key below HKCU, HKLM or HKU\\.Default: {entry}"))
		})
		.collect()
}

// ###############################################################
// # Saving and restoring

/// Reads a registry file (a missing one is empty), naming it in errors.
fn read_reg(path: &Path) -> Result<RegFile> {
	RegFile::read(path).with_context(|| format!("{}", path.display()))
}

/// Writes a registry file, naming it in errors.
fn write_reg(registry: &RegFile, path: &Path) -> Result<()> {
	registry.write(path).with_context(|| format!("{}", path.display()))
}

/// The hive files that have listed keys.
fn files_of(keys: &[KeyPath]) -> impl Iterator<Item = &'static str> {
	HIVES
		.iter()
		.map(|(_, file)| *file)
		.filter(|file| keys.iter().any(|key| key.file == *file))
}

/// Whether a key of a hive file is one of the listed keys or below one.
fn is_listed(keys: &[KeyPath], file: &str, key: &Key) -> bool {
	keys.iter().any(|listed| listed.contains(file, &key.path))
}

/// The listed keys of a hive file that the registry has (or keys below them).
fn keys_present_in(keys: &[KeyPath], file: &str, registry: &RegFile) -> Vec<KeyPath> {
	let has = |listed: &&KeyPath| registry.keys.iter().any(|key| listed.contains(file, &key.path));
	keys.iter().filter(|listed| listed.file == file).filter(has).cloned().collect()
}

/// Replaces the listed keys in the prefix's registry files with the saved ones: removes all
/// keys under them first, so keys the application deleted stay deleted, then appends the saved keys.
/// Listed keys that were never saved (first start, newly listed) keep the prefix's keys.
pub fn restore(saved: &Path, prefix: &Path, keys: &[KeyPath]) -> Result<()> {
	for file in files_of(keys) {
		let saved_registry = read_reg(&saved.join(file))?;
		let known = keys_present_in(keys, file, &saved_registry);
		let mut registry = read_reg(&prefix.join(file))?;
		registry.keys.retain(|key| !is_listed(&known, file, key));
		registry.append(saved_registry.keys.into_iter().filter(|key| is_listed(&known, file, key)).collect());
		write_reg(&registry, &prefix.join(file))?;
	}
	Ok(())
}

/// Clears the registry folder, then saves the listed keys from the prefix's registry files into
/// it: one file per hive, with the header of the prefix's file. A listed key the prefix does not
/// have (any more) is saved empty, so the next restore knows it was saved.
pub fn save(prefix: &Path, saved: &Path, keys: &[KeyPath]) -> Result<()> {
	clear_folder(saved)?;
	for file in files_of(keys) {
		let mut registry = read_reg(&prefix.join(file))?;
		registry.keys.retain(|key| is_listed(keys, file, key));
		let present = keys_present_in(keys, file, &registry);
		let missing = keys.iter().filter(|listed| listed.file == file && !present.contains(listed));
		registry.append(missing.map(|listed| Key::new(&listed.path, SystemTime::now(), vec![])).collect());
		write_reg(&registry, &saved.join(file))?;
	}
	Ok(())
}

// ###############################################################
// # Diff

/// Prints how the application changed the registry: the keys of the bottle's original registry files
/// (`original`) against the session's (`changed`), timestamps ignored, as `+` new, `~` changed and
/// `-` deleted keys with their changed values, in the notation of the persist_registry list.
pub fn print_changes(original: &Path, changed: &Path) -> Result<()> {
	println!("Changed in the registry (for the bottle's persist_registry list):");
	for (_, file) in HIVES {
		let before = read_reg(&original.join(file))?.into_keys_by_path();
		let after = read_reg(&changed.join(file))?.into_keys_by_path();
		for path in before.keys().chain(after.keys()).collect::<BTreeSet<_>>() {
			let (old, new) = (before.get(path), after.get(path));
			let display = KeyPath::new(file, old.or(new).map_or("", |key| &key.path));
			let (old_meta, old_values) = old.map(Key::content).unwrap_or_default();
			let (meta, values) = new.map(Key::content).unwrap_or_default();
			if display.is_volatile() || (old.is_some() && new.is_some() && old_meta == meta && old_values == values) {
				continue;
			}
			let sign = match (old, new) {
				(None, _) => '+',
				(_, None) => '-',
				_ => '~',
			};
			println!("  {sign} {display}");
			for (name, data) in &values {
				match old_values.get(name) {
					None => println!("      {name}={data}"),
					Some(old_data) if old_data != data => println!("      {name}: {old_data} -> {data}"),
					Some(_) => {},
				}
			}
			for name in old_values.keys().filter(|name| !values.contains_key(*name)) {
				println!("      {name}  (deleted)");
			}
		}
	}
	Ok(())
}

// ###############################################################

#[cfg(test)]
mod tests {
	use std::fs;

	use super::*;

	const SAMPLE: &str = "WINE REGISTRY Version 2\n;; All keys relative to \\\\User\\\\S-1-5-21-0-0-0-1000\n\n#arch=win64\n\n\
		[Software\\\\App] 1700000000\n#time=1da0000000000000\n\"Name\"=\"seiji\"\n\"Data\"=hex:01,02,\\\n  03,04\n@=\"default\"\n\n\
		[Software\\\\App\\\\Sub] 1700000001\n#time=1da0000000000001\n\"Level\"=dword:00000003\n\n\
		[Software\\\\Other] 1700000002\n#time=1da0000000000002\n\"X\"=\"y\"\n";

	#[test]
	fn listed_keys_refuse_unknown_hives() {
		assert!(listed_keys(&["HKCU\\Software\\App".to_string()]).is_ok());
		assert!(listed_keys(&["HKCR\\Foo".to_string()]).is_err());
	}

	#[test]
	fn restore_replaces_listed_keys() {
		let dir = std::env::temp_dir().join(format!("lapas-registry-test-{}", std::process::id()));
		let (prefix, saved) = (dir.join("prefix"), dir.join("saved"));
		fs::create_dir_all(&prefix).unwrap();
		fs::write(prefix.join("user.reg"), SAMPLE).unwrap();
		let keys = listed_keys(&["HKCU\\Software\\App".to_string()]).unwrap();

		// The application deletes the subkey and changes a value; that is saved
		let changed = SAMPLE
			.replace(
				"[Software\\\\App\\\\Sub] 1700000001\n#time=1da0000000000001\n\"Level\"=dword:00000003\n\n",
				"",
			)
			.replace("seiji", "player1");
		fs::write(prefix.join("user.reg"), &changed).unwrap();
		save(&prefix, &saved, &keys).unwrap();

		// The next session starts from the original prefix again
		fs::write(prefix.join("user.reg"), SAMPLE).unwrap();
		restore(&saved, &prefix, &keys).unwrap();
		let restored = read_reg(&prefix.join("user.reg")).unwrap();
		let paths: Vec<&str> = restored.keys.iter().map(|key| key.path.as_str()).collect();
		assert_eq!(paths, ["Software\\\\Other", "Software\\\\App"]);
		assert_eq!(restored.keys[1].content().1["\"Name\""], "\"player1\"");
		fs::remove_dir_all(&dir).unwrap();
	}

	#[test]
	fn restore_keeps_unsaved_keys() {
		let dir = std::env::temp_dir().join(format!("lapas-registry-unsaved-{}", std::process::id()));
		let (prefix, saved) = (dir.join("prefix"), dir.join("saved"));
		fs::create_dir_all(&prefix).unwrap();
		let other = listed_keys(&["HKCU\\Software\\Other".to_string()]).unwrap();
		let both = listed_keys(&["HKCU\\Software\\Other".to_string(), "HKCU\\Software\\App".to_string()]).unwrap();

		// First start: nothing saved yet, the prefix's keys stay
		fs::write(prefix.join("user.reg"), SAMPLE).unwrap();
		restore(&saved, &prefix, &other).unwrap();
		assert_eq!(fs::read_to_string(prefix.join("user.reg")).unwrap(), SAMPLE);

		// The application deletes Other: it is saved empty
		let deleted = SAMPLE.replace("[Software\\\\Other] 1700000002\n#time=1da0000000000002\n\"X\"=\"y\"\n", "");
		fs::write(prefix.join("user.reg"), deleted).unwrap();
		save(&prefix, &saved, &other).unwrap();

		// Next start, App listed since: Other comes back empty, App keeps the prefix's values
		fs::write(prefix.join("user.reg"), SAMPLE).unwrap();
		restore(&saved, &prefix, &both).unwrap();
		let restored = read_reg(&prefix.join("user.reg")).unwrap().into_keys_by_path();
		assert!(restored["software\\\\other"].content().1.is_empty());
		assert_eq!(restored["software\\\\app"].content().1["\"Name\""], "\"seiji\"");
		fs::remove_dir_all(&dir).unwrap();
	}
}

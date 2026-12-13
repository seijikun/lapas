//! Wine's registry: where Wine keeps its hives, and a lossless parser for its registry files
//! (system.reg, user.reg, userdef.reg).
//!
//! The files are text: a header, then one block per key: a `[path] <time>` line, metadata lines
//! (`#time=`, `#class=`, ...) and value lines (`"name"=data`, `@=data`, long ones continued on
//! lines after a trailing backslash). Every block keeps its raw lines, so writing a parsed file
//! reproduces it byte for byte.

use std::{
	collections::BTreeMap,
	fs, io,
	path::Path,
	time::{SystemTime, UNIX_EPOCH},
};

// ###############################################################
// # CONSTANTS

/// The registry hives and the files Wine keeps them in, by the prefixes keys are written with.
pub const HIVES: &[(&[&str], &str)] = &[
	(&["HKCU", "HKEY_CURRENT_USER"], "user.reg"),
	(&["HKLM", "HKEY_LOCAL_MACHINE"], "system.reg"),
	(&["HKU\\.Default", "HKEY_USERS\\.Default"], "userdef.reg"),
];

/// Keys Wine itself changes on every start, with their subkeys (devices, hardware, services, its
/// own settings): never an application's settings. Wine keeps the machine
/// settings in ControlSet001 (CurrentControlSet links to it).
pub const VOLATILE_KEYS: &[&str] = &[
	"HKCU\\Software\\Wine\\Drivers", "HKLM\\Hardware", "HKLM\\Software\\Wine",
	"HKLM\\Software\\Microsoft\\Windows\\CurrentVersion\\MMDevices", "HKLM\\System\\ControlSet001\\Control",
	"HKLM\\System\\ControlSet001\\Enum", "HKLM\\System\\ControlSet001\\Services",
];

// ###############################################################

/// A key's place in Wine's registry files: the file of its hive and its path in there.
#[derive(Clone, Debug, PartialEq)]
pub struct KeyPath {
	/// The hive's file, e.g. `user.reg`.
	pub file: &'static str,
	/// The path as written in the file (backslashes doubled), e.g. `Software\\Wine`.
	pub path: String,
}

impl KeyPath {
	/// The key at `path` (as written, backslashes doubled) in the hive file `file`.
	pub fn new(file: &'static str, path: impl Into<String>) -> KeyPath {
		KeyPath { file, path: path.into() }
	}

	/// A key in Windows notation (`HKCU\Software\App`, `HKEY_LOCAL_MACHINE\...`), ignoring case
	/// and a trailing backslash. None for unknown hives and for a hive itself.
	pub fn parse(key: &str) -> Option<KeyPath> {
		let key = key.trim_end_matches('\\');
		HIVES.iter().find_map(|(prefixes, file)| {
			let rest = prefixes
				.iter()
				.find_map(|prefix| strip_prefix_ignore_case(key, prefix)?.strip_prefix('\\'))?;
			(!rest.is_empty()).then(|| KeyPath::new(file, rest.replace('\\', "\\\\")))
		})
	}

	/// Whether the key at `path` (as written) in `file` is this key or below it, ignoring case.
	pub fn contains(&self, file: &str, path: &str) -> bool {
		let (own, path) = (self.path.to_ascii_lowercase(), path.to_ascii_lowercase());
		file == self.file && (path == own || path.strip_prefix(&own).is_some_and(|rest| rest.starts_with("\\\\")))
	}

	/// Whether this is one of the [`VOLATILE_KEYS`] or below one.
	pub fn is_volatile(&self) -> bool {
		VOLATILE_KEYS
			.iter()
			.filter_map(|key| KeyPath::parse(key))
			.any(|key| key.contains(self.file, &self.path))
	}
}

/// Windows notation: e.g. `HKCU\Software\App`.
impl std::fmt::Display for KeyPath {
	fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
		let hive = HIVES
			.iter()
			.find(|(_, file)| *file == self.file)
			.map_or("?", |(prefixes, _)| prefixes[0]);
		write!(f, "{hive}\\{}", self.path.replace("\\\\", "\\"))
	}
}

/// `text` without `prefix` at its start, compared ignoring ASCII case.
fn strip_prefix_ignore_case<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
	let head = text.get(..prefix.len())?;
	head.eq_ignore_ascii_case(prefix).then(|| &text[prefix.len()..])
}

// ###############################################################

/// A parsed Wine registry file: the lines before the first key, then its keys in file order.
pub struct RegFile {
	/// The lines before the first key (version, relative-to comment, `#arch=`), with line endings.
	pub header: Vec<String>,
	/// The key blocks in file order.
	pub keys: Vec<Key>,
}

impl RegFile {
	/// A file with the given header lines and no keys yet.
	pub fn new(header: Vec<String>) -> RegFile {
		RegFile { header, keys: Vec::new() }
	}

	/// Reads a registry file; a missing file is an empty one.
	pub fn read(path: &Path) -> io::Result<RegFile> {
		match fs::read_to_string(path) {
			Ok(text) => Ok(RegFile::parse(&text)),
			Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(RegFile::new(Vec::new())),
			Err(err) => Err(err),
		}
	}

	/// Parses the text of a registry file: every `[` line starts a key.
	pub fn parse(text: &str) -> RegFile {
		let mut file = RegFile::new(Vec::new());
		for line in text.split_inclusive('\n') {
			if line.starts_with('[') {
				file.keys.push(Key {
					path: key_path(line).to_string(),
					lines: Vec::new(),
				});
			}
			match file.keys.last_mut() {
				Some(key) => key.lines.push(line.to_string()),
				None => file.header.push(line.to_string()),
			}
		}
		file
	}

	/// Its keys by their path in lowercase, to find keys regardless of case.
	pub fn into_keys_by_path(self) -> BTreeMap<String, Key> {
		self.keys.into_iter().map(|key| (key.path.to_ascii_lowercase(), key)).collect()
	}

	/// The file's text again.
	pub fn text(&self) -> String {
		self.header
			.iter()
			.chain(self.keys.iter().flat_map(|key| &key.lines))
			.map(String::as_str)
			.collect()
	}

	/// Writes the file next to `path` and renames it into place, so it is never half written.
	pub fn write(&self, path: &Path) -> io::Result<()> {
		let temporary = path.with_extension("reg.writing");
		fs::write(&temporary, self.text())?;
		fs::rename(&temporary, path)
	}

	/// Appends keys at the end, after a blank line (Wine reads keys in any order).
	pub fn append(&mut self, keys: Vec<Key>) {
		if keys.is_empty() {
			return;
		}
		let last_line = self.keys.last().and_then(|key| key.lines.last()).or(self.header.last());
		if let Some(line) = last_line.filter(|line| line.trim() != "") {
			let separator = if line.ends_with('\n') { "\n" } else { "\n\n" };
			match self.keys.last_mut() {
				Some(key) => key.lines.push(separator.to_string()),
				None => self.header.push(separator.to_string()),
			}
		}
		self.keys.extend(keys);
	}
}

/// The path of a `[path] <time>` line: up to the first `]` not escaped by a backslash.
fn key_path(line: &str) -> &str {
	let inner = &line[1..];
	find_unescaped(inner, ']').map_or(inner.trim_end(), |end| &inner[..end])
}

/// The index of the first `wanted` in `text` not escaped by a backslash.
fn find_unescaped(text: &str, wanted: char) -> Option<usize> {
	let mut escaped = false;
	text.char_indices().find_map(|(index, char)| {
		let found = !escaped && char == wanted;
		escaped = !escaped && char == '\\';
		found.then_some(index)
	})
}

// ###############################################################

/// One key block of a registry file.
pub struct Key {
	/// The path as written in the file, e.g. `Software\\Wine\\Direct3D`.
	pub path: String,
	/// All its lines with line endings: the `[path] <time>` line, metadata, values, trailing blank lines.
	pub lines: Vec<String>,
}

impl Key {
	/// A new key block with the given value lines (with line endings), last written at `time`.
	pub fn new(path: &str, time: SystemTime, values: Vec<String>) -> Key {
		let seconds = time.duration_since(UNIX_EPOCH).map_or(0, |since| since.as_secs());
		// FILETIME: 100 ns intervals since 1601
		let filetime = (seconds + 11_644_473_600) * 10_000_000;
		Key {
			path: path.to_string(),
			lines: [format!("[{path}] {seconds}\n"), format!("#time={filetime:x}\n")]
				.into_iter()
				.chain(values)
				.collect(),
		}
	}

	/// What a key holds, for comparing: its metadata (without the `#time=` Wine updates on
	/// every write) and its values by name, continuation lines joined.
	pub fn content(&self) -> (Vec<String>, BTreeMap<String, String>) {
		let mut meta = Vec::new();
		let mut values = BTreeMap::new();
		let mut logical: Vec<String> = Vec::new();
		for line in self.lines.iter().skip(1) {
			let line = line.trim_end_matches(['\n', '\r']);
			match logical.last_mut() {
				Some(last) if last.ends_with('\\') => {
					last.pop();
					last.push_str(line.trim_start());
				},
				_ => logical.push(line.to_string()),
			}
		}
		for line in logical {
			if line.starts_with('#') {
				if !line.starts_with("#time=") {
					meta.push(line);
				}
			} else if let Some((name, data)) = split_value(&line) {
				values.insert(name.to_string(), data.to_string());
			}
		}
		(meta, values)
	}
}

/// Splits a value line into its name (`"name"` with quotes, or `@`) and its data.
fn split_value(line: &str) -> Option<(&str, &str)> {
	if let Some(data) = line.strip_prefix("@=") {
		return Some(("@", data));
	}
	let end = find_unescaped(line.get(1..)?, '"')? + 1;
	line[end + 1..].strip_prefix('=').map(|data| (&line[..=end], data))
}

// ###############################################################

#[cfg(test)]
mod tests {
	use super::*;

	const SAMPLE: &str = "WINE REGISTRY Version 2\n;; All keys relative to \\\\User\\\\S-1-5-21-0-0-0-1000\n\n#arch=win64\n\n\
		[Software\\\\App] 1700000000\n#time=1da0000000000000\n\"Name\"=\"seiji\"\n\"Data\"=hex:01,02,\\\n  03,04\n@=\"default\"\n\n\
		[Software\\\\App\\\\Sub] 1700000001\n#time=1da0000000000001\n\"Level\"=dword:00000003\n\n\
		[Software\\\\Other] 1700000002\n#time=1da0000000000002\n\"X\"=\"y\"\n";

	/// Real registry files survive parsing and writing byte for byte:
	/// `LAPAS_REG_FILES="a.reg b.reg" cargo test -p wineregistry -- --ignored`
	#[test]
	#[ignore]
	fn roundtrip_of_real_files_is_lossless() {
		let files = std::env::var("LAPAS_REG_FILES").expect("LAPAS_REG_FILES: registry files to check");
		for file in files.split_whitespace() {
			let text = fs::read_to_string(file).unwrap();
			assert!(RegFile::parse(&text).text() == text, "{file} changed in the roundtrip");
		}
	}

	#[test]
	fn key_paths_parse_contain_and_display() {
		let key = KeyPath::parse("hkcu\\software\\APP\\").unwrap();
		assert_eq!(key.file, "user.reg");
		assert!(key.contains("user.reg", "Software\\\\App"));
		assert!(key.contains("user.reg", "Software\\\\App\\\\Sub"));
		assert!(!key.contains("user.reg", "Software\\\\AppOther"));
		assert!(!key.contains("system.reg", "Software\\\\App"));
		assert_eq!(key.to_string(), "HKCU\\software\\APP");
		assert!(KeyPath::parse("HKCR\\Foo").is_none() && KeyPath::parse("HKCU").is_none());
		assert!(KeyPath::parse("HKLM\\System\\ControlSet001\\Services\\X").unwrap().is_volatile());
	}

	#[test]
	fn roundtrip_is_lossless() {
		assert_eq!(RegFile::parse(SAMPLE).text(), SAMPLE);
	}

	#[test]
	fn parses_key_paths() {
		let paths: Vec<String> = RegFile::parse(SAMPLE).keys.into_iter().map(|key| key.path).collect();
		assert_eq!(paths, ["Software\\\\App", "Software\\\\App\\\\Sub", "Software\\\\Other"]);
	}

	#[test]
	fn content_joins_continuations_and_ignores_time() {
		let file = RegFile::parse(SAMPLE);
		let (meta, values) = file.keys[0].content();
		assert!(meta.is_empty());
		assert_eq!(values["\"Data\""], "hex:01,02,03,04");
		assert_eq!(values["@"], "\"default\"");
	}
}

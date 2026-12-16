//! Wine's registry: where Wine keeps its hives, and a lossless parser for its registry files
//! (system.reg, user.reg, userdef.reg).
//!
//! The files are text: a header, then one block per key: a `[path] <time>` line, metadata lines
//! (`#time=`, `#class=`, ...) and value lines (`"name"=data`, `@=data`, long ones continued on
//! lines after a trailing backslash). Every block keeps its lines as written (see [`Line`]), so
//! writing a parsed file reproduces it byte for byte, except for blank lines: only the one Wine
//! writes before each key is kept. Setting a value ([`RegFile::set_value`]) changes only its own line.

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
	/// and a trailing backslash, its path escaped as Wine writes it. None for unknown hives and
	/// for a hive itself.
	pub fn parse(key: &str) -> Option<KeyPath> {
		let key = key.trim_end_matches('\\');
		HIVES.iter().find_map(|(prefixes, file)| {
			let rest = prefixes
				.iter()
				.find_map(|prefix| strip_prefix_ignore_case(key, prefix)?.strip_prefix('\\'))?;
			(!rest.is_empty()).then(|| KeyPath::new(file, escape(rest, ['[', ']'])))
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
	/// The lines before the first key (version, relative-to comment, `#arch=`), with line endings,
	/// without trailing blank lines.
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

	/// Parses the text of a registry file: every `[` line starts a key, the lines after it are its
	/// [`Line`]s, a line ending with a backslash continued by the next one. Blank lines are dropped.
	pub fn parse(text: &str) -> RegFile {
		let mut file = RegFile::new(Vec::new());
		let mut lines = text.split_inclusive('\n');
		while let Some(line) = lines.next() {
			if file.keys.is_empty() && !line.starts_with('[') {
				file.header.push(line.to_string());
				continue;
			}
			let mut entry = line.strip_suffix('\n').unwrap_or(line).to_string();
			if entry.trim().is_empty() {
				continue;
			}
			if entry.starts_with('[') {
				file.keys.push(Key {
					path: key_path(&entry).to_string(),
					header: entry,
					lines: Vec::new(),
				});
				continue;
			}
			while entry.ends_with('\\')
				&& let Some(next) = lines.next()
			{
				entry.push('\n');
				entry.push_str(next.strip_suffix('\n').unwrap_or(next));
			}
			if let Some(key) = file.keys.last_mut() {
				key.lines.push(Line::parse(entry));
			}
		}
		while file.header.last().is_some_and(|line| line.trim().is_empty()) {
			file.header.pop();
		}
		file
	}

	/// Its keys by their path in lowercase, to find keys regardless of case.
	pub fn into_keys_by_path(self) -> BTreeMap<String, Key> {
		self.keys.into_iter().map(|key| (key.path.to_ascii_lowercase(), key)).collect()
	}

	/// The file's text, as Wine writes it: the header, then each key after a blank line.
	pub fn text(&self) -> String {
		let mut text: String = self.header.concat();
		for key in &self.keys {
			if !text.is_empty() {
				if !text.ends_with('\n') {
					text.push('\n');
				}
				text.push('\n');
			}
			key.write_to(&mut text);
		}
		text
	}

	/// Writes the file next to `path` and renames it into place, so it is never half written.
	pub fn write(&self, path: &Path) -> io::Result<()> {
		let temporary = path.with_extension("reg.writing");
		fs::write(&temporary, self.text())?;
		fs::rename(&temporary, path)
	}

	/// Appends keys at the end (Wine reads keys in any order).
	pub fn append(&mut self, keys: Vec<Key>) {
		self.keys.extend(keys);
	}

	/// Sets a value of the key at `path` (as written, see [`KeyPath`]; found ignoring case): replaces
	/// the value's data, or adds the value at the key's end. A missing
	/// key is appended (Wine creates its parent keys itself when it loads the file). `name` "" or
	/// "@" is the key's default value.
	pub fn set_value(&mut self, path: &str, name: &str, value: &Value) {
		let line = Line::Value {
			name: value_name(name),
			data: value.data(),
		};
		match self.keys.iter_mut().find(|key| key.path.eq_ignore_ascii_case(path)) {
			Some(key) => key.set_value(line),
			None => self.append(vec![Key::new(path, SystemTime::now(), vec![line])]),
		}
	}

	/// The key at `path` (as written, see [`KeyPath`]; found ignoring case).
	pub fn key(&self, path: &str) -> Option<&Key> {
		self.keys.iter().find(|key| key.path.eq_ignore_ascii_case(path))
	}
}

/// A value name as written (escaped, without quotes), None for the default value ("" or "@").
fn value_name(name: &str) -> Option<String> {
	match name {
		"" | "@" => None,
		name => Some(escape(name, ['"', '"'])),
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
	/// The `[path] <time>` line, without its line ending.
	pub header: String,
	/// The lines after it: metadata and values.
	pub lines: Vec<Line>,
}

impl Key {
	/// A new key block with the given values, last written at `time`.
	pub fn new(path: &str, time: SystemTime, values: Vec<Line>) -> Key {
		let seconds = time.duration_since(UNIX_EPOCH).map_or(0, |since| since.as_secs());
		// FILETIME: 100 ns intervals since 1601
		let filetime = (seconds + 11_644_473_600) * 10_000_000;
		Key {
			path: path.to_string(),
			header: format!("[{path}] {seconds}"),
			lines: [Line::Meta {
				name: "time".to_string(),
				data: Some(format!("{filetime:x}")),
			}]
			.into_iter()
			.chain(values)
			.collect(),
		}
	}

	/// The data of the value named `name` ("" or "@": the default value; found ignoring case): as
	/// written, continuation lines joined.
	pub fn value(&self, name: &str) -> Option<String> {
		let name = value_name(name);
		self.lines.iter().find_map(|line| match line {
			Line::Value { data, .. } if line.name_eq(&name) => Some(joined(data)),
			_ => None,
		})
	}

	/// Replaces the value of the same name (compared ignoring case), or adds it at the end.
	fn set_value(&mut self, value: Line) {
		let Line::Value { name, .. } = &value else {
			return;
		};
		match self.lines.iter().position(|line| line.name_eq(name)) {
			Some(index) => self.lines[index] = value,
			None => self.lines.push(value),
		}
	}

	/// Appends the key's text: its lines, each with a line ending.
	fn write_to(&self, text: &mut String) {
		text.push_str(&self.header);
		text.push('\n');
		for line in &self.lines {
			line.write_to(text);
			text.push('\n');
		}
	}

	/// What a key holds, for comparing: its metadata (without the `#time=` Wine updates on
	/// every write) and its values by name (quoted, or `@`), continuation lines joined.
	pub fn content(&self) -> (Vec<String>, BTreeMap<String, String>) {
		let mut meta = Vec::new();
		let mut values = BTreeMap::new();
		for line in &self.lines {
			match line {
				Line::Meta { name, .. } if name == "time" => {},
				Line::Meta { .. } => {
					let mut text = String::new();
					line.write_to(&mut text);
					meta.push(text);
				},
				Line::Value { name, data } => {
					let name = name.as_ref().map_or("@".to_string(), |name| format!("\"{name}\""));
					values.insert(name, joined(data));
				},
				Line::Raw(_) => {},
			}
		}
		(meta, values)
	}
}

/// Data continued over several lines (`…,\` newline, indented `…`) as one line.
fn joined(data: &str) -> String {
	data.split("\\\n")
		.enumerate()
		.map(|(index, part)| if index == 0 { part } else { part.trim_start() })
		.collect()
}

/// One (logical) line of a key: continuation lines are part of the line they continue. All
/// parts are kept as written, so writing the line reproduces it.
#[derive(Clone, Debug, PartialEq)]
pub enum Line {
	/// `"name"=data` or `@=data`: the name as written (escaped, without its quotes), None for `@`.
	Value { name: Option<String>, data: String },
	/// `#time=…`, `#class="…"`, `#link`: the name without its `#`, the data after its `=`.
	Meta { name: String, data: Option<String> },
	/// Anything else, kept as it is.
	Raw(String),
}

impl Line {
	/// Parses a line (without its line ending).
	fn parse(line: String) -> Line {
		if let Some(meta) = line.strip_prefix('#') {
			return match meta.split_once('=') {
				Some((name, data)) => Line::Meta {
					name: name.to_string(),
					data: Some(data.to_string()),
				},
				None => Line::Meta {
					name: meta.to_string(),
					data: None,
				},
			};
		}
		if let Some(data) = line.strip_prefix("@=") {
			return Line::Value {
				name: None,
				data: data.to_string(),
			};
		}
		let quoted = line.strip_prefix('"').and_then(|rest| {
			let end = find_unescaped(rest, '"')?;
			let data = rest[end + 1..].strip_prefix('=')?;
			Some(Line::Value {
				name: Some(rest[..end].to_string()),
				data: data.to_string(),
			})
		});
		quoted.unwrap_or(Line::Raw(line))
	}

	/// Whether this is a value with the name `name` (as written, None for `@`), compared ignoring case.
	fn name_eq(&self, name: &Option<String>) -> bool {
		match (self, name) {
			(Line::Value { name: Some(found), .. }, Some(name)) => found.eq_ignore_ascii_case(name),
			(Line::Value { name: None, .. }, None) => true,
			_ => false,
		}
	}

	/// Appends the line's text, without a line ending.
	fn write_to(&self, text: &mut String) {
		match self {
			Line::Value { name: Some(name), data } => text.push_str(&format!("\"{name}\"={data}")),
			Line::Value { name: None, data } => text.push_str(&format!("@={data}")),
			Line::Meta { name, data: Some(data) } => text.push_str(&format!("#{name}={data}")),
			Line::Meta { name, data: None } => text.push_str(&format!("#{name}")),
			Line::Raw(raw) => text.push_str(raw),
		}
	}
}

// ###############################################################
// # Values

/// A registry value's type and data.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
	/// REG_SZ
	Sz(String),
	/// REG_EXPAND_SZ
	ExpandSz(String),
	/// REG_MULTI_SZ
	MultiSz(Vec<String>),
	/// REG_DWORD
	Dword(u32),
	/// REG_QWORD
	Qword(u64),
	/// REG_BINARY
	Binary(Vec<u8>),
}

impl Value {
	/// The data as written after the `=` of a value line. Strings other than REG_SZ are written
	/// as `hex(n):` (UTF-16LE with terminators), which Wine reads for any type.
	pub fn data(&self) -> String {
		match self {
			Value::Sz(text) => quote(text),
			Value::ExpandSz(text) => hex("hex(2):", &utf16z(text)),
			Value::MultiSz(texts) => {
				let mut bytes: Vec<u8> = texts.iter().flat_map(|text| utf16z(text)).collect();
				bytes.extend([0, 0]);
				hex("hex(7):", &bytes)
			},
			Value::Dword(number) => format!("dword:{number:08x}"),
			Value::Qword(number) => hex("hex(b):", &number.to_le_bytes()),
			Value::Binary(bytes) => hex("hex:", bytes),
		}
	}
}

/// A text as Wine writes it between `delimiters` (`""` for values, `[]` for key paths): a
/// backslash before backslashes and the delimiters, C or octal escapes below 32 and hex
/// escapes above 127 (UTF-16 units), 4 digits when a hex digit follows.
fn escape(text: &str, delimiters: [char; 2]) -> String {
	const ESCAPES: &[u8; 32] = b".......abtnvfr.............e....";
	let units: Vec<u16> = text.encode_utf16().collect();
	let mut escaped = String::new();
	for (index, &unit) in units.iter().enumerate() {
		let next = units.get(index + 1).and_then(|&next| char::from_u32(next.into()));
		if unit > 127 {
			match next.is_some_and(|next| next.is_ascii_hexdigit()) {
				true => escaped.push_str(&format!("\\x{unit:04x}")),
				false => escaped.push_str(&format!("\\x{unit:x}")),
			}
		} else if unit < 32 {
			match ESCAPES[unit as usize] {
				b'.' if next.is_some_and(|next| ('0'..='7').contains(&next)) => escaped.push_str(&format!("\\{unit:03o}")),
				b'.' => escaped.push_str(&format!("\\{unit:o}")),
				letter => escaped.extend(['\\', letter as char]),
			}
		} else {
			let char = unit as u8 as char;
			if char == '\\' || delimiters.contains(&char) {
				escaped.push('\\');
			}
			escaped.push(char);
		}
	}
	escaped
}

/// A value name or REG_SZ data, quoted and escaped.
fn quote(text: &str) -> String {
	format!("\"{}\"", escape(text, ['"', '"']))
}

/// A string as UTF-16LE bytes with its terminator.
fn utf16z(text: &str) -> Vec<u8> {
	text.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect()
}

/// Bytes as `<prefix>01,02,...`.
fn hex(prefix: &str, bytes: &[u8]) -> String {
	let bytes: Vec<String> = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
	format!("{prefix}{}", bytes.join(","))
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
	fn lines_are_parsed_into_values_and_meta() {
		let file = RegFile::parse(SAMPLE);
		let value = |name: Option<&str>, data: &str| Line::Value {
			name: name.map(str::to_string),
			data: data.to_string(),
		};
		assert_eq!(file.keys[0].header, "[Software\\\\App] 1700000000");
		assert_eq!(file.keys[0].lines, [
			Line::Meta {
				name: "time".to_string(),
				data: Some("1da0000000000000".to_string())
			},
			value(Some("Name"), "\"seiji\""),
			value(Some("Data"), "hex:01,02,\\\n  03,04"),
			value(None, "\"default\""),
		]);
		let link = RegFile::parse("[A] 1\n#link\n\"SymbolicLinkValue\"=hex(6):41,00\nstray\n");
		assert_eq!(link.keys[0].lines[0], Line::Meta {
			name: "link".to_string(),
			data: None
		});
		assert_eq!(link.keys[0].lines[2], Line::Raw("stray".to_string()));
	}

	#[test]
	fn appended_keys_follow_a_blank_line() {
		let mut file = RegFile::parse(SAMPLE.trim_end());
		let other = RegFile::parse("[New] 1\n\"X\"=dword:00000001\n");
		file.append(other.keys);
		assert_eq!(file.text(), format!("{}\n\n[New] 1\n\"X\"=dword:00000001\n", SAMPLE.trim_end()));
	}

	#[test]
	fn set_value_replaces_only_its_lines() {
		let mut file = RegFile::parse(SAMPLE);
		file.set_value("software\\\\app", "DATA", &Value::Dword(1504));
		file.set_value("Software\\\\App", "New", &Value::Sz("a\"b\\c".to_string()));
		file.set_value("Software\\\\Other", "@", &Value::Qword(1));
		let expected = SAMPLE
			.replace("\"Data\"=hex:01,02,\\\n  03,04\n", "\"DATA\"=dword:000005e0\n")
			.replace("@=\"default\"\n", "@=\"default\"\n\"New\"=\"a\\\"b\\\\c\"\n")
			.replace("\"X\"=\"y\"\n", "\"X\"=\"y\"\n@=hex(b):01,00,00,00,00,00,00,00\n");
		assert_eq!(file.text(), expected);
	}

	#[test]
	fn keys_and_values_are_found_ignoring_case() {
		let file = RegFile::parse(SAMPLE);
		let key = file.key("software\\\\app").unwrap();
		assert_eq!(key.value("data").as_deref(), Some("hex:01,02,03,04"));
		assert_eq!(key.value("@").as_deref(), Some("\"default\""));
		assert_eq!(key.value("").as_deref(), Some("\"default\""));
		assert_eq!(key.value("Level"), None);
		assert!(file.key("Software\\\\None").is_none());
	}

	#[test]
	fn set_value_appends_missing_keys() {
		let mut file = RegFile::parse(SAMPLE.trim_end());
		file.set_value("Software\\\\New", "Level", &Value::Dword(3));
		let text = file.text();
		assert!(text.starts_with(&format!("{}\n\n[Software\\\\New] ", SAMPLE.trim_end())));
		assert!(text.ends_with("\n\"Level\"=dword:00000003\n"));
		assert_eq!(RegFile::parse(&text).keys.len(), 4);
	}

	#[test]
	fn values_are_written_like_wine() {
		assert_eq!(
			Value::Sz("ä1 äx\n\u{1}2\u{1}".to_string()).data(),
			"\"\\x00e41 \\xe4x\\n\\0012\\1\""
		);
		assert_eq!(Value::ExpandSz("%A%".to_string()).data(), "hex(2):25,00,41,00,25,00,00,00");
		assert_eq!(
			Value::MultiSz(vec!["a".into(), "b".into()]).data(),
			"hex(7):61,00,00,00,62,00,00,00,00,00"
		);
		assert_eq!(Value::Binary(vec![1, 255]).data(), "hex:01,ff");
		assert_eq!(KeyPath::parse("HKCU\\A[1]\\B").unwrap().path, "A\\[1\\]\\\\B");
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

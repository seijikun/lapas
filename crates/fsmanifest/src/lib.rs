//! An XML manifest stating ownership and mode of every entry of a folder tree, e.g.
//!
//! ```xml
//! <manifest uid="0" gid="0" dir-mode="0755" file-mode="0644">
//!   <dir name="etc">
//!     <file name="motd"/>
//!     <file name="issue" overwrite="false"/>
//!   </dir>
//!   <dir name="home" uid="1000" gid="1000">
//!     <file name="run.sh" mode="0755"/>
//!     <link name="latest"/>
//!   </dir>
//! </manifest>
//! ```
//!
//! - `<dir>`, `<file>` and `<link>` (symlink) are one entry each, nested like the tree.
//! - `uid` and `gid` are inherited by everything below the entry that sets them.
//! - `mode` applies to its entry only and defaults to the root's `dir-mode` or `file-mode`; links have
//!   none (symlinks are always `0777`).
//! - `overwrite="false"` on a `<file>` or `<link>` marks it as only initially created: whoever installs
//!   the tree keeps an existing one instead of replacing it. Defaults to `true`; not inherited.
//!
//! [`Manifest::verify`] checks that a folder holds exactly the manifest's entries, each of its kind.

use std::{
	collections::BTreeMap,
	fs, io,
	path::{Path, PathBuf},
};

use roxmltree::Node;

// ###############################################################

/// What an entry is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
	Dir,
	File,
	Link,
}

/// Ownership and mode of one entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
	pub kind: Kind,
	pub uid: u32,
	pub gid: u32,
	pub mode: u32,
	/// Replace an existing entry when installing the tree; if false, only create it when missing.
	/// Always true for folders.
	pub overwrite: bool,
}

/// The entries by path relative to the tree's root (`etc/motd`), sorted: every folder comes before its
/// content.
#[derive(Debug, Clone, Default)]
pub struct Manifest {
	pub entries: BTreeMap<String, Entry>,
}

/// An invalid manifest, at a 1-based position.
#[derive(Debug, thiserror::Error)]
#[error("{line}:{column}: {message}")]
pub struct ParseError {
	pub line: u32,
	pub column: u32,
	pub message: String,
}

/// A tree that doesn't match its manifest.
#[derive(Debug, thiserror::Error)]
pub enum VerifyError {
	#[error("reading {path}: {source}")]
	Io { path: PathBuf, source: io::Error },
	#[error("out of sync. Not in the manifest: {missing:?}; in the manifest, but not in the tree: {extra:?}")]
	OutOfSync { missing: Vec<String>, extra: Vec<String> },
	#[error("{path} is a {manifest:?} in the manifest, but a {tree:?} in the tree")]
	WrongKind { path: String, manifest: Kind, tree: Kind },
}

impl Manifest {
	pub fn parse(text: &str) -> Result<Self, ParseError> {
		let doc = roxmltree::Document::parse(text).map_err(|e| ParseError {
			line: e.pos().row,
			column: e.pos().col,
			message: e.to_string(),
		})?;
		let root = doc.root_element();
		let error = |node: Node, message: String| {
			// text starts with the whitespace after the previous tag; point at the text itself
			let blank = node.text().filter(|_| node.is_text()).map_or(0, |t| t.len() - t.trim_start().len());
			let pos = doc.text_pos_at(node.range().start + blank);
			ParseError {
				line: pos.row,
				column: pos.col,
				message,
			}
		};
		if root.tag_name().name() != "manifest" {
			return Err(error(root, "the root element must be <manifest>".into()));
		}
		check_attributes(root, &["uid", "gid", "dir-mode", "file-mode"]).map_err(|e| error(root, e))?;
		let required = |name| {
			attribute(root, name)
				.map_err(|e| error(root, e))?
				.ok_or_else(|| error(root, format!("{name} missing")))
		};
		let parser = Parser {
			dir_mode: required("dir-mode")?,
			file_mode: required("file-mode")?,
			error: &error,
		};
		let mut manifest = Self::default();
		parser.walk(root, "", (required("uid")?, required("gid")?), &mut manifest.entries)?;
		Ok(manifest)
	}

	/// Check that `root` holds exactly the manifest's entries, each of the stated kind.
	pub fn verify(&self, root: &Path) -> Result<(), VerifyError> {
		let mut found = BTreeMap::new();
		scan(root, root, &mut found).map_err(|source| VerifyError::Io {
			path: root.to_owned(),
			source,
		})?;
		let missing: Vec<_> = found.keys().filter(|p| !self.entries.contains_key(*p)).cloned().collect();
		let extra: Vec<_> = self.entries.keys().filter(|p| !found.contains_key(*p)).cloned().collect();
		if !missing.is_empty() || !extra.is_empty() {
			return Err(VerifyError::OutOfSync { missing, extra });
		}
		match self.entries.iter().find(|(path, entry)| found[*path] != entry.kind) {
			Some((path, entry)) => Err(VerifyError::WrongKind {
				path: path.clone(),
				manifest: entry.kind,
				tree: found[path],
			}),
			None => Ok(()),
		}
	}
}

/// The root's defaults, for the walk through the elements.
struct Parser<'a> {
	dir_mode: u32,
	file_mode: u32,
	error: &'a dyn Fn(Node, String) -> ParseError,
}

impl Parser<'_> {
	/// Add the entries below `parent` (at `prefix`, owned by `owner` unless they say otherwise).
	fn walk(&self, parent: Node, prefix: &str, owner: (u32, u32), entries: &mut BTreeMap<String, Entry>) -> Result<(), ParseError> {
		let error = self.error;
		for node in parent.children() {
			if node.is_comment() || (node.is_text() && node.text().is_some_and(|t| t.trim().is_empty())) {
				continue;
			}
			let (kind, allowed): (_, &[_]) = match node.tag_name().name() {
				_ if !node.is_element() => return Err(error(node, "unexpected text".into())),
				"dir" => (Kind::Dir, &["name", "uid", "gid", "mode"]),
				"file" => (Kind::File, &["name", "uid", "gid", "mode", "overwrite"]),
				"link" => (Kind::Link, &["name", "uid", "gid", "overwrite"]),
				other => return Err(error(node, format!("unknown element <{other}>"))),
			};
			check_attributes(node, allowed).map_err(|e| error(node, e))?;
			if kind != Kind::Dir && node.has_children() {
				return Err(error(node, format!("<{}> can't have children", node.tag_name().name())));
			}
			let name = node.attribute("name").unwrap_or_default();
			if name.is_empty() || name == "." || name == ".." || name.contains('/') {
				return Err(error(node, format!("invalid name {name:?}")));
			}
			let get = |name| attribute(node, name).map_err(|e| error(node, e));
			let owner = (get("uid")?.unwrap_or(owner.0), get("gid")?.unwrap_or(owner.1));
			let mode = match kind {
				Kind::Dir => get("mode")?.unwrap_or(self.dir_mode),
				Kind::File => get("mode")?.unwrap_or(self.file_mode),
				Kind::Link => 0o777,
			};
			let overwrite = match node.attribute("overwrite") {
				None | Some("true") => true,
				Some("false") => false,
				Some(value) => return Err(error(node, format!("invalid overwrite={value:?}"))),
			};
			let path = if prefix.is_empty() { name.to_owned() } else { format!("{prefix}/{name}") };
			let entry = Entry {
				kind,
				uid: owner.0,
				gid: owner.1,
				mode,
				overwrite,
			};
			if entries.insert(path.clone(), entry).is_some() {
				return Err(error(node, format!("duplicate entry {path}")));
			}
			if kind == Kind::Dir {
				self.walk(node, &path, owner, entries)?;
			}
		}
		Ok(())
	}
}

/// Fail on attributes not in `allowed`, e.g. typos.
fn check_attributes(node: Node, allowed: &[&str]) -> Result<(), String> {
	match node.attributes().find(|a| !allowed.contains(&a.name())) {
		Some(a) => Err(format!("unknown attribute {:?} on <{}>", a.name(), node.tag_name().name())),
		None => Ok(()),
	}
}

/// The value of attribute `name`, if present: octal for modes (at most `07777`), decimal for ids.
fn attribute(node: Node, name: &str) -> Result<Option<u32>, String> {
	let Some(value) = node.attribute(name) else { return Ok(None) };
	let parsed = match name.ends_with("mode") {
		true => u32::from_str_radix(value, 8).ok().filter(|m| *m <= 0o7777),
		false => value.parse().ok(),
	};
	parsed.map(Some).ok_or_else(|| format!("invalid {name}={value:?}"))
}

/// Collect the kinds of all entries below `dir` by path relative to `root`, without following symlinks.
fn scan(root: &Path, dir: &Path, out: &mut BTreeMap<String, Kind>) -> io::Result<()> {
	for entry in fs::read_dir(dir)? {
		let path = entry?.path();
		let meta = fs::symlink_metadata(&path)?;
		let kind = match () {
			_ if meta.is_dir() => Kind::Dir,
			_ if meta.is_symlink() => Kind::Link,
			_ => Kind::File,
		};
		out.insert(path.strip_prefix(root).unwrap().to_string_lossy().into_owned(), kind);
		if kind == Kind::Dir {
			scan(root, &path, out)?;
		}
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;

	const EXAMPLE: &str = r#"<?xml version="1.0"?>
<!-- a comment -->
<manifest uid="0" gid="0" dir-mode="0755" file-mode="0644">
	<dir name="etc">
		<file name="motd"/>
	</dir>
	<dir name="home" uid="1000" gid="100" mode="0700">
		<file name="run.sh" mode="0755"/>
		<dir name="sub">
			<file name="data" gid="5" overwrite="false"/>
		</dir>
		<link name="latest" overwrite="true"/>
	</dir>
</manifest>"#;

	fn entry(kind: Kind, uid: u32, gid: u32, mode: u32) -> Entry {
		Entry {
			kind,
			uid,
			gid,
			mode,
			overwrite: true,
		}
	}

	#[test]
	fn defaults_and_inheritance() {
		let manifest = Manifest::parse(EXAMPLE).unwrap();
		let expected = [
			("etc", entry(Kind::Dir, 0, 0, 0o755)),
			("etc/motd", entry(Kind::File, 0, 0, 0o644)),
			// mode isn't inherited, ownership is
			("home", entry(Kind::Dir, 1000, 100, 0o700)),
			("home/latest", entry(Kind::Link, 1000, 100, 0o777)),
			("home/run.sh", entry(Kind::File, 1000, 100, 0o755)),
			("home/sub", entry(Kind::Dir, 1000, 100, 0o755)),
			// overwrite isn't inherited either
			("home/sub/data", Entry {
				overwrite: false,
				..entry(Kind::File, 1000, 5, 0o644)
			}),
		];
		let entries: Vec<_> = manifest.entries.iter().map(|(p, e)| (p.as_str(), e.clone())).collect();
		assert_eq!(entries, expected);
	}

	#[test]
	fn invalid_manifests() {
		let root = r#"<manifest uid="0" gid="0" dir-mode="0755" file-mode="0644">"#;
		for (body, line, message) in [
			(r#"<file name="a" mod="0755"/>"#, 2, r#"unknown attribute "mod" on <file>"#),
			(r#"<file name="a" mode="0899"/>"#, 2, r#"invalid mode="0899""#),
			(r#"<file name="a" mode="10000"/>"#, 2, r#"invalid mode="10000""#),
			(r#"<file name="a" uid="-1"/>"#, 2, r#"invalid uid="-1""#),
			(r#"<file name="a" overwrite="no"/>"#, 2, r#"invalid overwrite="no""#),
			(
				r#"<dir name="a" overwrite="false"/>"#, 2, r#"unknown attribute "overwrite" on <dir>"#,
			),
			(r#"<link name="a" mode="0755"/>"#, 2, r#"unknown attribute "mode" on <link>"#),
			("<file name=\"a\"/>\n<file name=\"a\"/>", 3, "duplicate entry a"),
			(r#"<file name="a"><file name="b"/></file>"#, 2, "<file> can't have children"),
			(r#"<dir name="a/b"/>"#, 2, r#"invalid name "a/b""#),
			(r#"<dir name=".."/>"#, 2, r#"invalid name "..""#),
			(r#"<file/>"#, 2, r#"invalid name """#),
			(r#"<socket name="a"/>"#, 2, "unknown element <socket>"),
			("stray", 2, "unexpected text"),
		] {
			let e = Manifest::parse(&format!("{root}\n{body}\n</manifest>")).unwrap_err();
			assert_eq!((e.line, e.message.as_str()), (line, message), "{body}");
		}
		let e = Manifest::parse(r#"<manifest uid="0" gid="0" dir-mode="0755"/>"#).unwrap_err();
		assert_eq!(e.message, "file-mode missing");
		let e = Manifest::parse(r#"<files uid="0"/>"#).unwrap_err();
		assert_eq!(e.message, "the root element must be <manifest>");
		assert!(Manifest::parse("<manifest").is_err());
		assert!(Manifest::parse(&format!("{root}\n<dir name=\"a\">")).is_err(), "unclosed elements");
	}

	#[test]
	fn verify_against_a_tree() {
		let tree = tempfile::tempdir().unwrap();
		let root = tree.path();
		fs::create_dir_all(root.join("etc")).unwrap();
		fs::write(root.join("etc/motd"), "hi").unwrap();
		fs::create_dir_all(root.join("home/sub")).unwrap();
		fs::write(root.join("home/run.sh"), "").unwrap();
		fs::write(root.join("home/sub/data"), "").unwrap();
		std::os::unix::fs::symlink("sub", root.join("home/latest")).unwrap();
		let manifest = Manifest::parse(EXAMPLE).unwrap();
		manifest.verify(root).unwrap();

		fs::write(root.join("etc/extra"), "").unwrap();
		fs::remove_file(root.join("etc/motd")).unwrap();
		match manifest.verify(root) {
			Err(VerifyError::OutOfSync { missing, extra }) => {
				assert_eq!((missing, extra), (vec!["etc/extra".into()], vec!["etc/motd".into()]))
			},
			other => panic!("{other:?}"),
		}
		fs::remove_file(root.join("etc/extra")).unwrap();
		fs::create_dir(root.join("etc/motd")).unwrap();
		match manifest.verify(root) {
			Err(VerifyError::WrongKind { path, manifest, tree }) => {
				assert_eq!((path.as_str(), manifest, tree), ("etc/motd", Kind::File, Kind::Dir))
			},
			other => panic!("{other:?}"),
		}
	}
}

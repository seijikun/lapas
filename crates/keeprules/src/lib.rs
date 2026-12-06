//! `.keep` rules: decide which files of a layered home folder survive a cleanup.
//!
//! One rule per line, `#` starts a comment line:
//! ```text
//! base:{keep,delete} user:{keep,delete} <pattern>
//! include "<file pattern>"
//! ```
//! (`base:` and `user:` may come in either order.) A pattern is a `/`-separated path relative to
//! the layer's root. Within a segment, `*` matches any part of a name; a segment that is exactly
//! `**` matches one or more path segments (zero when more segments follow it). A rule matching a
//! folder applies to everything inside it, and later rules overrule earlier ones. Files no rule
//! matches get the default action passed to [`Rules::load`] for their layer.
//!
//! `include` loads the rules of other files at its position, as if they were written there: every
//! file matching the pattern, in the order of their paths. The pattern is relative to the folder of
//! the file containing it, in shell glob syntax (`*`, `?`, `[…]` and `**` for any number of
//! folders; no hidden files unless the pattern names the leading `.`). Patterns matching nothing are
//! fine, and included files may include further files; every file may be loaded only once.
//!
//! Included files have to lie in the folder of the loaded file or below it: patterns can't start
//! with `/` or contain `..`, and files reached through symlinks pointing elsewhere are refused.
//!
//! The rules files themselves (the loaded file and everything it includes) are always kept in the
//! base layer and deleted from the user layer, whatever the rules say. The loaded file lies in the
//! layer's root: paths in the layer are those relative to its folder.
//!
//! The rules are stored as a tree: every node is one pattern segment, rules sharing a prefix share
//! the nodes of that prefix, and the node of a rule's last segment carries its actions together
//! with the rule's position in the file, which decides between several matching rules.

use std::{
	collections::HashSet,
	fs, io,
	path::{Path, PathBuf},
	str::FromStr,
};

// ###############################################################

/// The layer of a home folder the rules are applied to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layer {
	/// The base layer shared by all users.
	Base,
	/// A user's own layer on top of the base layer.
	User,
}

/// What happens to a file during cleanup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileAction {
	/// The file survives.
	Keep,
	/// The file is deleted.
	Delete,
}

/// A rules file could not be parsed.
#[derive(Debug, thiserror::Error)]
#[error("line {line}: {message}")]
pub struct ParseError {
	/// 1-based line of the invalid rule.
	pub line: usize,
	/// What is wrong with it.
	pub message: String,
}

/// A rules file could not be loaded.
#[derive(Debug, thiserror::Error)]
pub enum LoadError {
	#[error("reading {}", path.display())]
	Read { path: PathBuf, source: io::Error },
	#[error("parsing {}", path.display())]
	Parse { path: PathBuf, source: ParseError },
	#[error("{} is included more than once (or includes itself)", path.display())]
	IncludedTwice { path: PathBuf },
	#[error("{} lies outside the folder of the loaded rules file", path.display())]
	OutsideRoot { path: PathBuf },
}

/// One line of a rules file.
enum Line {
	/// Empty or a comment.
	Nothing,
	/// A rule.
	Rule(String),
	/// `include "<pattern>"`
	Include(String),
}

impl FromStr for Line {
	type Err = String;

	/// Classify one line of a rules file.
	fn from_str(line: &str) -> Result<Self, Self::Err> {
		let line = line.trim();
		if line.is_empty() || line.starts_with('#') {
			return Ok(Self::Nothing);
		}
		let Some(rest) = line.strip_prefix("include").filter(|rest| rest.starts_with(char::is_whitespace)) else {
			return Ok(Self::Rule(line.to_owned()));
		};
		match rest.trim().strip_prefix('"').and_then(|rest| rest.strip_suffix('"')) {
			Some(pattern) if !pattern.is_empty() && !pattern.contains('"') => Ok(Self::Include(pattern.to_owned())),
			_ => Err(format!("expected include \"<pattern>\", got {line}")),
		}
	}
}

/// One segment of a pattern.
#[derive(Debug, PartialEq, Eq)]
enum Segment {
	/// A single path segment; `*` matches any part of a name.
	Name(String),
	/// `**`: any number of path segments.
	AnySegments,
}

/// What a rule decides for the paths it matches.
#[derive(Debug, Clone, Copy)]
struct Action {
	/// Position of the rule in the file; a later rule overrules an earlier one.
	rule: usize,
	/// Whether matching paths are kept, indexed by [`Layer`].
	keep: [bool; 2],
}

/// A node of the rule tree: one pattern segment.
#[derive(Debug)]
struct Node {
	/// The segment this node matches.
	segment: Segment,
	/// Action of the rule ending at this node, if any.
	action: Option<Action>,
	/// Nodes of the following segments.
	children: Vec<Node>,
}

impl Node {
	/// A node without action and children.
	fn new(segment: Segment) -> Self {
		Self {
			segment,
			action: None,
			children: Vec::new(),
		}
	}

	/// The latest rule in this node's subtree.
	fn latest_rule(&self) -> Option<usize> {
		let own = self.action.map(|a| a.rule);
		self.children.iter().map(Node::latest_rule).fold(own, Option::max)
	}
}

/// Parsed `.keep` rules.
#[derive(Debug)]
pub struct Rules {
	/// Nodes of the patterns' first segments.
	roots: Vec<Node>,
	/// Number of rules added so far; the position of the next rule.
	count: usize,
	/// Whether paths no rule matches are kept, indexed by [`Layer`].
	default: [bool; 2],
	/// Paths of the loaded rules files, relative to the folder of the loaded file (the layer's root).
	rule_files: HashSet<PathBuf>,
}

impl Rules {
	/// Load the rules file `path` (lying in the root of the layers the rules are applied to) and the
	/// files it includes. `None` if `path` doesn't exist. Paths no rule matches get `base_default` in
	/// the base layer and `user_default` in the user layer.
	pub fn load(path: &Path, base_default: FileAction, user_default: FileAction) -> Result<Option<Self>, LoadError> {
		if !path.try_exists().map_err(|source| LoadError::Read { path: path.into(), source })? {
			return Ok(None);
		}
		let file = fs::canonicalize(path).map_err(|source| LoadError::Read { path: path.into(), source })?;
		let root = file.parent().expect("a file lies in a folder");
		let mut rules = Self::new(base_default, user_default);
		rules.load_file(path, root)?;
		Ok(Some(rules))
	}

	/// Rules without any rule: every path gets the defaults.
	fn new(base_default: FileAction, user_default: FileAction) -> Self {
		Self {
			roots: Vec::new(),
			count: 0,
			default: [base_default == FileAction::Keep, user_default == FileAction::Keep],
			rule_files: HashSet::new(),
		}
	}

	/// Append the rules of the file `path` and of the files it includes. `root` is the canonical
	/// folder of the loaded file. A file outside it is an error, like one loaded before (included
	/// twice or a cycle).
	fn load_file(&mut self, path: &Path, root: &Path) -> Result<(), LoadError> {
		let read_error = |source| LoadError::Read { path: path.into(), source };
		let canonical = fs::canonicalize(path).map_err(read_error)?;
		let Ok(rel) = canonical.strip_prefix(root) else {
			return Err(LoadError::OutsideRoot { path: path.into() });
		};
		if !self.rule_files.insert(rel.to_owned()) {
			return Err(LoadError::IncludedTwice { path: path.into() });
		}
		let text = fs::read_to_string(path).map_err(read_error)?;

		let dir = path.parent().unwrap_or(Path::new(""));
		for (i, line) in text.lines().enumerate() {
			let parse_error = |message| LoadError::Parse {
				path: path.into(),
				source: ParseError { line: i + 1, message },
			};
			match line.parse().map_err(parse_error)? {
				Line::Nothing => {},
				Line::Rule(rule) => self.add(&rule).map_err(parse_error)?,
				Line::Include(pattern) => {
					for file in included_files(dir, &pattern).map_err(|e| match e {
						IncludeError::Pattern(message) => parse_error(message),
						IncludeError::Read(e) => e,
					})? {
						self.load_file(&file, root)?;
					}
				},
			}
		}
		Ok(())
	}

	/// Parse one rule and add it to the tree.
	fn add(&mut self, line: &str) -> Result<(), String> {
		let mut parts = line.split_whitespace();
		let (Some(first), Some(second)) = (parts.next(), parts.next()) else {
			return Err("expected base:… user:… <pattern>".into());
		};
		let (base, user) = if first.starts_with("user:") { (second, first) } else { (first, second) };
		let action = |part: &str, layer: &str| match part.strip_prefix(layer) {
			Some("keep") => Ok(true),
			Some("delete") => Ok(false),
			_ => Err(format!("expected {layer}keep or {layer}delete, got {part}")),
		};
		let keep = [action(base, "base:")?, action(user, "user:")?];

		let pattern = parts.collect::<Vec<_>>().join(" ");
		let mut segments = Vec::new();
		for segment in pattern.split('/').filter(|s| !s.is_empty()) {
			segments.push(match segment {
				"**" => Segment::AnySegments,
				s if s.contains("**") => return Err(format!("`**` must be a whole path segment: {s}")),
				s => Segment::Name(s.to_owned()),
			});
		}
		let Some(last) = segments.pop() else { return Err("missing pattern".into()) };

		// walk down the shared prefix, creating the nodes that don't exist yet
		let mut nodes = &mut self.roots;
		for segment in segments {
			let at = match nodes.iter().position(|n| n.segment == segment) {
				Some(at) => at,
				None => {
					nodes.push(Node::new(segment));
					nodes.len() - 1
				},
			};
			nodes = &mut nodes[at].children;
		}
		let node = match nodes.iter().position(|n| n.segment == last) {
			Some(at) => &mut nodes[at],
			None => {
				nodes.push(Node::new(last));
				nodes.last_mut().unwrap()
			},
		};
		// an identical earlier pattern is overruled by this rule anyway
		node.action = Some(Action { rule: self.count, keep });
		self.count += 1;
		Ok(())
	}

	/// Delete everything in `root` (a layer of `layer`) that the rules don't keep. Doesn't follow symlinks.
	pub fn apply(&self, root: &Path, layer: Layer) -> io::Result<()> {
		self.walk(root, &mut Vec::new(), layer)
	}

	/// Apply the rules to the entries of `dir`, whose path relative to the layer root is `rel`.
	fn walk(&self, dir: &Path, rel: &mut Vec<String>, layer: Layer) -> io::Result<()> {
		for entry in fs::read_dir(dir)? {
			let entry = entry?;
			rel.push(entry.file_name().to_string_lossy().into_owned());
			let (keep, descend) = self.keep_and_descend(rel, layer);
			let is_dir = entry.file_type()?.is_dir();
			if is_dir && descend {
				self.walk(&entry.path(), rel, layer)?;
				if !keep {
					let _ = fs::remove_dir(entry.path()); // only succeeds once nothing inside is kept
				}
			} else if !keep {
				match is_dir {
					true => fs::remove_dir_all(entry.path())?,
					false => fs::remove_file(entry.path())?,
				}
			}
			rel.pop();
		}
		Ok(())
	}

	/// Whether `path` is kept in `layer`, and whether the cleanup has to descend into it because a
	/// rule may decide something inside it differently.
	fn keep_and_descend(&self, path: &[String], layer: Layer) -> (bool, bool) {
		let file: PathBuf = path.iter().collect();
		if self.rule_files.contains(&file) {
			return (layer == Layer::Base, false);
		}
		let segments: Vec<&str> = path.iter().map(String::as_str).collect();
		let mut matches = RuleMatches::default();
		visit(&self.roots, &segments, &mut matches);
		let keep = matches.matched.map_or(self.default[layer as usize], |a| a.keep[layer as usize]);
		// only a later rule than the matching one can decide something inside differently, and the
		// rules files inside have to be reached
		let descend = matches.deeper > matches.matched.map(|a| a.rule) || self.rule_files.iter().any(|f| f.starts_with(&file));
		(keep, descend)
	}
}

/// Result of matching a path against the rule tree.
#[derive(Default)]
struct RuleMatches {
	/// The latest rule matching the path (or one of its parents).
	matched: Option<Action>,
	/// The latest rule that might match something below the path.
	deeper: Option<usize>,
}

impl RuleMatches {
	/// Record a rule matching the path or one of its parents.
	fn matched(&mut self, action: Option<Action>) {
		if let Some(action) = action
			&& self.matched.is_none_or(|m| m.rule < action.rule)
		{
			self.matched = Some(action);
		}
	}

	/// Record a rule that might match something below the path.
	fn deeper(&mut self, rule: Option<usize>) {
		self.deeper = self.deeper.max(rule);
	}
}

/// Match the remaining `path` segments against `nodes` and their subtrees.
fn visit(nodes: &[Node], path: &[&str], matches: &mut RuleMatches) {
	for node in nodes {
		let Some((first, rest)) = path.split_first() else {
			// the path ends above this node: its rules can only match something deeper
			matches.deeper(node.latest_rule());
			continue;
		};
		match &node.segment {
			Segment::Name(pattern) => {
				if glob(pattern, first) {
					matches.matched(node.action);
					visit(&node.children, rest, matches);
				}
			},
			Segment::AnySegments => {
				// `**` consumes at least the first segment, so it matches the path itself...
				matches.matched(node.action);
				// ...and everything below it
				matches.deeper(node.action.map(|a| a.rule));
				// the following segments may start after any number of consumed segments
				for skip in 0..=path.len() {
					visit(&node.children, &path[skip..], matches);
				}
			},
		}
	}
}

/// Why the files of an include could not be listed.
enum IncludeError {
	/// The pattern is invalid.
	Pattern(String),
	/// A folder could not be read.
	Read(LoadError),
}

/// The files matching the include `pattern` relative to `dir`, sorted by path. Follows symlinks.
fn included_files(dir: &Path, pattern: &str) -> Result<Vec<PathBuf>, IncludeError> {
	if pattern.starts_with('/') || pattern.split('/').any(|segment| segment == "..") {
		return Err(IncludeError::Pattern(format!(
			"include patterns can't start with `/` or contain `..`: {pattern}"
		)));
	}
	let pattern = format!("{}/{pattern}", glob::Pattern::escape(&dir.to_string_lossy()));
	// like the shell: `*` doesn't match hidden files (e.g. editor swap files)
	let options = glob::MatchOptions {
		require_literal_leading_dot: true,
		..Default::default()
	};
	let mut files = Vec::new();
	for path in glob::glob_with(&pattern, options).map_err(|e| IncludeError::Pattern(e.to_string()))? {
		let path = path.map_err(|e| {
			IncludeError::Read(LoadError::Read {
				path: e.path().into(),
				source: e.into(),
			})
		})?;
		if path.is_file() {
			files.push(path);
		}
	}
	files.sort();
	Ok(files)
}

/// `*` matches any (possibly empty) part of a name.
fn glob(pattern: &str, name: &str) -> bool {
	let mut parts = pattern.split('*');
	let first = parts.next().unwrap();
	let Some(mut rest) = name.strip_prefix(first) else { return false };
	let parts: Vec<&str> = parts.collect();
	let Some((last, middle)) = parts.split_last() else { return rest.is_empty() };
	for part in middle {
		match rest.find(part) {
			Some(pos) => rest = &rest[pos + part.len()..],
			None => return false,
		}
	}
	rest.len() >= last.len() && rest.ends_with(last)
}

#[cfg(test)]
mod tests {
	use std::fmt::Write as _;

	use super::*;

	impl Rules {
		/// Rules parsed from `text`, without touching the filesystem.
		/// Like loaded from a `.keep` file in the layer's root, without includes.
		fn parse(text: &str, base_default: FileAction, user_default: FileAction) -> Result<Self, ParseError> {
			let mut rules = Self::new(base_default, user_default);
			rules.rule_files.insert(PathBuf::from(".keep"));
			for (i, line) in text.lines().enumerate() {
				let error = |message| ParseError { line: i + 1, message };
				match line.parse().map_err(error)? {
					Line::Nothing => {},
					Line::Rule(rule) => rules.add(&rule).map_err(error)?,
					Line::Include(_) => panic!("includes need files"),
				}
			}
			Ok(rules)
		}

		/// Render the rule tree in Graphviz DOT format, for debugging.
		fn to_dot(&self) -> String {
			fn node(out: &mut String, n: &Node, parent: &str, id: &mut usize) {
				*id += 1;
				let me = format!("n{id}");
				let label = match &n.segment {
					Segment::Name(s) => s.as_str(),
					Segment::AnySegments => "**",
				};
				let action = n.action.map_or(String::new(), |a| {
					let word = |k: bool| if k { "keep" } else { "delete" };
					format!("#{} base:{} user:{}", a.rule, word(a.keep[0]), word(a.keep[1]))
				});
				writeln!(out, "\"{me}\" [label=\"<f0> {label}| <f1> {action}\", shape=\"record\"];").unwrap();
				writeln!(out, "\"{parent}\" -> \"{me}\";").unwrap();
				for child in &n.children {
					node(out, child, &me, id);
				}
			}
			let mut out = String::from("digraph patterns {\nnode [shape=box];\ngraph [ rankdir=\"LR\" ];\n\"root\" [shape=\"diamond\"];\n");
			let mut id = 0;
			for root in &self.roots {
				node(&mut out, root, "root", &mut id);
			}
			out.push('}');
			out
		}

		/// Write the rule tree in Graphviz DOT format to `path`, for debugging.
		#[allow(unused)]
		fn write_dot_to_file(&self, path: &Path) -> io::Result<()> {
			fs::write(path, self.to_dot())
		}
	}

	/// Parse `text` with the defaults of the old keepEngine: delete from base, keep in user.
	fn rules(text: &str) -> Result<Rules, ParseError> {
		Rules::parse(text, FileAction::Delete, FileAction::Keep)
	}

	/// Assert `(descend, keep in base, keep in user)` for `path`.
	fn check(rules: &Rules, path: &str, descend: bool, base: bool, user: bool) {
		let path: Vec<String> = path.split('/').map(str::to_owned).collect();
		let (keep_base, descend_base) = rules.keep_and_descend(&path, Layer::Base);
		let (keep_user, _) = rules.keep_and_descend(&path, Layer::User);
		assert_eq!((descend_base, keep_base, keep_user), (descend, base, user), "{}", path.join("/"));
	}

	const K: bool = true;
	const D: bool = false;

	#[test]
	fn typical_lapas() {
		let rules = rules(
			"
			base:delete user:keep **
			base:keep user:keep .config/xfce4/xfconf/xfce-perchannel-xml
			base:keep user:keep .config/xfce4/panel
			base:keep user:delete .local/share/applications
			base:keep user:delete .lapas
			base:keep user:delete .bashrc
			user:delete base:keep .wineManager
			base:delete user:keep .wineManager/bottles/*/prefix/user.reg
			base:delete user:keep .wineManager/bottles/*/prefix/userdef.reg
			base:delete user:keep .wineManager/userdata
		",
		)
		.unwrap();
		check(&rules, ".wineManager", true, K, D);
		check(&rules, ".wineManager/helpers", false, K, D);
		check(&rules, ".wineManager/userdata", false, D, K);
		check(&rules, ".wineManager/bottles", true, K, D);
		check(&rules, ".wineManager/bottles/game0", true, K, D);
		check(&rules, ".wineManager/bottles/game0/prefix", true, K, D);
		check(&rules, ".wineManager/bottles/game0/prefix/drive_c", false, K, D);
		check(&rules, ".wineManager/bottles/game0/prefix/user.reg", false, D, K);
		check(&rules, ".wineManager/bottles/game0/prefix/userdef.reg", false, D, K);
		check(&rules, ".local", true, D, K);
		check(&rules, ".local/share", true, D, K);
		check(&rules, ".local/share/applications", false, K, D);
		check(&rules, ".keep", false, K, D);
		check(&rules, "Documents/notes.txt", false, D, K);
		assert!(rules.to_dot().starts_with("digraph patterns {"));
	}

	#[test]
	fn absolute_rule_ordering() {
		let rules = rules(
			"
			base:delete user:keep .config
			base:keep user:delete *
			base:delete user:keep .config/xfce4
		",
		)
		.unwrap();
		check(&rules, ".config", true, K, D);
		check(&rules, ".config/test.xml", false, K, D);
		check(&rules, ".config/xfce4", false, D, K);
		check(&rules, ".config/xfce4/test.xml", false, D, K);
	}

	#[test]
	fn double_star_in_the_middle() {
		let rules = rules("base:delete user:delete a/**/x.log").unwrap();
		check(&rules, "a", true, D, K);
		check(&rules, "a/x.log", false, D, D);
		check(&rules, "a/b/c/x.log", false, D, D);
		check(&rules, "a/b/c/y.log", true, D, K);
		check(&rules, "b/x.log", false, D, K);

		// `**` followed by more segments may match zero segments
		let zero = self::rules("base:keep user:delete a/**/test.log").unwrap();
		check(&zero, "a/test.log", false, K, D);
		check(&zero, "a/b/test.log", false, K, D);
		check(&zero, "a/other.log", true, D, K); // a folder of that name could contain test.log
		check(&zero, "test.log", false, D, K);
	}

	#[test]
	fn unmatched_paths_get_the_defaults() {
		let rules = rules("").unwrap();
		check(&rules, "anything", false, D, K);
		check(&rules, ".keep", false, K, D);
		let all_kept = Rules::parse("", FileAction::Keep, FileAction::Keep).unwrap();
		check(&all_kept, "anything", false, K, K);
	}

	#[test]
	fn invalid_rules() {
		for (text, line) in [
			("base:keep user:keep a**b", 1),
			("# comment\nbase:keep user:keep x\nbase:keep", 3),
			("base:maybe user:keep x", 1),
			("base:keep user:keep /", 1),
		] {
			assert_eq!(rules(text).unwrap_err().line, line, "{text}");
		}
	}

	/// A fresh folder for a test.
	fn test_dir(name: &str) -> PathBuf {
		let root = std::env::temp_dir().join(format!("keeprules-{name}-{}", std::process::id()));
		let _ = fs::remove_dir_all(&root);
		fs::create_dir_all(&root).unwrap();
		root
	}

	/// Write `files` (path, content) below `root`.
	fn write_files(root: &Path, files: &[(&str, &str)]) {
		for (file, content) in files {
			let path = root.join(file);
			fs::create_dir_all(path.parent().unwrap()).unwrap();
			fs::write(path, content).unwrap();
		}
	}

	fn load(root: &Path) -> Result<Option<Rules>, LoadError> {
		Rules::load(&root.join(".keep"), FileAction::Delete, FileAction::Keep)
	}

	#[test]
	fn include_loads_rules_at_its_position() {
		let root = test_dir("include");
		assert!(load(&root).unwrap().is_none());
		write_files(&root, &[
			(
				".keep",
				"base:keep user:keep a\nbase:keep user:keep b\ninclude \".keep.d/*\"\nbase:keep user:keep c",
			),
			(".keep.d/20-second", "base:delete user:delete b"),
			(
				".keep.d/10-first",
				"base:delete user:delete a\nbase:keep user:keep b\nbase:delete user:delete c",
			),
			(".keep.d/.10-first.swp", "invalid"),
			(".keep.d/subfolder/ignored", "invalid"),
			(".keep.d/30-nested", "include \"nested/*.keep\""),
			(".keep.d/nested/x.keep", "base:keep user:delete d"),
		]);
		let rules = load(&root).unwrap().unwrap();
		check(&rules, "a", false, D, D); // included rules overrule earlier ones
		check(&rules, "b", false, D, D); // 20-second comes after 10-first
		check(&rules, "c", false, K, K); // rules after the include overrule included ones
		check(&rules, "d", false, K, D); // includes of included files
		check(&rules, "e", false, D, K);
		fs::remove_dir_all(&root).unwrap();
	}

	#[test]
	fn rules_files_are_protected() {
		let root = test_dir("protected");
		let rules = "base:delete user:keep **\nbase:delete user:keep .keep\nbase:delete user:keep .keep.d\ninclude \".keep.d/*\"";
		write_files(&root, &[
			(".keep", rules),
			(".keep.d/rules", "base:delete user:keep .keep.d/rules"),
			(".keep.d/other/x", ""),
		]);
		let rules = load(&root).unwrap().unwrap();
		check(&rules, ".keep", false, K, D);
		check(&rules, ".keep.d", true, D, K); // contains rules files
		check(&rules, ".keep.d/rules", false, K, D);
		check(&rules, ".keep.d/other", false, D, K);

		rules.apply(&root, Layer::Base).unwrap();
		assert!(root.join(".keep").exists() && root.join(".keep.d/rules").exists());
		assert!(!root.join(".keep.d/other").exists());
		fs::remove_dir_all(&root).unwrap();
	}

	#[test]
	fn include_errors() {
		let root = test_dir("include-errors");
		write_files(&root, &[(".keep", "include \"rules/*\""), ("rules/a", "# comment\nbase:keep")]);
		let error = load(&root).unwrap_err();
		assert!(
			matches!(&error, LoadError::Parse { path, source } if path.ends_with("rules/a") && source.line == 2),
			"{error:?}"
		);

		for (keep, line) in [
			("\ninclude rules/*", 2),
			("include \"\"", 1),
			("include \"[a\"", 1),
			("include \"../x\"", 1),
			("include \"rules/../a\"", 1),
			("include \"/etc/x\"", 1),
		] {
			write_files(&root, &[(".keep", keep)]);
			let error = load(&root).unwrap_err();
			assert!(
				matches!(&error, LoadError::Parse { path, source } if path.ends_with(".keep") && source.line == line),
				"{error:?}"
			);
		}

		write_files(&root, &[
			(".keep", "include \"rules/a\""),
			("rules/a", "include \"b\""),
			("rules/b", "include \"a\""),
		]);
		assert!(matches!(load(&root).unwrap_err(), LoadError::IncludedTwice { path } if path.ends_with("rules/a")));
		fs::remove_file(root.join("rules/b")).unwrap();
		write_files(&root, &[(".keep", "include \"rules/*\"\ninclude \"rules/a\""), ("rules/a", "")]);
		assert!(matches!(load(&root).unwrap_err(), LoadError::IncludedTwice { path } if path.ends_with("rules/a")));

		// a symlink can't lead out of the folder either
		let outside = test_dir("include-errors-outside");
		write_files(&outside, &[("x", "")]);
		std::os::unix::fs::symlink(outside.join("x"), root.join("rules/link")).unwrap();
		write_files(&root, &[(".keep", "include \"rules/link\"")]);
		assert!(matches!(load(&root).unwrap_err(), LoadError::OutsideRoot { path } if path.ends_with("rules/link")));
		fs::remove_dir_all(&outside).unwrap();
		fs::remove_dir_all(&root).unwrap();
	}

	#[test]
	fn apply_deletes_per_layer() {
		let root = std::env::temp_dir().join(format!("keeprules-test-{}", std::process::id()));
		let _ = fs::remove_dir_all(&root);
		for file in ["keep/a", "drop/b", "mixed/keep.txt", "mixed/drop.log", ".keep"] {
			let path = root.join(file);
			fs::create_dir_all(path.parent().unwrap()).unwrap();
			fs::write(path, "x").unwrap();
		}
		let rules = rules(
			"
			base:delete user:delete drop
			base:delete user:delete mixed
			base:keep user:keep mixed/*.txt
		",
		)
		.unwrap();
		rules.apply(&root, Layer::User).unwrap();
		let exists = |p: &str| root.join(p).exists();
		assert!(exists("keep/a") && exists("mixed/keep.txt"));
		assert!(!exists("drop") && !exists("mixed/drop.log") && !exists(".keep"));
		fs::remove_dir_all(&root).unwrap();
	}
}

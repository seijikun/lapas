//! `.keep` rules: decide which files of a layered home folder survive a cleanup.
//!
//! One rule per line, `#` starts a comment line:
//! ```text
//! base:{keep,delete} user:{keep,delete} <pattern>
//! ```
//! (`base:` and `user:` may come in either order.) A pattern is a `/`-separated path relative to
//! the layer's root. Within a segment, `*` matches any part of a name; a segment that is exactly
//! `**` matches one or more path segments (zero when more segments follow it). A rule matching a
//! folder applies to everything inside it, and later rules overrule earlier ones. Files no rule
//! matches get the default action passed to [`Rules::parse`] for their layer. `.keep` itself is
//! always kept in the base layer and deleted from the user layer.
//!
//! The rules are stored as a tree: every node is one pattern segment, rules sharing a prefix share
//! the nodes of that prefix, and the node of a rule's last segment carries its actions together
//! with the rule's position in the file, which decides between several matching rules.

use std::{fs, io, path::Path};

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

/// Parsed `.keep` rules.
#[derive(Debug)]
pub struct Rules {
	/// Nodes of the patterns' first segments.
	roots: Vec<Node>,
	/// Number of rules added so far; the position of the next rule.
	count: usize,
	/// Whether paths no rule matches are kept, indexed by [`Layer`].
	default: [bool; 2],
}

/// Result of matching a path against the rule tree.
#[derive(Default)]
struct Decision {
	/// The latest rule matching the path (or one of its parents).
	matched: Option<Action>,
	/// The latest rule that might match something below the path.
	deeper: Option<usize>,
}

impl Rules {
	/// Parse the rules file content `text`. Paths no rule matches get `base_default` in the base
	/// layer and `user_default` in the user layer.
	pub fn parse(text: &str, base_default: FileAction, user_default: FileAction) -> Result<Self, ParseError> {
		let mut rules = Self {
			roots: Vec::new(),
			count: 0,
			default: [base_default == FileAction::Keep, user_default == FileAction::Keep],
		};
		for (i, line) in text.lines().enumerate() {
			let line = line.trim();
			if line.is_empty() || line.starts_with('#') {
				continue;
			}
			rules.add(line).map_err(|message| ParseError { line: i + 1, message })?;
		}
		rules.add("base:keep user:delete .keep").expect("built-in rule is valid");
		Ok(rules)
	}

	/// Parse one rule line and add it to the tree.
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
			let (keep, descend) = self.decide(rel, layer);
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

	/// Whether `path` is kept in `layer`, and whether something inside it may be decided differently.
	fn decide(&self, path: &[String], layer: Layer) -> (bool, bool) {
		let path: Vec<&str> = path.iter().map(String::as_str).collect();
		let mut decision = Decision::default();
		visit(&self.roots, &path, &mut decision);
		let keep = decision.matched.map_or(self.default[layer as usize], |a| a.keep[layer as usize]);
		// only a later rule than the matching one can decide something inside differently
		let descend = decision.deeper > decision.matched.map(|a| a.rule);
		(keep, descend)
	}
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

impl Decision {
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
fn visit(nodes: &[Node], path: &[&str], decision: &mut Decision) {
	for node in nodes {
		let Some((first, rest)) = path.split_first() else {
			// the path ends above this node: its rules can only match something deeper
			decision.deeper(node.latest_rule());
			continue;
		};
		match &node.segment {
			Segment::Name(pattern) => {
				if glob(pattern, first) {
					decision.matched(node.action);
					visit(&node.children, rest, decision);
				}
			},
			Segment::AnySegments => {
				// `**` consumes at least the first segment, so it matches the path itself...
				decision.matched(node.action);
				// ...and everything below it
				decision.deeper(node.action.map(|a| a.rule));
				// the following segments may start after any number of consumed segments
				for skip in 0..=path.len() {
					visit(&node.children, &path[skip..], decision);
				}
			},
		}
	}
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
		let (keep_base, descend_base) = rules.decide(&path, Layer::Base);
		let (keep_user, _) = rules.decide(&path, Layer::User);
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

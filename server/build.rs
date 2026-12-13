//! Packs `res/guest` (ownership and modes from `res/guest.xml`) plus the guest agent, its PAM
//! module and lapasUmuManager into two tarballs: `guest.tar` with everything that replaces existing files, and
//! `guest-initial.tar` with the files and links marked `overwrite="false"`, which are only created
//! when missing. `guest.tar` holds all folders, so it has to be extracted first. Both are built for the host's target (glibc; the guest's glibc must not be
//! older than the build host's) by a nested cargo build into `target/guest-agent`. The PAM module
//! links against libpam (needs `libpam.so`, package pam-devel).
//! Release builds also build the web interface (`web/dist`, needs npm), which they embed.

use std::{
	fs::{self, File},
	path::{Path, PathBuf},
	process::Command,
};

use fsmanifest::{Kind, Manifest};

// ###############################################################
// # CONSTANTS

/// Modification time of all bundled entries (2026-01-01), for reproducible bundles.
const MTIME: u64 = 1_767_225_600;
/// Where finalization finds the agent inside the guest.
const AGENT_PATH: &str = "usr/lib/lapas/lapas-guest-agent";
/// Where the guest's PAM looks for `pam_lapas.so`.
const PAM_MODULE_PATH: &str = "usr/lib64/security/pam_lapas.so";
/// lapasUmuManager, in every user's PATH (the desktop launchers run it by name).
const UMU_MANAGER_PATH: &str = "usr/local/bin/lapasUmuManager";

// ###############################################################

/// Build the guest agent, its PAM module and lapasUmuManager and bundle them with `res/guest` into `$OUT_DIR/guest.tar`
/// and `$OUT_DIR/guest-initial.tar`.
fn main() {
	println!("cargo:rerun-if-changed=../res/guest");
	println!("cargo:rerun-if-changed=../res/guest.xml");
	println!("cargo:rerun-if-changed=../crates/fsmanifest");
	println!("cargo:rerun-if-changed=../crates/fsutil");
	println!("cargo:rerun-if-changed=../guest");
	println!("cargo:rerun-if-changed=../crates/keeprules");
	println!("cargo:rerun-if-changed=../crates/userdb-varlink");
	println!("cargo:rerun-if-changed=../crates/wineregistry");
	// the guest agent's API; the server's own dependency on it doesn't rerun this script
	println!("cargo:rerun-if-changed=../crates/lapas-api");
	println!("cargo:rerun-if-changed=../Cargo.lock");
	let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
	let built = build_guest_binaries(&workspace).unwrap_or_else(|e| panic!("building the guest binaries failed: {e}"));
	let res = workspace.join("res");
	let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
	let extra = [
		(built.join("lapas-guest-agent"), AGENT_PATH),
		(built.join("libpam_lapas.so"), PAM_MODULE_PATH),
		(built.join("lapasUmuManager"), UMU_MANAGER_PATH),
	];
	if let Err(e) = bundle(&res.join("guest"), &res.join("guest.xml"), &extra, &out) {
		panic!("bundling res/guest failed: {e}");
	}

	if std::env::var("PROFILE").unwrap() == "release" {
		println!("cargo:rerun-if-changed=web/src");
		println!("cargo:rerun-if-changed=web/index.html");
		println!("cargo:rerun-if-changed=web/package-lock.json");
		println!("cargo:rerun-if-changed=web/vite.config.ts");
		build_web(&workspace.join("server/web")).unwrap_or_else(|e| panic!("building the web interface failed: {e}"));
	}
}

/// `npm ci` (once) and `npm run build` into `web/dist`.
fn build_web(web: &Path) -> Result<(), String> {
	let npm = |args: &[&str]| -> Result<(), String> {
		let status = Command::new("npm").args(args).current_dir(web).status();
		match status {
			Ok(status) if status.success() => Ok(()),
			Ok(status) => Err(format!("npm {} failed ({status})", args.join(" "))),
			Err(e) => Err(format!("running npm (is Node.js installed?): {e}")),
		}
	};
	if !web.join("node_modules").exists() {
		npm(&["ci", "--no-fund", "--no-audit"])?;
	}
	npm(&["run", "build"])
}

/// Nested cargo build of the guest agent, its PAM module and lapasUmuManager; returns the folder with them. Its own
/// target dir avoids waiting for the lock on the outer build's target dir.
fn build_guest_binaries(workspace: &Path) -> Result<PathBuf, String> {
	let target_dir = workspace.join("target/guest-agent");
	let mut cargo = Command::new(std::env::var("CARGO").unwrap());
	cargo
		.current_dir(workspace)
		.args(["build", "--release", "--locked", "-p", "lapas-guest-agent", "-p", "pam-lapas", "-p", "lapas-umu-manager"]);
	cargo.arg("--target-dir").arg(&target_dir);
	// the outer build's settings (flags, jobserver, wrappers) are not meant for this build
	for (key, _) in std::env::vars() {
		if (key.starts_with("CARGO_") && key != "CARGO_HOME") || key.starts_with("RUSTC") || key == "RUSTFLAGS" {
			cargo.env_remove(key);
		}
	}
	let status = cargo.status().map_err(|e| e.to_string())?;
	if !status.success() {
		return Err(format!("cargo failed ({status})"));
	}
	Ok(target_dir.join("release"))
}

/// Pack `root` into the tarballs `guest.tar` and `guest-initial.tar` in `out`, with ownership and
/// modes from `manifest`, plus the built files `extra` (source, path in the guest; owned by root,
/// executable; always replaced).
fn bundle(root: &Path, manifest: &Path, extra: &[(PathBuf, &str)], out: &Path) -> Result<(), String> {
	let text = fs::read_to_string(manifest).map_err(|e| format!("reading {}: {e}", manifest.display()))?;
	let manifest = Manifest::parse(&text).map_err(|e| format!("res/guest.xml:{e}"))?;
	manifest.verify(root).map_err(|e| format!("res/guest.xml: {e}"))?;

	let create = |name: &str| File::create(out.join(name)).map(tar::Builder::new).map_err(|e| e.to_string());
	let (mut replaced, mut initial) = (create("guest.tar")?, create("guest-initial.tar")?);
	// BTreeMap order puts every directory before its content
	for (path, entry) in &manifest.entries {
		let tar = if entry.overwrite { &mut replaced } else { &mut initial };
		let source = root.join(path);
		let mut header = tar::Header::new_gnu();
		header.set_uid(entry.uid.into());
		header.set_gid(entry.gid.into());
		header.set_mode(entry.mode);
		header.set_mtime(MTIME);
		let result = match entry.kind {
			Kind::Dir => {
				header.set_entry_type(tar::EntryType::Directory);
				header.set_size(0);
				tar.append_data(&mut header, format!("{path}/"), std::io::empty())
			},
			Kind::Link => {
				header.set_entry_type(tar::EntryType::Symlink);
				header.set_size(0);
				tar.append_link(&mut header, path, fs::read_link(&source).map_err(|e| e.to_string())?)
			},
			Kind::File => {
				header.set_entry_type(tar::EntryType::Regular);
				header.set_size(fs::metadata(&source).map_err(|e| e.to_string())?.len());
				tar.append_data(&mut header, path, File::open(&source).map_err(|e| e.to_string())?)
			},
		};
		result.map_err(|e| format!("adding {path}: {e}"))?;
	}
	for (source, path) in extra {
		let mut header = tar::Header::new_gnu();
		header.set_entry_type(tar::EntryType::Regular);
		header.set_mode(0o755);
		header.set_mtime(MTIME);
		header.set_size(fs::metadata(source).map_err(|e| format!("{}: {e}", source.display()))?.len());
		replaced
			.append_data(&mut header, path, File::open(source).map_err(|e| e.to_string())?)
			.map_err(|e| format!("adding {path}: {e}"))?;
	}
	replaced.finish().map_err(|e| e.to_string())?;
	initial.finish().map_err(|e| e.to_string())
}

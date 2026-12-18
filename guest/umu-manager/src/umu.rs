//! umu-launcher: shared by all users in the repository's runtime folder, and the environment it
//! runs Proton with.

use std::{
	env, fs,
	io::{self, Read},
	os::unix::fs::PermissionsExt,
	path::Path,
	process::{Command, Stdio},
};

use anyhow::{Context, Result, bail, ensure};
use indicatif::{ProgressBar, ProgressStyle};
use reqwest::blocking::{Client, Response};
use rustix::process::geteuid;

use crate::{
	io::subfolders,
	repo::{Bottle, Repo},
};

// ###############################################################
// # CONSTANTS

const UMU_LATEST_RELEASE: &str = "https://api.github.com/repos/Open-Wine-Components/umu-launcher/releases/latest";

const PROTON_RELEASES: &str = "https://api.github.com/repos/GloriousEggroll/proton-ge-custom/releases";

/// Per-user folder (+ uid) for pressure-vessel's runtime copies, on the root filesystem for hardlinks.
const VARIABLE_DIR_PREFIX: &str = "/var/tmp/umu-";

// ###############################################################

/// Whether umu-run has been downloaded.
pub fn is_installed(repo: &Repo) -> bool {
	repo.umu_run_path().is_file()
}

/// Makes the runtime folder usable for all users after a run (base user only): umu-run and umu-shim
/// 0755, the runtimes' lock files (<runtime>/*_platform_*/files/.ref) 0666.
pub fn fix_runtime_permissions(repo: &Repo) -> Result<()> {
	if !repo.is_base_user() {
		return Ok(());
	}
	let umu = repo.runtime_umu_folder();
	let mut files = vec![(umu.join("umu-run"), 0o755), (umu.join("umu-shim"), 0o755)];
	for runtime in subfolders(&umu)?.into_iter().map(|name| umu.join(name)) {
		for platform in subfolders(&runtime)?.into_iter().filter(|name| name.contains("_platform_")) {
			files.push((runtime.join(platform).join("files/.ref"), 0o666));
		}
	}
	for (path, mode) in files {
		fs::set_permissions(&path, fs::Permissions::from_mode(mode)).with_context(|| format!("chmod {}", path.display()))?;
	}
	Ok(())
}

// ###############################################################
// # Downloads

/// An HTTP client: GitHub's API refuses requests without a User-Agent.
fn client() -> Result<Client> {
	Ok(Client::builder().user_agent("lapasUmuManager").timeout(None).build()?)
}

/// GETs a URL, failing on HTTP errors.
fn get(url: &str) -> Result<Response> {
	Ok(client()?.get(url).send()?.error_for_status()?)
}

/// Fetches a GitHub API URL as JSON.
fn get_json(url: &str) -> Result<serde_json::Value> {
	Ok(serde_json::from_reader(get(url)?)?)
}

/// Download a tar archive (plain or .tar.gz) and unpack it into `dst`, streaming. With a
/// `progress` message, a progress bar shows the download (and with it the unpacking).
fn download_and_unpack(url: &str, dst: &Path, progress: Option<&str>) -> Result<()> {
	let response = get(url)?;
	let bar = match progress {
		Some(message) => download_bar(message, response.content_length()),
		None => ProgressBar::hidden(),
	};
	let reader = bar.wrap_read(response);
	let reader: Box<dyn Read> = if url.ends_with(".gz") { Box::new(flate2::read::GzDecoder::new(reader)) } else { Box::new(reader) };
	fs::create_dir_all(dst)?;
	tar::Archive::new(reader).unpack(dst).with_context(|| format!("Unpacking {url}"))?;
	bar.finish();
	Ok(())
}

/// A progress bar for a download of `length` bytes (a spinner when the length is unknown).
fn download_bar(message: &str, length: Option<u64>) -> ProgressBar {
	let (bar, template) = match length {
		Some(length) => (
			ProgressBar::new(length),
			"{msg} [{wide_bar}] {bytes}/{total_bytes} {bytes_per_sec} ETA {eta}",
		),
		None => (ProgressBar::new_spinner(), "{msg} {spinner} {bytes} {bytes_per_sec}"),
	};
	bar.set_style(
		ProgressStyle::with_template(template)
			.expect("valid progress template")
			.progress_chars("=> "),
	);
	bar.set_message(message.to_string());
	bar
}

/// The newest umu-launcher zipapp release into the runtime folder (base user only).
pub fn install(repo: &Repo) -> Result<()> {
	repo.require_base_user()?;
	let release = get_json(UMU_LATEST_RELEASE)?;
	let url = release["assets"]
		.as_array()
		.into_iter()
		.flatten()
		.find(|asset| asset["name"].as_str().is_some_and(|name| name.ends_with("-zipapp.tar")))
		.and_then(|asset| asset["browser_download_url"].as_str())
		.context("No umu-launcher zipapp in the latest release")?;
	println!("Installing umu-launcher from url: {url}");
	download_and_unpack(url, &repo.runtime_path(), None)
}

/// Makes sure umu-run is there: the base user downloads it, everyone else fails without it.
pub fn ensure(repo: &Repo) -> Result<()> {
	if repo.is_base_user() && !is_installed(repo) {
		install(repo)?;
	}
	ensure!(is_installed(repo), "umu-launcher is not installed yet: the base user runs `lapasUmuManager system updateUmu`");
	Ok(())
}

/// The download URL of a GE-Proton release's archive for this machine's architecture: the
/// one named after it, or for older releases (x86_64 only) the single .tar.gz.
fn proton_archive(release: &serde_json::Value) -> Option<String> {
	let arch = env::consts::ARCH;
	let archives: Vec<(&str, &str)> = release["assets"]
		.as_array()?
		.iter()
		.filter_map(|asset| Some((asset["name"].as_str()?, asset["browser_download_url"].as_str()?)))
		.filter(|(name, _)| name.ends_with(".tar.gz"))
		.collect();
	let for_arch = archives.iter().find(|(name, _)| name.ends_with(&format!("-{arch}.tar.gz")));
	let single = (arch == "x86_64" && archives.len() == 1).then(|| archives.first()).flatten();
	for_arch.or(single).map(|(_, url)| url.to_string())
}

/// The GE-Proton releases with an archive for this machine's architecture, newest first.
pub fn available_protons() -> Result<Vec<String>> {
	let mut tags = Vec::new();
	for page in 1.. {
		let releases = get_json(&format!("{PROTON_RELEASES}?per_page=100&page={page}"))?;
		let Some(releases) = releases.as_array().filter(|releases| !releases.is_empty()) else {
			break;
		};
		let supported = releases.iter().filter(|release| proton_archive(release).is_some());
		tags.extend(supported.filter_map(|release| release["tag_name"].as_str().map(str::to_string)));
	}
	Ok(tags)
}

/// A GE-Proton release (its tag, e.g. GE-Proton11-17, or "latest") into the repository's
/// protons folder: the archive for this machine's architecture.
pub fn add_proton(repo: &Repo, version: &str) -> Result<()> {
	let release_url = match version {
		"latest" => format!("{PROTON_RELEASES}/latest"),
		tag => format!("{PROTON_RELEASES}/tags/{tag}"),
	};
	let release = get_json(&release_url).with_context(|| format!("GE-Proton release {version}"))?;
	let tag = release["tag_name"]
		.as_str()
		.with_context(|| format!("GE-Proton release {version} has no tag"))?;
	let url = proton_archive(&release).with_context(|| format!("GE-Proton release {tag} has no archive for {}", env::consts::ARCH))?;
	let target = repo.proton_path(tag);
	if target.exists() {
		bail!("{tag} is already installed");
	}

	// Unpacked next to the others first, then its single top folder (e.g. GE-Proton11-17-x86_64)
	// is moved into place named like the release (GE-Proton11-17)
	println!("Adding {tag} from {url}");
	let unpack_folder = repo.protons_path().join(format!(".{tag}.unpacking"));
	if unpack_folder.exists() {
		fs::remove_dir_all(&unpack_folder)?;
	}
	download_and_unpack(&url, &unpack_folder, Some(&format!("Downloading {tag}")))?;
	let mut top_folders = fs::read_dir(&unpack_folder)?.collect::<io::Result<Vec<_>>>()?;
	let [top_folder] = top_folders.as_mut_slice() else {
		bail!("{url} does not contain a single top folder");
	};
	fs::rename(top_folder.path(), &target)?;
	fs::remove_dir(&unpack_folder)?;
	Ok(())
}

// ###############################################################
// # Running

/// Whether vulkaninfo finds a GPU, deciding between DXVK/VKD3D and wined3d.
fn has_vulkan_gpu() -> bool {
	let Ok(output) = Command::new("vulkaninfo").stdin(Stdio::null()).stderr(Stdio::null()).output() else {
		return false;
	};
	let text = String::from_utf8_lossy(&output.stdout).to_lowercase();
	output.status.success() && (text.contains("gpu id") || text.contains("physical device"))
}

/// umu-run with a program (a path, or a Wine builtin like winecfg) and its arguments, run in the
/// bottle's prefix mounted at `prefix` (also the working folder). The bottle's launcher_env
/// overrides the environment.
pub fn command(repo: &Repo, bottle: &Bottle, prefix: &Path, program: &str, args: &[String]) -> Result<Command> {
	let settings = bottle.settings()?;
	let mut command = Command::new(repo.umu_run_path());
	command
		.arg(program)
		.args(args)
		.current_dir(prefix)
		.env("WINEPREFIX", prefix)
		.envs([("GAMEID", "0"), ("STORE", "none"), ("UMU_RUNTIME_UPDATE", "0"), ("PROTONFIXES_DISABLE", "1")])
		// Shared runtime, visible in the container; runtime copies in a per-user folder
		.env("UMU_FOLDERS_PATH", repo.runtime_path())
		.env("PRESSURE_VESSEL_FILESYSTEMS_RO", repo.runtime_path())
		.env(
			"PRESSURE_VESSEL_VARIABLE_DIR",
			format!("{VARIABLE_DIR_PREFIX}{}", geteuid().as_raw()),
		)
		.env("WINEDEBUG", "-all+warn+error")
		.env("PROTONPATH", repo.proton_path(&settings.proton))
		.env("PROTON_USE_WINED3D", if has_vulkan_gpu() { "0" } else { "1" })
		.envs(&settings.launcher_env);
	Ok(command)
}

/// Create or update the bottle's prefix for its configured Proton, without any window.
/// umu-run's "createprefix" runs Proton with an empty executable. Every Proton verb but
/// runinprefix sets the prefix up first (and upgrades it when the Proton version changed),
/// and the getcompatpath verb then only runs winepath: no steam.exe, no application, no window.
/// The output of umu and Proton is only shown when the update fails.
pub fn update_prefix(repo: &Repo, bottle: &Bottle) -> Result<bool> {
	ensure(repo)?;
	let output = command(repo, bottle, &bottle.prefix_path(), "createprefix", &[])?
		.env("PROTON_VERB", "getcompatpath")
		.stdin(Stdio::null())
		.stderr(Stdio::piped())
		.stdout(Stdio::piped())
		.output()?;
	// umu-run exits with 0 even when it fails (e.g. an invalid PROTONPATH), so also check that
	// the prefix is now set up for the configured Proton.
	let proton = repo.proton_path(&bottle.settings()?.proton);
	let success = output.status.success() && prefix_uses_proton(&bottle.prefix_path(), &proton);
	if !success {
		use io::Write;
		let mut stderr = io::stderr();
		stderr.write_all(&output.stdout)?;
		stderr.write_all(&output.stderr)?;
		return Ok(false);
	}
	fix_runtime_permissions(repo)?;
	Ok(true)
}

/// Whether Proton set the prefix up from the given Proton: its config_info names that
/// Proton's fonts folder (<proton>/files/share/fonts/) in the second line.
fn prefix_uses_proton(prefix: &Path, proton: &Path) -> bool {
	let Ok(text) = fs::read_to_string(prefix.join("config_info")) else {
		return false;
	};
	let (Some(line), Ok(proton)) = (text.lines().nth(1), fs::canonicalize(proton)) else {
		return false;
	};
	fs::canonicalize(line).is_ok_and(|fonts| fonts.starts_with(proton))
}

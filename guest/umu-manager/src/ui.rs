//! Progress window while something starts, and the desktop launchers.

use std::{
	env, fs,
	io::{BufRead, BufReader, Write},
	path::Path,
	process::{Child, ChildStdin, Command, ExitStatus, Stdio},
	sync::{Arc, Mutex},
	thread,
	time::Duration,
};

use anyhow::Result;

use crate::repo::Repo;

// ###############################################################
// # CONSTANTS

/// The command the desktop launchers run, found through PATH.
const LAUNCHER_COMMAND: &str = "lapasUmuManager";

// ###############################################################

/// A zenity progress window (if a display is available) and its current value.
struct Progress {
	window: Option<(Child, ChildStdin)>,
	value: f64,
}

impl Progress {
	/// Opens the progress window with the given text, or none without a display or zenity.
	fn open(text: &str) -> Progress {
		let has_display = env::var_os("DISPLAY").is_some() || env::var_os("WAYLAND_DISPLAY").is_some();
		let window = has_display
			.then(|| {
				Command::new("zenity")
					.args(["--progress", "--no-cancel", "--title", "Starting", "--text", text])
					.stdin(Stdio::piped())
					.spawn()
					.ok()
			})
			.flatten()
			.and_then(|mut child| child.stdin.take().map(|stdin| (child, stdin)));
		Progress { window, value: 2.0 }
	}

	/// Moves the progress forward, staying below 100% until the program exits.
	fn advance(&mut self, by: f64) {
		self.value = (self.value + by).min(99.9);
		if let Some((_, stdin)) = &mut self.window {
			let _ = writeln!(stdin, "{}", self.value);
		}
	}

	/// Closes the progress window.
	fn close(&mut self) {
		if let Some((mut child, _)) = self.window.take() {
			let _ = child.kill();
			let _ = child.wait();
		}
	}
}

// ###############################################################

/// Run the command while a progress window ("Starting: <name>...") advances with every line it
/// writes to stderr (passed through) and over time. Closes the window when it exits.
pub fn run_with_progress(command: &mut Command, name: &str) -> Result<ExitStatus> {
	let progress = Arc::new(Mutex::new(Progress::open(&format!("Starting: {name}..."))));
	let mut child = command.stderr(Stdio::piped()).spawn()?;
	let stderr = child.stderr.take().expect("piped stderr");

	let ticker = {
		let progress = progress.clone();
		thread::spawn(move || {
			loop {
				thread::sleep(Duration::from_millis(500));
				let mut progress = progress.lock().unwrap();
				if progress.window.is_none() {
					break;
				}
				progress.advance(0.25);
			}
		})
	};

	let mut out = std::io::stderr();
	for line in BufReader::new(stderr).split(b'\n').map_while(Result::ok) {
		let _ = out.write_all(&line);
		let _ = out.write_all(b"\n");
		progress.lock().unwrap().advance(3.0);
	}
	let status = child.wait()?;
	progress.lock().unwrap().close();
	let _ = ticker.join();
	Ok(status)
}

/// Quotes an argument for the Exec line of a .desktop file.
fn desktop_quote(arg: &str) -> String {
	if arg.chars().all(|c| c.is_ascii_alphanumeric() || "_-./".contains(c)) {
		arg.to_string()
	} else {
		let escaped: String = arg
			.chars()
			.flat_map(|c| match c {
				'"' | '`' | '$' | '\\' => vec!['\\', c],
				c => vec![c],
			})
			.collect();
		format!("\"{}\"", escaped.replace('%', "%%"))
	}
}

/// Replace all umu_*.desktop launchers of the user with one per visible shortcut.
pub fn update_desktop_files(repo: &Repo) -> Result<()> {
	println!("Updating Desktop Launchers...");
	let home = env::var_os("HOME").unwrap_or_default();
	let launcher_dir = Path::new(&home).join(".local/share/applications");
	fs::create_dir_all(&launcher_dir)?;
	for entry in fs::read_dir(&launcher_dir)?.filter_map(|entry| entry.ok()) {
		let name = entry.file_name().to_string_lossy().into_owned();
		if name.starts_with("umu_") && name.ends_with(".desktop") {
			fs::remove_file(entry.path())?;
		}
	}

	for bottle in repo.bottles()? {
		println!("  - Bottle: \x1b[1;97m{}\x1b[0m", bottle.name);
		for shortcut in bottle.shortcuts()? {
			let settings = &shortcut.settings;
			println!(
				"      - \x1b[1;97m{}\x1b[0m{}",
				shortcut.name,
				if settings.visible { "" } else { " [hidden]" }
			);
			if !settings.visible {
				continue;
			}
			let icon = shortcut.icon().unwrap_or_else(|| bottle.path.clone());
			let exec = [LAUNCHER_COMMAND, "start", &bottle.name, &shortcut.name]
				.map(desktop_quote)
				.join(" ");
			let mut keywords = settings.keywords.clone();
			keywords.sort();
			keywords.dedup();
			let content = format!(
				"[Desktop Entry]\nType=Application\nName={}\nComment={}\nKeywords={}\nIcon={}\n\
                 Exec={exec}\nTerminal=false\nNoDisplay=false\nCategories=Game\n\
                 StartupNotify=true\nPrefersNonDefaultGPU=true\n",
				settings.name,
				settings.comment,
				keywords.join(";"),
				icon.display(),
			);
			let path = launcher_dir.join(format!("umu_{}_{}.desktop", bottle.name, shortcut.name));
			fs::write(path, content)?;
		}
	}
	Ok(())
}

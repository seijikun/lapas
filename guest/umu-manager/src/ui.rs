//! Progress window while something starts, and the desktop launchers.

use std::{
	env, fs,
	io::{self, Read, Write},
	path::Path,
	process::{Child, ChildStdin, Command, ExitStatus, Stdio},
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
};

use anyhow::{Context, Result};
use rustix::{
	event::{PollFd, PollFlags, Timespec, poll},
	io::Errno,
	process::{Pid, Signal, kill_process},
};
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};

use crate::repo::Repo;

// ###############################################################
// # CONSTANTS

/// The signals that stop a running program or session.
pub const STOP_SIGNALS: [i32; 3] = [SIGINT, SIGTERM, SIGHUP];

/// The command the desktop launchers run, found through PATH.
const LAUNCHER_COMMAND: &str = "lapasUmuManager";

// ###############################################################

/// A zenity progress window (if a display is available) and its current value.
pub struct Progress {
	window: Option<(Child, ChildStdin)>,
	value: f64,
}

impl Progress {
	/// Opens the progress window "Starting: <name>...", or none without a display or zenity.
	pub fn spawn(name: &str) -> Progress {
		let text = format!("Starting: {name}...");
		let has_display = env::var_os("DISPLAY").is_some() || env::var_os("WAYLAND_DISPLAY").is_some();
		let window = has_display
			.then(|| {
				Command::new("zenity")
					.args(["--progress", "--no-cancel", "--title", "Starting", "--text", &text])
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

	/// Runs the command while the window advances with every line it writes to stderr (passed
	/// through) and over time, and closes the window when it exits. Ctrl+C, SIGTERM and SIGHUP are
	/// passed on to it as SIGTERM instead of ending this process. Single-threaded: start calls it in
	/// a process that may not create threads (see the namespace module).
	pub fn run(mut self, command: &mut Command) -> Result<ExitStatus> {
		let stop = Arc::new(AtomicBool::new(false));
		for signal in STOP_SIGNALS {
			signal_hook::flag::register(signal, stop.clone())?;
		}
		let mut child = command.stderr(Stdio::piped()).spawn()?;
		let pid = Pid::from_raw(child.id() as i32).context("Invalid pid")?;
		let mut stderr = child.stderr.take().expect("piped stderr");
		let tick = Timespec {
			tv_sec: 0,
			tv_nsec: 500_000_000,
		};
		let mut buffer = [0; 4096];
		loop {
			if stop.swap(false, Ordering::SeqCst) {
				let _ = kill_process(pid, Signal::TERM);
			}
			match poll(&mut [PollFd::new(&stderr, PollFlags::IN)], Some(&tick)) {
				Ok(0) => self.advance(0.25),
				Ok(_) => match stderr.read(&mut buffer) {
					Ok(0) => break,
					Ok(read) => {
						let _ = io::stderr().write_all(&buffer[..read]);
						self.advance(3.0 * buffer[..read].iter().filter(|byte| **byte == b'\n').count() as f64);
					},
					Err(err) if err.kind() == io::ErrorKind::Interrupted => {},
					Err(err) => return Err(err.into()),
				},
				Err(Errno::INTR) => {},
				Err(err) => return Err(err.into()),
			}
		}
		Ok(child.wait()?)
	}
}

impl Drop for Progress {
	/// Closes the progress window.
	fn drop(&mut self) {
		if let Some((mut child, _)) = self.window.take() {
			let _ = child.kill();
			let _ = child.wait();
		}
	}
}

// ###############################################################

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

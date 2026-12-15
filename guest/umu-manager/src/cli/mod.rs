//! The command line: the top-level commands, which use a bottle, and the nested groups
//! `bottles` (bottles.rs) and `system` (system.rs).

mod bottles;
mod protons;
mod system;

// ###############################################################

use std::{
	path::PathBuf,
	process::{ExitCode, ExitStatus},
};

use anyhow::Result;
use clap::{Parser, Subcommand};

use crate::{
	repo::{Bottle, Repo},
	session::Session,
	ui, umu,
};

// ###############################################################

/// The parsed command line of lapasUmuManager.
#[derive(Parser)]
#[command(name = "lapasUmuManager", about = "UMU Manager", arg_required_else_help = true)]
pub struct Cli {
	#[command(subcommand)]
	command: Cmd,
}

impl Cli {
	/// Runs the parsed command and returns its exit code.
	pub fn run(self) -> Result<ExitCode> {
		crate::env::check_tools()?;
		let repo = Repo::open()?;
		match self.command {
			Cmd::Bottles(command) => command.run(&repo),
			Cmd::Protons(command) => command.run(&repo),
			Cmd::System(command) => command.run(&repo),
			Cmd::Start { bottle, shortcut, persist } => Ok(exit_code(Session::setup(&repo, &bottle, &shortcut, persist)?.start()?)),
			Cmd::Winecfg { bottle } => run_in_bottle(&repo, &repo.bottle(&bottle)?, "winecfg", &[]),
			Cmd::Winetricks { bottle, verbs } => run_in_bottle(&repo, &repo.bottle(&bottle)?, "winetricks", &verbs),
			Cmd::Exec { bottle, binary, args } => {
				let binary = std::path::absolute(binary)?;
				run_in_bottle(&repo, &repo.bottle(&bottle)?, &binary.to_string_lossy(), &args)
			},
			Cmd::Session { bottle, shortcut, persist } => Ok(exit_code(Session::setup(&repo, &bottle, &shortcut, persist)?.run()?)),
		}
	}
}

/// Maintenance: a program run by the base user directly in the bottle's prefix.
fn run_in_bottle(repo: &Repo, bottle: &Bottle, program: &str, args: &[String]) -> Result<ExitCode> {
	repo.require_base_user()?;
	umu::ensure()?;
	let mut command = umu::command(repo, bottle, &bottle.prefix_path(), program, args)?;
	Ok(exit_code(ui::run_with_progress(&mut command, program)?))
}

/// The exit code of a program's exit status (1 when killed by a signal).
fn exit_code(status: ExitStatus) -> ExitCode {
	ExitCode::from(status.code().unwrap_or(1) as u8)
}

// ###############################################################

/// The top-level commands: the bottles and system groups, and the commands that use a bottle.
#[derive(Subcommand)]
#[command(rename_all = "camelCase")]
enum Cmd {
	/// Manage bottles
	#[command(subcommand)]
	Bottles(bottles::BottlesCmd),
	/// List and add GE-Proton versions
	#[command(subcommand)]
	Protons(protons::ProtonsCmd),
	/// Manage umu-launcher, prefixes and desktop launchers
	#[command(subcommand)]
	System(system::SystemCmd),
	/// Start the shortcut with the given name (as defined in the bottle root folder)
	Start {
		/// Bottle to use
		bottle: String,
		/// Shortcut to start
		shortcut: String,
		/// (base user only) Run in the bottle's prefix itself, keeping every change: no overlay,
		/// no hooks, no persisted files or registry keys
		#[arg(long)]
		persist: bool,
	},
	/// Start the winecfg tool in the selected bottle
	Winecfg {
		/// Bottle to run winecfg in
		bottle: String,
	},
	/// Start the winetricks tool in the selected bottle (without verbs: its window)
	Winetricks {
		/// Bottle to run winetricks in
		bottle: String,
		/// winetricks verbs to apply
		verbs: Vec<String>,
	},
	/// Start the given executable in the prefix of the selected bottle
	Exec {
		/// Bottle to use
		bottle: String,
		/// Binary to execute
		binary: PathBuf,
		/// Arguments passed to the binary
		#[arg(trailing_var_arg = true, allow_hyphen_values = true)]
		args: Vec<String>,
	},
	/// (internal, in the application's systemd unit) Mount the prefix and run the application
	#[command(hide = true)]
	Session {
		bottle: String,
		shortcut: String,
		#[arg(long)]
		persist: bool,
	},
}

//! `lapasUmuManager bottles …`: listing, creating and deleting bottles.

use std::process::ExitCode;

use anyhow::{Result, bail};
use clap::Subcommand;

use crate::{repo::Repo, umu};

// ###############################################################

/// The commands of the bottles group: listing, creating and deleting bottles.
#[derive(Subcommand)]
#[command(rename_all = "camelCase")]
pub enum BottlesCmd {
	/// Show list of bottles and their respective shortcuts
	#[command(alias = "ls")]
	List,
	/// Create basic folder structure for bottle
	Create {
		/// Bottle to create
		bottle: String,
	},
	/// Delete a bottle (not while it is running)
	Delete {
		/// Bottle to delete
		bottle: String,
	},
}

impl BottlesCmd {
	/// Runs the bottles command and returns its exit code.
	pub fn run(self, repo: &Repo) -> Result<ExitCode> {
		match self {
			BottlesCmd::List => print_list(repo)?,
			BottlesCmd::Create { bottle } => {
				repo.require_base_user()?;
				let bottle = repo.create_bottle(&bottle)?;
				// silent: no window, umu's and Proton's output only on failure
				if !umu::update_prefix(repo, &bottle)? {
					bail!("Initializing the prefix of {} failed", bottle.name);
				}
				println!("New bottle created: {}", bottle.name);
			},
			BottlesCmd::Delete { bottle } => {
				repo.require_base_user()?;
				repo.delete_bottle(&bottle)?;
			},
		}
		Ok(ExitCode::SUCCESS)
	}
}

/// Prints the bottles with their shortcuts, the Protons and the umu-launcher state.
fn print_list(repo: &Repo) -> Result<()> {
	println!("### BOTTLES");
	for bottle in repo.bottles()? {
		println!("  - Bottle: {}", bottle.name);
		for shortcut in bottle.shortcuts()? {
			println!("      - {}", shortcut.name);
		}
	}
	println!("### PROTON RUNTIMES");
	for proton in repo.protons()? {
		println!("  - {proton}");
	}
	println!("### UMU LAUNCHER");
	match umu::is_installed(repo) {
		true => println!("  - {}", repo.umu_run_path().display()),
		false => println!("  - not installed (the base user runs: lapasUmuManager system updateUmu)"),
	}
	Ok(())
}

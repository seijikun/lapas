//! `lapasUmuManager protons …`: the GE-Proton versions available on GitHub, and adding one.

use std::process::ExitCode;

use anyhow::Result;
use clap::Subcommand;

use crate::{repo::Repo, umu};

// ###############################################################

/// The commands of the protons group: listing the available GE-Proton versions and adding one.
#[derive(Subcommand)]
#[command(rename_all = "camelCase")]
pub enum ProtonsCmd {
	/// List all GE-Proton versions available for this machine (see: https://github.com/GloriousEggroll/proton-ge-custom/releases)
	List,
	/// Download a GE-Proton version into the repository
	Add {
		/// Version (release tag) from `protons list`, e.g. GE-Proton11-17, or "latest"
		version: String,
	},
}

impl ProtonsCmd {
	/// Runs the protons command and returns its exit code.
	pub fn run(self, repo: &Repo) -> Result<ExitCode> {
		match self {
			ProtonsCmd::List => print_list(repo)?,
			ProtonsCmd::Add { version } => {
				repo.require_base_user()?;
				umu::add_proton(repo, &version)?;
			},
		}
		Ok(ExitCode::SUCCESS)
	}
}

/// Prints the available GE-Proton versions, newest first, marking the installed ones.
fn print_list(repo: &Repo) -> Result<()> {
	let installed = repo.protons()?;
	for version in umu::available_protons()? {
		println!("{version}{}", if installed.contains(&version) { "  [installed]" } else { "" });
	}
	Ok(())
}

//! `lapasUmuManager system …`: umu-launcher, prefixes and desktop launchers.

use std::process::ExitCode;

use anyhow::Result;
use clap::Subcommand;

use crate::{repo::Repo, ui, umu};

// ###############################################################

/// The commands of the system group: umu-launcher, prefixes and desktop launchers.
#[derive(Subcommand)]
#[command(rename_all = "camelCase")]
#[allow(clippy::enum_variant_names, reason = "the command names: system updateUmu, updatePrefixes, ...")]
pub enum SystemCmd {
	/// Download the newest umu-launcher (zipapp release) into the shared runtime folder. Done automatically on the base user's first start
	UpdateUmu,
	/// Update the prefixes of all bottles to their configured Proton
	UpdatePrefixes,
	/// Create .desktop starter files for all bottle shortcuts
	UpdateDesktopFiles,
}

impl SystemCmd {
	/// Runs the system command and returns its exit code.
	pub fn run(self, repo: &Repo) -> Result<ExitCode> {
		match self {
			SystemCmd::UpdateUmu => umu::install(repo)?,
			SystemCmd::UpdatePrefixes => return update_prefixes(repo),
			SystemCmd::UpdateDesktopFiles => ui::update_desktop_files(repo)?,
		}
		Ok(ExitCode::SUCCESS)
	}
}

/// Updates every bottle's prefix to its configured Proton, reporting the ones that failed.
fn update_prefixes(repo: &Repo) -> Result<ExitCode> {
	repo.require_base_user()?;
	let mut failed = Vec::new();
	for bottle in repo.bottles()? {
		let proton = bottle.settings()?.proton;
		println!("Updating prefix: \x1b[1;97m{}\x1b[0m (Proton: {proton})", bottle.name);
		if !umu::update_prefix(repo, &bottle)? {
			failed.push(bottle.name);
		}
	}
	if failed.is_empty() {
		return Ok(ExitCode::SUCCESS);
	}
	eprintln!("Failed to update: {}", failed.join(", "));
	Ok(ExitCode::FAILURE)
}

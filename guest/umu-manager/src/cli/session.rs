//! `lapasUmuManager session …` (hidden): the commands that only work inside a running session,
//! never typed by hand.

use std::process::ExitCode;

use anyhow::Result;
use clap::Subcommand;

use super::exit_code;
use crate::{repo::Repo, session::Session};

// ###############################################################

/// The commands of the session group, run by lapasUmuManager itself.
#[derive(Subcommand)]
#[command(rename_all = "camelCase")]
pub enum SessionCmd {
	/// (in the application's systemd unit) Mount the prefix and run the application
	Run {
		bottle: String,
		shortcut: String,
		#[arg(long)]
		persist: bool,
	},
}

impl SessionCmd {
	/// Runs the session command and returns its exit code.
	pub fn run(self, repo: &Repo) -> Result<ExitCode> {
		match self {
			SessionCmd::Run { bottle, shortcut, persist } => Ok(exit_code(Session::setup(repo, &bottle, &shortcut, persist)?.run()?)),
		}
	}
}

//! `lapas-guest-agent`: the LAPAS side of the guest OS.

mod api;
mod boot;
mod daemon;
mod home;

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use keeprules::{FileAction, Layer, Rules};

// ###############################################################

#[derive(Debug, Parser)]
#[command(version, about = "LAPAS guest agent")]
struct Cli {
	#[command(subcommand)]
	command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
	/// Serve the players as userdb records and manage their homes (systemd service)
	Daemon,
	/// Apply .keep rules to a home layer
	Keep {
		layer: KeepLayer,
		keep_file: PathBuf,
		folder: PathBuf,
	},
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum KeepLayer {
	Base,
	User,
}

#[tokio::main]
async fn main() -> Result<()> {
	tracing_subscriber::fmt()
		.with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
		.with_writer(std::io::stderr)
		.with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
		.init();
	match Cli::parse().command {
		Command::Daemon => daemon::run(boot::Boot::read()?).await,
		Command::Keep { layer, keep_file, folder } => {
			let layer = match layer {
				KeepLayer::Base => Layer::Base,
				KeepLayer::User => Layer::User,
			};
			keep(&keep_file, &folder, layer)
		},
	}
}

/// Apply the rules of `keep_file` (a `.keep` file) and of the files it includes to the
/// home layer `folder`. Without `keep_file`, nothing is deleted.
pub fn keep(keep_file: &Path, folder: &Path, layer: Layer) -> Result<()> {
	// unmatched files: base layer delete, user layer keep (like the old keepEngine)
	let Some(rules) = Rules::load(keep_file, FileAction::Delete, FileAction::Keep)? else {
		return Ok(());
	};
	rules
		.apply(folder, layer)
		.with_context(|| format!("applying .keep rules to {}", folder.display()))
}

//! `lapas-guest-agent`: the LAPAS side of the guest OS.

mod api;
mod boot;
mod daemon;
mod home;

use std::path::PathBuf;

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
	Keep { layer: KeepLayer, rules: PathBuf, folder: PathBuf },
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
		Command::Keep { layer, rules, folder } => {
			let layer = match layer {
				KeepLayer::Base => Layer::Base,
				KeepLayer::User => Layer::User,
			};
			keep(&rules, &folder, layer)
		},
	}
}

/// Apply the rules file `rules` to `folder`; a missing rules file keeps everything.
pub fn keep(rules: &std::path::Path, folder: &std::path::Path, layer: Layer) -> Result<()> {
	let rules: Rules = match std::fs::read_to_string(rules) {
		// unmatched files: base layer delete, user layer keep (like the old keepEngine)
		Ok(content) => {
			Rules::parse(&content, FileAction::Delete, FileAction::Keep).with_context(|| format!("parsing {}", rules.display()))?
		},
		Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
		Err(e) => return Err(e).context(format!("reading {}", rules.display())),
	};
	rules
		.apply(folder, layer)
		.with_context(|| format!("applying .keep rules to {}", folder.display()))
}

mod api;
mod cli;
mod config;
mod datadir;
mod env;
mod image;
mod services;
mod users;

use clap::Parser;
use tracing_subscriber::EnvFilter;

// ###############################################################

/// Set up logging, parse the command line and run the subcommand.
fn main() -> anyhow::Result<()> {
	tracing_subscriber::fmt()
		.with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
		.with_writer(std::io::stderr)
		.with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
		.init();
	let cli = cli::Cli::parse();
	if let cli::Command::Chrootd { image } = &cli.command {
		chrootd::child_main(image);
	}
	// The runtime is built only after argument parsing: hidden sandbox subcommands (chrootd) have to
	// unshare their mount namespace before any additional threads exist.
	tokio::runtime::Runtime::new()?.block_on(cli.run())
}

mod cli;
mod env;
mod hooks;
mod io;
mod namespace;
mod persist;
mod repo;
mod session;
mod ui;
mod umu;

// ###############################################################

use std::process::ExitCode;

use clap::Parser;

// ###############################################################

/// Entry point: parses the command line, runs it, and turns errors into a failure exit code.
fn main() -> ExitCode {
	match cli::Cli::parse().run() {
		Ok(code) => code,
		Err(err) => {
			eprintln!("Error: {err:#}");
			ExitCode::FAILURE
		},
	}
}

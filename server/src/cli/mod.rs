//! Command line interface of the `lapas` binary.

mod forwarding;
mod image;
mod serve;
mod setup;
mod shell;
mod user;

use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand};

// ###############################################################

#[derive(Debug, Parser)]
#[command(version, about = "LAnPArtyServer - network boot server for LAN parties")]
pub struct Cli {
	#[command(subcommand)]
	pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
	/// Run all lapas services. The working directory must be the data folder.
	Serve,
	/// Interactively create a new data folder including the initial guestdisk
	Setup { folder: PathBuf },
	/// Manage player accounts
	#[command(subcommand)]
	User(UserCommand),
	/// Manage guestdisk revisions
	#[command(subcommand)]
	Image(ImageCommand),
	/// Show or switch internet access for the internal network
	Forwarding { state: Option<OnOff> },
	/// Internal: mount the image and serve the chroot daemon on stdin/stdout
	#[command(hide = true)]
	Chrootd { image: PathBuf },
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum OnOff {
	On,
	Off,
}

#[derive(Debug, Subcommand)]
pub enum UserCommand {
	/// Add a new player
	Add {
		name: String,
		#[arg(long)]
		display_name: Option<String>,
	},
	/// Delete a player including their home disk
	Delete { name: String },
	/// Change a player's password
	Passwd { name: String },
	/// Replace a player's home disk with a fresh, empty one (refused while they are logged in)
	ResetHome { name: String },
	/// List all players
	List,
}

#[derive(Debug, Subcommand)]
pub enum ImageCommand {
	/// List published revisions and the pending image
	List,
	/// Finalize and publish a pending image left behind by a dropped admin session
	Commit,
	/// Delete a published revision (refused while it is in use, and for the latest one while a pending
	/// image exists)
	Delete { revision: u64 },
	/// Discard the pending image with all its unpublished changes (shut a still running admin guest down
	/// first: it would continue on a fresh copy of the latest revision)
	Discard,
	/// Open a shell inside the pending image, then finalize and publish it on exit
	Shell {
		/// Keep the image pending instead of publishing it on exit
		#[arg(long)]
		no_commit: bool,
	},
}

impl Cli {
	/// Execute the parsed subcommand.
	pub async fn run(self) -> Result<()> {
		match self.command {
			Command::Serve => serve::run().await,
			Command::Setup { folder } => setup::run(folder).await,
			Command::User(cmd) => user::run(cmd).await,
			Command::Image(ImageCommand::Shell { no_commit }) => shell::run(no_commit).await,
			Command::Image(cmd) => image::run(cmd).await,
			Command::Forwarding { state } => forwarding::run(state).await,
			Command::Chrootd { .. } => unreachable!("handled before the runtime starts"),
		}
	}
}

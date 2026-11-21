//! Isolated modification of ext4 filesystem images.
//!
//! The parent ([`Chroot`]) spawns a child process (usually a hidden subcommand of the same binary),
//! which calls [`child_main`]: it mounts the image via a loop device in a private mount namespace,
//! chroots into it and serves a gRPC service on its stdin/stdout. When the child exits, the kernel
//! tears down the namespace, the mount and the loop device - even if it crashes.

mod client;
mod sandbox;
mod server;

use std::path::Path;

pub use client::{Chroot, Exec, ExecSpec};
pub use proto::{ExitStatus, FileStat, FileType, exec_event::Event, exit_status};

// ###############################################################
// # CONSTANTS

/// Byte the child writes to stdout once the sandbox is set up.
const READY: u8 = b'R';

// ###############################################################

pub mod proto {
	tonic::include_proto!("chrootd");
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
	#[error("sandbox setup failed: {0}")]
	Sandbox(String),
	#[error("serving failed: {0}")]
	Serve(String),
	#[error(transparent)]
	Io(#[from] std::io::Error),
	/// A filesystem operation inside the chroot failed; `source` carries its errno if it had one.
	#[error("{message}")]
	Remote {
		message: String,
		#[source]
		source: std::io::Error,
	},
	#[error("chroot daemon failed to start; it exited with {0}")]
	Startup(std::process::ExitStatus),
	#[error("connecting to chroot daemon failed: {0}")]
	Connect(#[from] tonic::transport::Error),
	#[error("{}: {}", .0.code(), .0.message())]
	Status(#[from] tonic::Status),
	#[error("chroot daemon exited with {0}")]
	ChildFailed(std::process::ExitStatus),
	#[error("{program} failed: {status}")]
	ExecFailed { program: String, status: String },
}

/// Entry point of the child process. Must be called before any other threads were started.
/// Never returns: the process exits when the parent hangs up.
pub fn child_main(image: &Path) -> ! {
	// A panic must take the whole process down, which also releases the mount and the loop device.
	let default_hook = std::panic::take_hook();
	std::panic::set_hook(Box::new(move |info| {
		default_hook(info);
		std::process::abort();
	}));
	let result = sandbox::enter(image).and_then(|()| {
		// tell the parent that the sandbox is up before the gRPC stream starts
		std::io::Write::write_all(&mut std::io::stdout(), &[READY]).and_then(|()| std::io::Write::flush(&mut std::io::stdout()))?;
		tokio::runtime::Builder::new_current_thread()
			.enable_all()
			.build()?
			.block_on(server::serve_stdio())
	});
	if let Err(e) = result {
		eprintln!("chrootd: {e}");
		std::process::exit(1);
	}
	std::process::exit(0)
}

//! What the server put on the kernel command line (see the server's tftp.rs).

use std::net::SocketAddr;

use anyhow::{Context, Result};

// ###############################################################

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
	User,
	Admin,
}

#[derive(Debug, Clone, Copy)]
pub struct Boot {
	pub mode: Mode,
	/// HTTP API of the server (`lapas.api=<ip>:<port>`); its NBD server listens on the same address.
	pub api: SocketAddr,
}

impl Boot {
	pub fn read() -> Result<Self> {
		Self::parse(&std::fs::read_to_string("/proc/cmdline")?)
	}

	fn parse(cmdline: &str) -> Result<Self> {
		let arg = |key: &str| cmdline.split_whitespace().find_map(|a| a.strip_prefix(key)?.strip_prefix('='));
		let mode = match arg("lapas.mode") {
			Some("admin") => Mode::Admin,
			Some("user") => Mode::User,
			_ => anyhow::bail!("not booted by lapas (no lapas.mode on the kernel command line)"),
		};
		let api = arg("lapas.api").context("lapas.api missing on the kernel command line")?;
		Ok(Self {
			mode,
			api: api.parse().with_context(|| format!("invalid lapas.api={api}"))?,
		})
	}
}

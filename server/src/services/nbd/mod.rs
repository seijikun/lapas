//! NBD exports:
//! - `user/<revision>/guestdisk.img`: read-only revision with a write overlay per client (by MAC).
//! - `admin/guestdisk.img`: the writable pending image (`pending/source.img`; the name is part of
//!   the guest's boot command line); one admin client at a time. A clean disconnect finalizes and
//!   publishes it.
//! - `home/<user>.img`: a player's home disk; one client at a time.
//!
//! All connections of one client to the same export share a session (the NBD server opens the
//! export once and shares the device). When the last one closes and all of them closed cleanly,
//! the session is torn down (overlay deleted / pending image committed).

mod export;
mod session;
mod sessions;

use std::{net::SocketAddr, sync::Arc, time::Duration};

use anyhow::Result;
use nbdserver::{LookupError, serve};

pub use self::sessions::NbdSessions;
use super::net;
use crate::config::Config;

// ###############################################################
// # CONSTANTS

/// How often orphaned overlays are looked for.
const GC_INTERVAL: Duration = Duration::from_secs(600);

/// The default NBD port, the only one usable: dracut's nbd module can only pass an export name
/// together with the default port.
const PORT: u16 = 10809;

// ###############################################################

/// Serve the guest disks via NBD and periodically garbage-collect orphaned overlays.
pub async fn run(config: &Config, sessions: NbdSessions) -> Result<()> {
	let addr = SocketAddr::from(([0, 0, 0, 0], PORT));
	let listener = net::tcp_listener(addr, &config.network.internal.nic)?;
	tracing::info!(%addr, nic = %config.network.internal.nic, "nbd server listening");
	let gc = sessions.0.clone();
	let ttl = config.nbd.overlay_ttl;
	tokio::spawn(async move {
		loop {
			if let Err(e) = gc.collect_overlays(ttl) {
				tracing::warn!(error = %e, "overlay cleanup failed");
			}
			tokio::time::sleep(GC_INTERVAL).await;
		}
	});
	Ok(serve(listener, Arc::new(sessions)).await?)
}

/// Wrap an error for NBD clients.
fn platform(e: impl std::fmt::Display) -> LookupError {
	LookupError::Platform(format!("{e:#}"))
}

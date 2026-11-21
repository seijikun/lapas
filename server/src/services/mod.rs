//! The network services run by `lapas serve`.

mod api;
mod dhcp;
mod dns;
mod hostnet;
mod nbd;
mod net;
mod tftp;

use std::sync::{Arc, atomic::AtomicBool};

use anyhow::{Context, Result};
pub use nbd::NbdSessions;
use tokio::signal::unix::{SignalKind, signal};

use crate::{config::Config, datadir::DataDir, image::ImageStore};

// ###############################################################

/// Run all services until one fails or the server is asked to stop.
pub async fn run(dir: DataDir, config: Config) -> Result<()> {
	hostnet::check_internal_nic(&config).await?;
	if config.network.upstream.is_none() {
		tracing::warn!("network.upstream.nic is not configured: internet forwarding is unavailable");
	}
	let store = ImageStore::new(dir.clone());
	let sessions = NbdSessions::new(dir.clone(), store.clone());
	// whether internet forwarding is on; the DNS server only resolves upstream while it is
	let forwarding_enabled = Arc::new(AtomicBool::new(false));
	let forwarding = Arc::new(hostnet::Forwarding::new(&dir, &config, forwarding_enabled.clone()).await?);
	let (mut terminate, mut interrupt) = (signal(SignalKind::terminate())?, signal(SignalKind::interrupt())?);
	let result = tokio::select! {
		result = dhcp::run(&config, &dir) => result.context("dhcp server"),
		result = tftp::run(&config, store.clone()) => result.context("tftp server"),
		result = dns::run(&config, forwarding_enabled) => result.context("dns server"),
		result = nbd::run(&config, sessions.clone()) => result.context("nbd server"),
		result = api::run(&config, store, sessions, forwarding.clone()) => result.context("api"),
		_ = terminate.recv() => Ok(()),
		_ = interrupt.recv() => Ok(()),
	};
	// the host's network goes back to how it was; the requested state is restored on the next start
	if let Err(e) = forwarding.shutdown().await {
		tracing::error!(error = format!("{e:#}"), "disabling internet forwarding failed");
	}
	result
}

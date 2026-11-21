//! Host networking: the internal NIC's state and address check and the internet forwarding switch,
//! which turns the `net.ipv4.ip_forward` sysctl, a masquerade rule on the upstream NIC (nftables table
//! `ip lapas`, managed with `nft`) and the DNS server's upstream forwarding on and off together. The
//! requested state is persisted and restored on startup.

use std::{
	path::PathBuf,
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
};

use anyhow::{Context, Result, bail, ensure};
use ipnet::Ipv4Net;
use serde::{Deserialize, Serialize};
use tokio::{io::AsyncWriteExt, sync::Mutex};

use crate::{config::Config, datadir::DataDir, env};

// ###############################################################
// # CONSTANTS

const IP_FORWARD: &str = "/proc/sys/net/ipv4/ip_forward";
const TABLE: &str = "ip lapas";

// ###############################################################

/// Warn if the internal NIC is down or lacks the configured address (assigning it is the admin's job).
pub async fn check_internal_nic(config: &Config) -> Result<()> {
	/// A link in the JSON output of `ip -j addr`.
	#[derive(Deserialize)]
	struct Link {
		flags: Vec<String>,
		addr_info: Vec<Addr>,
	}
	/// An address of a [`Link`].
	#[derive(Deserialize)]
	struct Addr {
		local: std::net::IpAddr,
		prefixlen: u8,
	}
	let net = &config.network.internal;
	let output = env::command("ip")?
		.args(["-j", "addr", "show", "dev", &net.nic])
		.output()
		.await
		.context("running ip")?;
	ensure!(output.status.success(), "network interface {} not found", net.nic);
	let links: Vec<Link> = serde_json::from_slice(&output.stdout).context("parsing the output of ip")?;
	let up = links
		.iter()
		.any(|l| l.flags.iter().any(|f| f == "UP") && l.flags.iter().any(|f| f == "LOWER_UP"));
	if !up {
		tracing::warn!(nic = %net.nic, "the internal network interface is down");
	} else {
		let found = links
			.iter()
			.flat_map(|l| &l.addr_info)
			.any(|a| a.local == net.ipv4.addr() && a.prefixlen == net.ipv4.prefix_len());
		if !found {
			tracing::warn!(
				nic = %net.nic,
				addr = %net.ipv4,
				"the internal network interface doesn't have the address network.internal.ipv4; assign it"
			);
		}
	}
	Ok(())
}

/// Content of the persisted forwarding state file.
#[derive(Serialize, Deserialize)]
struct Requested {
	enabled: bool,
}

// ###############################################################

/// Internet forwarding for the guests: IP forwarding, NAT via nftables and DNS forwarding.
pub struct Forwarding {
	/// Where the requested state is persisted.
	state_file: PathBuf,
	upstream: Option<String>,
	internal: Ipv4Net,
	/// Whether internet forwarding is on.
	enabled: Arc<AtomicBool>,
	/// While forwarding is on: the `net.ipv4.ip_forward` value from before, restored when switching off.
	/// Its lock also serializes switching.
	saved_ip_forward: Mutex<Option<String>>,
}

impl Forwarding {
	/// Removes a masquerade table left behind by a crashed server, then restores the persisted state.
	/// If that fails, forwarding stays off, but the request is kept for the next start.
	pub async fn new(dir: &DataDir, config: &Config, enabled: Arc<AtomicBool>) -> Result<Self> {
		let this = Self {
			state_file: dir.forwarding(),
			upstream: config.network.upstream.as_ref().map(|u| u.nic.clone()),
			internal: config.network.internal.ipv4.trunc(),
			enabled,
			saved_ip_forward: Mutex::new(None),
		};
		if this.upstream.is_some() {
			nft(&format!("destroy table {TABLE}\n")).await?;
		}
		if this.requested()? {
			tracing::info!("restoring internet forwarding");
			if let Err(e) = this.switch(true).await {
				tracing::error!(error = format!("{e:#}"), "restoring internet forwarding failed, it stays off");
			}
		}
		Ok(this)
	}

	/// The persisted state; off if there is none.
	fn requested(&self) -> Result<bool> {
		let path = &self.state_file;
		match std::fs::read(path) {
			Ok(data) => {
				let requested: Requested = serde_json::from_slice(&data).with_context(|| format!("parsing {}", path.display()))?;
				Ok(requested.enabled)
			},
			Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
			Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
		}
	}

	/// Whether internet forwarding is on.
	pub fn enabled(&self) -> bool {
		self.enabled.load(Ordering::SeqCst)
	}

	/// Switch internet forwarding (NAT and DNS forwarding) on or off, and persist that as the state
	/// to restore on startup.
	pub async fn set(&self, enable: bool) -> Result<()> {
		self.switch(enable).await?;
		let tmp = self.state_file.with_extension("tmp");
		std::fs::write(&tmp, serde_json::to_vec_pretty(&Requested { enabled: enable })?)?;
		std::fs::rename(&tmp, &self.state_file).with_context(|| format!("writing {}", self.state_file.display()))
	}

	/// Switch the host back to how it was, keeping the persisted state (server shutdown).
	pub async fn shutdown(&self) -> Result<()> {
		self.switch(false).await
	}

	/// Switch internet forwarding on or off.
	async fn switch(&self, enable: bool) -> Result<()> {
		let mut saved_ip_forward = self.saved_ip_forward.lock().await;
		if enable == saved_ip_forward.is_some() {
			return Ok(());
		}
		if enable {
			let Some(upstream) = &self.upstream else { bail!("network.upstream.nic is not configured") };
			let previous = std::fs::read_to_string(IP_FORWARD)?.trim().to_owned();
			let ruleset = format!(
				"destroy table {TABLE}\n\
				 table {TABLE} {{\n\
				 \tchain postrouting {{\n\
				 \t\ttype nat hook postrouting priority srcnat; policy accept;\n\
				 \t\tip saddr {} oifname \"{upstream}\" masquerade\n\
				 \t}}\n\
				 }}\n",
				self.internal
			);
			nft(&ruleset).await?;
			if let Err(e) = std::fs::write(IP_FORWARD, "1") {
				let _ = nft(&format!("destroy table {TABLE}\n")).await;
				return Err(e).context("enabling net.ipv4.ip_forward");
			}
			*saved_ip_forward = Some(previous);
		} else {
			nft(&format!("destroy table {TABLE}\n")).await?;
			std::fs::write(IP_FORWARD, saved_ip_forward.as_deref().unwrap()).context("restoring net.ipv4.ip_forward")?;
			*saved_ip_forward = None;
		}
		self.enabled.store(enable, Ordering::SeqCst);
		tracing::info!(enabled = enable, "internet forwarding switched");
		Ok(())
	}
}

/// Apply an nftables script (one transaction).
async fn nft(script: &str) -> Result<()> {
	let mut child = env::command("nft")?
		.args(["-f", "-"])
		.stdin(std::process::Stdio::piped())
		.stderr(std::process::Stdio::piped())
		.spawn()
		.context("running nft")?;
	child.stdin.take().unwrap().write_all(script.as_bytes()).await?;
	let output = child.wait_with_output().await?;
	ensure!(output.status.success(), "nft failed: {}", String::from_utf8_lossy(&output.stderr).trim());
	Ok(())
}

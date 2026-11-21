//! `lapas.toml` schema.

use std::{
	net::{Ipv4Addr, SocketAddr},
	path::Path,
	time::Duration,
};

use anyhow::{Context, Result, ensure};
use ipnet::Ipv4Net;
use serde::{Deserialize, Serialize};
use smart_default::SmartDefault;

// ###############################################################
// # CONSTANTS

pub const CONFIG_FILE: &str = "lapas.toml";
/// Rough size of the installed guest including zypper caches during installation.
pub const MIN_GUEST_DISK_SIZE: u64 = 24 << 30;

// ###############################################################

/// The whole configuration file.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
	pub network: NetworkConfig,
	pub guest: GuestConfig,
	pub web: WebConfig,
	pub dhcp: DhcpConfig,
	pub tftp: TftpConfig,
	pub nbd: NbdConfig,
}

/// `[network]`: the host's network interfaces.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NetworkConfig {
	pub internal: InternalNetConfig,
	/// Without an upstream nic, IP forwarding can not be enabled.
	pub upstream: Option<UpstreamNetConfig>,
}

/// `[network.internal]`: the interface the guests are connected to.
#[derive(Debug, Clone, SmartDefault, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct InternalNetConfig {
	pub nic: String,
	#[default(Ipv4Net::new(Ipv4Addr::new(192, 168, 42, 1), 24).unwrap())]
	pub ipv4: Ipv4Net,
}

/// `[network.upstream]`: the interface internet forwarding goes out of.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpstreamNetConfig {
	pub nic: String,
}

/// `[guest]`: guest OS and disk sizes.
#[derive(Debug, Clone, SmartDefault, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GuestConfig {
	#[default("lapas".into())]
	pub root_password: String,
	#[default(1 << 40)]
	pub disk_size: u64,
	#[default(16 << 30)]
	pub home_disk_size: u64,
}

/// `[web]`: the HTTP API and web interface.
#[derive(Debug, Clone, SmartDefault, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WebConfig {
	pub password: String,
	#[default(([0, 0, 0, 0], 80).into())]
	pub listen_addr: SocketAddr,
}

/// `[dhcp]`: listen address and dynamic address range.
#[derive(Debug, Clone, SmartDefault, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DhcpConfig {
	#[default(([0, 0, 0, 0], 67).into())]
	pub listen_addr: SocketAddr,
	#[default(Ipv4Addr::new(192, 168, 42, 10))]
	pub dynamic_start: Ipv4Addr,
	#[default(Ipv4Addr::new(192, 168, 42, 240))]
	pub dynamic_end: Ipv4Addr,
}

/// `[tftp]`: listen address of the boot file server.
#[derive(Debug, Clone, SmartDefault, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TftpConfig {
	#[default(([0, 0, 0, 0], 69).into())]
	pub listen_addr: SocketAddr,
}

/// `[nbd]`: overlay cleanup. The server always listens on port 10809 of the internal nic.
#[derive(Debug, Clone, SmartDefault, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NbdConfig {
	/// Client write-overlays that were not connected for this long are garbage collected.
	#[default(Duration::from_secs(12 * 3600))]
	#[serde(with = "humantime_serde")]
	pub overlay_ttl: Duration,
}

impl Config {
	/// Read and validate the configuration at `path`.
	pub fn load(path: &Path) -> Result<Self> {
		let content = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
		let config: Self = toml::from_str(&content).with_context(|| format!("parsing {}", path.display()))?;
		config.validate()?;
		Ok(config)
	}

	/// Write the configuration to `path` as TOML.
	pub fn save(&self, path: &Path) -> Result<()> {
		std::fs::write(path, toml::to_string_pretty(self)?).with_context(|| format!("writing {}", path.display()))
	}

	/// Check the configuration for consistency (addresses, DHCP range, required fields).
	pub fn validate(&self) -> Result<()> {
		let net = &self.network.internal;
		ensure!(!net.nic.is_empty(), "network.internal.nic must be set");
		ensure!(
			net.ipv4.addr() != net.ipv4.network() && net.ipv4.addr() != net.ipv4.broadcast(),
			"network.internal.ipv4 must be a host address"
		);
		if let Some(upstream) = &self.network.upstream {
			ensure!(!upstream.nic.is_empty(), "network.upstream.nic must not be empty (remove the section instead)");
			ensure!(upstream.nic != net.nic, "upstream and internal nic must differ");
		}
		let range = (self.dhcp.dynamic_start, self.dhcp.dynamic_end);
		ensure!(range.0 <= range.1, "dhcp.dynamic_start must not be after dhcp.dynamic_end");
		ensure!(
			net.ipv4.contains(&range.0) && net.ipv4.contains(&range.1),
			"dhcp dynamic range must lie within {}",
			net.ipv4.trunc()
		);
		ensure!(
			!(range.0..=range.1).contains(&net.ipv4.addr()),
			"dhcp dynamic range must not contain the server address"
		);
		ensure!(!self.web.password.is_empty(), "web.password must be set");
		ensure!(self.guest.disk_size >= MIN_GUEST_DISK_SIZE, "guest.disk_size must be at least {} GiB", MIN_GUEST_DISK_SIZE >> 30);
		Ok(())
	}
}

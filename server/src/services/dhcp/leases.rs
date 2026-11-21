//! Persistent DHCP lease table. Leases never expire, so an address is never handed out twice.

use std::{collections::BTreeMap, net::Ipv4Addr, ops::RangeInclusive, path::PathBuf};

use anyhow::{Context, Result};

// ###############################################################

pub struct Leases {
	path: PathBuf,
	range: RangeInclusive<u32>,
	/// MAC address -> IP address
	leases: BTreeMap<String, Ipv4Addr>,
}

impl Leases {
	/// Load the lease table from `path` (empty if missing), allocating new leases from `first` to `last`.
	pub fn load(path: PathBuf, first: Ipv4Addr, last: Ipv4Addr) -> Result<Self> {
		let leases = match std::fs::read(&path) {
			Ok(data) => serde_json::from_slice(&data).with_context(|| format!("parsing {}", path.display()))?,
			Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
			Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
		};
		Ok(Self {
			path,
			range: first.into()..=last.into(),
			leases,
		})
	}

	/// The address of `mac`, allocating the first free one of the range for new clients.
	/// `None` if the range is exhausted.
	pub fn get_or_allocate(&mut self, mac: &str) -> Result<Option<Ipv4Addr>> {
		// leases outside the range (it was changed in the config) are replaced
		if let Some(ip) = self.leases.get(mac).filter(|ip| self.range.contains(&u32::from(**ip))) {
			return Ok(Some(*ip));
		}
		let used: Vec<u32> = self.leases.values().map(|ip| u32::from(*ip)).collect();
		let Some(ip) = self.range.clone().find(|ip| !used.contains(ip)).map(Ipv4Addr::from) else {
			return Ok(None);
		};
		self.leases.insert(mac.to_owned(), ip);
		let tmp = self.path.with_extension("tmp");
		std::fs::write(&tmp, serde_json::to_vec_pretty(&self.leases)?)?;
		std::fs::rename(&tmp, &self.path)?;
		tracing::info!(%mac, %ip, "new dhcp lease");
		Ok(Some(ip))
	}
}

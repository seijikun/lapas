//! Export lookup: a registry resolves names to export handles, which describe an export and open it.

use std::{net::SocketAddr, sync::Arc};

use async_trait::async_trait;

use crate::{BlockSize, DeviceFeatures, NbdBlockDevice, protocol::consts::*};

// ###############################################################

/// Connection details passed to the registry.
#[derive(Debug, Clone, Copy)]
pub struct ClientInfo {
	/// Address of the client.
	pub peer: SocketAddr,
	/// Local address the client connected to.
	pub local: SocketAddr,
}

/// What is advertised to clients about an export during negotiation, and enforced during transmission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExportInfo {
	/// Size of the export in bytes.
	pub size: u64,
	/// Capabilities of the export.
	pub features: DeviceFeatures,
	/// Block size constraints of the export.
	pub block_size: BlockSize,
}

/// Errors a lookup may fail with.
#[derive(Debug, thiserror::Error)]
pub enum LookupError {
	/// No export of that name exists.
	#[error("unknown export")]
	Unknown,
	/// The client is not allowed to use the export.
	#[error("refused by policy: {0}")]
	Policy(String),
	/// The export exists but could not be provided.
	#[error("platform error: {0}")]
	Platform(String),
	/// The server is shutting down and accepts no new sessions.
	#[error("server is shutting down")]
	Shutdown,
}

impl LookupError {
	/// Option reply type sent to the client for this error.
	pub(crate) fn reply_type(&self) -> u32 {
		match self {
			Self::Unknown => REP_ERR_UNKNOWN,
			Self::Policy(_) => REP_ERR_POLICY,
			Self::Platform(_) => REP_ERR_PLATFORM,
			Self::Shutdown => REP_ERR_SHUTDOWN,
		}
	}
}

/// An export that was found but not opened yet.
///
/// `NBD_OPT_INFO` only reads the [`info`](Self::info); `NBD_OPT_GO` reuses the handle of a directly
/// preceding `NBD_OPT_INFO` for the same name, so both report the same info, as the protocol requires.
#[async_trait]
pub trait NbdExportHandle: Send + Sync {
	/// What is advertised about the export. It is also enforced on the device [`open`](Self::open)
	/// returns: requests outside its size or not allowed by its features never reach the device.
	/// The handle may assume the info does not change between its creation and `open`.
	fn info(&self) -> ExportInfo;

	/// Open the export for use. Side effects like starting a session belong here, not into
	/// [`NbdExportRegistry::lookup`]. The handle may be old: things it found may be gone by now.
	async fn open(self: Box<Self>) -> Result<Arc<dyn NbdBlockDevice>, LookupError>;
}

/// An export whose device is open already.
pub struct OpenExport {
	/// Info of `device`.
	pub info: ExportInfo,
	/// The device.
	pub device: Arc<dyn NbdBlockDevice>,
}

#[async_trait]
impl NbdExportHandle for OpenExport {
	fn info(&self) -> ExportInfo {
		self.info
	}

	async fn open(self: Box<Self>) -> Result<Arc<dyn NbdBlockDevice>, LookupError> {
		Ok(self.device)
	}
}

/// Resolves export names to export handles, possibly creating the exports on demand.
///
/// Only asked for the first connection of a client (by IP address) to an export: further
/// connections share the device it opened until the last of them ended (multi-connection).
#[async_trait]
pub trait NbdExportRegistry: Send + Sync + 'static {
	/// Resolve the export `name` requested by `client`. Must not have side effects: the client may
	/// only inspect the export and never open it.
	async fn lookup(&self, name: &str, client: &ClientInfo) -> Result<Box<dyn NbdExportHandle>, LookupError>;
}

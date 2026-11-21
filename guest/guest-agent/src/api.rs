//! Client of the server's API (native gRPC over the HTTP port).

use std::{net::SocketAddr, time::Duration};

pub use lapas_api::{Empty, UserRecord, lapas_client::LapasClient};
use tonic::transport::{Channel, Endpoint};

// ###############################################################

/// Client of the API at `api`. It connects on first use and reconnects by itself after errors, so one
/// client serves the guest agent's whole lifetime.
pub fn client(api: SocketAddr) -> anyhow::Result<LapasClient<Channel>> {
	let channel = Endpoint::from_shared(format!("http://{api}"))?
		.connect_timeout(Duration::from_secs(5))
		.timeout(Duration::from_secs(10))
		.connect_lazy();
	Ok(LapasClient::new(channel))
}

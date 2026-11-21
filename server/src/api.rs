//! The gRPC API (crate `lapas-api`) and the client side of its unix socket.

use anyhow::{Context, Result};
use hyper_util::rt::TokioIo;
pub use lapas_api as proto;
pub use proto::lapas_client::LapasClient;
use tonic::transport::{Channel, Endpoint, Uri};

// ###############################################################
// # CONSTANTS

/// Unix socket of a running server. Connections over it count as authenticated, so only root may use it.
pub const API_SOCKET: &str = "/run/lapas/api.socket";

// ###############################################################

/// Connect to the server running on this host, via its unix socket.
pub async fn connect_local() -> Result<LapasClient<Channel>> {
	let connector =
		tower::service_fn(|_: Uri| async { Ok::<_, std::io::Error>(TokioIo::new(tokio::net::UnixStream::connect(API_SOCKET).await?)) });
	// tonic needs a URI, but the connector ignores it and always opens the unix socket
	let channel = Endpoint::from_static("http://lapas.lan")
		.connect_with_connector(connector)
		.await
		.with_context(|| format!("connecting to the lapas server via {API_SOCKET} (is it running, and are you root?)"))?;
	Ok(LapasClient::new(channel))
}

/// Error of an API call, without tonic's decoration.
pub fn error(status: tonic::Status) -> anyhow::Error {
	anyhow::anyhow!("{}", status.message())
}

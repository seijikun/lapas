pub(crate) mod consts;
mod handshake;
mod shares;
mod transmission;

use std::{io, sync::Arc, time::Duration};

use rustix::net::sockopt;
use tokio::net::{TcpListener, TcpStream};
use tracing::Instrument;

use self::shares::Shares;
use crate::{ClientInfo, NbdExportRegistry};

// ###############################################################
// # CONSTANTS

/// Idle time before the first keepalive probe is sent.
const KEEPALIVE_IDLE: Duration = Duration::from_secs(5);
/// Interval between unanswered keepalive probes.
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(2);
/// Unanswered probes after which the connection is dropped (~11 s after the peer vanished).
const KEEPALIVE_PROBES: u32 = 3;
/// Preferred TCP congestion control algorithm; the kernel default stays if it is unavailable.
const CONGESTION_CONTROL: &str = "bbr";

// ###############################################################

/// Detect dead peers quickly via TCP keepalive and try to switch to [`CONGESTION_CONTROL`].
fn tune_socket(stream: &TcpStream) -> io::Result<()> {
	sockopt::set_socket_keepalive(stream, true)?;
	sockopt::set_tcp_keepidle(stream, KEEPALIVE_IDLE)?;
	sockopt::set_tcp_keepintvl(stream, KEEPALIVE_INTERVAL)?;
	sockopt::set_tcp_keepcnt(stream, KEEPALIVE_PROBES)?;
	if let Err(e) = sockopt::set_tcp_congestion(stream, CONGESTION_CONTROL) {
		tracing::debug!(error = %e, algorithm = CONGESTION_CONTROL, "keeping default congestion control");
	}
	Ok(())
}

/// Accept NBD connections on `listener` forever, resolving exports through `registry`.
///
/// All connections of a client (by IP address) to the same export share one device: the registry is
/// only asked for the first of them, and the device is closed when the last of them ended.
pub async fn serve<R: NbdExportRegistry + ?Sized>(listener: TcpListener, registry: Arc<R>) -> io::Result<()> {
	let shares = Arc::new(Shares::default());
	loop {
		let (stream, peer) = match listener.accept().await {
			Ok(conn) => conn,
			Err(e) => {
				tracing::warn!(error = %e, "accepting nbd connection failed");
				tokio::time::sleep(std::time::Duration::from_millis(100)).await;
				continue;
			},
		};
		let (registry, shares) = (registry.clone(), shares.clone());
		tokio::spawn(
			async move {
				if let Err(e) = handle_connection(stream, registry.as_ref(), &shares).await {
					tracing::debug!(error = %e, "connection failed");
				}
			}
			.instrument(tracing::info_span!("nbd", %peer)),
		);
	}
}

/// Run the protocol on a single connection until it is closed.
async fn handle_connection<R: NbdExportRegistry + ?Sized>(mut stream: TcpStream, registry: &R, shares: &Arc<Shares>) -> io::Result<()> {
	stream.set_nodelay(true)?;
	tune_socket(&stream)?;
	let client = ClientInfo {
		peer: stream.peer_addr()?,
		local: stream.local_addr()?,
	};
	let Some(member) = handshake::negotiate(&mut stream, registry, shares, &client).await? else {
		return Ok(());
	};
	let clean = transmission::transmission(stream, member.info, member.device.clone()).await;
	member.leave(clean).await;
	Ok(())
}

#[cfg(test)]
mod tests {
	use std::sync::{
		Mutex,
		atomic::{AtomicU32, Ordering},
	};

	use async_trait::async_trait;
	use tokio::io::{AsyncReadExt, AsyncWriteExt};

	use super::{consts::*, *};
	use crate::{ExportInfo, LookupError, NbdBlockDevice, NbdExportHandle, OpenExport, ReadError};

	/// Logs when it is closed.
	struct Device(Arc<Mutex<Vec<bool>>>);

	#[async_trait]
	impl NbdBlockDevice for Device {
		async fn read(&self, _offset: u64, len: u32) -> Result<Vec<u8>, ReadError> {
			Ok(vec![0; len as usize])
		}
		async fn close(&self, clean: bool) {
			self.0.lock().unwrap().push(clean);
		}
	}

	/// Counts lookups; all exports are the same device.
	#[derive(Default)]
	struct Registry {
		lookups: AtomicU32,
		closes: Arc<Mutex<Vec<bool>>>,
	}

	#[async_trait]
	impl NbdExportRegistry for Registry {
		async fn lookup(&self, _name: &str, _client: &ClientInfo) -> Result<Box<dyn NbdExportHandle>, LookupError> {
			self.lookups.fetch_add(1, Ordering::SeqCst);
			Ok(Box::new(OpenExport {
				info: ExportInfo::file(4096, true),
				device: Arc::new(Device(self.closes.clone())),
			}))
		}
	}

	/// A connected client, negotiated up to (excluding) transmission.
	async fn connect(listener: &TcpListener, registry: &Arc<Registry>, shares: &Arc<Shares>) -> (TcpStream, tokio::task::JoinHandle<()>) {
		let mut client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
		let (server, _) = listener.accept().await.unwrap();
		let (registry, shares) = (registry.clone(), shares.clone());
		let server = tokio::spawn(async move { handle_connection(server, registry.as_ref(), &shares).await.unwrap() });
		client.read_exact(&mut [0; 18]).await.unwrap();
		client.write_u32(FLAG_C_FIXED_NEWSTYLE | FLAG_C_NO_ZEROES).await.unwrap();
		(client, server)
	}

	/// Send a disconnect request and wait for the server side of the connection to end.
	async fn disconnect((mut client, server): (TcpStream, tokio::task::JoinHandle<()>)) {
		let mut request = REQUEST_MAGIC.to_be_bytes().to_vec();
		request.extend(0u16.to_be_bytes());
		request.extend(CMD_DISC.to_be_bytes());
		request.extend([0; 20]);
		client.write_all(&request).await.unwrap();
		server.await.unwrap();
	}

	#[tokio::test]
	async fn connections_of_a_client_share_the_export() {
		let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
		let (registry, shares) = (Arc::new(Registry::default()), Arc::new(Shares::default()));
		let mut a = connect(&listener, &registry, &shares).await;
		handshake::tests::request(&mut a.0, OPT_GO, "x").await;
		let mut b = connect(&listener, &registry, &shares).await;
		handshake::tests::request(&mut b.0, OPT_INFO, "x").await;
		handshake::tests::request(&mut b.0, OPT_GO, "x").await;
		assert_eq!(registry.lookups.load(Ordering::SeqCst), 1, "the registry is only asked once");

		disconnect(a).await;
		assert!(
			registry.closes.lock().unwrap().is_empty(),
			"the device stays open while a connection uses it"
		);
		disconnect(b).await;
		assert_eq!(*registry.closes.lock().unwrap(), [true], "closed once, cleanly");

		// a new connection after the last one ended opens the export again
		let mut c = connect(&listener, &registry, &shares).await;
		handshake::tests::request(&mut c.0, OPT_GO, "x").await;
		assert_eq!(registry.lookups.load(Ordering::SeqCst), 2);
		drop(c.0);
		c.1.await.unwrap();
		assert_eq!(
			*registry.closes.lock().unwrap(),
			[true, false],
			"a dropped connection closes uncleanly"
		);
	}
}

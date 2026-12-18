//! Fixed newstyle negotiation (option haggling).

use std::{io, sync::Arc};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use super::{
	consts::*,
	shares::{Member, Shares},
};
use crate::{ClientInfo, DeviceFeatures, ExportInfo, LookupError, NbdBlockDevice, NbdExportHandle, NbdExportRegistry};

// ###############################################################

pub(crate) type Device = Arc<dyn NbdBlockDevice>;

/// An export handle together with the name it was looked up by.
type Cached = Option<(String, Box<dyn NbdExportHandle>)>;

/// Negotiate an export. Returns the connection's membership in the share of the export, or `None`
/// if the client aborted or negotiation can not continue.
///
/// If the client has the export open already (another connection), its info and device are used
/// without asking the registry.
pub(crate) async fn negotiate<S, R>(stream: &mut S, registry: &R, shares: &Arc<Shares>, client: &ClientInfo) -> io::Result<Option<Member>>
where
	S: AsyncRead + AsyncWrite + Unpin,
	R: NbdExportRegistry + ?Sized,
{
	stream.write_u64(NBDMAGIC).await?;
	stream.write_u64(IHAVEOPT).await?;
	stream.write_u16(FLAG_FIXED_NEWSTYLE | FLAG_NO_ZEROES).await?;
	stream.flush().await?;
	let client_flags = stream.read_u32().await?;
	if client_flags & !(FLAG_C_FIXED_NEWSTYLE | FLAG_C_NO_ZEROES) != 0 {
		tracing::debug!(client_flags, "unknown client flags");
		return Ok(None);
	}
	let no_zeroes = client_flags & FLAG_C_NO_ZEROES != 0;
	// The handle of the last successful `NBD_OPT_INFO`. A following `NBD_OPT_GO` for the same name
	// reuses it, so it is guaranteed to report the same info.
	let mut cached: Cached = None;

	loop {
		if stream.read_u64().await? != IHAVEOPT {
			return Ok(None);
		}
		let option = stream.read_u32().await?;
		let len = stream.read_u32().await?;
		if len > MAX_OPTION_LEN {
			return Ok(None);
		}
		let mut data = vec![0; len as usize];
		stream.read_exact(&mut data).await?;
		tracing::trace!(option, len, "option");

		match option {
			OPT_EXPORT_NAME => {
				let Ok(name) = String::from_utf8(data) else { return Ok(None) };
				// errors can't be reported for this option, the connection is just closed
				let member = match join(registry, shares, &mut cached, &name, client).await {
					Ok(member) => member,
					Err(e) => {
						tracing::info!(name, error = %e, "export refused");
						return Ok(None);
					},
				};
				let info = member.info;
				let sent = async {
					stream.write_u64(info.size).await?;
					stream.write_u16(transmission_flags(info.features)).await?;
					if !no_zeroes {
						stream.write_all(&[0; 124]).await?;
					}
					stream.flush().await
				};
				return finish(sent.await, member).await;
			},
			OPT_ABORT => {
				reply(stream, option, REP_ACK, &[]).await?;
				return Ok(None);
			},
			OPT_INFO | OPT_GO => {
				let Some((name, infos)) = parse_info_request(&data) else {
					reply(stream, option, REP_ERR_INVALID, b"malformed request").await?;
					continue;
				};
				if option == OPT_GO {
					match join(registry, shares, &mut cached, &name, client).await {
						Ok(member) => return finish(send_info(stream, option, &member.info, &infos).await, member).await,
						Err(e) => refuse(stream, option, &name, e).await?,
					}
					continue;
				}
				if let Some(info) = shares.info(client.peer.ip(), &name).await {
					send_info(stream, option, &info, &infos).await?;
					continue;
				}
				match handle(registry, &mut cached, &name, client).await {
					Ok(handle) => {
						send_info(stream, option, &handle.info(), &infos).await?;
						cached = Some((name, handle));
					},
					Err(e) => refuse(stream, option, &name, e).await?,
				}
			},
			OPT_LIST => reply(stream, option, REP_ERR_POLICY, b"listing exports is not supported").await?,
			_ => reply(stream, option, REP_ERR_UNSUP, &[]).await?,
		}
	}
}

/// The handle for export `name`: the cached one if it is for `name`, else a fresh one.
async fn handle<R: NbdExportRegistry + ?Sized>(
	registry: &R, cached: &mut Cached, name: &str, client: &ClientInfo,
) -> Result<Box<dyn NbdExportHandle>, LookupError> {
	match cached.take() {
		Some((cached_name, handle)) if cached_name == name => Ok(handle),
		_ => registry.lookup(name, client).await,
	}
}

/// Join the client's share of export `name`, opening the export if the client has none.
async fn join<R: NbdExportRegistry + ?Sized>(
	registry: &R, shares: &Arc<Shares>, cached: &mut Cached, name: &str, client: &ClientInfo,
) -> Result<Member, LookupError> {
	shares
		.join(client.peer.ip(), name, async || {
			let handle = handle(registry, cached, name, client).await?;
			let info = handle.info();
			Ok((info, handle.open().await?))
		})
		.await
}

/// Enter the transmission phase as `member` once the last negotiation reply was `sent`. If sending
/// failed, the connection leaves the share again, uncleanly as it never used the device.
async fn finish(sent: io::Result<()>, member: Member) -> io::Result<Option<Member>> {
	match sent {
		Ok(()) => Ok(Some(member)),
		Err(e) => {
			member.leave(false).await;
			Err(e)
		},
	}
}

/// Answer `option` for export `name` with the error `e`.
async fn refuse<S: AsyncWrite + Unpin>(stream: &mut S, option: u32, name: &str, e: LookupError) -> io::Result<()> {
	tracing::info!(name, error = %e, "export refused");
	reply(stream, option, e.reply_type(), e.to_string().as_bytes()).await
}

/// Send the successful answer to `NBD_OPT_INFO`/`NBD_OPT_GO`: `info` and the requested info types `infos`.
async fn send_info<S: AsyncWrite + Unpin>(stream: &mut S, option: u32, info: &ExportInfo, infos: &[u16]) -> io::Result<()> {
	let mut export = INFO_EXPORT.to_be_bytes().to_vec();
	export.extend(info.size.to_be_bytes());
	export.extend(transmission_flags(info.features).to_be_bytes());
	reply(stream, option, REP_INFO, &export).await?;
	if infos.contains(&INFO_BLOCK_SIZE) {
		let bs = info.block_size;
		let block_size: Vec<u8> =
			[&INFO_BLOCK_SIZE.to_be_bytes()[..], &bs.min.to_be_bytes(), &bs.preferred.to_be_bytes(), &bs.max.to_be_bytes()].concat();
		reply(stream, option, REP_INFO, &block_size).await?;
	}
	reply(stream, option, REP_ACK, &[]).await
}

/// Parse the payload of `NBD_OPT_INFO`/`NBD_OPT_GO`: name and the list of requested info types.
fn parse_info_request(data: &[u8]) -> Option<(String, Vec<u16>)> {
	let name_len = u32::from_be_bytes(data.get(..4)?.try_into().ok()?) as usize;
	let name = String::from_utf8(data.get(4..4 + name_len)?.to_vec()).ok()?;
	let rest = data.get(4 + name_len..)?;
	let count = u16::from_be_bytes(rest.get(..2)?.try_into().ok()?) as usize;
	let infos = rest.get(2..)?;
	if infos.len() != count * 2 {
		return None;
	}
	Some((name, infos.as_chunks::<2>().0.iter().map(|c| u16::from_be_bytes(*c)).collect()))
}

/// Send an option reply of `reply_type` with payload `data` for `option`.
async fn reply<S: AsyncWrite + Unpin>(stream: &mut S, option: u32, reply_type: u32, data: &[u8]) -> io::Result<()> {
	stream.write_u64(OPTION_REPLY_MAGIC).await?;
	stream.write_u32(option).await?;
	stream.write_u32(reply_type).await?;
	stream.write_u32(data.len() as u32).await?;
	stream.write_all(data).await?;
	stream.flush().await
}

/// Transmission flags advertised for a device with `features`.
fn transmission_flags(features: DeviceFeatures) -> u16 {
	// all connections of a client share one device (see `shares`), so a flush on one of them
	// covers the writes of all
	let mut flags = TFLAG_HAS_FLAGS | TFLAG_CAN_MULTI_CONN;
	if features.contains(DeviceFeatures::READ_ONLY) {
		flags |= TFLAG_READ_ONLY;
	} else {
		if features.contains(DeviceFeatures::FLUSH) {
			flags |= TFLAG_SEND_FLUSH;
		}
		if features.contains(DeviceFeatures::FUA) {
			flags |= TFLAG_SEND_FUA;
		}
		if features.contains(DeviceFeatures::TRIM) {
			flags |= TFLAG_SEND_TRIM;
		}
		if features.contains(DeviceFeatures::WRITE_ZEROES) {
			flags |= TFLAG_SEND_WRITE_ZEROES | TFLAG_SEND_FAST_ZERO;
		}
	}
	flags
}

#[cfg(test)]
pub(crate) mod tests {
	use std::sync::atomic::{AtomicU64, Ordering};

	use async_trait::async_trait;
	use tokio::io::{DuplexStream, duplex};

	use super::*;
	use crate::{OpenExport, ReadError};

	/// A device reading zeroes.
	struct Zeroes;

	#[async_trait]
	impl NbdBlockDevice for Zeroes {
		async fn read(&self, _offset: u64, len: u32) -> Result<Vec<u8>, ReadError> {
			Ok(vec![0; len as usize])
		}
	}

	/// Every lookup describes the export differently: with a size of 4 KiB times the lookup count.
	#[derive(Default)]
	struct Changing(AtomicU64);

	#[async_trait]
	impl NbdExportRegistry for Changing {
		async fn lookup(&self, _name: &str, _client: &ClientInfo) -> Result<Box<dyn NbdExportHandle>, LookupError> {
			let n = self.0.fetch_add(1, Ordering::SeqCst) + 1;
			Ok(Box::new(OpenExport {
				info: ExportInfo::file(n * 4096, true),
				device: Arc::new(Zeroes),
			}))
		}
	}

	/// Send `option` for export `name` and return the size of the `NBD_INFO_EXPORT` reply.
	pub(crate) async fn request<S: AsyncRead + AsyncWrite + Unpin>(client: &mut S, option: u32, name: &str) -> u64 {
		let mut data = (name.len() as u32).to_be_bytes().to_vec();
		data.extend(name.as_bytes());
		data.extend(0u16.to_be_bytes());
		client.write_u64(IHAVEOPT).await.unwrap();
		client.write_u32(option).await.unwrap();
		client.write_u32(data.len() as u32).await.unwrap();
		client.write_all(&data).await.unwrap();
		let mut size = None;
		loop {
			assert_eq!(client.read_u64().await.unwrap(), OPTION_REPLY_MAGIC);
			assert_eq!(client.read_u32().await.unwrap(), option);
			let reply_type = client.read_u32().await.unwrap();
			let mut payload = vec![0; client.read_u32().await.unwrap() as usize];
			client.read_exact(&mut payload).await.unwrap();
			match reply_type {
				REP_INFO if payload[..2] == INFO_EXPORT.to_be_bytes() => {
					size = Some(u64::from_be_bytes(payload[2..10].try_into().unwrap()))
				},
				REP_INFO => {},
				REP_ACK => return size.unwrap(),
				other => panic!("unexpected reply {other:#x}"),
			}
		}
	}

	/// Run the negotiation against `client`, returning the negotiated device and the lookup count.
	async fn negotiate_with(client: impl AsyncFnOnce(&mut DuplexStream)) -> (u64, u64) {
		let registry = Changing::default();
		let (mut client_end, mut server_end) = duplex(4096);
		let info = ClientInfo {
			peer: "127.0.0.1:1".parse().unwrap(),
			local: "127.0.0.1:2".parse().unwrap(),
		};
		let shares = Arc::new(Shares::default());
		let (member, ()) = tokio::join!(negotiate(&mut server_end, &registry, &shares, &info), async {
			client_end.read_exact(&mut [0; 18]).await.unwrap();
			client_end.write_u32(FLAG_C_FIXED_NEWSTYLE | FLAG_C_NO_ZEROES).await.unwrap();
			client(&mut client_end).await;
		});
		(member.unwrap().unwrap().info.size, registry.0.load(Ordering::SeqCst))
	}

	#[tokio::test]
	async fn go_reuses_the_handle_of_info() {
		let (size, lookups) = negotiate_with(async |c| {
			let info = request(c, OPT_INFO, "a").await;
			assert_eq!(request(c, OPT_GO, "a").await, info);
		})
		.await;
		assert_eq!((size, lookups), (4096, 1));
	}

	#[tokio::test]
	async fn go_for_another_export_looks_up_again() {
		let (size, lookups) = negotiate_with(async |c| {
			assert_eq!(request(c, OPT_INFO, "a").await, 4096);
			assert_eq!(request(c, OPT_INFO, "b").await, 2 * 4096);
			assert_eq!(request(c, OPT_GO, "a").await, 3 * 4096);
		})
		.await;
		assert_eq!((size, lookups), (3 * 4096, 3));
	}

	#[test]
	fn flush_and_fua_are_advertised_separately() {
		let send = |features| transmission_flags(features) & (TFLAG_SEND_FLUSH | TFLAG_SEND_FUA);
		assert_eq!(send(DeviceFeatures::TRIM), 0);
		assert_eq!(send(DeviceFeatures::FLUSH), TFLAG_SEND_FLUSH);
		assert_eq!(send(DeviceFeatures::FUA), TFLAG_SEND_FUA);
		assert_eq!(send(DeviceFeatures::FLUSH | DeviceFeatures::FUA), TFLAG_SEND_FLUSH | TFLAG_SEND_FUA);
		assert_eq!(send(DeviceFeatures::READ_ONLY | DeviceFeatures::FLUSH), 0, "read-only devices take no writes");
	}
}

//! Transmission phase: requests are executed concurrently and answered out of order. A request is
//! only answered once it was executed, so a flush covers all writes answered before it, as the
//! protocol requires. A disconnect waits for all requests.
//!
//! Replies are sent through a channel to a single writer task, which serializes them to the socket
//! and only flushes once no further reply is queued, batching replies under load.

use std::{io, sync::Arc};

use tokio::{
	io::{AsyncReadExt, AsyncWriteExt, BufReader, BufWriter},
	net::{TcpStream, tcp::OwnedWriteHalf},
	sync::{Semaphore, mpsc},
};

use super::{consts::*, handshake::Device};
use crate::{DeviceFeatures, ExportInfo, ZeroFlags};

// ###############################################################
// # CONSTANTS

/// Upper bound of concurrently executing requests per connection.
const MAX_INFLIGHT: usize = 128;

// ###############################################################

/// Reply to a request, queued for the writer task.
struct Reply {
	/// Cookie of the request being answered.
	cookie: u64,
	/// Read data (empty for other commands) or an NBD error code.
	result: Result<Vec<u8>, u32>,
}

/// Header of a transmission request.
#[derive(Debug, Clone, Copy)]
struct Request {
	/// Command flags (`CMD_FLAG_*`).
	flags: u16,
	/// Command type (`CMD_*`).
	kind: u16,
	/// Opaque handle echoed back in the reply.
	cookie: u64,
	/// Start of the affected range.
	offset: u64,
	/// Length of the affected range.
	len: u32,
}

/// Serve requests for `device`, described by `info`, until the client disconnects or the connection
/// breaks, then wait for all in-flight requests. Returns whether the client disconnected cleanly.
pub(crate) async fn transmission(stream: TcpStream, info: ExportInfo, device: Device) -> bool {
	let (reader, writer) = stream.into_split();
	let mut reader = BufReader::new(reader);
	// every reply belongs to a request holding a permit, so the queue never exceeds MAX_INFLIGHT
	let (replies, queue) = mpsc::channel(MAX_INFLIGHT);
	let writer = tokio::spawn(write_replies(BufWriter::new(writer), queue));
	let limit = Arc::new(Semaphore::new(MAX_INFLIGHT));

	let clean = loop {
		let mut header = [0; 28];
		if reader.read_exact(&mut header).await.is_err() {
			break false;
		}
		let be_u64 = |at: usize| u64::from_be_bytes(header[at..at + 8].try_into().unwrap());
		if u32::from_be_bytes(header[..4].try_into().unwrap()) != REQUEST_MAGIC {
			tracing::debug!("invalid request magic");
			break false;
		}
		let req = Request {
			flags: u16::from_be_bytes([header[4], header[5]]),
			kind: u16::from_be_bytes([header[6], header[7]]),
			cookie: be_u64(8),
			offset: be_u64(16),
			len: u32::from_be_bytes(header[24..28].try_into().unwrap()),
		};
		tracing::trace!(?req, "request");
		if req.kind == CMD_DISC {
			break true;
		}
		let payload = match req.kind {
			CMD_WRITE if req.len > MAX_PAYLOAD => break false,
			CMD_WRITE => {
				let mut data = vec![0; req.len as usize];
				if reader.read_exact(&mut data).await.is_err() {
					break false;
				}
				data
			},
			_ => Vec::new(),
		};

		// Backpressure: stop reading new requests while MAX_INFLIGHT requests are still running.
		let permit = limit.clone().acquire_owned().await.expect("semaphore is never closed");
		let (device, replies) = (device.clone(), replies.clone());
		// Run the request concurrently; the read loop continues with the next request immediately.
		tokio::spawn(async move {
			let result = execute(&device, &info, req, payload).await;
			// Failures are answered with an errno; log them for debugging only.
			if let Err(errno) = &result {
				tracing::debug!(?req, errno, "request failed");
			}
			// Queue the reply for the writer task; fails only if it gave up on a broken connection.
			let _ = replies
				.send(Reply {
					cookie: req.cookie,
					result,
				})
				.await;
			// Free the slot only after the reply is queued, which also bounds the reply queue.
			drop(permit);
		});
	};

	// Every running request holds a sender, so the writer task ends only after the last reply was
	// sent (or the connection broke) and all requests are done.
	drop(replies);
	match writer.await {
		Ok(Err(e)) => tracing::debug!(error = %e, "sending replies failed"),
		Err(e) => tracing::warn!(error = %e, "reply writer task failed"),
		Ok(Ok(())) => {},
	}
	tracing::debug!(clean, "connection closed");
	clean
}

/// Validate a request against `info` and run it on `device`. Returns the reply payload or an NBD error code.
async fn execute(device: &Device, info: &ExportInfo, req: Request, payload: Vec<u8>) -> Result<Vec<u8>, u32> {
	let in_range = req.offset.checked_add(req.len.into()).is_some_and(|end| end <= info.size);
	let writable = !info.features.contains(DeviceFeatures::READ_ONLY);
	let flag = |f: u16| req.flags & f != 0;
	match req.kind {
		CMD_READ if req.len > MAX_PAYLOAD => Err(EOVERFLOW),
		CMD_READ if !in_range => Err(EINVAL),
		CMD_READ => device.read(req.offset, req.len).await.map_err(|e| e.errno()),
		CMD_FLUSH => device.flush().await.map(|()| Vec::new()).map_err(|e| e.errno()),
		CMD_WRITE | CMD_TRIM | CMD_WRITE_ZEROES if !writable => Err(EPERM),
		CMD_WRITE if !in_range => Err(ENOSPC),
		CMD_TRIM | CMD_WRITE_ZEROES if !in_range => Err(EINVAL),
		CMD_WRITE | CMD_TRIM | CMD_WRITE_ZEROES if req.len == 0 => Ok(Vec::new()),
		CMD_WRITE => device
			.write(req.offset, payload, flag(CMD_FLAG_FUA))
			.await
			.map(|()| Vec::new())
			.map_err(|e| e.errno()),
		CMD_TRIM => device.trim(req.offset, req.len).await.map(|()| Vec::new()).map_err(|e| e.errno()),
		CMD_WRITE_ZEROES => {
			let flags = ZeroFlags {
				no_hole: flag(CMD_FLAG_NO_HOLE),
				fast: flag(CMD_FLAG_FAST_ZERO),
			};
			device
				.write_zeroes(req.offset, req.len, flags)
				.await
				.map(|()| Vec::new())
				.map_err(|e| e.errno())
		},
		_ => Err(EINVAL),
	}
}

/// Write queued replies to the socket until all senders are gone, then shut the socket down.
/// Flushes only when the queue is empty, so replies that complete together share TCP segments.
async fn write_replies(mut writer: BufWriter<OwnedWriteHalf>, mut queue: mpsc::Receiver<Reply>) -> io::Result<()> {
	while let Some(mut reply) = queue.recv().await {
		loop {
			writer.write_u32(SIMPLE_REPLY_MAGIC).await?;
			writer.write_u32(*reply.result.as_ref().err().unwrap_or(&0)).await?;
			writer.write_u64(reply.cookie).await?;
			if let Ok(data) = &reply.result {
				writer.write_all(data).await?;
			}
			match queue.try_recv() {
				Ok(next) => reply = next,
				Err(_) => break,
			}
		}
		writer.flush().await?;
	}
	writer.shutdown().await
}

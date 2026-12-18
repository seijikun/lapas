//! The [`NbdBlockDevice`] trait and its per-request error types.

mod cow;
mod file;

use std::io;

use async_trait::async_trait;
use bitflags::bitflags;
pub use cow::{CowDevice, CowSyncMode};
pub use file::FileDevice;

use crate::{ExportInfo, protocol::consts::*};

// ###############################################################

bitflags! {
	/// Capabilities a device advertises to clients.
	#[derive(Debug, Clone, Copy, PartialEq, Eq)]
	pub struct DeviceFeatures: u8 {
		/// Writes, trims and zeroing are refused.
		const READ_ONLY = 1 << 0;
		/// Trim requests are supported.
		const TRIM = 1 << 1;
		/// Write-zeroes requests are supported.
		const WRITE_ZEROES = 1 << 2;
		/// Flush requests are supported. Without them, clients treat the device as having no write
		/// cache and send none.
		const FLUSH = 1 << 3;
		/// Writes with FUA (force unit access) are supported. Without it, clients send plain writes
		/// instead (emulating FUA with a flush if [`FLUSH`](Self::FLUSH) is supported).
		const FUA = 1 << 4;
	}
}

/// Block size constraints reported to clients that ask for them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockSize {
	/// Smallest supported request alignment and size.
	pub min: u32,
	/// Alignment and size that performs best.
	pub preferred: u32,
	/// Largest supported request payload.
	pub max: u32,
}

impl Default for BlockSize {
	fn default() -> Self {
		Self {
			min: 1,
			preferred: 4096,
			max: MAX_PAYLOAD,
		}
	}
}

/// Options of a `WRITE_ZEROES` request.
#[derive(Debug, Clone, Copy, Default)]
pub struct ZeroFlags {
	/// Zeroes must be written; punching a hole is not allowed.
	pub no_hole: bool,
	/// Fail with [`WriteZeroesError::NotFast`] instead of zeroing slowly.
	pub fast: bool,
}

/// A block device that can be exported over NBD.
///
/// The server validates ranges against the size of the export's [`ExportInfo`] and rejects requests
/// its features don't allow, so implementations only deal with valid requests.
/// Requests are executed concurrently and in no particular order. A request is answered once it
/// returned, so [`flush`](Self::flush) only has to make the writes durable that already returned.
#[async_trait]
pub trait NbdBlockDevice: Send + Sync + 'static {
	/// Read `len` bytes starting at `offset`. The returned buffer must be exactly `len` bytes long.
	async fn read(&self, offset: u64, len: u32) -> Result<Vec<u8>, ReadError>;

	/// Write `data` at `offset`. With `fua` (force unit access) the data must be durable before
	/// returning. Defaults to failing with [`WriteError::ReadOnly`].
	async fn write(&self, _offset: u64, _data: Vec<u8>, _fua: bool) -> Result<(), WriteError> {
		Err(WriteError::ReadOnly)
	}

	/// Make all completed writes durable. Defaults to a no-op.
	async fn flush(&self) -> Result<(), FlushError> {
		Ok(())
	}

	/// Discard a range. Afterwards its content is unspecified (but must not leak foreign data).
	/// Defaults to a no-op.
	async fn trim(&self, _offset: u64, _len: u32) -> Result<(), TrimError> {
		Ok(())
	}

	/// Make `len` bytes starting at `offset` read as zeroes. See [`ZeroFlags`] for the options.
	/// Defaults to failing with [`WriteZeroesError::ReadOnly`].
	async fn write_zeroes(&self, _offset: u64, _len: u32, _flags: ZeroFlags) -> Result<(), WriteZeroesError> {
		Err(WriteZeroesError::ReadOnly)
	}

	/// Called once, when the last connection using this device ended (all connections of a client
	/// to an export share its device). `clean` is true if all of them sent a disconnect request
	/// and their requests completed; false if any connection dropped.
	async fn close(&self, _clean: bool) {}
}

macro_rules! request_error {
	($(#[$meta:meta])* $name:ident { $($(#[$vmeta:meta])* $variant:ident => $errno:ident),* $(,)? }) => {
		$(#[$meta])*
		#[derive(Debug, thiserror::Error)]
		pub enum $name {
			/// Any other I/O failure.
			#[error("I/O error: {0}")]
			Io(#[source] io::Error),
			$($(#[$vmeta])* $variant,)*
		}
		impl $name {
			/// NBD error code sent to the client for this error.
			pub(crate) fn errno(&self) -> u32 {
				match self {
					Self::Io(_) => EIO,
					$(Self::$variant => $errno,)*
				}
			}
		}
	};
}

request_error!(
	/// Errors a `READ` request may fail with.
	ReadError {
		/// The buffer for the data could not be allocated.
		#[error("out of memory")]
		NoMemory => ENOMEM,
	}
);
request_error!(
	/// Errors a `WRITE` request may fail with.
	WriteError {
		/// The device does not accept modifications.
		#[error("device is read-only")]
		ReadOnly => EPERM,
		/// The backing storage is full.
		#[error("no space left on device")]
		NoSpace => ENOSPC,
		/// Offset or length violate the device's minimum block size.
		#[error("request not aligned to the minimum block size")]
		Unaligned => EINVAL,
	}
);
request_error!(
	/// Errors a `FLUSH` request may fail with.
	FlushError {
		/// The backing storage is full.
		#[error("no space left on device")]
		NoSpace => ENOSPC,
	}
);
request_error!(
	/// Errors a `TRIM` request may fail with.
	TrimError {
		/// The device does not accept modifications.
		#[error("device is read-only")]
		ReadOnly => EPERM,
		/// Offset or length violate the device's minimum block size.
		#[error("request not aligned to the minimum block size")]
		Unaligned => EINVAL,
	}
);
request_error!(
	/// Errors a `WRITE_ZEROES` request may fail with.
	WriteZeroesError {
		/// The device does not accept modifications.
		#[error("device is read-only")]
		ReadOnly => EPERM,
		/// The backing storage is full.
		#[error("no space left on device")]
		NoSpace => ENOSPC,
		/// [`ZeroFlags::fast`] was requested but zeroing would be slow.
		#[error("zeroing can not be done fast")]
		NotFast => ENOTSUP,
		/// Offset or length violate the device's minimum block size.
		#[error("request not aligned to the minimum block size")]
		Unaligned => EINVAL,
	}
);

/// `io::Error` -> request error, mapping "disk full" where the request allows it.
macro_rules! from_io {
	($name:ident) => {
		impl From<io::Error> for $name {
			fn from(e: io::Error) -> Self {
				Self::Io(e)
			}
		}
	};
	($name:ident, nospace) => {
		impl From<io::Error> for $name {
			fn from(e: io::Error) -> Self {
				match e.kind() {
					io::ErrorKind::StorageFull => Self::NoSpace,
					_ => Self::Io(e),
				}
			}
		}
	};
}
from_io!(ReadError);
from_io!(TrimError);
from_io!(WriteError, nospace);
from_io!(FlushError, nospace);
from_io!(WriteZeroesError, nospace);

impl From<WriteError> for WriteZeroesError {
	fn from(e: WriteError) -> Self {
		match e {
			WriteError::Io(e) => Self::Io(e),
			WriteError::ReadOnly => Self::ReadOnly,
			WriteError::NoSpace => Self::NoSpace,
			WriteError::Unaligned => Self::Unaligned,
		}
	}
}

impl From<ReadError> for WriteError {
	fn from(e: ReadError) -> Self {
		match e {
			ReadError::Io(e) => Self::Io(e),
			ReadError::NoMemory => Self::Io(io::ErrorKind::OutOfMemory.into()),
		}
	}
}

impl From<WriteZeroesError> for TrimError {
	fn from(e: WriteZeroesError) -> Self {
		match e {
			WriteZeroesError::Io(e) => Self::Io(e),
			WriteZeroesError::ReadOnly => Self::ReadOnly,
			WriteZeroesError::NoSpace => Self::Io(io::ErrorKind::StorageFull.into()),
			WriteZeroesError::NotFast => Self::Io(io::ErrorKind::Unsupported.into()),
			WriteZeroesError::Unaligned => Self::Unaligned,
		}
	}
}

/// Run blocking file I/O on tokio's blocking pool.
pub(crate) async fn blocking<T: Send + 'static>(f: impl FnOnce() -> io::Result<T> + Send + 'static) -> io::Result<T> {
	tokio::task::spawn_blocking(f).await.map_err(io::Error::other)?
}

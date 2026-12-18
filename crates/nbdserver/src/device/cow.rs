//! Copy-on-write wrapper routing all modifications of a base device into a sparse overlay file.
//!
//! Overlay file layout: `[data: base size][bitmap: 1 bit per 4 KiB block]`.
//! Data blocks live at the same offset as on the base device. A set bit means the block is served
//! from the overlay. Only the bitmap is memory mapped; data goes through regular positional I/O so a
//! full disk surfaces as `ENOSPC` instead of `SIGBUS`.
//!
//! The device's minimum block size is 4 KiB: writes, trims and zeroing must be 4 KiB aligned in
//! offset and length and are refused with `EINVAL` otherwise. Every modification thus replaces
//! whole blocks, so no block ever needs a read-modify-write and no locking is needed. Reads may be
//! unaligned.
//!
//! Simplifications, on purpose:
//! - The `no_hole` option of write-zeroes ([`ZeroFlags::no_hole`]) is ignored: zeroed blocks always
//!   become holes in the overlay. Holes read as zeroes, and keeping the overlay sparse is the point.
//! - Overlay crash consistency is not guaranteed: the kernel may write back bitmap pages (memory
//!   mapped) before the data they describe is durable, e.g. while a write is still in flight during
//!   a flush. After a host crash, such a block may read as zeroes instead of its old content. This
//!   only matters on a host crash, not when `lapas serve` restarts (data and bitmap both live in the
//!   page cache), and the overlay is ephemeral client state anyway. Avoiding it would need ordered
//!   bitmap updates or a journal.
//! - Whether flushes sync the overlay at all is configurable, see [`CowSyncMode`].

use std::{fs::File, io, ops::Range, os::unix::fs::FileExt, path::Path, sync::Arc};

use async_trait::async_trait;
use misc::bitmap::MmapBitmap;
use rustix::fs::{FallocateFlags, fallocate};

use super::{file::read_full_at, *};

// ###############################################################
// # CONSTANTS

/// Granularity of the overlay bitmap and minimum block size of modifications.
const BLOCK: u64 = 4096;

// ###############################################################

/// What flush requests (and FUA writes) do on a [`CowDevice`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CowSyncMode {
	/// Flushes sync the overlay: its data, then its bitmap. Writes a client flushed survive a host
	/// crash, within the limits of the module docs. Every flush costs two syncs of the host's storage.
	Durable,
	/// The fastest: the device supports neither flushes nor FUA, so clients treat it as having no
	/// write cache and send neither (a guest's `fsync` costs no request). The overlay is only
	/// written back by the host's page cache writeback; a host crash loses what wasn't yet.
	Volatile,
}

// ###############################################################

/// Copy-on-write overlay on top of a base device; the base is only ever read.
///
/// See the module documentation for the overlay file layout.
pub struct CowDevice<B> {
	/// The device that serves all blocks not yet written.
	base: B,
	/// The overlay file, shared with blocking I/O tasks.
	overlay: Arc<File>,
	/// Size (the size of `base`), features and block size of the device.
	info: ExportInfo,
	/// One bit per block; a set bit means the block is served from the overlay.
	///
	/// The bitmap's `Relaxed` ordering suffices: a bit is only set after the overlay write it covers
	/// has returned, and readers access the data with a later `pread`, which the kernel orders after
	/// that write.
	bitmap: Arc<MmapBitmap>,
	/// What flushes do.
	sync_mode: CowSyncMode,
}

impl ExportInfo {
	/// The info of a [`CowDevice`] with `sync_mode` on top of a base with this info.
	pub fn with_overlay(self, sync_mode: CowSyncMode) -> Self {
		let features = DeviceFeatures::TRIM | DeviceFeatures::WRITE_ZEROES;
		Self {
			size: self.size,
			features: match sync_mode {
				CowSyncMode::Durable => features | DeviceFeatures::FLUSH | DeviceFeatures::FUA,
				CowSyncMode::Volatile => features,
			},
			block_size: BlockSize {
				min: BLOCK as u32,
				preferred: BLOCK as u32,
				..self.block_size
			},
		}
	}
}

impl<B: NbdBlockDevice> CowDevice<B> {
	/// Open the overlay at `path` on top of `base`, creating it if it doesn't exist.
	/// `base_info` describes `base`, `sync_mode` says what flushes do. An existing overlay continues
	/// where it left off. The base size must be a multiple of 4 KiB.
	pub fn open(base: B, base_info: ExportInfo, path: &Path, sync_mode: CowSyncMode) -> io::Result<Self> {
		let size = base_info.size;
		if !size.is_multiple_of(BLOCK) {
			return Err(io::Error::new(
				io::ErrorKind::InvalidInput,
				format!("base size {size} is not a multiple of {BLOCK}"),
			));
		}
		let data_len = size;
		let bitmap_len = size.div_ceil(BLOCK).div_ceil(8).next_multiple_of(BLOCK);
		let overlay = File::options().read(true).write(true).create(true).truncate(false).open(path)?;
		match overlay.metadata()?.len() {
			0 => overlay.set_len(data_len + bitmap_len)?,
			len if len == data_len + bitmap_len => {},
			len => {
				return Err(io::Error::new(
					io::ErrorKind::InvalidData,
					format!("overlay {} has unexpected size {len}", path.display()),
				));
			},
		}
		let bitmap = MmapBitmap::open(&overlay, data_len, size.div_ceil(BLOCK) as usize)?;
		Ok(Self {
			base,
			overlay: Arc::new(overlay),
			info: base_info.with_overlay(sync_mode),
			bitmap: Arc::new(bitmap),
			sync_mode,
		})
	}

	/// Size, features and block size of the device.
	pub fn info(&self) -> ExportInfo {
		self.info
	}

	/// Whether `block` is served from the overlay.
	fn is_set(&self, block: u64) -> bool {
		self.bitmap.get(block as usize)
	}

	/// Mark `blocks` as served from the overlay.
	fn set(&self, blocks: Range<u64>) {
		for block in blocks {
			self.bitmap.set(block as usize, true);
		}
	}

	/// Split `range` into runs of bytes that are served by the same layer: `(range, from_overlay)`.
	fn runs(&self, range: Range<u64>) -> Vec<(Range<u64>, bool)> {
		let mut runs = Vec::new();
		let mut pos = range.start;
		while pos < range.end {
			let in_overlay = self.is_set(pos / BLOCK);
			let mut next = (pos / BLOCK + 1) * BLOCK;
			while next < range.end && self.is_set(next / BLOCK) == in_overlay {
				next += BLOCK;
			}
			let next = next.min(range.end);
			runs.push((pos..next, in_overlay));
			pos = next;
		}
		runs
	}

	/// Run blocking I/O on the overlay file on tokio's blocking pool.
	async fn overlay_io<T: Send + 'static>(&self, f: impl FnOnce(&File) -> io::Result<T> + Send + 'static) -> io::Result<T> {
		let file = self.overlay.clone();
		blocking(move || f(&file)).await
	}

	/// Whether `offset` and `len` are multiples of the block size.
	fn aligned(offset: u64, len: u64) -> bool {
		offset.is_multiple_of(BLOCK) && len.is_multiple_of(BLOCK)
	}

	/// Zero whole blocks by punching a hole into the overlay and serving them from there.
	async fn zero(&self, offset: u64, len: u32) -> Result<(), WriteZeroesError> {
		let len = u64::from(len);
		if !Self::aligned(offset, len) {
			return Err(WriteZeroesError::Unaligned);
		}
		let punch = FallocateFlags::PUNCH_HOLE | FallocateFlags::KEEP_SIZE;
		self.overlay_io(move |f| Ok(fallocate(f, punch, offset, len)?)).await?;
		self.set(offset / BLOCK..(offset + len) / BLOCK);
		Ok(())
	}
}

#[async_trait]
impl<B: NbdBlockDevice> NbdBlockDevice for CowDevice<B> {
	async fn read(&self, offset: u64, len: u32) -> Result<Vec<u8>, ReadError> {
		let mut out = vec![0; len as usize];
		let mut from_overlay = Vec::new();
		for (run, in_overlay) in self.runs(offset..offset + u64::from(len)) {
			let at = (run.start - offset) as usize..(run.end - offset) as usize;
			match in_overlay {
				true => from_overlay.push((run.start, at)),
				false => out[at].copy_from_slice(&self.base.read(run.start, (run.end - run.start) as u32).await?),
			}
		}
		if !from_overlay.is_empty() {
			out = self
				.overlay_io(move |f| {
					for (pos, at) in from_overlay {
						read_full_at(f, &mut out[at], pos)?;
					}
					Ok(out)
				})
				.await?;
		}
		Ok(out)
	}

	async fn write(&self, offset: u64, data: Vec<u8>, fua: bool) -> Result<(), WriteError> {
		if !Self::aligned(offset, data.len() as u64) {
			return Err(WriteError::Unaligned);
		}
		let blocks = offset / BLOCK..(offset + data.len() as u64) / BLOCK;
		self.overlay_io(move |f| f.write_all_at(&data, offset)).await?;
		// only after the data is written, so readers never see the bit without the data
		self.set(blocks);
		if fua {
			self.flush().await.map_err(|e| match e {
				FlushError::Io(e) => WriteError::Io(e),
				FlushError::NoSpace => WriteError::NoSpace,
			})?;
		}
		Ok(())
	}

	async fn flush(&self) -> Result<(), FlushError> {
		// volatile devices don't support flushes; one sent anyway has nothing to do
		if self.sync_mode == CowSyncMode::Volatile {
			return Ok(());
		}
		// data before bitmap, so the bits of all answered writes are persisted after their data;
		// bitmap pages may still be written back earlier by the kernel (see module docs)
		self.overlay_io(|f| f.sync_data()).await?;
		let bitmap = self.bitmap.clone();
		Ok(blocking(move || bitmap.flush()).await?)
	}

	async fn trim(&self, offset: u64, len: u32) -> Result<(), TrimError> {
		Ok(self.zero(offset, len).await?)
	}

	async fn write_zeroes(&self, offset: u64, len: u32, _flags: ZeroFlags) -> Result<(), WriteZeroesError> {
		// `no_hole` is ignored on purpose and `fast` always holds: zeroing punches holes (see module docs)
		self.zero(offset, len).await
	}

	async fn close(&self, clean: bool) {
		self.base.close(clean).await
	}
}

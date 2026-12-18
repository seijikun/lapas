//! Block device backed by a (sparse) regular file.

use std::{fs::File, io, os::unix::fs::FileExt, path::Path, sync::Arc};

use async_trait::async_trait;
use rustix::fs::{FallocateFlags, fallocate};

use super::*;

// ###############################################################

impl ExportInfo {
	/// The info of a [`FileDevice`] opened with `read_only` on a file of `size` bytes.
	pub fn file(size: u64, read_only: bool) -> Self {
		Self {
			size,
			features: match read_only {
				true => DeviceFeatures::READ_ONLY,
				false => DeviceFeatures::TRIM | DeviceFeatures::WRITE_ZEROES | DeviceFeatures::FLUSH | DeviceFeatures::FUA,
			},
			block_size: BlockSize::default(),
		}
	}
}

// ###############################################################

/// Block device backed by a regular file; trim and zeroing punch holes into it.
pub struct FileDevice {
	/// The backing file, shared with blocking I/O tasks.
	file: Arc<File>,
	/// Size of the file when it was opened, and what follows from `read_only`.
	info: ExportInfo,
	/// Whether modifications are refused.
	read_only: bool,
}

impl FileDevice {
	/// Open the file at `path` as a device of the file's current size.
	pub fn open(path: &Path, read_only: bool) -> io::Result<Self> {
		let file = File::options().read(true).write(!read_only).open(path)?;
		Ok(Self {
			info: ExportInfo::file(file.metadata()?.len(), read_only),
			file: Arc::new(file),
			read_only,
		})
	}

	/// Size, features and block size of the device.
	pub fn info(&self) -> ExportInfo {
		self.info
	}

	/// Run blocking I/O on the file on tokio's blocking pool.
	async fn io<T: Send + 'static>(&self, f: impl FnOnce(&File) -> io::Result<T> + Send + 'static) -> io::Result<T> {
		let file = self.file.clone();
		blocking(move || f(&file)).await
	}

	/// Deallocate a range of the file, keeping its size; the range reads as zeroes afterwards.
	async fn punch_hole(&self, offset: u64, len: u32) -> io::Result<()> {
		self.io(move |f| {
			Ok(fallocate(
				f,
				FallocateFlags::PUNCH_HOLE | FallocateFlags::KEEP_SIZE,
				offset,
				len.into(),
			)?)
		})
		.await
	}
}

/// Read `buf.len()` bytes at `offset`; bytes beyond the end of the file read as zeroes.
pub(crate) fn read_full_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
	while !buf.is_empty() {
		match file.read_at(buf, offset) {
			Ok(0) => break,
			Ok(n) => {
				buf = &mut buf[n..];
				offset += n as u64;
			},
			Err(e) if e.kind() == io::ErrorKind::Interrupted => {},
			Err(e) => return Err(e),
		}
	}
	buf.fill(0);
	Ok(())
}

#[async_trait]
impl NbdBlockDevice for FileDevice {
	async fn read(&self, offset: u64, len: u32) -> Result<Vec<u8>, ReadError> {
		Ok(self
			.io(move |f| {
				let mut buf = vec![0; len as usize];
				read_full_at(f, &mut buf, offset)?;
				Ok(buf)
			})
			.await?)
	}

	async fn write(&self, offset: u64, data: Vec<u8>, fua: bool) -> Result<(), WriteError> {
		if self.read_only {
			return Err(WriteError::ReadOnly);
		}
		Ok(self
			.io(move |f| {
				f.write_all_at(&data, offset)?;
				if fua { f.sync_data() } else { Ok(()) }
			})
			.await?)
	}

	async fn flush(&self) -> Result<(), FlushError> {
		Ok(self.io(|f| f.sync_data()).await?)
	}

	async fn trim(&self, offset: u64, len: u32) -> Result<(), TrimError> {
		if self.read_only {
			return Err(TrimError::ReadOnly);
		}
		Ok(self.punch_hole(offset, len).await?)
	}

	async fn write_zeroes(&self, offset: u64, len: u32, flags: ZeroFlags) -> Result<(), WriteZeroesError> {
		if self.read_only {
			return Err(WriteZeroesError::ReadOnly);
		}
		if !flags.no_hole {
			return Ok(self.punch_hole(offset, len).await?);
		}
		let zero_range = FallocateFlags::ZERO_RANGE | FallocateFlags::KEEP_SIZE;
		match self.io(move |f| Ok(fallocate(f, zero_range, offset, len.into())?)).await {
			Ok(()) => Ok(()),
			Err(_) if flags.fast => Err(WriteZeroesError::NotFast),
			// filesystem without ZERO_RANGE support: write real zeroes
			Err(_) => Ok(self.write(offset, vec![0; len as usize], false).await?),
		}
	}
}

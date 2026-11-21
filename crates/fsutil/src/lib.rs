//! Filesystem helpers.

pub mod fifo;

use std::{fs::File, io, path::Path};

use rustix::{fs::ioctl_ficlone, io::Errno};

// ###############################################################

/// Copy `src` to the new file `dst` by sharing its extents (`cp --reflink=always`).
/// Fails if the filesystem can't reflink; a partially created `dst` is removed.
pub fn reflink(src: &Path, dst: &Path) -> io::Result<()> {
	let src = File::open(src)?;
	let dst_file = File::options().write(true).create_new(true).open(dst)?;
	let result = ioctl_ficlone(&dst_file, &src)
		.map_err(io::Error::from)
		.and_then(|()| dst_file.set_permissions(src.metadata()?.permissions()));
	if result.is_err() {
		let _ = std::fs::remove_file(dst);
	}
	result
}

/// Whether files in `dir` can be reflinked.
pub fn supports_reflink(dir: &Path) -> io::Result<bool> {
	let src = tempfile::NamedTempFile::new_in(dir)?;
	std::io::Write::write_all(&mut src.as_file(), &[0; 4096])?;
	let dst = tempfile::NamedTempFile::new_in(dir)?;
	match ioctl_ficlone(dst.as_file(), src.as_file()) {
		Ok(()) => Ok(true),
		Err(Errno::OPNOTSUPP | Errno::XDEV | Errno::INVAL) => Ok(false),
		Err(e) => Err(e.into()),
	}
}

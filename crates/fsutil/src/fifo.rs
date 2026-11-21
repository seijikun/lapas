//! Reference counting with a FIFO, like systemd-homed's home references: every holder of a reference
//! keeps a write end open, the owner holds the read end and sees a hangup once no writer is left. The
//! kernel closes the write ends of processes that die, so references can't leak.

use std::{
	io,
	os::fd::{AsFd, OwnedFd},
	path::Path,
};

use rustix::{
	event::{PollFd, PollFlags, Timespec, poll},
	fs::{CWD, Mode, OFlags, mkfifoat, open},
	io::Errno,
};

// ###############################################################

/// The read end of the FIFO `path` (created with mode 0600 if missing; an existing one is reused, so
/// references opened before stay valid), non-blocking.
pub fn open_fifo_read_end(path: &Path) -> io::Result<OwnedFd> {
	match mkfifoat(CWD, path, Mode::RUSR | Mode::WUSR) {
		Ok(()) | Err(Errno::EXIST) => {},
		Err(e) => return Err(e.into()),
	}
	let reader = open(path, OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC, Mode::empty())?;
	// a FIFO only reports a hangup once a writer was opened after its read end: open one, so the
	// hangup shows from now on whenever there are no writers (also with writers that are still open)
	drop(open_fifo_write_end(path)?);
	Ok(reader)
}

/// A new reference: a write end of the FIFO `path`, whose read end must be open.
pub fn open_fifo_write_end(path: &Path) -> io::Result<OwnedFd> {
	Ok(open(path, OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC, Mode::empty())?)
}

/// Whether the FIFO of `reader` (from [`open_fifo_read_end`]) has writers, i.e. references.
pub fn fifo_has_writers(reader: impl AsFd) -> io::Result<bool> {
	let mut fds = [PollFd::new(&reader, PollFlags::IN)];
	poll(&mut fds, Some(&Timespec::default()))?;
	Ok(!fds[0].revents().contains(PollFlags::HUP))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn counts_writers() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("ref");

		let reader = open_fifo_read_end(&path).unwrap();
		assert!(!fifo_has_writers(&reader).unwrap(), "no references yet");
		let first = open_fifo_write_end(&path).unwrap();
		let second = open_fifo_write_end(&path).unwrap();
		assert!(fifo_has_writers(&reader).unwrap());
		drop(first);
		assert!(fifo_has_writers(&reader).unwrap(), "one reference left");
		drop(second);
		assert!(!fifo_has_writers(&reader).unwrap(), "all references closed");
		let again = open_fifo_write_end(&path).unwrap();
		assert!(fifo_has_writers(&reader).unwrap(), "a later reference ends the hangup");
		drop(again);
		assert!(!fifo_has_writers(&reader).unwrap());

		// a new read end (e.g. the owner restarted) sees references that are still open
		let kept = open_fifo_write_end(&path).unwrap();
		drop(reader);
		let reader = open_fifo_read_end(&path).unwrap();
		assert!(fifo_has_writers(&reader).unwrap());
		drop(kept);
		assert!(!fifo_has_writers(&reader).unwrap());
	}
}

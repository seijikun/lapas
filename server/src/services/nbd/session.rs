//! A session: one client using one export (with all its NBD connections, which share the device).

use std::{fmt, path::PathBuf, sync::Arc};

use async_trait::async_trait;
use nbdserver::*;

use super::{export::Export, sessions::Inner};
use crate::datadir::Revision;

// ###############################################################

/// Key of a session: identifies the writable image it works on, i.e. the export, and for `user/`
/// exports the client's overlay on it. At most one session works on an image.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct SessionKey {
	pub(super) export: Export,
	/// Client whose overlay this is; only for [`Export::User`].
	mac: Option<String>,
}

impl SessionKey {
	/// The pending image of the admin session.
	pub(super) const PENDING: Self = Self {
		export: Export::Admin,
		mac: None,
	};

	/// The key of a session of client `mac` on `export`.
	pub(super) fn new(export: Export, mac: &str) -> Self {
		let mac = matches!(export, Export::User(_)).then(|| mac.to_owned());
		Self { export, mac }
	}

	/// The overlay of client `mac` on revision `rev`.
	pub(super) fn overlay(rev: Revision, mac: &str) -> Self {
		Self::new(Export::User(rev), mac)
	}
}

impl fmt::Display for SessionKey {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		match &self.mac {
			Some(mac) => write!(f, "{} of {mac}", self.export),
			None => write!(f, "{}", self.export),
		}
	}
}

// ###############################################################

/// A client using an export (with all its NBD connections).
pub(super) struct Session {
	pub(super) mac: String,
	/// Being torn down (admin: finalizing); no new connections.
	pub(super) closing: bool,
	pub(super) teardown: Teardown,
}

// ###############################################################

#[derive(Clone)]
pub(super) enum Teardown {
	DeleteOverlay(PathBuf),
	Commit,
	Nothing,
}

// ###############################################################

/// The device of a session as handed to the NBD server: tells the session manager when the
/// client's last connection ended.
pub(super) struct Connection {
	pub(super) inner: Arc<Inner>,
	pub(super) key: SessionKey,
	pub(super) device: Arc<dyn NbdBlockDevice>,
}

#[async_trait]
impl NbdBlockDevice for Connection {
	async fn read(&self, offset: u64, len: u32) -> Result<Vec<u8>, ReadError> {
		self.device.read(offset, len).await
	}
	async fn write(&self, offset: u64, data: Vec<u8>, fua: bool) -> Result<(), WriteError> {
		self.device.write(offset, data, fua).await
	}
	async fn flush(&self) -> Result<(), FlushError> {
		self.device.flush().await
	}
	async fn trim(&self, offset: u64, len: u32) -> Result<(), TrimError> {
		self.device.trim(offset, len).await
	}
	async fn write_zeroes(&self, offset: u64, len: u32, flags: ZeroFlags) -> Result<(), WriteZeroesError> {
		self.device.write_zeroes(offset, len, flags).await
	}
	async fn close(&self, clean: bool) {
		self.inner.release(&self.key, clean, &self.device);
	}
}

//! Export names and their lookup.

use std::{
	fmt,
	path::{Path, PathBuf},
	sync::Arc,
};

use async_trait::async_trait;
use nbdserver::*;

use super::{
	net, platform,
	session::{Connection, SessionKey, Teardown},
	sessions::{Inner, NbdSessions},
};
use crate::datadir::{HOME_IMG, Revision};

// ###############################################################
// # CONSTANTS

/// What flushes do on the overlays of user sessions: nothing, the fastest (a guest's `fsync` costs no
/// sync of the server's storage). If the server loses power, the overlays lose their latest writes,
/// but the guests lose their root disk then and have to reboot anyway.
const OVERLAY_SYNC_MODE: CowSyncMode = CowSyncMode::Volatile;

// ###############################################################

/// A parsed export name.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) enum Export {
	User(Revision),
	Admin,
	Home(String),
}

/// Parse an export name: `user/<rev>/guestdisk.img`, `admin/guestdisk.img` or `home/<user>.img`.
fn parse_export(name: &str) -> Option<Export> {
	match name.split('/').collect::<Vec<_>>()[..] {
		["user", rev, "guestdisk.img"] => Some(Export::User(rev.parse().ok()?)),
		["admin", "guestdisk.img"] => Some(Export::Admin),
		["home", file] => {
			let user = file.strip_suffix(".img")?;
			(!user.is_empty() && !user.starts_with('.')).then(|| Export::Home(user.to_owned()))
		},
		_ => None,
	}
}

/// The export name, as parsed by [`parse_export`].
impl fmt::Display for Export {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		match self {
			Self::User(rev) => write!(f, "user/{rev}/guestdisk.img"),
			Self::Admin => write!(f, "admin/guestdisk.img"),
			Self::Home(user) => write!(f, "home/{user}.img"),
		}
	}
}

// ###############################################################

#[async_trait]
impl NbdExportRegistry for NbdSessions {
	async fn lookup(&self, name: &str, client: &ClientInfo) -> Result<Box<dyn NbdExportHandle>, LookupError> {
		let store = &self.0.store;
		let export = parse_export(name).ok_or(LookupError::Unknown)?;
		let image = match &export {
			Export::User(rev) => store.image(*rev),
			// a session works on the pending image, which is created from the latest revision on demand
			Export::Admin if store.has_pending() => store.pending_image(),
			Export::Admin => store.source(store.latest().map_err(platform)?.ok_or(LookupError::Unknown)?),
			Export::Home(user) => self.0.dir.user(user).join(HOME_IMG),
		};
		// the size of the image is the size of every device that is opened on it (see `open`)
		let size = image_size(&image)?;
		let info = match &export {
			Export::User(_) => ExportInfo::file(size, true).with_overlay(OVERLAY_SYNC_MODE),
			Export::Admin | Export::Home(_) => ExportInfo::file(size, false),
		};
		Ok(Box::new(ExportHandle {
			inner: self.0.clone(),
			name: name.to_owned(),
			client: *client,
			export,
			image,
			info,
		}))
	}
}

// ###############################################################

/// Size of the image at `path`; unknown export if there is none.
fn image_size(path: &Path) -> Result<u64, LookupError> {
	match std::fs::metadata(path) {
		Ok(meta) if meta.is_file() => Ok(meta.len()),
		Ok(_) => Err(LookupError::Unknown),
		Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(LookupError::Unknown),
		Err(e) => Err(platform(e)),
	}
}

// ###############################################################

/// An export that was looked up; opening it joins or starts its session.
struct ExportHandle {
	inner: Arc<Inner>,
	name: String,
	client: ClientInfo,
	export: Export,
	/// The image the export is served from (for admin without pending image: the one it is created from).
	image: PathBuf,
	info: ExportInfo,
}

#[async_trait]
impl NbdExportHandle for ExportHandle {
	fn info(&self) -> ExportInfo {
		self.info
	}

	async fn open(self: Box<Self>) -> Result<Arc<dyn NbdBlockDevice>, LookupError> {
		let Self {
			inner,
			name,
			client,
			export,
			image,
			..
		} = *self;
		// the image may have vanished since the lookup (e.g. revision deleted)
		image_size(&image)?;
		let mac = net::neighbor_mac(client.peer.ip()).map_err(platform)?;
		let mac = mac.ok_or_else(|| LookupError::Platform(format!("no MAC address known for {}", client.peer.ip())))?;
		if let Export::User(rev) = &export {
			inner.delete_other_overlays(*rev, &mac);
		}
		let key = SessionKey::new(export.clone(), &mac);
		let device = inner.attach(&key, &mac, || match &export {
			Export::User(rev) => {
				let overlay = inner.dir.overlay(*rev, &mac);
				std::fs::create_dir_all(overlay.parent().unwrap())?;
				let base = FileDevice::open(&image, true)?;
				let base_info = base.info();
				let device = CowDevice::open(base, base_info, &overlay, OVERLAY_SYNC_MODE)?;
				Ok((Arc::new(device) as Arc<dyn NbdBlockDevice>, Teardown::DeleteOverlay(overlay)))
			},
			Export::Admin => {
				let pending = inner.store.ensure_pending()?;
				Ok((Arc::new(FileDevice::open(&pending, false)?), Teardown::Commit))
			},
			Export::Home(_) => Ok((Arc::new(FileDevice::open(&image, false)?), Teardown::Nothing)),
		})?;
		tracing::info!(export = %name, %mac, "client connected");
		Ok(Arc::new(Connection { inner, key, device }))
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn display_is_the_parsed_name() {
		for name in ["user/3/guestdisk.img", "admin/guestdisk.img", "home/alice.img"] {
			assert_eq!(parse_export(name).unwrap().to_string(), name);
		}
	}

	#[test]
	fn only_overlays_belong_to_a_client() {
		assert_eq!(SessionKey::new(Export::User(3), "aa").to_string(), "user/3/guestdisk.img of aa");
		assert_eq!(SessionKey::new(Export::Admin, "aa").to_string(), "admin/guestdisk.img");
		assert_eq!(SessionKey::new(Export::Home("alice".into()), "aa").to_string(), "home/alice.img");
	}
}

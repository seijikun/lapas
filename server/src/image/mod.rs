//! Guestdisk revisions: immutable published revisions plus at most one writable `pending` image.

mod finalize;

use std::{
	fs,
	path::PathBuf,
	time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail, ensure};
pub use finalize::{NETBOOT_DIR, spawn_chroot};
use semver::Version;
use serde::{Deserialize, Serialize};

use crate::datadir::{DataDir, GUESTDISK_IMG, GUESTDISK_META, Revision};

// ###############################################################
// # CONSTANTS

/// Filesystem UUID of every guestdisk; the guest's root filesystem is found by it.
pub const GUEST_FS_UUID: &str = "16d4a517-bf5d-45f3-8fd3-92f1edcb613e";

// ###############################################################

/// Content of `guestdisk.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RevisionMeta {
	/// Assigned on commit; 0 while pending.
	pub revision: Revision,
	/// Revision the image was copied from.
	pub parent: Option<Revision>,
	/// Version of lapas that finalized the revision.
	pub lapas_version: String,
	/// Unix timestamp of the commit.
	pub committed: u64,
}

/// Published guestdisk revisions and the pending image of a data folder.
#[derive(Debug, Clone)]
pub struct ImageStore {
	dir: DataDir,
}

impl ImageStore {
	/// The image store of the data folder `dir`.
	pub fn new(dir: DataDir) -> Self {
		Self { dir }
	}

	/// The data folder the store lives in.
	pub fn datadir(&self) -> &DataDir {
		&self.dir
	}

	/// Published revisions in ascending order.
	pub fn revisions(&self) -> Result<Vec<Revision>> {
		let mut revisions: Vec<Revision> = fs::read_dir(self.dir.images())?
			.filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
			.collect();
		revisions.sort_unstable();
		Ok(revisions)
	}

	/// The newest published revision, if any.
	pub fn latest(&self) -> Result<Option<Revision>> {
		Ok(self.revisions()?.pop())
	}

	/// Guestdisk image of the published revision `rev`.
	pub fn image(&self, rev: Revision) -> PathBuf {
		self.dir.revision(rev).join(GUESTDISK_IMG)
	}

	/// Guestdisk image of the pending revision (it may not exist).
	pub fn pending_image(&self) -> PathBuf {
		self.dir.pending().join(GUESTDISK_IMG)
	}

	/// Whether a pending image exists.
	pub fn has_pending(&self) -> bool {
		self.pending_image().is_file()
	}

	/// Metadata of the published revision `rev`.
	pub fn meta(&self, rev: Revision) -> Result<RevisionMeta> {
		read_meta(&self.dir.revision(rev).join(GUESTDISK_META))
	}

	/// Create an empty, sparse pending image (initial setup).
	pub fn create_empty_pending(&self, size: u64) -> Result<PathBuf> {
		ensure!(!self.has_pending(), "a pending image already exists");
		fs::create_dir_all(self.dir.pending())?;
		let image = self.pending_image();
		fs::File::create_new(&image)?.set_len(size)?;
		write_meta(&self.dir.pending().join(GUESTDISK_META), &RevisionMeta::default())?;
		Ok(image)
	}

	/// Return the pending image, creating it as reflink copy of the latest revision if there is none.
	pub fn ensure_pending(&self) -> Result<PathBuf> {
		if self.has_pending() {
			return Ok(self.pending_image());
		}
		let Some(latest) = self.latest()? else { bail!("there is no published revision to start from") };
		// copy into a temporary folder first: an existing `pending` folder always holds a complete image
		let staging = self.dir.images().join(".pending-staging");
		let _ = fs::remove_dir_all(&staging);
		fs::create_dir_all(&staging)?;
		fsutil::reflink(&self.image(latest), &staging.join(GUESTDISK_IMG)).context("reflink copy of the latest revision")?;
		write_meta(&staging.join(GUESTDISK_META), &RevisionMeta {
			parent: Some(latest),
			..Default::default()
		})?;
		fs::rename(&staging, self.dir.pending())?;
		tracing::info!(parent = latest, "created pending image");
		Ok(self.pending_image())
	}

	/// If an older lapas version finalized the latest revision, finalize a copy of it again and publish
	/// that as new revision, so the guest gets this version's files. Skipped while a pending image
	/// exists: it may hold unfinished admin work.
	pub async fn refinalize_outdated(&self) -> Result<Option<Revision>> {
		let Some(latest) = self.latest()? else { return Ok(None) };
		let finalized_by = self.meta(latest)?.lapas_version;
		let current = Version::parse(env!("CARGO_PKG_VERSION"))?;
		if Version::parse(&finalized_by).is_ok_and(|v| v >= current) {
			return Ok(None);
		}
		if self.has_pending() {
			tracing::warn!(
				revision = latest,
				%finalized_by,
				"the latest revision was finalized by an older lapas version, but a pending image exists: \
				 committing it (lapas image commit) finalizes it with this version"
			);
			return Ok(None);
		}
		tracing::info!(revision = latest, %finalized_by, "the latest revision was finalized by an older lapas version, finalizing it again");
		self.ensure_pending()?;
		self.commit_pending().await.map(Some).inspect_err(|_| {
			// the copy holds no admin work: drop it, so the next attempt starts from the latest revision again
			let _ = fs::remove_dir_all(self.dir.pending());
		})
	}

	/// Finalize the pending image and publish it as new revision.
	pub async fn commit_pending(&self) -> Result<Revision> {
		ensure!(self.has_pending(), "there is no pending image");
		finalize::prepare(&self.dir, &self.pending_image())
			.await
			.context("preparing the pending image")?;
		finalize::sanitize(&self.dir, &self.pending_image())
			.await
			.context("applying the .keep rules")?;

		let rev = self.allocate_revision()?;
		let meta_path = self.dir.pending().join(GUESTDISK_META);
		let mut meta = read_meta(&meta_path).unwrap_or_default();
		meta.revision = rev;
		meta.lapas_version = env!("CARGO_PKG_VERSION").into();
		meta.committed = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
		write_meta(&meta_path, &meta)?;
		fs::rename(self.dir.pending(), self.dir.revision(rev))?;
		fs::File::open(self.dir.images())?.sync_all()?;
		tracing::info!(revision = rev, "published new guestdisk revision");
		Ok(rev)
	}

	/// Next revision number. Numbers are never reused, even after deleting the newest revision:
	/// client overlays are bound to the revision number.
	fn allocate_revision(&self) -> Result<Revision> {
		let counter = self.dir.images().join(".next-revision");
		let stored = fs::read_to_string(&counter).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(1);
		let rev = stored.max(self.latest()?.map_or(1, |l| l + 1));
		write_atomic(&counter, format!("{}\n", rev + 1).as_bytes())?;
		Ok(rev)
	}
}

/// Read a `guestdisk.json`.
fn read_meta(path: &std::path::Path) -> Result<RevisionMeta> {
	Ok(serde_json::from_slice(
		&fs::read(path).with_context(|| format!("reading {}", path.display()))?,
	)?)
}

/// Write a `guestdisk.json` atomically.
fn write_meta(path: &std::path::Path, meta: &RevisionMeta) -> Result<()> {
	write_atomic(path, &serde_json::to_vec_pretty(meta)?)
}

/// Replace `path` with `data` via a synced temporary file and a rename.
fn write_atomic(path: &std::path::Path, data: &[u8]) -> Result<()> {
	let tmp = path.with_extension("tmp");
	fs::write(&tmp, data)?;
	fs::File::open(&tmp)?.sync_all()?;
	fs::rename(&tmp, path).with_context(|| format!("writing {}", path.display()))
}

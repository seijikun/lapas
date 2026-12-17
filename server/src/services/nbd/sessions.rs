//! The session manager: which sessions exist, joining and leaving them, and cleanup of what
//! sessions leave behind.

use std::{
	collections::{HashMap, HashSet},
	path::Path,
	sync::{
		Arc, Mutex,
		atomic::{AtomicBool, Ordering},
	},
	time::Duration,
};

use anyhow::{Result, bail, ensure};
use nbdserver::*;

use super::{
	export::Export,
	platform,
	session::{Session, SessionKey, Teardown},
};
use crate::{
	datadir::{DataDir, HOME_IMG, Revision},
	image::ImageStore,
};

// ###############################################################

/// The NBD sessions; shared with the API, which needs to know what is in use.
#[derive(Clone)]
pub struct NbdSessions(pub(super) Arc<Inner>);

impl NbdSessions {
	/// No sessions yet.
	pub fn new(dir: DataDir, store: ImageStore) -> Self {
		Self(Arc::new(Inner {
			dir,
			store,
			sessions: Default::default(),
			admin_locked: AtomicBool::new(false),
		}))
	}

	/// Lock the pending image for work outside of an admin guest session.
	pub fn lock_admin(&self) -> Result<AdminLock> {
		let sessions = self.0.sessions.lock().unwrap();
		ensure!(!sessions.contains_key(&SessionKey::PENDING), "an admin guest session is running");
		ensure!(!self.0.admin_locked.swap(true, Ordering::SeqCst), "the pending image is in use (shell or commit)");
		Ok(AdminLock(self.0.clone()))
	}

	/// Check whether an admin session (guest, shell or commit) currently works on the pending image.
	pub fn admin_active(&self) -> bool {
		let sessions = self.0.sessions.lock().unwrap();
		sessions.contains_key(&SessionKey::PENDING) || self.0.admin_locked.load(Ordering::SeqCst)
	}

	/// Revisions booted by clients right now.
	pub fn revisions_in_use(&self) -> HashSet<Revision> {
		let sessions = self.0.sessions.lock().unwrap();
		sessions
			.keys()
			.filter_map(|k| match k.export {
				Export::User(rev) => Some(rev),
				_ => None,
			})
			.collect()
	}

	/// Users whose home disk is attached right now.
	pub fn users_online(&self) -> HashSet<String> {
		let sessions = self.0.sessions.lock().unwrap();
		sessions
			.keys()
			.filter_map(|k| match &k.export {
				Export::Home(user) => Some(user.clone()),
				_ => None,
			})
			.collect()
	}

	/// Delete a revision and its overlays. Refused while clients use it, for the only revision, and for
	/// the one the pending image was copied from (committing it would publish the deleted state again).
	pub fn delete_revision(&self, rev: Revision) -> Result<()> {
		let path = {
			// no client can start booting the revision while it is moved away
			let sessions = self.0.sessions.lock().unwrap();
			let store = &self.0.store;
			ensure!(store.revisions()?.contains(&rev), "revision {rev} does not exist");
			ensure!(store.revisions()?.len() > 1, "revision {rev} is the only one");
			if sessions.keys().any(|k| k.export == Export::User(rev)) {
				bail!("revision {rev} is booted by clients");
			}
			if store.pending_parent()? == Some(rev) {
				bail!("a pending image was copied from revision {rev}: commit or discard it (lapas image commit / discard) first");
			}
			let trash = self.0.dir.tmp().join(format!("deleted-revision-{rev}"));
			std::fs::rename(self.0.dir.revision(rev), &trash)?;
			trash
		};
		std::fs::remove_dir_all(path)?;
		let _ = std::fs::remove_dir_all(self.0.dir.overlays().join(rev.to_string()));
		tracing::info!(revision = rev, "deleted revision");
		Ok(())
	}

	/// Delete a user, refused while their home disk is attached.
	pub fn delete_user(&self, name: &str) -> Result<()> {
		let sessions = self.0.sessions.lock().unwrap();
		ensure_offline(&sessions, name)?;
		let dir = self.0.dir.user(name);
		let trash = self.0.dir.tmp().join(format!("deleted-user-{name}"));
		std::fs::rename(&dir, &trash)?;
		drop(sessions);
		std::fs::remove_dir_all(trash)?;
		Ok(())
	}

	/// Move `fresh` over the home disk of user `name`, refused while it is attached.
	pub fn replace_home(&self, name: &str, fresh: &Path) -> Result<()> {
		let sessions = self.0.sessions.lock().unwrap();
		ensure_offline(&sessions, name)?;
		std::fs::rename(fresh, self.0.dir.user(name).join(HOME_IMG))?;
		Ok(())
	}
}

/// Fail if the home disk of user `name` is attached.
fn ensure_offline(sessions: &HashMap<SessionKey, Session>, name: &str) -> Result<()> {
	let online = sessions.keys().any(|k| matches!(&k.export, Export::Home(user) if user == name));
	ensure!(!online, "{name} is logged in");
	Ok(())
}

// ###############################################################

/// Shared state of [`NbdSessions`].
pub(super) struct Inner {
	pub(super) dir: DataDir,
	pub(super) store: ImageStore,
	sessions: Mutex<HashMap<SessionKey, Session>>,
	/// The pending image is held outside of NBD (shell or commit via API). Only changed while
	/// holding `sessions`, so it and the admin session exclude each other.
	admin_locked: AtomicBool,
}

impl Inner {
	/// Start the session `key` for client `mac`. The NBD server opens an export only once per
	/// client, so an existing session belongs to another client or is still being finalized.
	pub(super) fn attach(
		&self, key: &SessionKey, mac: &str, create: impl FnOnce() -> Result<(Arc<dyn NbdBlockDevice>, Teardown)>,
	) -> Result<Arc<dyn NbdBlockDevice>, LookupError> {
		let mut sessions = self.sessions.lock().unwrap();
		if *key == SessionKey::PENDING && self.admin_locked.load(Ordering::SeqCst) {
			return Err(LookupError::Policy("the pending image is in use (shell or commit)".into()));
		}
		if let Some(session) = sessions.get_mut(key) {
			if session.closing {
				return Err(LookupError::Policy(format!("{key} is being finalized")));
			}
			return Err(LookupError::Policy(format!("{key} is in use by {}", session.mac)));
		}
		let (device, teardown) = create().map_err(platform)?;
		let session = Session {
			mac: mac.to_owned(),
			closing: false,
			teardown,
		};
		sessions.insert(key.clone(), session);
		Ok(device)
	}

	/// The client's last connection to session `key`, using `device`, ended; `clean` if all of them
	/// ended cleanly.
	pub(super) fn release(self: &Arc<Self>, key: &SessionKey, clean: bool, device: &Arc<dyn NbdBlockDevice>) {
		let mut sessions = self.sessions.lock().unwrap();
		let Some(session) = sessions.get_mut(key) else { return };
		if !clean {
			tracing::warn!(session = %key, "client disconnected uncleanly, keeping its data");
			sessions.remove(key);
			return;
		}
		tracing::info!(session = %key, "client disconnected");
		match session.teardown.clone() {
			Teardown::DeleteOverlay(overlay) => {
				sessions.remove(key);
				let _ = std::fs::remove_file(overlay);
			},
			Teardown::Nothing => drop(sessions.remove(key)),
			Teardown::Commit => {
				session.closing = true;
				let (this, key, device) = (self.clone(), key.clone(), device.clone());
				tokio::spawn(async move {
					let result = match device.flush().await {
						Ok(()) => this.store.commit_pending().await,
						Err(e) => Err(e.into()),
					};
					if let Err(e) = result {
						tracing::error!(
							error = format!("{e:#}"),
							"publishing the admin session failed, the image stays pending"
						);
					}
					this.sessions.lock().unwrap().remove(&key);
				});
			},
		}
	}

	/// Overlays of `mac` for other revisions are stale: the client booted another revision.
	pub(super) fn delete_other_overlays(&self, rev: Revision, mac: &str) {
		let sessions = self.sessions.lock().unwrap();
		let Ok(entries) = std::fs::read_dir(self.dir.overlays()) else { return };
		for other in entries
			.filter_map(|e| e.ok()?.file_name().to_str()?.parse::<Revision>().ok())
			.filter(|r| *r != rev)
		{
			if !sessions.contains_key(&SessionKey::overlay(other, mac)) {
				let _ = std::fs::remove_file(self.dir.overlay(other, mac));
			}
		}
	}

	/// Delete overlays without session that weren't written to for `ttl`, or whose revision is gone.
	pub(super) fn collect_overlays(&self, ttl: Duration) -> Result<()> {
		for rev_dir in std::fs::read_dir(self.dir.overlays())? {
			let rev_dir = rev_dir?.path();
			let rev = rev_dir.file_name().and_then(|n| n.to_str()?.parse::<Revision>().ok());
			let revision_exists = rev.is_some_and(|rev| self.store.image(rev).is_file());
			for overlay in std::fs::read_dir(&rev_dir)? {
				let overlay = overlay?.path();
				let mac = overlay.file_stem().and_then(|m| m.to_str()).unwrap_or_default();
				let active = rev.is_some_and(|rev| self.sessions.lock().unwrap().contains_key(&SessionKey::overlay(rev, mac)));
				let age = overlay.metadata()?.modified()?.elapsed().unwrap_or_default();
				if !active && (!revision_exists || age > ttl) {
					tracing::info!(overlay = %overlay.display(), "deleting orphaned overlay");
					std::fs::remove_file(&overlay)?;
				}
			}
			let _ = std::fs::remove_dir(&rev_dir); // only succeeds once empty
		}
		Ok(())
	}
}

// ###############################################################

/// Exclusive access to the pending image, released on drop.
pub struct AdminLock(Arc<Inner>);

impl Drop for AdminLock {
	fn drop(&mut self) {
		let _sessions = self.0.sessions.lock().unwrap();
		self.0.admin_locked.store(false, Ordering::SeqCst);
	}
}

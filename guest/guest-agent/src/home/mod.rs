//! Player homes, owned by the agent's daemon. Works like systemd-homed:
//! - `pam_lapas.so` (crate `pam-lapas`) calls `io.lapas.Homes.AcquireHome` when a session opens. The
//!   daemon mounts the home (see [`mount`]) unless it is mounted already, and returns a reference: the
//!   write end of the home's FIFO (`/run/lapas/homes/<user>.ref`). The module keeps it in the PAM handle
//!   until the session closes (or the login process dies).
//! - The daemon holds the read end. Once all write ends are closed, it sees a hangup: the home is
//!   unreferenced. It tries to unmount the home right away, and again every [`RETRY`] while the
//!   home stays unreferenced (processes outlive their sessions and keep the home busy). A new
//!   reference stops the retries.
//! - At system shutdown, the daemon unmounts all homes and disconnects their home disks (its unit is
//!   ordered after the user sessions and before the network). When only the daemon restarts, the homes
//!   stay; the new daemon adopts them.

mod mount;

use std::{
	collections::HashMap,
	os::fd::OwnedFd,
	path::{Path, PathBuf},
	sync::{Arc, RwLock},
	time::Duration,
};

use anyhow::{Context, Result};
use fsutil::fifo;
use tokio::{
	io::{Interest, unix::AsyncFd},
	sync::Mutex,
};
use userdb_varlink::Records;
use zlink::{interface, introspect};

use crate::boot::Boot;

// ###############################################################
// # CONSTANTS

/// The varlink socket of `io.lapas.Homes` (root only).
const SOCKET: &str = "/run/lapas/io.lapas.Homes";
/// Pause between attempts to unmount an unreferenced home that is still in use (as systemd-homed).
const RETRY: Duration = Duration::from_secs(15);

// ###############################################################

/// The players' homes; shared by the varlink service and the watchers.
pub struct Homes {
	boot: Boot,
	/// The players (from the daemon's userdb records).
	records: Arc<RwLock<Records>>,
	/// Read ends of the reference FIFOs of all mounted homes. Locked while a home is mounted or
	/// unmounted, so the watchers never take apart a home that is referenced meanwhile.
	references: Mutex<HashMap<String, Arc<AsyncFd<OwnedFd>>>>,
}

impl Homes {
	/// Adopts the homes mounted by an earlier instance of the daemon.
	pub async fn new(boot: Boot, records: Arc<RwLock<Records>>) -> Result<Arc<Self>> {
		let this = Arc::new(Self {
			boot,
			records,
			references: Default::default(),
		});
		let mut references = this.references.lock().await;
		for user in mount::mounted_homes()? {
			tracing::info!(user, "adopting mounted home");
			this.watch_reference_fifo(&mut references, &user)?;
		}
		drop(references);
		Ok(this)
	}

	/// Mount the home of `user` (if needed) and return a reference to it.
	async fn acquire_home(self: &Arc<Self>, user: &str) -> Result<Option<OwnedFd>> {
		let uid = self.records.read().unwrap().users.iter().find(|u| u.name == user).map(|u| u.uid);
		let Some(uid) = uid else { return Ok(None) };
		let mut references = self.references.lock().await;
		// watched before mounting: if mounting fails halfway, nothing references the home, and the
		// watcher takes apart what was mounted
		if !references.contains_key(user) {
			self.watch_reference_fifo(&mut references, user)?;
		}
		mount::mount_home(&self.boot, user, uid).await?;
		// handed out while holding the lock: a watcher sees it before its next unmount attempt
		Ok(Some(open_new_reference(&reference_fifo_path(user))?))
	}

	/// Open the reference FIFO of `user` (created if needed) and watch it.
	fn watch_reference_fifo(self: &Arc<Self>, references: &mut HashMap<String, Arc<AsyncFd<OwnedFd>>>, user: &str) -> Result<()> {
		let read = Arc::new(open_reference_reader(&reference_fifo_path(user))?);
		references.insert(user.to_owned(), read.clone());
		tokio::spawn(self.clone().unmount_when_unreferenced(user.to_owned(), read));
		Ok(())
	}

	/// Unmount the home of `user` whenever it stays unreferenced; ends once it is unmounted.
	async fn unmount_when_unreferenced(self: Arc<Self>, user: String, read: Arc<AsyncFd<OwnedFd>>) {
		loop {
			// until the last reference is gone
			loop {
				let Ok(mut ready) = read.readable().await else { return };
				if !is_referenced(&read) {
					break;
				}
				ready.clear_ready();
			}
			loop {
				let mut references = self.references.lock().await;
				if is_referenced(&read) {
					break;
				}
				match mount::unmount_home(&user).await {
					Ok(()) => {
						references.remove(&user);
						let _ = std::fs::remove_file(reference_fifo_path(&user));
						return;
					},
					Err(e) => tracing::debug!(user, error = format!("{e:#}"), "home still in use"),
				}
				drop(references);
				tokio::time::sleep(RETRY).await;
			}
		}
	}

	/// Unmount all homes and disconnect their home disks (system shutdown).
	pub async fn release_all_homes(&self) {
		let mut references = self.references.lock().await;
		for user in references.keys() {
			if let Err(e) = mount::unmount_home(user).await {
				tracing::error!(user, error = format!("{e:#}"), "unmounting the home failed");
			}
		}
		references.clear();
	}
}

/// The read end of the reference FIFO `path` (see [`fsutil::fifo`]), registered with tokio.
fn open_reference_reader(path: &Path) -> Result<AsyncFd<OwnedFd>> {
	let reader = fifo::open_fifo_read_end(path).with_context(|| format!("opening {}", path.display()))?;
	// SAFETY: an OwnedFd always returns the fd it owns, and keeps it open until dropped
	Ok(unsafe { AsyncFd::register_with_interest(reader, Interest::READABLE) }.map_err(|e| e.into_parts().1)?)
}

/// A new reference: a write end of the reference FIFO `path`.
fn open_new_reference(path: &Path) -> Result<OwnedFd> {
	fifo::open_fifo_write_end(path).with_context(|| format!("opening {}", path.display()))
}

/// Whether the home of the reference FIFO `read` is referenced.
fn is_referenced(read: &AsyncFd<OwnedFd>) -> bool {
	fifo::fifo_has_writers(read.get_ref()).unwrap_or(true)
}

/// The reference FIFO of `user`'s home.
fn reference_fifo_path(user: &str) -> PathBuf {
	Path::new(mount::STATE).join(format!("{user}.ref"))
}

// ###############################################################

/// Bind the `io.lapas.Homes` socket. Once this returns, clients can connect; the returned future serves
/// them until an error occurs.
pub fn serve_homes_interface(homes: Arc<Homes>) -> Result<impl Future<Output = zlink::Result<()>>> {
	std::fs::create_dir_all(mount::STATE)?;
	let _ = std::fs::remove_file(SOCKET);
	let listener = zlink::tokio::unix::bind(SOCKET)?;
	std::fs::set_permissions(SOCKET, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
	tracing::info!(socket = SOCKET, "serving homes");
	let service = HomesService { homes: Interface(homes) };
	Ok(zlink::Server::new(listener, service).run())
}

/// The varlink service: `io.lapas.Homes`, plus the standard `org.varlink.service`.
#[derive(zlink::Service)]
#[zlink(vendor = "LAPAS", product = "guest-agent", version = "1")]
struct HomesService {
	homes: Interface,
}

/// The `io.lapas.Homes` interface.
struct Interface(Arc<Homes>);

/// Errors of `io.lapas.Homes`.
#[derive(Debug, Clone, PartialEq, zlink::ReplyError, introspect::ReplyError)]
#[zlink(interface = "io.lapas.Homes")]
enum HomesError {
	/// The user is not a player (e.g. a local user): there is no home to mount.
	NoSuchPlayer,
	/// Mounting the home failed.
	Failed { message: String },
}

#[interface("io.lapas.Homes")]
impl Interface {
	/// Mount the home of player `userName` (unless mounted) and return a reference to it, which keeps
	/// it mounted while open: the only file descriptor sent with the (empty) reply.
	#[zlink(return_fds)]
	async fn acquire_home(&self, #[zlink(rename = "userName")] user_name: String) -> (Result<(), HomesError>, Vec<OwnedFd>) {
		match self.0.acquire_home(&user_name).await {
			Ok(Some(reference)) => (Ok(()), vec![reference]),
			Ok(None) => (Err(HomesError::NoSuchPlayer), Vec::new()),
			Err(e) => {
				let message = format!("{e:#}");
				tracing::error!(user = user_name, error = message, "mounting the home failed");
				(Err(HomesError::Failed { message }), Vec::new())
			},
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// The watcher wakes up whenever the last reference is closed (the counting itself is tested in
	/// `fsutil::fifo`).
	#[tokio::test]
	async fn watcher_wakes_up_without_references() {
		let dir = std::env::temp_dir().join(format!("lapas-home-ref-test-{}", std::process::id()));
		let _ = std::fs::remove_dir_all(&dir);
		std::fs::create_dir(&dir).unwrap();
		let path = dir.join("player.ref");
		let wakes_up = async |read: &AsyncFd<OwnedFd>| {
			let ready = tokio::time::timeout(Duration::from_secs(1), read.readable()).await;
			ready.expect("no wakeup").unwrap().clear_ready();
		};

		let read = open_reference_reader(&path).unwrap();
		let (first, second) = (open_new_reference(&path).unwrap(), open_new_reference(&path).unwrap());
		drop(first);
		assert!(is_referenced(&read));
		drop(second);
		wakes_up(&read).await;
		assert!(!is_referenced(&read));

		// again for a later reference
		let again = open_new_reference(&path).unwrap();
		assert!(is_referenced(&read));
		drop(again);
		wakes_up(&read).await;
		assert!(!is_referenced(&read));
		std::fs::remove_dir_all(&dir).unwrap();
	}
}

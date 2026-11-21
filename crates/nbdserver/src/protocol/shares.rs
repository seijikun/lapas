//! Multi-connection: all connections of a client (by IP address) to the same export share the
//! device the first of them opened. It is closed once, when the last of them ended.

use std::{
	collections::HashMap,
	net::IpAddr,
	sync::{Arc, Mutex},
};

use tokio::sync::Mutex as AsyncMutex;

use super::handshake::Device;
use crate::{ExportInfo, LookupError};

// ###############################################################

/// A client and the name of an export.
type Key = (IpAddr, String);

/// The exports clients have open, shared by all connections of a client to the same export.
#[derive(Default)]
pub(crate) struct Shares(Mutex<HashMap<Key, Arc<Slot>>>);

impl Shares {
	/// Info of export `name` if `client` has it open.
	pub(crate) async fn info(&self, client: IpAddr, name: &str) -> Option<ExportInfo> {
		let slot = self.0.lock().unwrap().get(&(client, name.to_owned())).cloned()?;
		let state = slot.0.lock().await;
		state.open.as_ref().map(|open| open.info)
	}

	/// Join the share of `client` for export `name`. If there is none, the export is opened with
	/// `open`; concurrent joins of the same share wait for it.
	pub(crate) async fn join(
		self: &Arc<Self>, client: IpAddr, name: &str, open: impl AsyncFnOnce() -> Result<(ExportInfo, Device), LookupError>,
	) -> Result<Member, LookupError> {
		let key = (client, name.to_owned());
		let mut open = Some(open);
		loop {
			let slot = self.0.lock().unwrap().entry(key.clone()).or_default().clone();
			let mut state = slot.0.lock().await;
			if state.removed {
				continue; // ended while we waited for it
			}
			let (info, device) = match &mut state.open {
				Some(shared) => {
					shared.connections += 1;
					(shared.info, shared.device.clone())
				},
				None => match (open.take().expect("only opened once"))().await {
					Ok((info, device)) => {
						state.open = Some(Open {
							info,
							device: device.clone(),
							connections: 1,
							clean: true,
						});
						(info, device)
					},
					Err(e) => {
						state.removed = true;
						self.remove(&key, &slot);
						return Err(e);
					},
				},
			};
			drop(state);
			return Ok(Member {
				shares: self.clone(),
				key,
				slot,
				info,
				device,
			});
		}
	}

	/// Forget `slot`, unless it was replaced already.
	fn remove(&self, key: &Key, slot: &Arc<Slot>) {
		let mut slots = self.0.lock().unwrap();
		if slots.get(key).is_some_and(|s| Arc::ptr_eq(s, slot)) {
			slots.remove(key);
		}
	}
}

// ###############################################################

/// One client's use of one export. Locked while the export is opened or closed, so the
/// connections of a client never open it twice.
#[derive(Default)]
struct Slot(AsyncMutex<SlotState>);

#[derive(Default)]
struct SlotState {
	open: Option<Open>,
	/// The slot ended and was removed from [`Shares`]; joins have to use a new one.
	removed: bool,
}

// ###############################################################

/// An opened export and the connections using it.
struct Open {
	info: ExportInfo,
	device: Device,
	connections: usize,
	/// Whether all connections that ended so far ended cleanly.
	clean: bool,
}

// ###############################################################

/// A connection's use of a share; ended with [`leave`](Self::leave).
pub(crate) struct Member {
	shares: Arc<Shares>,
	key: Key,
	slot: Arc<Slot>,
	/// Info of the shared export.
	pub(crate) info: ExportInfo,
	/// The shared device.
	pub(crate) device: Device,
}

impl Member {
	/// The connection ended. The last one to leave closes the device; cleanly if all connections
	/// ended cleanly.
	pub(crate) async fn leave(self, clean: bool) {
		let mut state = self.slot.0.lock().await;
		let shared = state.open.as_mut().expect("a joined slot is open");
		shared.connections -= 1;
		shared.clean &= clean;
		if shared.connections > 0 {
			return;
		}
		let shared = state.open.take().unwrap();
		// still holding the slot: connections arriving meanwhile wait until the device is closed
		shared.device.close(shared.clean).await;
		state.removed = true;
		self.shares.remove(&self.key, &self.slot);
	}
}

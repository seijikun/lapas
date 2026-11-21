//! `lapas forwarding`: internet access of the internal network.

use anyhow::Result;

use super::OnOff;
use crate::api::{
	self,
	proto::{Empty, Forwarding},
};

// ###############################################################

/// Show or switch internet forwarding of the running server.
pub async fn run(state: Option<OnOff>) -> Result<()> {
	let mut api = api::connect_local().await?;
	let state = match state {
		None => api.get_forwarding(Empty {}).await,
		Some(state) => {
			let enabled = matches!(state, OnOff::On);
			api.set_forwarding(Forwarding { enabled }).await
		},
	};
	let enabled = state.map_err(api::error)?.into_inner().enabled;
	println!("internet forwarding is {}", if enabled { "on" } else { "off" });
	Ok(())
}

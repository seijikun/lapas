//! The daemon (systemd service): serves the players as userdb records, refreshed from the server every
//! few seconds, and owns the players' homes (see [`crate::home`]). In admin mode the players are served
//! too, but locked: they exist (e.g. as file owners), but may not log in.

use std::{
	sync::{Arc, RwLock},
	time::Duration,
};

use anyhow::{Context, Result};
use tokio::signal::unix::{SignalKind, signal};
use userdb_varlink::{Records, User};

use crate::{
	boot::{Boot, Mode},
	home::{self, Homes},
};

// ###############################################################
// # CONSTANTS

pub const SERVICE: &str = "io.lapas.Players";
const REFRESH: Duration = Duration::from_secs(10);
/// Retry interval while the user database was never fetched yet (the service is still starting).
const WARMUP_RETRY: Duration = Duration::from_secs(2);

// ###############################################################

pub async fn run(boot: Boot) -> Result<()> {
	let records = Arc::new(RwLock::new(Records::default()));
	let mut api = crate::api::client(boot.api)?;

	// warm the cache before serving anything: an empty cache would answer "no such user" to every login
	let mut warned = false;
	while let Err(e) = refresh(&mut api, &records, boot.mode, &mut false).await {
		if !std::mem::replace(&mut warned, true) {
			tracing::warn!(error = format!("{e:#}"), "fetching the user database failed, retrying");
		}
		tokio::time::sleep(WARMUP_RETRY).await;
	}
	tracing::info!(players = records.read().unwrap().users.len(), "user database fetched");

	let refreshed = records.clone();
	tokio::spawn(async move {
		let mut failing = false;
		loop {
			tokio::time::sleep(REFRESH).await;
			// keep serving the last known players
			if let Err(e) = refresh(&mut api, &refreshed, boot.mode, &mut failing).await
				&& !std::mem::replace(&mut failing, true)
			{
				tracing::warn!(error = format!("{e:#}"), "refreshing the user database failed");
			}
		}
	});

	let homes = Homes::new(boot, records.clone()).await?;
	let userdb = userdb_varlink::serve(SERVICE, records).context("binding the userdb socket")?;
	let homes_interface = home::serve_homes_interface(homes.clone()).context("binding the homes socket")?;
	tracing::info!(mode = ?boot.mode, service = SERVICE, "serving userdb");
	// both sockets accept connections from here on: logins can proceed (`Type=notify`)
	if let Err(e) = sd_notify::notify(&[sd_notify::NotifyState::Ready]) {
		tracing::warn!(error = %e, "notifying systemd failed");
	}

	let mut terminate = signal(SignalKind::terminate())?;
	tokio::select! {
		result = userdb => result.context("userdb service")?,
		result = homes_interface => result.context("homes service")?,
		_ = terminate.recv() => {
			// a restart of the daemon keeps the homes, the next instance adopts them
			if is_system_stopping().await {
				tracing::info!("system shutdown: releasing all homes");
				homes.release_all_homes().await;
			}
		},
	}
	Ok(())
}

/// Fetch the user database into `records`. Clears `failing` (logging the recovery) on success.
async fn refresh(
	api: &mut crate::api::LapasClient<tonic::transport::Channel>, records: &RwLock<Records>, mode: Mode, failing: &mut bool,
) -> Result<()> {
	let db = api.get_user_database(crate::api::Empty {}).await?.into_inner();
	records.write().unwrap().users = db.users.into_iter().map(|u| user(u, mode)).collect();
	if std::mem::take(failing) {
		tracing::info!("user database reachable again");
	}
	Ok(())
}

/// Whether the whole system is shutting down (not just this service stopping).
async fn is_system_stopping() -> bool {
	let output = tokio::process::Command::new("/usr/bin/systemctl")
		.arg("is-system-running")
		.output()
		.await;
	output.is_ok_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "stopping")
}

fn user(record: crate::api::UserRecord, mode: Mode) -> User {
	User {
		home: format!("/home/{}", record.name),
		name: record.name,
		uid: record.uid,
		gid: record.gid,
		real_name: record.display_name,
		shell: "/bin/bash".into(),
		hashed_passwords: vec![record.password_hash],
		locked: mode == Mode::Admin,
	}
}

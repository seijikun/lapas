//! `lapas serve`: the server itself.

use anyhow::{Result, ensure};

use crate::{api, config::Config, datadir::DataDir, env, image::ImageStore, services};

// ###############################################################

/// Run all services on the data folder in the current directory.
pub async fn run() -> Result<()> {
	env::require_root("lapas serve")?;
	ensure!(
		tokio::net::UnixStream::connect(api::API_SOCKET).await.is_err(),
		"another lapas server is running ({} accepts connections)",
		api::API_SOCKET
	);
	let datadir = DataDir::open_cwd()?;
	let config = Config::load(&datadir.config())?;
	config.validate()?;
	datadir.create_structure()?;
	datadir.clear_tmp()?;
	// after a lapas update: the latest revision gets this version's guest files (before any client can boot)
	if let Err(e) = ImageStore::new(datadir.clone()).refinalize_outdated().await {
		tracing::error!(
			error = format!("{e:#}"),
			"finalizing the latest revision with this lapas version failed, serving it as is"
		);
	}
	tracing::info!(root = %datadir.root().display(), nic = %config.network.internal.nic, "starting lapas");
	services::run(datadir, config).await
}

//! `lapas image`: guestdisk revisions (`lapas image shell` lives in [`super::shell`]).

use anyhow::Result;

use super::ImageCommand;
use crate::api::{
	self,
	proto::{Empty, Revision},
};

// ###############################################################

/// List, commit, discard or delete guest image revisions through the API.
pub async fn run(cmd: ImageCommand) -> Result<()> {
	let mut api = api::connect_local().await?;
	match cmd {
		ImageCommand::List => {
			let list = api.list_images(Empty {}).await.map_err(api::error)?.into_inner();
			for image in list.images {
				let committed = humantime::format_rfc3339_seconds(std::time::UNIX_EPOCH + std::time::Duration::from_secs(image.committed));
				println!(
					"{:>6}  parent {:<6}  lapas {:<8}  committed {committed}{}",
					image.revision,
					image.parent.map_or("-".into(), |p| p.to_string()),
					image.lapas_version,
					if image.in_use { "  in use" } else { "" },
				);
			}
			match (list.pending, list.admin_session) {
				(_, true) => println!("pending (admin session running)"),
				(true, false) => println!("pending (lapas image commit publishes it, lapas image discard discards it)"),
				_ => {},
			}
		},
		ImageCommand::Commit => {
			tracing::info!("finalizing the pending image, this takes a while ...");
			let rev = api.commit_image(Empty {}).await.map_err(api::error)?.into_inner();
			tracing::info!(revision = rev.revision, "published the image");
		},
		ImageCommand::Discard => {
			api.discard_image(Empty {}).await.map_err(api::error)?;
			tracing::info!("discarded the pending image");
		},
		ImageCommand::Delete { revision } => {
			api.delete_image(Revision { revision }).await.map_err(api::error)?;
			tracing::info!(revision, "deleted the revision");
		},
		ImageCommand::Shell { .. } => unreachable!(),
	}
	Ok(())
}

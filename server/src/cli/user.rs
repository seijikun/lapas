//! `lapas user`: player accounts.

use anyhow::Result;
use inquire::{Password, PasswordDisplayMode};

use super::UserCommand;
use crate::api::{
	self,
	proto::{AddUserRequest, Empty, SetPasswordRequest, UserName},
};

// ###############################################################

/// Manage players through the API of the running server.
pub async fn run(cmd: UserCommand) -> Result<()> {
	let mut api = api::connect_local().await?;
	match cmd {
		UserCommand::Add { name, display_name } => {
			let password = read_password(&format!("Password of {name}:"))?;
			let user = api
				.add_user(AddUserRequest {
					name,
					display_name,
					password,
				})
				.await
				.map_err(api::error)?
				.into_inner();
			println!("added {} (uid {})", user.name, user.uid);
		},
		UserCommand::Delete { name } => {
			api.delete_user(UserName { name: name.clone() }).await.map_err(api::error)?;
			println!("deleted {name}");
		},
		UserCommand::Passwd { name } => {
			let password = read_password(&format!("New password of {name}:"))?;
			api.set_password(SetPasswordRequest { name, password }).await.map_err(api::error)?;
		},
		UserCommand::ResetHome { name } => {
			api.reset_home(UserName { name: name.clone() }).await.map_err(api::error)?;
			println!("reset the home disk of {name}");
		},
		UserCommand::List => {
			for user in api.list_users(Empty {}).await.map_err(api::error)?.into_inner().users {
				let online = if user.online { "online" } else { "" };
				println!(
					"{:<32} {:>6}  {:<32} {online}",
					user.name,
					user.uid,
					user.display_name.unwrap_or_default()
				);
			}
		},
	}
	Ok(())
}

/// Prompt for a password, or read it as one line from stdin when that isn't a terminal (scripts).
fn read_password(prompt: &str) -> Result<String> {
	if !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
		let mut line = String::new();
		std::io::stdin().read_line(&mut line)?;
		return Ok(line.trim_end_matches(['\r', '\n']).to_owned());
	}
	Ok(Password::new(prompt).with_display_mode(PasswordDisplayMode::Masked).prompt()?)
}

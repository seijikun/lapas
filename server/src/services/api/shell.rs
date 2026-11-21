//! `ImageShell`: an interactive shell inside the pending image, as admin session.

use std::sync::Arc;

use anyhow::Result;
use chrootd::{Event, ExecSpec, exit_status};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Status, Streaming};

use super::{Shared, failed};
use crate::{
	api::proto::{ShellExit, ShellInput, ShellOutput, shell_input::Input, shell_output::Output},
	image::spawn_chroot,
};

// ###############################################################

pub type OutputStream = ReceiverStream<Result<ShellOutput, Status>>;

/// Run an interactive shell in the pending image for an `ImageShell` call; the first input message must be `start`.
pub async fn start(shared: Arc<Shared>, mut input: Streaming<ShellInput>) -> Result<OutputStream, Status> {
	let Some(ShellInput {
		input: Some(Input::Start(start)),
	}) = input.message().await?
	else {
		return Err(Status::invalid_argument("the first message must be start"));
	};
	let lock = shared.sessions.lock_admin().map_err(failed)?;
	let pending = shared.store.ensure_pending().map_err(failed)?;
	let (chroot, scratch) = spawn_chroot(shared.store.datadir(), &pending).await.map_err(failed)?;
	let size = start.window_size.unwrap_or_default();
	let term = if start.term.is_empty() { "xterm".into() } else { start.term };
	let spec = ExecSpec::new("/bin/bash")
		.args(["--login"])
		.env("TERM", term)
		.tty(size.rows, size.cols);
	let mut exec = chroot.exec(spec).await.map_err(|e| failed(e.into()))?;
	tracing::info!("admin shell started");

	let (tx, rx) = mpsc::channel(16);
	tokio::spawn(async move {
		let send = |output| tx.send(Ok(ShellOutput { output: Some(output) }));
		let code = loop {
			tokio::select! {
				message = input.message() => match message {
					Ok(Some(ShellInput { input: Some(Input::Stdin(data)) })) => exec.stdin(data).await,
					Ok(Some(ShellInput { input: Some(Input::Resize(size)) })) => exec.resize(size.rows, size.cols).await,
					Ok(Some(_)) => {},
					// the client is gone: dropping the chroot daemon kills the shell, the image stays pending
					Ok(None) | Err(_) => {
						tracing::warn!("admin shell client disconnected, the image stays pending");
						return;
					},
				},
				event = exec.next() => match event {
					Ok(Event::Stdout(data) | Event::Stderr(data)) => { let _ = send(Output::Stdout(data)).await; },
					Ok(Event::Exit(status)) => break match status.status {
						Some(exit_status::Status::Code(code)) => code,
						Some(exit_status::Status::Signal(signal)) => 128 + signal,
						None => -1,
					},
					Err(e) => {
						tracing::error!(error = %e, "admin shell failed, the image stays pending");
						let _ = tx.send(Err(Status::internal(e.to_string()))).await;
						return;
					},
				},
			}
		};
		drop(exec);
		if !start.no_commit {
			let _ = send(Output::Stdout(b"\r\nfinalizing and publishing the image ...\r\n".to_vec())).await;
		}
		let mut exit = ShellExit {
			code,
			..Default::default()
		};
		let result = async {
			chroot.close().await?;
			drop(scratch);
			Ok::<_, anyhow::Error>(match start.no_commit {
				true => None,
				false => Some(shared.store.commit_pending().await?),
			})
		}
		.await;
		match result {
			Ok(revision) => exit.revision = revision,
			Err(e) => {
				tracing::error!(
					error = format!("{e:#}"),
					"publishing the admin shell's changes failed, the image stays pending"
				);
				exit.error = Some(format!("{e:#}"));
			},
		}
		drop(lock);
		tracing::info!(code, revision = exit.revision, "admin shell ended");
		let _ = send(Output::Exit(exit)).await;
	});
	Ok(ReceiverStream::new(rx))
}

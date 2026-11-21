//! `lapas image shell`: the terminal side of the API's `ImageShell`.

use std::io::{IsTerminal, Read, Write};

use anyhow::{Result, bail, ensure};
use rustix::termios::{OptionalActions, Termios, tcgetattr, tcgetwinsize, tcsetattr};
use tokio::{
	signal::unix::{SignalKind, signal},
	sync::mpsc,
};
use tokio_stream::wrappers::ReceiverStream;

use crate::api::{
	self,
	proto::{ShellInput, ShellOutput, ShellStart, WindowSize, shell_input::Input, shell_output::Output},
};

// ###############################################################

/// Open an interactive shell in the pending image via the API and report whether it got published.
pub async fn run(no_commit: bool) -> Result<()> {
	ensure!(std::io::stdin().is_terminal(), "lapas image shell needs a terminal");
	let mut api = api::connect_local().await?;
	let (tx, rx) = mpsc::channel(16);
	let start = ShellStart {
		window_size: Some(window_size()?),
		term: std::env::var("TERM").unwrap_or_default(),
		no_commit,
	};
	tx.send(ShellInput {
		input: Some(Input::Start(start)),
	})
	.await?;
	let mut output = api.image_shell(ReceiverStream::new(rx)).await.map_err(api::error)?.into_inner();

	let raw = RawMode::enable()?;
	// tokio's stdin uses uncancelable blocking reads internally, which would cause the runtime to hang
	// on shutdown. So we instead use a simple std::thread.
	let stdin_tx = tx.clone();
	std::thread::spawn(move || {
		let mut buf = [0; 4096];
		while let Ok(n @ 1..) = std::io::stdin().read(&mut buf) {
			let input = ShellInput {
				input: Some(Input::Stdin(buf[..n].to_vec())),
			};
			if stdin_tx.blocking_send(input).is_err() {
				break;
			}
		}
	});
	let mut winch = signal(SignalKind::window_change())?;
	tokio::spawn(async move {
		while winch.recv().await.is_some() {
			let Ok(size) = window_size() else { continue };
			if tx
				.send(ShellInput {
					input: Some(Input::Resize(size)),
				})
				.await
				.is_err()
			{
				break;
			}
		}
	});

	let mut stdout = std::io::stdout();
	let exit = loop {
		match output.message().await.map_err(api::error)? {
			Some(ShellOutput {
				output: Some(Output::Stdout(data)),
			}) => {
				stdout.write_all(&data)?;
				stdout.flush()?;
			},
			Some(ShellOutput {
				output: Some(Output::Exit(exit)),
			}) => break exit,
			Some(_) => {},
			None => bail!("the server ended the shell unexpectedly"),
		}
	};
	drop(raw);
	match (exit.revision, exit.error) {
		(Some(rev), _) => tracing::info!(revision = rev, "published the image"),
		(None, Some(error)) => bail!("publishing failed, the image stays pending: {error}"),
		(None, None) => tracing::info!("the image stays pending"),
	}
	if exit.code != 0 {
		std::process::exit(exit.code);
	}
	Ok(())
}

/// Current size of the local terminal.
fn window_size() -> Result<WindowSize> {
	let size = tcgetwinsize(std::io::stdout())?;
	Ok(WindowSize {
		rows: size.ws_row.into(),
		cols: size.ws_col.into(),
	})
}

/// The terminal passes every key through to the remote shell while this lives.
struct RawMode(Termios);

impl RawMode {
	/// Switch stdin to raw mode; the original mode is restored on drop.
	fn enable() -> Result<Self> {
		let original = tcgetattr(std::io::stdin())?;
		let mut raw = original.clone();
		raw.make_raw();
		tcsetattr(std::io::stdin(), OptionalActions::Now, &raw)?;
		Ok(Self(original))
	}
}

impl Drop for RawMode {
	fn drop(&mut self) {
		let _ = tcsetattr(std::io::stdin(), OptionalActions::Now, &self.0);
	}
}

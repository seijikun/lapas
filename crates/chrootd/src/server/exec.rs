//! `Exec`: run a process inside the chroot, optionally on a pseudo terminal.

use std::{
	fs::File,
	io,
	os::{
		fd::{BorrowedFd, OwnedFd},
		unix::{ffi::OsStrExt, fs::OpenOptionsExt, process::ExitStatusExt},
	},
	process::Stdio,
	time::Duration,
};

use rustix::{
	fs::OFlags,
	process::{ioctl_tiocsctty, setsid},
	pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt},
	termios::{Winsize, tcsetwinsize},
};
use tokio::{
	io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
	process::Command,
	sync::mpsc,
	task::JoinHandle,
};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Status, Streaming};

use super::{ExecStream, io_status};
use crate::proto::{exec_event::Event, exec_input::Input, exit_status, *};

// ###############################################################
// # CONSTANTS

const DEFAULT_ENV: [(&str, &str); 3] =
	[("PATH", "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"), ("HOME", "/root"), ("LANG", "C.UTF-8")];
/// How long output is still collected after the process exited (background children may hold the pipes).
const DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

// ###############################################################

type Events = mpsc::Sender<Result<ExecEvent, Status>>;

pub(super) async fn exec(mut input: Streaming<ExecInput>) -> Result<ExecStream, Status> {
	let Some(ExecInput {
		input: Some(Input::Start(start)),
	}) = input.message().await?
	else {
		return Err(Status::invalid_argument("first exec message must be `start`"));
	};
	let mut cmd = Command::new(&start.program);
	cmd.args(&start.args)
		.env_clear()
		.envs(DEFAULT_ENV)
		.envs(&start.env)
		.current_dir("/")
		.kill_on_drop(true);
	let pty = match start.tty {
		true => Some(attach_pty(&mut cmd, start.window_size).map_err(|e| io_status("allocating pty for", &start.program, e))?),
		false => {
			cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
			None
		},
	};
	let mut child = cmd.spawn().map_err(|e| io_status("exec", &start.program, e))?;
	drop(cmd); // closes our copies of the pty slave

	let (tx, rx) = mpsc::channel(32);
	let (stdin, pumps): (Box<dyn AsyncWrite + Send + Unpin>, Vec<_>) = match &pty {
		Some(master) => {
			let dup = || master.try_clone().map(|fd| tokio::fs::File::from_std(File::from(fd)));
			let (reader, writer) = (dup()?, dup()?);
			(Box::new(writer), vec![pump(reader, tx.clone(), Event::Stdout)])
		},
		None => (Box::new(child.stdin.take().expect("piped")), vec![
			pump(child.stdout.take().expect("piped"), tx.clone(), Event::Stdout),
			pump(child.stderr.take().expect("piped"), tx.clone(), Event::Stderr),
		]),
	};
	tokio::spawn(forward_input(input, stdin, pty));
	tokio::spawn(async move {
		let status = child.wait().await;
		let deadline = tokio::time::Instant::now() + DRAIN_TIMEOUT;
		for pump in pumps {
			let abort = pump.abort_handle();
			if tokio::time::timeout_at(deadline, pump).await.is_err() {
				abort.abort();
			}
		}
		let event = status
			.map(|s| {
				let status = s
					.code()
					.map(exit_status::Status::Code)
					.or(s.signal().map(exit_status::Status::Signal));
				ExecEvent {
					event: Some(Event::Exit(ExitStatus { status })),
				}
			})
			.map_err(|e| Status::internal(format!("waiting for process: {e}")));
		let _ = tx.send(event).await;
	});
	Ok(Box::pin(ReceiverStream::new(rx)))
}

/// Forward stdin data and terminal resizes; closes stdin when the input stream ends.
async fn forward_input(mut input: Streaming<ExecInput>, mut stdin: Box<dyn AsyncWrite + Send + Unpin>, pty: Option<OwnedFd>) {
	while let Ok(Some(ExecInput { input: Some(msg) })) = input.message().await {
		match msg {
			// write errors (process stopped reading) are ignored, the input is drained regardless
			Input::Stdin(data) => {
				let _: io::Result<()> = async {
					stdin.write_all(&data).await?;
					stdin.flush().await
				}
				.await;
			},
			Input::Resize(size) => {
				if let Some(master) = &pty {
					let _ = tcsetwinsize(master, winsize(size));
				}
			},
			Input::Start(_) => {},
		}
	}
}

fn pump(mut reader: impl AsyncRead + Send + Unpin + 'static, tx: Events, kind: fn(Vec<u8>) -> Event) -> JoinHandle<()> {
	tokio::spawn(async move {
		let mut buf = vec![0; 16 << 10];
		// a pty master reports EIO once the terminal is closed: treated like EOF
		while let Ok(n @ 1..) = reader.read(&mut buf).await {
			if tx
				.send(Ok(ExecEvent {
					event: Some(kind(buf[..n].to_vec())),
				}))
				.await
				.is_err()
			{
				break;
			}
		}
	})
}

fn winsize(size: WindowSize) -> Winsize {
	Winsize {
		ws_row: size.rows as u16,
		ws_col: size.cols as u16,
		ws_xpixel: 0,
		ws_ypixel: 0,
	}
}

/// Run `cmd` on a new pseudo terminal as session leader. Returns the master side.
fn attach_pty(cmd: &mut Command, size: Option<WindowSize>) -> io::Result<OwnedFd> {
	let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC)?;
	grantpt(&master)?;
	unlockpt(&master)?;
	if let Some(size) = size {
		tcsetwinsize(&master, winsize(size))?;
	}
	let name = ptsname(&master, Vec::new())?;
	let slave = File::options()
		.read(true)
		.write(true)
		.custom_flags(OFlags::NOCTTY.bits() as i32)
		.open(std::ffi::OsStr::from_bytes(name.to_bytes()))?;
	cmd.stdin(slave.try_clone()?).stdout(slave.try_clone()?).stderr(slave);
	// SAFETY: only async-signal-safe raw syscalls between fork and exec.
	unsafe {
		cmd.pre_exec(|| {
			setsid()?;
			ioctl_tiocsctty(BorrowedFd::borrow_raw(0))?;
			Ok(())
		});
	}
	Ok(master)
}

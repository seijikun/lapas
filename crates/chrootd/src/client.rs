//! Parent side: spawn the sandboxed child and talk to it over its stdio.

use std::{collections::HashMap, process::Stdio, sync::Mutex};

use hyper_util::rt::TokioIo;
use tokio::{
	io::{AsyncRead, AsyncReadExt},
	process::{Child, Command},
	sync::mpsc,
};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{
	Streaming,
	transport::{Channel, Endpoint, Uri},
};

use crate::{
	Error,
	proto::{chroot_client::ChrootClient, exec_event::Event, exec_input::Input, exit_status, *},
};

// ###############################################################

/// Handle to a running chroot daemon. Dropping it kills the daemon; use [`close`](Self::close) to end it orderly.
pub struct Chroot {
	client: ChrootClient<Channel>,
	child: Child,
}

impl Chroot {
	/// Spawn the daemon. `command` must start a process that calls [`crate::child_main`] with the image path.
	/// Its working directory is used as scratch space: the image is mounted at `./mnt`.
	pub async fn spawn(mut command: Command) -> Result<Self, Error> {
		let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).kill_on_drop(true).spawn()?;
		let mut stdout = child.stdout.take().expect("piped");
		// the child reports sandbox errors on stderr (inherited) and exits without sending READY
		if stdout.read_u8().await.ok() != Some(crate::READY) {
			return Err(Error::Startup(child.wait().await?));
		}
		let io = tokio::io::join(stdout, child.stdin.take().expect("piped"));
		// the connector hands out the one and only stdio connection
		let io = Mutex::new(Some(io));
		let connector = tower::service_fn(move |_: Uri| {
			let io = io.lock().unwrap().take();
			async move {
				io.map(TokioIo::new)
					.ok_or_else(|| std::io::Error::other("stdio connection already used"))
			}
		});
		let channel = Endpoint::from_static("http://chrootd").connect_with_connector(connector).await?;
		Ok(Self {
			client: ChrootClient::new(channel),
			child,
		})
	}

	pub async fn write(&self, path: &str, data: impl Into<Vec<u8>>) -> Result<(), Error> {
		io_result(
			self.client
				.clone()
				.write(WriteRequest {
					path: path.into(),
					data: data.into(),
				})
				.await?,
		)
	}

	pub async fn chown(&self, path: &str, uid: u32, gid: u32) -> Result<(), Error> {
		io_result(
			self.client
				.clone()
				.chown(ChownRequest {
					path: path.into(),
					uid,
					gid,
				})
				.await?,
		)
	}

	pub async fn chmod(&self, path: &str, mode: u32) -> Result<(), Error> {
		io_result(self.client.clone().chmod(ChmodRequest { path: path.into(), mode }).await?)
	}

	pub async fn delete(&self, path: &str, recursive: bool) -> Result<(), Error> {
		io_result(
			self.client
				.clone()
				.delete(DeleteRequest {
					path: path.into(),
					recursive,
				})
				.await?,
		)
	}

	/// Describe `path`, following a final symlink if `follow_symlinks` is set. A missing path
	/// fails with [`Error::Remote`] carrying ENOENT (see [`exists`](Self::exists)).
	pub async fn stat(&self, path: &str, follow_symlinks: bool) -> Result<FileStat, Error> {
		let StatResult { result, stat } = self
			.client
			.clone()
			.stat(StatRequest {
				path: path.into(),
				follow_symlinks,
			})
			.await?
			.into_inner();
		check(result.unwrap_or_default())?;
		stat.ok_or_else(|| Error::Status(tonic::Status::internal("stat reply without file information")))
	}

	/// Whether `path` exists. A symlink counts as existing even if its target doesn't. Fails if
	/// existence can't be determined (e.g. permission denied on a parent directory).
	pub async fn exists(&self, path: &str) -> Result<bool, Error> {
		match self.stat(path, false).await {
			Ok(_) => Ok(true),
			Err(Error::Remote { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => Ok(false),
			Err(e) => Err(e),
		}
	}

	/// Start a process inside the chroot.
	pub async fn exec(&self, spec: ExecSpec) -> Result<Exec, Error> {
		let (tx, rx) = mpsc::channel(16);
		let start = ExecStart {
			program: spec.program.clone(),
			args: spec.args,
			env: spec.env,
			tty: spec.tty.is_some(),
			window_size: spec.tty,
		};
		tx.send(ExecInput {
			input: Some(Input::Start(start)),
		})
		.await
		.expect("receiver alive");
		let events = self.client.clone().exec(ReceiverStream::new(rx)).await?.into_inner();
		Ok(Exec {
			program: spec.program,
			input: Some(tx),
			events,
		})
	}

	/// Run a process to completion, feeding it `stdin` and logging its output.
	/// Fails if it does not exit with code 0.
	pub async fn run(&self, spec: ExecSpec, mut stdin: impl AsyncRead + Send + Unpin + 'static) -> Result<(), Error> {
		let mut exec = self.exec(spec).await?;
		let input = exec.input.take().expect("fresh exec");
		tokio::spawn(async move {
			let mut buf = vec![0; 64 << 10];
			while let Ok(n @ 1..) = stdin.read(&mut buf).await {
				if input
					.send(ExecInput {
						input: Some(Input::Stdin(buf[..n].to_vec())),
					})
					.await
					.is_err()
				{
					break;
				}
			}
		});
		let (mut out, mut err) = (LineLogger::default(), LineLogger::default());
		let status = loop {
			match exec.next().await? {
				Event::Stdout(data) => out.feed(&exec.program, &data),
				Event::Stderr(data) => err.feed(&exec.program, &data),
				Event::Exit(status) => break status.status,
			}
		};
		out.flush(&exec.program);
		err.flush(&exec.program);
		match status {
			Some(exit_status::Status::Code(0)) => Ok(()),
			status => Err(Error::ExecFailed {
				program: exec.program,
				status: format!("{status:?}"),
			}),
		}
	}

	/// Shut the daemon down orderly: unmounts the image and detaches the loop device.
	pub async fn close(mut self) -> Result<(), Error> {
		drop(self.client);
		let status = self.child.wait().await?;
		if !status.success() {
			return Err(Error::ChildFailed(status));
		}
		Ok(())
	}
}

/// Turn an [`IoResult`] reply into a `Result`, keeping the errno of a failure if there is one.
fn io_result(reply: tonic::Response<IoResult>) -> Result<(), Error> {
	check(reply.into_inner())
}

/// Turn an [`IoResult`] into a `Result`, keeping the errno of a failure if there is one.
fn check(IoResult { success, errno, message }: IoResult) -> Result<(), Error> {
	match (success, errno) {
		(true, _) => Ok(()),
		(false, Some(errno)) => Err(Error::Remote {
			message,
			source: std::io::Error::from_raw_os_error(errno),
		}),
		(false, None) => Err(Error::Remote {
			source: std::io::Error::other(message.clone()),
			message,
		}),
	}
}

impl FileStat {
	/// Whether this is a regular file.
	pub fn is_file(&self) -> bool {
		self.file_type() == FileType::Regular
	}

	/// Whether this is a directory.
	pub fn is_dir(&self) -> bool {
		self.file_type() == FileType::Directory
	}

	/// Whether this is a symlink (only reported when not following symlinks).
	pub fn is_symlink(&self) -> bool {
		self.file_type() == FileType::Symlink
	}
}

/// What to run with [`Chroot::exec`].
#[derive(Debug, Clone)]
pub struct ExecSpec {
	pub program: String,
	pub args: Vec<String>,
	pub env: HashMap<String, String>,
	/// Run on a pseudo terminal of this size.
	pub tty: Option<WindowSize>,
}

impl ExecSpec {
	pub fn new(program: impl Into<String>) -> Self {
		Self {
			program: program.into(),
			args: Vec::new(),
			env: HashMap::new(),
			tty: None,
		}
	}

	pub fn args<S: Into<String>>(mut self, args: impl IntoIterator<Item = S>) -> Self {
		self.args.extend(args.into_iter().map(Into::into));
		self
	}

	pub fn env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
		self.env.insert(key.into(), value.into());
		self
	}

	pub fn tty(mut self, rows: u32, cols: u32) -> Self {
		self.tty = Some(WindowSize { rows, cols });
		self
	}
}

/// A running process inside the chroot.
pub struct Exec {
	program: String,
	input: Option<mpsc::Sender<ExecInput>>,
	events: Streaming<ExecEvent>,
}

impl Exec {
	pub async fn stdin(&self, data: Vec<u8>) {
		self.send(Input::Stdin(data)).await
	}

	pub async fn resize(&self, rows: u32, cols: u32) {
		self.send(Input::Resize(WindowSize { rows, cols })).await
	}

	/// Close the process' stdin.
	pub fn close_stdin(&mut self) {
		self.input = None;
	}

	async fn send(&self, input: Input) {
		if let Some(tx) = &self.input {
			let _ = tx.send(ExecInput { input: Some(input) }).await;
		}
	}

	/// Next output or exit event. The stream ends after [`Event::Exit`].
	pub async fn next(&mut self) -> Result<Event, Error> {
		match self.events.message().await? {
			Some(ExecEvent { event: Some(event) }) => Ok(event),
			_ => Err(Error::Status(tonic::Status::aborted("exec stream ended without exit status"))),
		}
	}
}

/// Splits process output into lines for logging.
#[derive(Default)]
struct LineLogger(Vec<u8>);

impl LineLogger {
	fn feed(&mut self, program: &str, data: &[u8]) {
		self.0.extend_from_slice(data);
		while let Some(pos) = self.0.iter().position(|&b| b == b'\n') {
			let line: Vec<u8> = self.0.drain(..=pos).collect();
			tracing::info!(target: "chrootd", "[{program}] {}", String::from_utf8_lossy(&line).trim_end());
		}
	}

	fn flush(&mut self, program: &str) {
		if !self.0.is_empty() {
			self.feed(program, b"\n");
		}
	}
}

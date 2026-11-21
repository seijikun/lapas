//! The guest agent's `io.lapas.Homes` varlink service, as a minimal blocking client: one call per
//! connection, the reply's file descriptors received along with it.

use std::{
	io::{self, IoSliceMut, Write},
	mem::MaybeUninit,
	os::{fd::OwnedFd, unix::net::UnixStream},
	path::Path,
	time::{Duration, Instant},
};

use rustix::net::{RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, recvmsg};
use serde_json::{Value, json};

// ###############################################################
// # CONSTANTS

/// The agent's varlink socket (root only).
pub const SOCKET: &str = "/run/lapas/io.lapas.Homes";
/// How long the agent may take to mount a home (the first mount applies the `.keep` rules).
const TIMEOUT: Duration = Duration::from_secs(120);
/// How long to wait for the agent's socket, e.g. while the agent restarts.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

// ###############################################################

/// Call `io.lapas.Homes.AcquireHome` for `user` on the agent's `socket`: the reference on its
/// mounted home, or `None` if the agent doesn't manage `user`.
pub fn acquire_home(socket: &Path, user: &str) -> io::Result<Option<OwnedFd>> {
	let mut socket = connect_to_agent(socket)?;
	socket.set_read_timeout(Some(TIMEOUT))?;
	socket.set_write_timeout(Some(TIMEOUT))?;
	let call = json!({ "method": "io.lapas.Homes.AcquireHome", "parameters": { "userName": user } });
	let mut message = serde_json::to_vec(&call)?;
	message.push(0);
	socket.write_all(&message)?;

	let (reply, fds) = receive_message(&socket)?;
	let reply: Value = serde_json::from_slice(&reply)?;
	match reply["error"].as_str() {
		Some("io.lapas.Homes.NoSuchPlayer") => return Ok(None),
		Some(error) => return Err(io::Error::other(format!("{error}: {}", reply["parameters"]))),
		None => {},
	}
	// the reference is the only file descriptor sent with the reply
	let reference = fds.into_iter().next().ok_or_else(|| io::Error::other("reply without reference"))?;
	Ok(Some(reference))
}

/// Connect to the agent's `socket`, waiting up to [`CONNECT_TIMEOUT`] for it.
fn connect_to_agent(socket: &Path) -> io::Result<UnixStream> {
	let start = Instant::now();
	loop {
		match UnixStream::connect(socket) {
			Err(e)
				if start.elapsed() < CONNECT_TIMEOUT && matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused) =>
			{
				std::thread::sleep(Duration::from_millis(500));
			},
			result => return result,
		}
	}
}

/// Receive one varlink message (up to its terminating NUL) and the file descriptors sent along.
fn receive_message(socket: &UnixStream) -> io::Result<(Vec<u8>, Vec<OwnedFd>)> {
	let (mut message, mut fds) = (Vec::new(), Vec::new());
	let mut buf = [0u8; 4096];
	let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(4))];
	loop {
		let mut control = RecvAncillaryBuffer::new(&mut space);
		let received = recvmsg(socket, &mut [IoSliceMut::new(&mut buf)], &mut control, RecvFlags::CMSG_CLOEXEC)?;
		for ancillary in control.drain() {
			if let RecvAncillaryMessage::ScmRights(received_fds) = ancillary {
				fds.extend(received_fds);
			}
		}
		if received.bytes == 0 {
			return Err(io::ErrorKind::UnexpectedEof.into());
		}
		message.extend_from_slice(&buf[..received.bytes]);
		if let Some(end) = message.iter().position(|b| *b == 0) {
			message.truncate(end);
			return Ok((message, fds));
		}
	}
}

#[cfg(test)]
mod tests {
	use std::{io::Read, os::unix::net::UnixStream as StdStream};

	use zlink::{interface, introspect};

	use super::*;

	/// Talks to a zlink service like the agent's: references arrive with the reply, unknown users and
	/// errors are told apart.
	#[tokio::test(flavor = "multi_thread")]
	async fn acquires_from_a_zlink_service() {
		let dir = std::env::temp_dir().join(format!("pam-lapas-test-{}", std::process::id()));
		let _ = std::fs::remove_dir_all(&dir);
		std::fs::create_dir(&dir).unwrap();
		let path = dir.join("io.lapas.Homes");
		let server = zlink::Server::new(zlink::tokio::unix::bind(&path).unwrap(), Service { homes: Homes });
		let client = {
			let path = path.clone();
			tokio::task::spawn_blocking(move || {
				let reference = acquire_home(&path, "player").unwrap().expect("a reference");
				let mut content = String::new();
				StdStream::from(reference).read_to_string(&mut content).unwrap();
				assert_eq!(content, "home of player");
				assert!(acquire_home(&path, "root").unwrap().is_none());
				let error = acquire_home(&path, "broken").unwrap_err().to_string();
				assert!(error.contains("io.lapas.Homes.Failed") && error.contains("disk full"), "{error}");
			})
		};
		tokio::select! {
			result = server.run() => panic!("server stopped: {result:?}"),
			result = client => result.unwrap(),
		}
		std::fs::remove_dir_all(&dir).unwrap();
	}

	#[derive(zlink::Service)]
	#[zlink(vendor = "test", product = "homes", version = "1")]
	struct Service {
		homes: Homes,
	}

	struct Homes;

	#[derive(Debug, Clone, PartialEq, zlink::ReplyError, introspect::ReplyError)]
	#[zlink(interface = "io.lapas.Homes")]
	enum HomesError {
		NoSuchPlayer,
		Failed { message: String },
	}

	#[interface("io.lapas.Homes")]
	impl Homes {
		/// Replies like the agent; the reference is a socket carrying a greeting.
		#[zlink(return_fds)]
		async fn acquire_home(&self, #[zlink(rename = "userName")] user_name: String) -> (Result<(), HomesError>, Vec<OwnedFd>) {
			match user_name.as_str() {
				"player" => {
					let (reference, mut writer) = StdStream::pair().unwrap();
					writer.write_all(b"home of player").unwrap();
					(Ok(()), vec![reference.into()])
				},
				"broken" => (
					Err(HomesError::Failed {
						message: "disk full".into(),
					}),
					Vec::new(),
				),
				_ => (Err(HomesError::NoSuchPlayer), Vec::new()),
			}
		}
	}
}

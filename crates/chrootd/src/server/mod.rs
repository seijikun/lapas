//! Child side: gRPC service served over stdin/stdout from inside the chroot.

mod exec;

use std::{
	io,
	os::unix::fs::{FileTypeExt, MetadataExt},
	pin::Pin,
};

use hyper_util::{
	rt::{TokioExecutor, TokioIo},
	service::TowerToHyperService,
};
use rustix::fs::{Gid, Mode, Uid};
use tokio_stream::Stream;
use tonic::{Request, Response, Status, Streaming};

use crate::proto::{chroot_server::*, *};

// ###############################################################

struct Service;

type ExecStream = Pin<Box<dyn Stream<Item = Result<ExecEvent, Status>> + Send>>;

/// Turn the outcome of a filesystem operation into the [`IoResult`] reply.
fn io_result(op: &str, path: &str, result: Result<(), impl Into<io::Error>>) -> Response<IoResult> {
	Response::new(io_result_of(op, path, result))
}

/// [`IoResult`] describing the outcome of a filesystem operation.
fn io_result_of(op: &str, path: &str, result: Result<(), impl Into<io::Error>>) -> IoResult {
	match result {
		Ok(()) => IoResult {
			success: true,
			errno: None,
			message: String::new(),
		},
		Err(e) => {
			let e = e.into();
			IoResult {
				success: false,
				errno: e.raw_os_error(),
				message: format!("{op} {path}: {e}"),
			}
		},
	}
}

/// Describe `path`, following a final symlink if `follow` is set.
async fn file_stat(path: &str, follow: bool) -> io::Result<FileStat> {
	let meta = match follow {
		true => tokio::fs::metadata(path).await?,
		false => tokio::fs::symlink_metadata(path).await?,
	};
	let ft = meta.file_type();
	let file_type = match () {
		_ if ft.is_file() => FileType::Regular,
		_ if ft.is_dir() => FileType::Directory,
		_ if ft.is_symlink() => FileType::Symlink,
		_ if ft.is_block_device() => FileType::BlockDevice,
		_ if ft.is_char_device() => FileType::CharDevice,
		_ if ft.is_fifo() => FileType::Fifo,
		_ if ft.is_socket() => FileType::Socket,
		_ => FileType::Unspecified,
	};
	let symlink_target = match ft.is_symlink() {
		true => tokio::fs::read_link(path).await?.to_string_lossy().into_owned(),
		false => String::new(),
	};
	Ok(FileStat {
		file_type: file_type.into(),
		size: meta.len(),
		mode: meta.mode() & 0o7777,
		uid: meta.uid(),
		gid: meta.gid(),
		mtime: meta.mtime(),
		nlink: meta.nlink(),
		symlink_target,
	})
}

/// gRPC error for an operation failure outside the filesystem methods (process start).
fn io_status(op: &str, path: &str, e: impl Into<io::Error>) -> Status {
	let e = e.into();
	let msg = format!("{op} {path}: {e}");
	match e.kind() {
		io::ErrorKind::NotFound => Status::not_found(msg),
		io::ErrorKind::PermissionDenied => Status::permission_denied(msg),
		io::ErrorKind::AlreadyExists => Status::already_exists(msg),
		_ => Status::internal(msg),
	}
}

#[tonic::async_trait]
impl Chroot for Service {
	async fn write(&self, req: Request<WriteRequest>) -> Result<Response<IoResult>, Status> {
		let WriteRequest { path, data } = req.into_inner();
		Ok(io_result("write", &path, tokio::fs::write(&path, data).await))
	}

	async fn chown(&self, req: Request<ChownRequest>) -> Result<Response<IoResult>, Status> {
		let ChownRequest { path, uid, gid } = req.into_inner();
		Ok(io_result(
			"chown",
			&path,
			rustix::fs::chown(&path, Some(Uid::from_raw(uid)), Some(Gid::from_raw(gid))),
		))
	}

	async fn chmod(&self, req: Request<ChmodRequest>) -> Result<Response<IoResult>, Status> {
		let ChmodRequest { path, mode } = req.into_inner();
		Ok(io_result("chmod", &path, rustix::fs::chmod(&path, Mode::from_raw_mode(mode))))
	}

	async fn delete(&self, req: Request<DeleteRequest>) -> Result<Response<IoResult>, Status> {
		let DeleteRequest { path, recursive } = req.into_inner();
		let result = async {
			match (tokio::fs::symlink_metadata(&path).await?.is_dir(), recursive) {
				(true, true) => tokio::fs::remove_dir_all(&path).await,
				(true, false) => tokio::fs::remove_dir(&path).await,
				(false, _) => tokio::fs::remove_file(&path).await,
			}
		}
		.await;
		Ok(io_result("delete", &path, result))
	}

	async fn stat(&self, req: Request<StatRequest>) -> Result<Response<StatResult>, Status> {
		let StatRequest { path, follow_symlinks } = req.into_inner();
		let (result, stat) = match file_stat(&path, follow_symlinks).await {
			Ok(stat) => (Ok(()), Some(stat)),
			Err(e) => (Err(e), None),
		};
		Ok(Response::new(StatResult {
			result: Some(io_result_of("stat", &path, result)),
			stat,
		}))
	}

	type ExecStream = ExecStream;

	async fn exec(&self, req: Request<Streaming<ExecInput>>) -> Result<Response<Self::ExecStream>, Status> {
		exec::exec(req.into_inner()).await.map(Response::new)
	}
}

/// Serve exactly one HTTP/2 connection on stdin/stdout; returns when the parent hangs up.
pub(crate) async fn serve_stdio() -> Result<(), crate::Error> {
	let io = tokio::io::join(tokio::io::stdin(), tokio::io::stdout());
	let service = TowerToHyperService::new(ChrootServer::new(Service));
	match hyper::server::conn::http2::Builder::new(TokioExecutor::new())
		.serve_connection(TokioIo::new(io), service)
		.await
	{
		// The parent closing both pipes is the normal end; our final GOAWAY then hits EPIPE.
		Err(e) if !is_hangup(&e) => Err(crate::Error::Serve(e.to_string())),
		_ => Ok(()),
	}
}

fn is_hangup(e: &hyper::Error) -> bool {
	let mut source = std::error::Error::source(e);
	while let Some(err) = source {
		if let Some(io) = err.downcast_ref::<io::Error>() {
			return matches!(
				io.kind(),
				io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset | io::ErrorKind::UnexpectedEof
			);
		}
		source = err.source();
	}
	false
}

#[cfg(test)]
mod tests {
	use std::os::unix::fs::PermissionsExt;

	use super::*;

	#[tokio::test]
	async fn stat_reports_type_size_mode_and_symlinks() {
		let dir = std::env::temp_dir().join(format!("chrootd-stat-{}", std::process::id()));
		let _ = std::fs::remove_dir_all(&dir);
		std::fs::create_dir(&dir).unwrap();
		let file = dir.join("file");
		std::fs::write(&file, b"12345").unwrap();
		std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o4750)).unwrap();
		std::os::unix::fs::symlink("file", dir.join("link")).unwrap();
		let path = |name: &str| dir.join(name).to_str().unwrap().to_owned();

		let stat = file_stat(&path("file"), false).await.unwrap();
		assert_eq!((stat.file_type(), stat.size, stat.mode), (FileType::Regular, 5, 0o4750));
		assert_eq!(
			file_stat(dir.to_str().unwrap(), false).await.unwrap().file_type(),
			FileType::Directory
		);

		let link = file_stat(&path("link"), false).await.unwrap();
		assert_eq!(
			(link.file_type(), link.symlink_target.as_str(), link.size),
			(FileType::Symlink, "file", 4)
		);
		let followed = file_stat(&path("link"), true).await.unwrap();
		assert_eq!(
			(followed.file_type(), followed.size, followed.symlink_target.as_str()),
			(FileType::Regular, 5, "")
		);

		let missing = file_stat(&path("missing"), false).await.unwrap_err();
		let result = io_result_of("stat", &path("missing"), Err(missing));
		assert_eq!((result.success, result.errno), (false, Some(2)));
		assert!(result.message.starts_with("stat "), "{}", result.message);

		std::fs::remove_dir_all(&dir).unwrap();
	}
}

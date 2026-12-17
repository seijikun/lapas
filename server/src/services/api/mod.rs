//! The gRPC API, served on the unix socket (implicitly authenticated) and over HTTP, as native gRPC and
//! grpc-web, next to the web interface (the web password as bearer credential on every call).

mod shell;
#[cfg(not(debug_assertions))]
mod web;
// the web interface is only embedded into release builds
use std::sync::Arc;

use anyhow::{Context, Result};
#[cfg(debug_assertions)]
use rust_embed as _;
use tokio::net::{TcpListener, UnixListener};
use tokio_stream::wrappers::UnixListenerStream;
use tonic::{Request, Response, Status, Streaming, transport::Server};

use super::{hostnet::Forwarding as HostForwarding, nbd::NbdSessions};
use crate::{
	api::{API_SOCKET, proto::*},
	config::Config,
	image::ImageStore,
	users::{GROUP_GID, GROUP_NAME, UserStore},
};

// ###############################################################

/// State shared by the local and the remote API.
struct Shared {
	password: String,
	users: UserStore,
	store: ImageStore,
	sessions: NbdSessions,
	forwarding: Arc<HostForwarding>,
}

/// The gRPC service, once per listener.
#[derive(Clone)]
struct Api {
	shared: Arc<Shared>,
	/// Unix socket: every call counts as authenticated.
	trusted: bool,
}

/// Serve the API: trusted on the unix socket, password-protected via HTTP (gRPC-web and the web interface).
pub async fn run(config: &Config, store: ImageStore, sessions: NbdSessions, forwarding: Arc<HostForwarding>) -> Result<()> {
	let shared = Arc::new(Shared {
		password: config.web.password.clone(),
		users: UserStore::new(store.datadir().clone(), store.clone(), config.guest.home_disk_size),
		store,
		sessions,
		forwarding,
	});
	let local = Api {
		shared: shared.clone(),
		trusted: true,
	};
	let remote = Api { shared, trusted: false };

	let socket = bind_socket().await?;
	let http = TcpListener::bind(config.web.listen_addr)
		.await
		.with_context(|| format!("binding {}", config.web.listen_addr))?;
	tracing::info!(socket = API_SOCKET, addr = %config.web.listen_addr, "api listening");

	// gRPC paths (`/lapas.v1.Lapas/<method>`) never collide with the web interface's files
	let app = tonic::service::Routes::new(lapas_server::LapasServer::new(remote))
		.into_axum_router()
		.layer(tonic_web::GrpcWebLayer::new());
	// set after the layer: the web interface isn't grpc-web
	#[cfg(not(debug_assertions))]
	let app = app.fallback(web::serve);
	tokio::select! {
		result = Server::builder().add_service(lapas_server::LapasServer::new(local)).serve_with_incoming(UnixListenerStream::new(socket)) => result.context("unix socket"),
		result = axum::serve(http, app) => result.context("http"),
	}
}

/// Bind the unix socket, accessible by root only, replacing a leftover socket file.
/// (`lapas serve` refuses to start while another server accepts connections on it.)
async fn bind_socket() -> Result<UnixListener> {
	let path = std::path::Path::new(API_SOCKET);
	let dir = path.parent().unwrap();
	std::fs::create_dir_all(dir)?;
	let _ = std::fs::remove_file(path);
	// created inside a private folder first, so it is never reachable with the default mode
	let staging = tempfile::Builder::new().prefix(".api-").tempdir_in(dir)?;
	let listener = UnixListener::bind(staging.path().join("socket"))?;
	std::fs::set_permissions(staging.path().join("socket"), std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
	std::fs::rename(staging.path().join("socket"), path)?;
	Ok(listener)
}

impl Api {
	/// Accept calls on the trusted socket, or with the web password as `Bearer` token.
	fn authorize<T>(&self, request: &Request<T>) -> Result<(), Status> {
		if self.trusted {
			return Ok(());
		}
		let password = request
			.metadata()
			.get("authorization")
			.and_then(|v| v.to_str().ok()?.strip_prefix("Bearer "));
		match password {
			Some(password) if password == self.shared.password => Ok(()),
			Some(_) => {
				tracing::info!("api call with wrong password");
				Err(Status::unauthenticated("wrong password"))
			},
			None => Err(Status::unauthenticated("password required")),
		}
	}
}

/// Errors of an operation, shown to the admin as they are.
fn failed(e: anyhow::Error) -> Status {
	Status::failed_precondition(format!("{e:#}"))
}

#[tonic::async_trait]
impl lapas_server::Lapas for Api {
	async fn list_users(&self, request: Request<Empty>) -> Result<Response<UserList>, Status> {
		self.authorize(&request)?;
		let online = self.shared.sessions.users_online();
		let users = self.shared.users.list().map_err(failed)?;
		let users = users
			.into_iter()
			.map(|(name, meta)| User {
				online: online.contains(&name),
				name,
				uid: meta.uid,
				display_name: meta.display_name,
			})
			.collect();
		Ok(Response::new(UserList { users }))
	}

	async fn add_user(&self, request: Request<AddUserRequest>) -> Result<Response<User>, Status> {
		self.authorize(&request)?;
		let AddUserRequest {
			name,
			display_name,
			password,
		} = request.into_inner();
		let meta = self.shared.users.add(&name, display_name, &password).await.map_err(failed)?;
		Ok(Response::new(User {
			name,
			uid: meta.uid,
			display_name: meta.display_name,
			online: false,
		}))
	}

	async fn delete_user(&self, request: Request<UserName>) -> Result<Response<Empty>, Status> {
		self.authorize(&request)?;
		let name = request.into_inner().name;
		self.shared.users.delete(&name, &self.shared.sessions).await.map_err(failed)?;
		Ok(Response::new(Empty {}))
	}

	async fn set_password(&self, request: Request<SetPasswordRequest>) -> Result<Response<Empty>, Status> {
		self.authorize(&request)?;
		let SetPasswordRequest { name, password } = request.into_inner();
		self.shared.users.set_password(&name, &password).await.map_err(failed)?;
		Ok(Response::new(Empty {}))
	}

	async fn reset_home(&self, request: Request<UserName>) -> Result<Response<Empty>, Status> {
		self.authorize(&request)?;
		let name = request.into_inner().name;
		self.shared.users.reset_home(&name, &self.shared.sessions).await.map_err(failed)?;
		Ok(Response::new(Empty {}))
	}

	async fn get_user_database(&self, _: Request<Empty>) -> Result<Response<UserDatabase>, Status> {
		let users = self.shared.users.list().map_err(failed)?;
		let users = users
			.into_iter()
			.map(|(name, meta)| UserRecord {
				name,
				uid: meta.uid,
				gid: GROUP_GID,
				display_name: meta.display_name,
				password_hash: meta.password_hash,
			})
			.collect();
		Ok(Response::new(UserDatabase {
			users,
			gid: GROUP_GID,
			group_name: GROUP_NAME.into(),
		}))
	}

	async fn get_forwarding(&self, request: Request<Empty>) -> Result<Response<Forwarding>, Status> {
		self.authorize(&request)?;
		let enabled = self.shared.forwarding.enabled();
		Ok(Response::new(Forwarding { enabled }))
	}

	async fn set_forwarding(&self, request: Request<Forwarding>) -> Result<Response<Forwarding>, Status> {
		self.authorize(&request)?;
		let enabled = request.into_inner().enabled;
		self.shared.forwarding.set(enabled).await.map_err(failed)?;
		Ok(Response::new(Forwarding { enabled }))
	}

	async fn list_images(&self, request: Request<Empty>) -> Result<Response<ImageList>, Status> {
		self.authorize(&request)?;
		let store = &self.shared.store;
		let in_use = self.shared.sessions.revisions_in_use();
		let mut images = Vec::new();
		for revision in store.revisions().map_err(failed)? {
			let meta = store.meta(revision).map_err(failed)?;
			images.push(Image {
				revision,
				parent: meta.parent,
				lapas_version: meta.lapas_version,
				committed: meta.committed,
				in_use: in_use.contains(&revision),
			});
		}
		Ok(Response::new(ImageList {
			images,
			pending: store.has_pending(),
			admin_session: self.shared.sessions.admin_active(),
		}))
	}

	async fn commit_image(&self, request: Request<Empty>) -> Result<Response<Revision>, Status> {
		self.authorize(&request)?;
		let _lock = self.shared.sessions.lock_admin().map_err(failed)?;
		let revision = self.shared.store.commit_pending().await.map_err(failed)?;
		Ok(Response::new(Revision { revision }))
	}

	async fn discard_image(&self, request: Request<Empty>) -> Result<Response<Empty>, Status> {
		self.authorize(&request)?;
		let _lock = self.shared.sessions.lock_admin().map_err(failed)?;
		self.shared.store.discard_pending().map_err(failed)?;
		Ok(Response::new(Empty {}))
	}

	async fn delete_image(&self, request: Request<Revision>) -> Result<Response<Empty>, Status> {
		self.authorize(&request)?;
		self.shared
			.sessions
			.delete_revision(request.into_inner().revision)
			.map_err(failed)?;
		Ok(Response::new(Empty {}))
	}

	type ImageShellStream = shell::OutputStream;

	async fn image_shell(&self, request: Request<Streaming<ShellInput>>) -> Result<Response<Self::ImageShellStream>, Status> {
		self.authorize(&request)?;
		let stream = shell::start(self.shared.clone(), request.into_inner()).await?;
		Ok(Response::new(stream))
	}
}

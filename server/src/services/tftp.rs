//! TFTP server reading boot files directly out of the guestdisk images.
//!
//! - `*/grub.cfg`: generated on every request.
//! - `rev/<revision>/<path>`: `<path>` inside that revision's image (kernel and initrd).
//! - `admin/<path>`: `<path>` inside the pending image if there is one, the latest revision's source
//!   image otherwise.
//! - everything else: `/boot` of the latest revision (shim, grub and its modules in `grub2/`).

use std::{
	collections::HashMap,
	io::Cursor,
	net::Ipv4Addr,
	path::PathBuf,
	sync::{Arc, Mutex, Weak},
};

use anyhow::{Context, Result, anyhow, bail};
use tftp_rs::{
	handler::{FsUpload, HandlerError, ReadRequest, WriteRequest},
	server::{ServerConfig, ServerEvent, run_with_socket},
};
use tokio::sync::{mpsc, watch};

use super::net;
use crate::{
	config::Config,
	datadir::Revision,
	image::{ImageStore, NETBOOT_DIR},
};

// ###############################################################
// # CONSTANTS

/// Kernel arguments of both boot entries. The root disk is `root=nbd:<server>:<export>`: only with
/// `root=` (not `netroot=`) dracut's nbd generator creates the /sysroot mount, and its nbd module
/// only supports export names together with the default NBD port (10809). The serial console comes
/// first, so the screen (the last console) stays the main one.
const CMDLINE: &str = "rd.neednet=1 ip=dhcp rw console=ttyS0,115200 console=tty0";

/// Boot menu settings; the menu is also shown on the first serial port (headless machines).
const GRUB_HEADER: &str = "set default=user\nset timeout=5\n\
	if serial --unit=0 --speed=115200; then\n\tterminal_input --append serial\n\tterminal_output --append serial\nfi\n";

/// Folder of the grub.cfg hooks (see `res/guest/boot/grub2/cfghooks`). Like the kernel paths of the
/// entries, relative to the TFTP root: `/boot` of the latest revision.
const GRUB_HOOKS_DIR: &str = "/grub2/cfghooks";

/// Largest RFC 7440 window a client may negotiate. UEFI firmware asks for one (shim and grub), GRUB
/// itself does not.
const MAX_WINDOW_SIZE: u16 = 64;

// ###############################################################

type Cache = Arc<Mutex<HashMap<(PathBuf, String), Weak<[u8]>>>>;

/// A requested path, see the module documentation.
#[derive(Debug, PartialEq)]
enum RequestPath<'a> {
	/// `grub.cfg` in any folder.
	GrubCfg,
	/// `rev/<revision>/<file>`
	Revision(Revision, &'a str),
	/// `admin/<file>`
	Admin(&'a str),
	/// Anything else: a file in `/boot`.
	Netboot(&'a str),
}

impl<'a> RequestPath<'a> {
	fn parse(path: &'a str) -> Result<Self> {
		let path = path.trim_start_matches('/');
		if path == "grub.cfg" || path.ends_with("/grub.cfg") {
			return Ok(Self::GrubCfg);
		}
		Ok(match path.split_once('/') {
			Some(("rev", rest)) => {
				let (rev, file) = rest.split_once('/').context("invalid revision path")?;
				Self::Revision(rev.parse().context("invalid revision")?, file)
			},
			Some(("admin", file)) => Self::Admin(file),
			_ => Self::Netboot(path),
		})
	}
}

/// Serves the boot files: the generated `grub.cfg` and files from the guestdisk images.
struct Handler {
	store: ImageStore,
	server: Ipv4Addr,
	/// Port of the HTTP API, for the guest agent.
	api_port: u16,
	/// Contents of files currently being transferred, so concurrent clients share them.
	cache: Cache,
}

/// Serve the boot files via TFTP on the internal network.
pub async fn run(config: &Config, store: ImageStore) -> Result<()> {
	let handler = Handler {
		store,
		server: config.network.internal.ipv4.addr(),
		api_port: config.web.listen_addr.port(),
		cache: Default::default(),
	};
	let (events, event_rx) = mpsc::unbounded_channel();
	tokio::spawn(log_events(event_rx));
	// the server stops once the sender is gone, so it is kept until the server ends
	let (_shutdown, shutdown_rx) = watch::channel(false);
	let server_config = ServerConfig {
		enable_write: false,
		max_window_size: MAX_WINDOW_SIZE,
		..Default::default()
	};
	let (addr, nic) = (config.tftp.listen_addr, &config.network.internal.nic);
	// bound here rather than by tftp-rs, for IP_FREEBIND. Its transfer sockets then aren't bound to
	// the nic, but they are connected to the client, so they only talk to it
	let socket = net::std_udp_socket(addr, nic).with_context(|| format!("binding {addr} on {nic}"))?;
	tracing::info!(%addr, %nic, "tftp server listening");
	run_with_socket(socket, handler, events, shutdown_rx, server_config).await
}

/// Log what the server reports. The handler logs requests itself; progress is not logged.
async fn log_events(mut events: mpsc::UnboundedReceiver<ServerEvent>) {
	while let Some(event) = events.recv().await {
		match event {
			// the listening line is logged by `run`, in the format of the other services
			ServerEvent::Log(line) if line.starts_with("Listening on") => {},
			ServerEvent::Log(line) => tracing::debug!("{line}"),
			ServerEvent::TransferFailed { id, error } => tracing::debug!(id, error, "tftp transfer failed"),
			_ => {},
		}
	}
}

impl tftp_rs::handler::Handler for Handler {
	type Reader = Cursor<Arc<[u8]>>;
	/// Never created: uploads are disabled.
	type Writer = FsUpload;

	async fn read(&self, request: ReadRequest<'_>) -> Result<(Self::Reader, Option<u64>), HandlerError> {
		let (client, path) = (request.peer, request.filename);
		match self.file(path).await {
			Ok(data) => {
				tracing::debug!(%client, path, size = data.len(), "tftp transfer");
				let len = data.len() as u64;
				Ok((Cursor::new(data), Some(len)))
			},
			Err(e) => {
				tracing::info!(%client, path, error = format!("{e:#}"), "tftp request failed");
				Err(HandlerError::not_found(e))
			},
		}
	}

	async fn write(&self, _: WriteRequest<'_>) -> Result<Self::Writer, HandlerError> {
		Err(HandlerError::illegal_operation(anyhow!("uploads are not supported")))
	}
}

impl Handler {
	/// Content of the requested file: the generated `grub.cfg`, or a file read from a guestdisk image.
	async fn file(&self, path: &str) -> Result<Arc<[u8]>> {
		let (image, inner) = match RequestPath::parse(path)? {
			RequestPath::GrubCfg => return Ok(self.grub_cfg()?.into_bytes().into()),
			RequestPath::Revision(rev, file) => (self.store.image(rev), format!("/{file}")),
			RequestPath::Admin(file) if self.store.has_pending() => (self.store.pending_image(), format!("/{file}")),
			RequestPath::Admin(file) => (self.store.source(self.latest()?), format!("/{file}")),
			RequestPath::Netboot(file) => (self.store.image(self.latest()?), format!("{NETBOOT_DIR}/{file}")),
		};
		if !image.is_file() {
			bail!("{} does not exist", image.display());
		}
		self.read_cached(image, inner).await
	}

	/// The file `inner` of the guestdisk `image`; shared with transfers of it that are still running.
	async fn read_cached(&self, image: PathBuf, inner: String) -> Result<Arc<[u8]>> {
		let key = (image, inner);
		if let Some(data) = self.cache.lock().unwrap().get(&key).and_then(Weak::upgrade) {
			return Ok(data);
		}
		let (image, inner) = key.clone();
		let data: Arc<[u8]> = tokio::task::spawn_blocking(move || -> Result<Vec<u8>> {
			let fs = ext4_view::Ext4::load_from_path(&image).with_context(|| format!("opening {}", image.display()))?;
			Ok(fs.read(inner.as_str())?)
		})
		.await??
		.into();
		let mut cache = self.cache.lock().unwrap();
		cache.retain(|_, data| data.strong_count() > 0);
		cache.insert(key, Arc::downgrade(&data));
		Ok(data)
	}

	/// The newest published revision; fails if there is none.
	fn latest(&self) -> Result<Revision> {
		self.store.latest()?.context("there is no published revision")
	}

	/// The GRUB menu, with entries booting the latest revision; the `init` hook comes right before them.
	fn grub_cfg(&self) -> Result<String> {
		let latest = self.latest()?;
		let (server, api_port) = (self.server, self.api_port);
		// `mode` is the menu entry id and the guest's lapas.mode; `dir` the TFTP folder of kernel and initrd
		let entry = |title: &str, mode: &str, dir: &str, export: &str| {
			format!(
				"menuentry '{title}' --id {mode} {{\n\
				 \techo 'Loading kernel ...'\n\
				 \tlinux /{dir}/boot/vmlinuz {CMDLINE} root=nbd:{server}:{export} lapas.mode={mode} lapas.api={server}:{api_port}\n\
				 \techo 'Loading initrd ...'\n\
				 \tinitrd /{dir}/boot/initrd\n\
				 }}\n"
			)
		};
		let user = entry(
			&format!("LAPAS (revision {latest})"),
			"user",
			&format!("rev/{latest}"),
			&format!("user/{latest}/guestdisk.img"),
		);
		let admin = entry("LAPAS Admin", "admin", "admin", "admin/guestdisk.img");
		Ok(format!("{GRUB_HEADER}\nsource {GRUB_HOOKS_DIR}/init\n\n{user}\n{admin}"))
	}
}

#[cfg(test)]
mod tests {
	use super::RequestPath::{self, *};

	#[test]
	fn parse_request_paths() {
		let parse = |p| RequestPath::parse(p).unwrap();
		assert_eq!(parse("grub.cfg"), GrubCfg);
		assert_eq!(parse("/grub2/x86_64-efi/grub.cfg"), GrubCfg);
		assert_eq!(parse("rev/42/boot/vmlinuz"), Revision(42, "boot/vmlinuz"));
		assert_eq!(parse("/admin/boot/initrd"), Admin("boot/initrd"));
		assert_eq!(parse("shim.efi"), Netboot("shim.efi"));
		assert_eq!(parse("grub2/i386-pc/core.0"), Netboot("grub2/i386-pc/core.0"));
		assert!(RequestPath::parse("rev/x/boot/vmlinuz").is_err());
		assert!(RequestPath::parse("rev/42").is_err());
	}
}

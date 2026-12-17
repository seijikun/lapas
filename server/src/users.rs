//! Player accounts: `users/<name>/user.json` plus the sparse home disk `users/<name>/home.img`.

use std::{fs, mem::DropGuard, path::Path};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha_crypt::{PasswordHasher, ShaCrypt};
use tokio::sync::Mutex;

use crate::{
	datadir::{DataDir, HOME_IMG, USER_META},
	env,
	image::ImageStore,
	services::NbdSessions,
};

// ###############################################################
// # CONSTANTS

/// Group of all players (and of the base user `lapas`).
pub const GROUP_GID: u32 = 1000;
pub const GROUP_NAME: &str = "lanparty";
const FIRST_UID: u32 = 10000;

// ###############################################################

/// Content of `user.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserMeta {
	pub uid: u32,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub display_name: Option<String>,
	/// SHA-512-crypt
	pub password_hash: String,
}

/// The players of a data folder: metadata and home disks.
pub struct UserStore {
	dir: DataDir,
	store: ImageStore,
	home_size: u64,
	/// Serializes modifications.
	lock: Mutex<()>,
}

impl UserStore {
	/// The players of the data folder `dir`, with home disks of `home_size` bytes.
	pub fn new(dir: DataDir, store: ImageStore, home_size: u64) -> Self {
		Self {
			dir,
			store,
			home_size,
			lock: Mutex::new(()),
		}
	}

	/// All users, sorted by name.
	pub fn list(&self) -> Result<Vec<(String, UserMeta)>> {
		let mut users = Vec::new();
		for entry in fs::read_dir(self.dir.users())? {
			let name = entry?.file_name().into_string().unwrap_or_default();
			if valid_name(&name) {
				users.push((name.clone(), read_meta(&self.dir.user(&name))?));
			}
		}
		users.sort_by(|a, b| a.0.cmp(&b.0));
		Ok(users)
	}

	/// Create the player `name` including a fresh, empty home disk.
	pub async fn add(&self, name: &str, display_name: Option<String>, password: &str) -> Result<UserMeta> {
		let _lock = self.lock.lock().await;
		ensure!(valid_name(name), "invalid user name {name:?}: use up to 32 of a-z, 0-9, _ and -, starting with a letter or _");
		ensure!(!password.is_empty(), "the password must not be empty");
		ensure!(!self.dir.user(name).exists(), "user {name} already exists");
		ensure!(!self.guest_users()?.iter().any(|n| n == name), "{name} is a user of the guest OS");

		let next_uid = self.dir.next_uid();
		let uid = fs::read_to_string(&next_uid)
			.ok()
			.and_then(|s| s.trim().parse().ok())
			.unwrap_or(FIRST_UID);
		let meta = UserMeta {
			uid,
			display_name,
			password_hash: hash(password)?,
		};
		// assemble in a hidden folder, so a user folder is always complete
		let staging = self.dir.users().join(format!(".{name}.new"));
		let _ = fs::remove_dir_all(&staging);
		fs::create_dir(&staging)?;
		let result = async {
			self.make_home(&staging.join(HOME_IMG), uid).await?;
			write_meta(&staging, &meta)?;
			fs::write(&next_uid, format!("{}\n", uid + 1))?;
			fs::rename(&staging, self.dir.user(name))?;
			Ok::<_, anyhow::Error>(())
		}
		.await;
		if result.is_err() {
			let _ = fs::remove_dir_all(&staging);
		}
		result?;
		tracing::info!(name, uid, "user added");
		Ok(meta)
	}

	/// Delete a user including the home disk, refused while it is attached.
	pub async fn delete(&self, name: &str, sessions: &NbdSessions) -> Result<()> {
		let _lock = self.lock.lock().await;
		self.existing(name)?;
		sessions.delete_user(name)?;
		tracing::info!(name, "user deleted");
		Ok(())
	}

	/// Replace the home disk of the player `name` with a fresh, empty one, refused while it is attached.
	pub async fn reset_home(&self, name: &str, sessions: &NbdSessions) -> Result<()> {
		let _lock = self.lock.lock().await;
		let dir = self.existing(name)?;
		let uid = read_meta(&dir)?.uid;
		// format next to the old disk first, then swap it in while no session can attach
		let fresh = dir.join(format!("{HOME_IMG}.new"));
		let _ = fs::remove_file(&fresh);
		self.make_home(&fresh, uid).await?;
		sessions.replace_home(name, &fresh).inspect_err(|_| {
			let _ = fs::remove_file(&fresh);
		})?;
		tracing::info!(name, "home disk reset");
		Ok(())
	}

	/// Replace the password of the player `name`.
	pub async fn set_password(&self, name: &str, password: &str) -> Result<()> {
		let _lock = self.lock.lock().await;
		ensure!(!password.is_empty(), "the password must not be empty");
		let dir = self.existing(name)?;
		let mut meta = read_meta(&dir)?;
		meta.password_hash = hash(password)?;
		write_meta(&dir, &meta)?;
		tracing::info!(name, "password changed");
		Ok(())
	}

	/// Create the empty, sparse home disk `path` owned by `uid`; removed again on failure.
	async fn make_home(&self, path: &Path, uid: u32) -> Result<()> {
		let file = fs::File::create_new(path)?;
		let guard = DropGuard::new(path, |path| {
			let _ = fs::remove_file(path);
		});
		file.set_len(self.home_size)?;
		let status = env::command("mkfs.ext4")?
			.args(["-q", "-F", "-L", "home", "-E"])
			.arg(format!("root_owner={uid}:{GROUP_GID}"))
			.arg(path)
			.status()
			.await?;
		ensure!(status.success(), "mkfs.ext4 failed ({status})");
		DropGuard::dismiss(guard);
		Ok(())
	}

	/// Folder of the player `name`, failing if there is no such player.
	fn existing(&self, name: &str) -> Result<std::path::PathBuf> {
		let dir = self.dir.user(name);
		if !valid_name(name) || !dir.join(USER_META).is_file() {
			bail!("user {name} does not exist");
		}
		Ok(dir)
	}

	/// Users of the guest OS (latest revision), which players must not shadow.
	fn guest_users(&self) -> Result<Vec<String>> {
		let Some(latest) = self.store.latest()? else { return Ok(Vec::new()) };
		let fs = ext4_view::Ext4::load_from_path(self.store.image(latest))
			.with_context(|| format!("reading the users of the guest OS (revision {latest})"))?;
		let passwd = fs.read_to_string("/etc/passwd").unwrap_or_default();
		Ok(passwd.lines().filter_map(|l| l.split(':').next()).map(str::to_owned).collect())
	}
}

/// Like useradd's default: `[a-z_][a-z0-9_-]{0,31}`. Also keeps names usable as file names.
pub fn valid_name(name: &str) -> bool {
	let mut chars = name.chars();
	name.len() <= 32
		&& chars.next().is_some_and(|c| c.is_ascii_lowercase() || c == '_')
		&& chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

/// glibc/libxcrypt only use the first 16 salt characters: 12 bytes are exactly 16 in crypt's base64.
/// (sha-crypt's default salt is longer, which crypt() truncates, so the hash would never match.)
fn hash(password: &str) -> Result<String> {
	let mut salt = [0; 12];
	getrandom::fill(&mut salt).map_err(|e| anyhow::anyhow!("getting random bytes failed: {e}"))?;
	let hash = ShaCrypt::default()
		.hash_password_with_salt(password.as_bytes(), &salt)
		.map_err(|e| anyhow::anyhow!("hashing the password failed: {e}"))?;
	Ok(hash.as_str().to_owned())
}

/// Read a player's `user.json`.
fn read_meta(dir: &Path) -> Result<UserMeta> {
	let path = dir.join(USER_META);
	serde_json::from_slice(&fs::read(&path)?).with_context(|| format!("parsing {}", path.display()))
}

/// Write a player's `user.json` atomically.
fn write_meta(dir: &Path, meta: &UserMeta) -> Result<()> {
	let (path, tmp) = (dir.join(USER_META), dir.join(".user.json.tmp"));
	fs::write(&tmp, serde_json::to_vec_pretty(meta)?)?;
	fs::rename(&tmp, path)?;
	Ok(())
}

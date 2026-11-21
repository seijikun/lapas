//! Download of the newest openSUSE Tumbleweed rootfs tarball.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use reqwest::Client;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

// ###############################################################
// # CONSTANTS

const APPLIANCES: &str = "https://download.opensuse.org/tumbleweed/appliances/";
const PROGRESS_STEP: u64 = 64 << 20;

// ###############################################################

/// The appliance folder's `?jsontable` listing.
#[derive(Deserialize)]
struct Listing {
	data: Vec<ListingEntry>,
}

/// A file of the appliance listing.
#[derive(Deserialize)]
struct ListingEntry {
	name: String,
	#[serde(default)]
	mtime: u64,
}

/// `openSUSE-Tumbleweed-<snapshot>.x86_64.tar.xz`
fn is_rootfs(name: &str) -> bool {
	let snapshot = name
		.strip_prefix("openSUSE-Tumbleweed-")
		.and_then(|n| n.strip_suffix(".x86_64.tar.xz"));
	snapshot.is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
}

/// Download the newest rootfs tarball into `dir` and verify its checksum.
pub async fn rootfs(dir: &Path) -> Result<PathBuf> {
	let client = Client::builder().user_agent("lapas").build()?;
	let listing = client
		.get(format!("{APPLIANCES}?jsontable"))
		.send()
		.await?
		.error_for_status()?
		.bytes()
		.await?;
	let listing: Listing = serde_json::from_slice(&listing).context("parsing the appliance listing")?;
	let name = listing
		.data
		.into_iter()
		.filter(|e| is_rootfs(&e.name))
		.max_by_key(|e| e.mtime)
		.map(|e| e.name);
	let name = name.context("no openSUSE Tumbleweed rootfs tarball found")?;
	let checksum = client
		.get(format!("{APPLIANCES}{name}.sha256"))
		.send()
		.await?
		.error_for_status()?
		.text()
		.await?;
	let expected = checksum.split_whitespace().next().context("empty checksum file")?.to_lowercase();
	let rootfs = dir.join(&name);
	fetch(&client, &format!("{APPLIANCES}{name}"), &rootfs, &expected)
		.await
		.with_context(|| format!("downloading {name}"))?;
	Ok(rootfs)
}

/// Download `url` to `path`, logging progress, and verify its SHA-256 checksum.
async fn fetch(client: &Client, url: &str, path: &Path, sha256: &str) -> Result<()> {
	let mut response = client.get(url).send().await?.error_for_status()?;
	let total = response.content_length().unwrap_or(0);
	tracing::info!(url, size = total, "downloading");
	let mut file = tokio::fs::File::create(path)
		.await
		.with_context(|| format!("creating {}", path.display()))?;
	let (mut hasher, mut done, mut reported) = (Sha256::new(), 0u64, 0u64);
	while let Some(chunk) = response.chunk().await? {
		hasher.update(&chunk);
		file.write_all(&chunk)
			.await
			.with_context(|| format!("writing {}", path.display()))?;
		done += chunk.len() as u64;
		if done - reported >= PROGRESS_STEP {
			reported = done;
			tracing::info!("downloaded {} of {} MiB", done >> 20, total >> 20);
		}
	}
	file.sync_all().await?;
	let actual: String = hasher.finalize().iter().map(|b| format!("{b:02x}")).collect();
	ensure!(actual == sha256, "checksum mismatch for {url}: expected {sha256}, got {actual}");
	Ok(())
}

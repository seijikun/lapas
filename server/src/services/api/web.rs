//! The web interface (`web/dist`), embedded into release builds. Debug builds serve none: use the vite dev
//! server (`npm run dev` in server/web), which proxies the API.

use axum::{
	http::{StatusCode, Uri, header},
	response::{IntoResponse, Response},
};

// ###############################################################

/// The built web interface, embedded in release builds.
#[derive(rust_embed::Embed)]
#[folder = "web/dist"]
struct Dist;

/// Files by path; everything else gets the app (index.html).
pub async fn serve(uri: Uri) -> Response {
	let path = uri.path().trim_start_matches('/');
	let (path, file) = match Dist::get(path) {
		Some(file) => (path, file),
		None => match Dist::get("index.html") {
			Some(file) => ("index.html", file),
			None => return StatusCode::NOT_FOUND.into_response(),
		},
	};
	// vite puts a content hash into the names of everything below assets/
	let cache = if path.starts_with("assets/") { "public, max-age=31536000, immutable" } else { "no-cache" };
	(
		[(header::CONTENT_TYPE, file.metadata.mimetype()), (header::CACHE_CONTROL, cache)],
		file.data,
	)
		.into_response()
}

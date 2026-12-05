//! Static asset serving for the built SPA.
//!
//! Files are read from `--web` on every request (no `include_dir!`), so
//! `vite build --watch` keeps a running server current. Path normalisation
//! rejects `..` and absolute components before touching the filesystem, the
//! same discipline `crates/pi-phone-server/src/http.rs` uses for its embedded
//! assets.

use std::path::{Component, Path, PathBuf};

use axum::body::Body;
use axum::extract::State;
use axum::http::{header, HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Response};

use crate::state::AppState;

/// Resolve a request path below `root`, or `None` if it would escape.
pub fn resolve(root: &Path, requested: &str) -> Option<PathBuf> {
    let mut cleaned = PathBuf::new();
    for component in Path::new(requested.trim_start_matches('/')).components() {
        match component {
            Component::Normal(part) => {
                let part = part.to_str()?;
                // A dotfile is never part of the build output.
                if part.starts_with('.') {
                    return None;
                }
                cleaned.push(part);
            }
            Component::CurDir => {}
            // `..`, a root, or a prefix: never allowed.
            _ => return None,
        }
    }
    if cleaned.as_os_str().is_empty() {
        return None;
    }
    Some(root.join(cleaned))
}

fn cache_control(path: &Path) -> &'static str {
    // `index.html` names hashed assets, so it must never be cached; everything
    // under `assets/` is content-hashed by Vite and can be cached forever.
    if path.file_name().is_some_and(|name| name == "index.html") {
        "no-cache"
    } else {
        "public, max-age=31536000, immutable"
    }
}

async fn file_response(path: &Path) -> Response {
    let Ok(bytes) = tokio::fs::read(path).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let mime = mime_guess::from_path(path).first_or_octet_stream();
    let content_type = HeaderValue::from_str(mime.as_ref())
        .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"));
    let cache = HeaderValue::from_static(cache_control(path));
    (
        [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, cache),
        ],
        bytes,
    )
        .into_response()
}

/// Serve a file from the web root, falling back to `index.html` for client-side
/// routes (anything without a file extension). `/api/*` is matched by a real
/// route first, so it never reaches this handler.
pub async fn serve(State(state): State<AppState>, uri: Uri) -> Response {
    let requested = uri.path();

    if let Some(path) = resolve(&state.config.web_dir, requested) {
        if tokio::fs::metadata(&path)
            .await
            .is_ok_and(|metadata| metadata.is_file())
        {
            return file_response(&path).await;
        }
    }

    // A request for something that looks like a file (has an extension) is a
    // genuine 404; a path without one is a SPA route.
    let looks_like_file = Path::new(requested.trim_end_matches('/'))
        .extension()
        .is_some();
    if looks_like_file {
        return StatusCode::NOT_FOUND.into_response();
    }

    let index = state.config.web_dir.join("index.html");
    match tokio::fs::read(&index).await {
        Ok(bytes) => (
            [
                (
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("text/html; charset=utf-8"),
                ),
                (header::CACHE_CONTROL, HeaderValue::from_static("no-cache")),
            ],
            Body::from(bytes),
        )
            .into_response(),
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            "the site has not been built yet: run `npm run build` in site/web, \
             or start `npm run watch` and pass `--web site/web/dist`",
        )
            .into_response(),
    }
}

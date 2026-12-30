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

fn cache_control(root: &Path, path: &Path) -> &'static str {
    cache_control_for(path.strip_prefix(root).unwrap_or(path))
}

/// The `Cache-Control` value for a file **relative to the web root**.
///
/// Only Vite's content-hashed build output in `assets/` may be cached forever:
/// its file name changes whenever the bytes do. `index.html` names those hashed
/// assets, so it must be revalidated. Everything else — `favicon.svg`,
/// `robots.txt`, `install.sh`, any hand-placed file in `dist/` — keeps its name
/// across edits, so `immutable` would pin a stale copy in every browser for a
/// year and replacing the file could never reach it.
fn cache_control_for(relative: &Path) -> &'static str {
    let in_hashed_assets = matches!(
        relative.components().next(),
        Some(Component::Normal(part)) if part == "assets"
    );
    if in_hashed_assets {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    }
}

async fn file_response(root: &Path, path: &Path) -> Response {
    let Ok(bytes) = tokio::fs::read(path).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let mime = mime_guess::from_path(path).first_or_octet_stream();
    let content_type = HeaderValue::from_str(mime.as_ref())
        .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"));
    let cache = HeaderValue::from_static(cache_control(root, path));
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
            return file_response(&state.config.web_dir, &path).await;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashed_assets_are_immutable() {
        assert_eq!(
            cache_control_for(Path::new("assets/DocView-CMzTIgTL.js")),
            "public, max-age=31536000, immutable"
        );
        assert_eq!(
            cache_control_for(Path::new("assets/nested/chunk-abc.css")),
            "public, max-age=31536000, immutable"
        );
    }

    #[test]
    fn revalidated_files_are_not_immutable() {
        // `index.html` names the hashed assets, so it must never be cached.
        assert_eq!(cache_control_for(Path::new("index.html")), "no-cache");
        // A name that survives an edit: caching these as immutable would make
        // replacing them unreachable for a year.
        for path in [
            "favicon.svg",
            "favicon.ico",
            "robots.txt",
            "og.svg",
            "install.sh",
            "install.ps1",
            "assets-notes.txt",
        ] {
            assert_eq!(
                cache_control_for(Path::new(path)),
                "no-cache",
                "{path} keeps its name across edits"
            );
        }
    }

    #[test]
    fn cache_control_strips_the_web_root() {
        let root = Path::new("site/web/dist");
        assert_eq!(
            cache_control(root, &root.join("assets/index-abc.js")),
            "public, max-age=31536000, immutable"
        );
        assert_eq!(cache_control(root, &root.join("robots.txt")), "no-cache");
        // A path outside the root is treated as relative to it rather than
        // inheriting the asset policy from a coincidental `assets` component.
        assert_eq!(cache_control(root, Path::new("robots.txt")), "no-cache");
    }
}

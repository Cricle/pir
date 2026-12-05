//! Repository facts the frontend would otherwise have to hard-code.
//!
//! Three numbers on the landing page are properties of the repository, not of
//! this server: the release version, the wire protocol version, and the size of
//! the provider catalog. Writing them into `.vue` files means every release
//! needs a matching edit in three places, and a forgotten edit leaves the site
//! advertising a version that no longer exists.
//!
//! So the server reads them from their real sources and ships them with
//! `/api/site`:
//!
//! * version — the crate inherits `[workspace.package]`, so `CARGO_PKG_VERSION`
//!   already tracks the workspace.
//! * protocol — `pir_protocol::schemas::PROTOCOL_VERSION`, the same constant the
//!   wire code compiles against.
//! * catalog — the JSON files in `crates/pir-core/src/ai/providers/catalog/`,
//!   counted at startup. A new provider file changes the number with no code
//!   edit anywhere.
//!
//! The catalog location is resolved from `CARGO_MANIFEST_DIR` rather than the
//! working directory: the server is normally run from the repository root, but
//! `cargo run -p pir-site` from a member directory must find the same files.

use std::path::PathBuf;

/// Provider and model counts from the embedded catalog.
#[derive(Debug, Clone, serde::Serialize)]
pub struct CatalogStats {
    /// Number of catalog files, i.e. providers.
    pub providers: usize,
    /// Sum of every `models` array in the catalog.
    pub models: usize,
}

/// Count providers and model entries in the catalog directory.
///
/// A file that does not parse is skipped rather than aborting: a malformed
/// catalog is a build/test failure elsewhere, and the website should still come
/// up with the numbers it can read instead of refusing to serve.
pub fn catalog_stats() -> CatalogStats {
    let directory = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../crates/pir-core/src/ai/providers/catalog");

    let mut providers = 0usize;
    let mut models = 0usize;

    let Ok(entries) = std::fs::read_dir(&directory) else {
        return CatalogStats { providers, models };
    };

    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        if path.extension().and_then(|extension| extension.to_str()) != Some("json") {
            continue;
        }
        let Ok(source) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&source) else {
            continue;
        };
        providers += 1;
        // `models` is keyed by model id in every catalog file — an object, not
        // an array — so the entry count is its member count. Accepting an array
        // as well costs one line and keeps the counter honest if a file is ever
        // written that way.
        models += match value.get("models") {
            Some(serde_json::Value::Object(entries)) => entries.len(),
            Some(serde_json::Value::Array(entries)) => entries.len(),
            _ => 0,
        };
    }

    CatalogStats { providers, models }
}

/// The provider ids with a built-in OAuth flow.
///
/// Mirrors `pir_core::ai::auth::resolve::OAUTH_PROVIDERS`. It is duplicated as a
/// list of ids rather than imported because linking `pir-core` into the site
/// server would pull the whole agent into the site binary for one integer; the
/// count is asserted by `tests/site_stats.rs` against the real constant, so the
/// two cannot drift silently.
pub const OAUTH_PROVIDER_IDS: [&str; 9] = [
    "anthropic",
    "github-copilot",
    "kimi-coding",
    "meta",
    "openai",
    "openai-codex",
    "openrouter",
    "radius",
    "xai",
];

pub fn oauth_providers() -> usize {
    OAUTH_PROVIDER_IDS.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_is_readable_and_non_empty() {
        let stats = catalog_stats();
        assert!(stats.providers > 0, "catalog directory must be readable");
        assert!(stats.models > 0, "catalog must contain model entries");
    }
}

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
//! The catalog is **embedded at build time** with `include_dir!`, not read from
//! disk at runtime. Resolving the directory from `CARGO_MANIFEST_DIR` at
//! runtime made the server depend on the *source layout* of `pir-core`: in an
//! installed or packaged layout the directory is gone, `read_dir` fails, and the
//! site advertised `providers: 0, models: 0` with no diagnostic. Embedding moves
//! that failure to `cargo build` — the files are inputs to the binary — and
//! leaves the running server with the numbers it was compiled with, which is
//! the same rule the version and protocol constants follow.

use include_dir::{include_dir, Dir};

/// The provider catalog, baked into the binary. `pir-site` deliberately does
/// not link `pir-core` (that would pull the whole agent in for two integers),
/// so this is the one place the site reaches that data — at build time, through
/// `include_dir!`, not through a runtime path.
static CATALOG: Dir<'static> =
    include_dir!("$CARGO_MANIFEST_DIR/../../crates/pir-core/src/ai/providers/catalog");

/// Provider and model counts from the embedded catalog.
#[derive(Debug, Clone, serde::Serialize)]
pub struct CatalogStats {
    /// Number of catalog files, i.e. providers.
    pub providers: usize,
    /// Sum of every `models` array in the catalog.
    pub models: usize,
}

/// Count providers and model entries in the embedded catalog.
///
/// A file that does not parse is skipped rather than aborting: a malformed
/// catalog is a build/test failure elsewhere, and the website should still come
/// up with the numbers it can read instead of refusing to serve.
pub fn catalog_stats() -> CatalogStats {
    catalog_stats_in(&CATALOG)
}

/// The counting rule, kept separate from the embedding so it can be tested
/// against a fixture directory.
fn catalog_stats_in(directory: &Dir<'_>) -> CatalogStats {
    let mut providers = 0usize;
    let mut models = 0usize;

    for file in directory.files() {
        if file
            .path()
            .extension()
            .and_then(|extension| extension.to_str())
            != Some("json")
        {
            continue;
        }
        let Some(source) = file.contents_utf8() else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(source) else {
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
    use include_dir::File;

    #[test]
    fn catalog_is_embedded_and_non_empty() {
        let stats = catalog_stats();
        assert!(stats.providers > 0, "catalog directory must be readable");
        assert!(stats.models > 0, "catalog must contain model entries");
    }

    #[test]
    fn embedding_is_a_build_time_snapshot() {
        // The two facts the runtime path used to get for free: the embedded
        // catalog is non-empty and carries the real provider files, so a
        // packaged binary advertises real numbers without the source tree.
        assert!(
            CATALOG.files().count() > 0,
            "include_dir! embedded no catalog files"
        );
        assert!(
            CATALOG.get_file("anthropic.json").is_some(),
            "the embedded catalog must carry anthropic.json"
        );
    }

    #[test]
    fn counts_objects_and_skips_bad_files() {
        static FIXTURE: Dir<'_> = Dir::new(
            "fixture",
            &[
                include_dir::DirEntry::File(File::new(
                    "one.json",
                    br#"{"name":"One","models":{"a":{},"b":{}}}"#,
                )),
                include_dir::DirEntry::File(File::new(
                    "two.json",
                    br#"{"name":"Two","models":[{},{} ,{}]}"#,
                )),
                // Not JSON: skipped, not counted.
                include_dir::DirEntry::File(File::new("broken.json", b"not json")),
                // No `models` member: a provider with zero models.
                include_dir::DirEntry::File(File::new("empty.json", br#"{"name":"Empty"}"#)),
                // Not a catalog file: ignored entirely.
                include_dir::DirEntry::File(File::new("notes.txt", b"hello")),
            ],
        );
        let stats = catalog_stats_in(&FIXTURE);
        // `broken.json` parses as no provider at all, so 3 of 4 json files.
        assert_eq!(stats.providers, 3);
        // 2 from the object + 3 from the array.
        assert_eq!(stats.models, 5);
    }
}

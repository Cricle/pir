//! The site server reports facts about the repository, and this is the check
//! that keeps a reported fact equal to the real one.
//!
//! `pir-site` deliberately does not link `pir-core` — that would pull the whole
//! agent (QuickJS, SWC, every tool) into a static-file server for a handful of
//! integers. So the OAuth provider list in `site/server/src/stats.rs` is a copy.
//! A copy is only safe if something fails when the two drift, which is what
//! this test is for.
//!
//! The list is read out of the server source rather than imported because
//! `pir-site` is a binary crate: there is no library to link against from here.

use std::path::{Path, PathBuf};

fn stats_source() -> String {
    // `CARGO_MANIFEST_DIR` is the root package (the crate that owns `tests/`),
    // so the site server sits one level down from it.
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("site/server/src/stats.rs");
    std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("{} must be readable: {error}", path.display()))
}

/// The string literals inside the `OAUTH_PROVIDER_IDS` initializer.
fn declared_oauth_ids(source: &str) -> Vec<&str> {
    let body = source
        .split("pub const OAUTH_PROVIDER_IDS:")
        .nth(1)
        .expect("stats.rs must declare OAUTH_PROVIDER_IDS");
    let initializer = body
        .split('=')
        .nth(1)
        .expect("OAUTH_PROVIDER_IDS must have an initializer");
    let array = initializer
        .split(';')
        .next()
        .expect("the initializer must terminate");
    array
        .lines()
        .filter_map(|line| line.trim().strip_prefix('"'))
        .filter_map(|line| line.split('"').next())
        .filter(|id| !id.is_empty())
        .collect()
}

#[test]
fn site_oauth_list_matches_the_real_registry() {
    let source = stats_source();
    let mut declared = declared_oauth_ids(&source);

    // The declared array length is part of the type, so a list that grew
    // without updating the length would not compile — but a list that was
    // reordered or lost a member would. Compare as sets to catch both.
    let length: usize = source
        .split("pub const OAUTH_PROVIDER_IDS: [&str; ")
        .nth(1)
        .and_then(|rest| rest.split(']').next())
        .and_then(|value| value.trim().parse().ok())
        .expect("OAUTH_PROVIDER_IDS must carry an explicit array length");
    assert_eq!(
        length,
        declared.len(),
        "the declared array length must equal the number of listed ids"
    );

    let mut truth: Vec<&str> = pir_core::ai::auth::OAUTH_PROVIDERS.to_vec();

    declared.sort_unstable();
    truth.sort_unstable();

    assert_eq!(
        truth, declared,
        "site/server/src/stats.rs OAUTH_PROVIDER_IDS drifted from \
         pir_core::ai::auth::OAUTH_PROVIDERS — update the copy in stats.rs"
    );
}

#[test]
fn catalog_count_matches_the_catalog_directory() {
    let directory =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("crates/pir-core/src/ai/providers/catalog");
    let files: Vec<_> = std::fs::read_dir(&directory)
        .unwrap_or_else(|error| panic!("{} must be readable: {error}", directory.display()))
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|value| value.to_str()) == Some("json"))
        .collect();
    assert!(
        files.len() >= 40,
        "the catalog should hold every provider file, found {}",
        files.len()
    );

    for path in &files {
        let source = std::fs::read_to_string(path)
            .unwrap_or_else(|error| panic!("{} must be readable: {error}", path.display()));
        let value: serde_json::Value = serde_json::from_str(&source)
            .unwrap_or_else(|error| panic!("{} must parse as JSON: {error}", path.display()));
        // Catalog files key `models` by model id (an object); the site counts
        // its members. An array would work too, but a missing or scalar
        // `models` would silently count as zero, so it is rejected here.
        let models = value.get("models").unwrap_or_else(|| {
            panic!("{} must declare `models`", path.display());
        });
        assert!(
            models.is_object() || models.is_array(),
            "{} `models` must be an object or array, found {}",
            path.display(),
            models
        );
    }
}

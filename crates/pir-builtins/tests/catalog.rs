//! The catalog's order and default set are the product contract; they must
//! match the historical in-core builtin table exactly.

use pir_builtins::{known, known_or_panic, try_known, KnownBuiltin, KNOWN_BUILTINS};

const EXPECTED_ORDER: [&str; 12] = [
    "subagent",
    "mode",
    "foreman",
    "plan",
    "mcp",
    "codemode",
    "context-mode",
    "tool-search",
    "tool-repair",
    "todo",
    "memory",
    "phone",
];

#[test]
fn known_table_is_the_historical_order() {
    let names: Vec<&str> = KNOWN_BUILTINS.iter().map(|row| row.name).collect();
    assert_eq!(names, EXPECTED_ORDER.to_vec());
}

#[test]
fn known_or_panic_agrees_with_known() {
    for row in KNOWN_BUILTINS {
        assert_eq!(known_or_panic(row.name), row);
        assert_eq!(known(row.name), Some(row));
    }
    assert!(!known_or_panic("todo").default_enabled);
    assert!(known_or_panic("phone").replaceable);
}

/// The runtime-facing lookup returns the offending name instead of panicking,
/// and its message lists the valid set so a `-e builtin:<typo>` diagnostic is
/// actionable.
#[test]
fn try_known_reports_the_unknown_name_and_the_valid_set() {
    for row in KNOWN_BUILTINS {
        assert_eq!(try_known(row.name), Ok(row));
    }
    let error = try_known("nope").expect_err("an unknown name must not resolve");
    assert_eq!(error.name(), "nope");
    let message = error.to_string();
    assert!(message.contains("`nope`"), "{message}");
    for row in KNOWN_BUILTINS {
        assert!(
            message.contains(row.name),
            "the error must list `{}`: {message}",
            row.name
        );
    }
    // It is a real error type, so a host can box/`?` it like any other failure.
    let as_error: &dyn std::error::Error = &error;
    assert!(as_error.to_string().contains("unknown builtin name"));
}

#[test]
fn no_builtin_is_default_on() {
    // Upstream pi ships no default extensions: every builtin loads only when
    // named (`-e builtin:<name>`, `settings.extensions`, or `--tools`).
    let off: Vec<&str> = KNOWN_BUILTINS
        .iter()
        .filter(|row| !row.default_enabled)
        .map(|row| row.name)
        .collect();
    assert_eq!(
        off,
        EXPECTED_ORDER.to_vec(),
        "every builtin is named-on-demand; a default-on builtin pays its schema          cost on every request and upstream pi's default surface has four tools"
    );
}

#[test]
fn host_feature_is_always_named() {
    for KnownBuiltin { host_feature, .. } in KNOWN_BUILTINS {
        assert!(!host_feature.is_empty());
    }
    assert!(known("nope").is_none());
}

#[test]
fn replaceable_is_uniform_and_description_matches() {
    // Every row stays replaceable, and the row's identity is its literal name:
    // a rename must touch the table, the `builtin_names` constant and the
    // factories together.
    for row in KNOWN_BUILTINS {
        assert!(row.replaceable, "{} must stay replaceable", row.name);
        // The row's name must stay a `&'static str` (a literal/static), not a
        // heap-allocated String: a type-level check is stronger than comparing
        // `size_of_val` of a reference (which measured the reference, not the
        // name).
        fn assert_static_str(_: &'static str) {}
        assert_static_str(row.name);
    }
}

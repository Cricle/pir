//! The catalog's order, default set and feature mapping are the product
//! contract; they must match the historical in-core builtin table exactly.

use pir_builtins::*;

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
fn catalog_order_is_stable() {
    assert_eq!(names(), EXPECTED_ORDER.to_vec());
}

#[test]
fn descriptors_are_a_projection_of_the_known_table() {
    for entry in descriptors() {
        let row = known(entry.name).expect("every descriptor has a known row");
        assert_eq!(entry.feature, row.host_feature, "{}", entry.name);
        assert_eq!(entry.default_enabled, row.default_enabled, "{}", entry.name);
        assert_eq!(entry.replaceable, row.replaceable, "{}", entry.name);
        assert!(entry.replaceable, "{} must stay replaceable", entry.name);
    }
    // ... and nothing in the table is silently missing from a full build.
    assert_eq!(
        names(),
        EXPECTED_ORDER.to_vec(),
        "full build projects every row"
    );
}

#[test]
fn known_or_panic_agrees_with_known() {
    for row in KNOWN_BUILTINS {
        assert_eq!(known_or_panic(row.name), row);
        assert_eq!(known(row.name), Some(row));
    }
    assert_eq!(known_or_panic("todo").default_enabled, true);
    assert_eq!(known_or_panic("phone").replaceable, true);
}

#[test]
fn only_the_mode_plugins_and_todo_are_default_on() {
    let defaults = default_names();
    assert_eq!(
        defaults,
        vec!["subagent", "mode", "foreman", "plan", "todo"]
    );
    let off: Vec<&str> = KNOWN_BUILTINS
        .iter()
        .filter(|row| !row.default_enabled)
        .map(|row| row.name)
        .collect();
    assert_eq!(
        off,
        vec![
            "mcp",
            "codemode",
            "context-mode",
            "tool-search",
            "tool-repair",
            "memory",
            "phone"
        ],
        "the default plan is deliberately small: a builtin turns default-on only \
         when a measurement justifies its schema cost on every request"
    );
}

#[test]
fn every_descriptor_instantiates_with_its_builtin_identity() {
    for entry in descriptors() {
        let plugin = (entry.factory)();
        assert_eq!(plugin.info().path, format!("builtin:{}", entry.name));
    }
}

#[test]
fn lookup_and_instantiate_agree() {
    for name in names() {
        assert!(descriptor(name).is_some(), "{name}");
        assert!(instantiate(name).is_some(), "{name}");
    }
    assert!(descriptor("nope").is_none());
    assert!(instantiate("nope").is_none());
    assert!(known("nope").is_none());
}

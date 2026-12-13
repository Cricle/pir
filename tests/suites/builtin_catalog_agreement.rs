//! The engine's builtin factory table and the `pir-builtins` catalog must
//! describe the same builtins, with the same flags.
//!
//! `pir-builtins` owns the metadata (order, default-enable, replaceable, host
//! feature) for every builtin; `pir-core` owns the concrete factories and
//! their per-session `rewire` hooks. The factory table reads its flags from
//! `KNOWN_BUILTINS` through `builtin_def`, so a row added to one and not the
//! other is a compile error or a silent product change. These tests pin the
//! remaining runtime invariants: the name sets agree and the order comes from
//! the catalog.

use std::collections::BTreeSet;

use pir::plugins::builtin::{
    builtin_extension_def, builtin_names, BUILTIN_EXTENSION_FACTORIES, KNOWN_BUILTINS,
};
use pir::plugins::plugin_api::builtin_names as builtin;
use pir::plugins::plugin_api::{is_builtin_path, BuiltinPlugin};
use pir::plugins::AgentPlugin;

#[test]
fn factory_table_and_known_table_list_the_same_names() {
    let factories: BTreeSet<&str> = BUILTIN_EXTENSION_FACTORIES
        .iter()
        .map(|def| def.name)
        .collect();
    let known: BTreeSet<&str> = KNOWN_BUILTINS.iter().map(|row| row.name).collect();
    assert_eq!(
        factories, known,
        "pir-core's factory table and pir-builtins::KNOWN_BUILTINS must list the same builtins"
    );
    assert_eq!(
        BUILTIN_EXTENSION_FACTORIES.len(),
        KNOWN_BUILTINS.len(),
        "neither table may repeat a name"
    );
}

#[test]
fn factory_table_reads_its_flags_from_the_catalog() {
    for def in BUILTIN_EXTENSION_FACTORIES {
        let row = KNOWN_BUILTINS
            .iter()
            .find(|row| row.name == def.name)
            .unwrap_or_else(|| panic!("{} has no known row", def.name));
        assert_eq!(
            def.default_enabled, row.default_enabled,
            "{} default_enabled disagrees between the factory table and the catalog",
            def.name
        );
        assert_eq!(
            def.replaceable, row.replaceable,
            "{} replaceable disagrees between the factory table and the catalog",
            def.name
        );
    }
}

#[test]
fn builtin_names_follow_the_catalog_order() {
    let expected: Vec<&str> = KNOWN_BUILTINS
        .iter()
        .map(|row| row.name)
        .filter(|name| builtin_extension_def(name).is_some())
        .collect();
    assert_eq!(
        builtin_names(),
        expected,
        "builtin_names must be the compiled-in projection of KNOWN_BUILTINS, in catalog order"
    );
}

#[test]
fn default_plan_flags_match_the_catalog() {
    // `default_builtin_paths` reads `KNOWN_BUILTINS`, so this is the
    // engine-side half of the same contract the crate-level catalog test pins.
    let default_on: BTreeSet<&str> = KNOWN_BUILTINS
        .iter()
        .filter(|row| row.default_enabled)
        .filter(|row| builtin_extension_def(row.name).is_some())
        .map(|row| row.name)
        .collect();
    assert_eq!(
        default_on,
        BTreeSet::from([
            builtin::SUBAGENT,
            builtin::MODE,
            builtin::FOREMAN,
            builtin::PLAN,
            builtin::TODO,
        ]),
        "the default plan is todo, subagent, mode and its two mode plugins: every \
         other builtin must be named by a flag, a setting or a tool selection, \
         because its schema is paid for on every request"
    );
}

#[test]
fn every_factory_entry_resolves_by_name() {
    for def in BUILTIN_EXTENSION_FACTORIES {
        let resolved = builtin_extension_def(def.name)
            .unwrap_or_else(|| panic!("{} does not resolve from the active catalog", def.name));
        assert_eq!(resolved.name, def.name);
    }
    assert!(builtin_names().contains(&builtin::MCP));
}

#[test]
fn plugin_shell_names_match_the_protocol_and_catalog() {
    // The two distinct shell shapes (core-owned and protocol-crate-owned)
    // must resolve through the same identity helper.
    let shell_names = [
        (
            builtin::TOOL_SEARCH,
            pir::plugins::builtin::builtin_plugin_info(builtin::TOOL_SEARCH),
        ),
        (
            builtin::TOOL_REPAIR,
            pir::plugins::builtin::builtin_plugin_info(builtin::TOOL_REPAIR),
        ),
    ];
    for (name, info) in &shell_names {
        assert_eq!(info.name, *name);
        assert_eq!(info.path, format!("builtin:{name}"));
        assert!(is_builtin_path(&info.path));
        assert!(info.replaceable);
        assert!(
            KNOWN_BUILTINS.iter().any(|row| row.name == info.name),
            "{} has no catalog row",
            info.name
        );
    }

    assert_eq!(
        pir::plugins::builtin::foreman::PLUGIN_NAME,
        builtin::FOREMAN
    );
    assert_eq!(pir::plugins::builtin::plan::PLUGIN_NAME, builtin::PLAN);
}

#[test]
fn builtin_name_constants_are_the_catalog_names() {
    assert_eq!(
        [
            builtin::SUBAGENT,
            builtin::MODE,
            builtin::FOREMAN,
            builtin::PLAN,
            builtin::MCP,
            builtin::CODEMODE,
            builtin::CONTEXT_MODE,
            builtin::TOOL_SEARCH,
            builtin::TOOL_REPAIR,
            builtin::TODO,
            builtin::MEMORY,
            builtin::PHONE,
        ],
        [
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
        ],
        "the protocol name table must stay a literal golden: it is the shared \
         identity used by the catalog, factories, loader and plugin shells"
    );
    for name in builtin_names() {
        assert!(
            [
                builtin::SUBAGENT,
                builtin::MODE,
                builtin::FOREMAN,
                builtin::PLAN,
                builtin::MCP,
                builtin::CODEMODE,
                builtin::CONTEXT_MODE,
                builtin::TOOL_SEARCH,
                builtin::TOOL_REPAIR,
                builtin::TODO,
                builtin::MEMORY,
                builtin::PHONE,
            ]
            .contains(&name),
            "{name} has no protocol constant"
        );
    }
}

#[test]
fn ctx_tool_name_table_is_an_eleven_name_identity() {
    assert_eq!(
        pir::plugins::plugin_api::CTX_TOOL_NAMES,
        [
            "ctx_execute",
            "ctx_execute_file",
            "ctx_batch_execute",
            "ctx_batch",
            "ctx_index",
            "ctx_search",
            "ctx_resume",
            "ctx_fetch_and_index",
            "ctx_stats",
            "ctx_purge",
            "ctx_doctor",
        ],
        "the shared `ctx_*` table is a model-visible identity; adding, removing \
         or reordering it changes every consumer of the protocol crate"
    );
}

/// The enabled name set is identical on both sides (order is pinned by
/// `builtin_names_follow_the_catalog_order`; this one catches a name that is
/// listed in only one table).
///
/// The catalog side is filtered by *instantiability*, not by the engine's own
/// factory lookup — filtering by the table under test would make the assertion
/// true by construction.
#[test]
fn name_sets_are_identical() {
    let engine: BTreeSet<&str> = builtin_names().into_iter().collect();
    let catalog: BTreeSet<&str> = pir::plugins::builtin::KNOWN_BUILTINS
        .iter()
        .map(|row| row.name)
        .filter(|name| pir::plugins::instantiate_builtin(name).is_some())
        .collect();
    assert_eq!(engine, catalog);
}

/// `--tools <name>` for a non-default builtin must bring that builtin with it,
/// or the declared surface silently loses the tool the user asked for.
///
/// `memory` is the case this can regress on: it is not default-on, and the tool
/// it registers is named `memory`, which is not a core tool name. The mapping
/// therefore has to name it explicitly.
#[test]
fn an_explicit_memory_tool_selection_brings_its_builtin() {
    let paths =
        pir::coding_agent::tool_selection::builtin_paths_for_selected_tools(&["memory".to_owned()]);
    assert_eq!(
        paths,
        vec![std::path::PathBuf::from("builtin:memory")],
        "`--tools memory` must enable `builtin:memory`: the tool is registered by that builtin \
         only, and the builtin is not on the default plan"
    );
}

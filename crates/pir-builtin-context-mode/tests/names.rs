//! The context-mode tool names are pinned by NAME, not by their position in
//! the shared table: inserting or reordering a `CTX_TOOL_NAMES` row must fail
//! the build (the `const fn` lookup panics) instead of silently re-pointing
//! `CTX_BATCH_TOOL_NAME` / `CTX_FETCH_AND_INDEX_TOOL_NAME` at another tool.

#[test]
fn ctx_tool_names_are_pinned_by_name_not_position() {
    assert_eq!(
        pir_builtin_context_mode::CTX_BATCH_TOOL_NAME,
        "ctx_batch"
    );
    assert_eq!(
        pir_builtin_context_mode::CTX_FETCH_AND_INDEX_TOOL_NAME,
        "ctx_fetch_and_index"
    );
    for name in [
        pir_builtin_context_mode::CTX_BATCH_TOOL_NAME,
        pir_builtin_context_mode::CTX_FETCH_AND_INDEX_TOOL_NAME,
    ] {
        assert!(
            pir_plugin_api::CTX_TOOL_NAMES.contains(&name),
            "{name} must come from the shared table"
        );
    }
    // The table order is not part of the contract, but the names must stay
    // distinct rows.
    assert_ne!(
        pir_builtin_context_mode::CTX_BATCH_TOOL_NAME,
        pir_builtin_context_mode::CTX_FETCH_AND_INDEX_TOOL_NAME
    );
}

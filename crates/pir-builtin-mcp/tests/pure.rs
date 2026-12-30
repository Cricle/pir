use pir_builtin_mcp::*;

#[test]
fn tool_names_use_the_double_underscore_namespace() {
    // `mcpNamespace` and `createMcpToolName` share ONE sanitizer (everything
    // outside `[A-Za-z0-9_]` becomes `_`) and preserve case.
    assert_eq!(mcp_namespace("my-server"), "mcp__my_server");
    assert_eq!(mcp_namespace("App"), "mcp__App");
    assert_eq!(plain_tool_name("App", "read"), "mcp__App__read");
    assert_eq!(plain_tool_name("my server", "x y"), "mcp__my_server__x_y");
    assert_eq!(plain_tool_name("a-b", "c.d"), "mcp__a_b__c_d");
    assert_eq!(
        (MCP_TOOL_PREFIX, MCP_NAME_SEPARATOR),
        ("mcp__", "__"),
        "the prefix and separator are the two wire constants"
    );
    assert!(is_mcp_tool_name("mcp__a__b"));
    assert!(!is_mcp_tool_name("read"));
}

#[test]
fn namespace_is_a_prefix_of_the_registered_tool_name() {
    // A server name with a dot/space must not lose exposure attribution: the
    // namespace has to be the exact prefix the registered names carry.
    let namespace = mcp_namespace("my.server name");
    assert_eq!(namespace, "mcp__my_server_name");
    let name = plain_tool_name("my.server name", "do.it");
    assert_eq!(name, "mcp__my_server_name__do_it");
    assert!(
        name.starts_with(&namespace),
        "{name} must start with {namespace}"
    );
    // The `-`/`_` and `.`/`_` collisions are caught by the registry's
    // namespace-collision check, which compares namespaces exactly.
    assert_eq!(mcp_namespace("a.b"), mcp_namespace("a_b"));
}

#[test]
fn plugin_identity() {}

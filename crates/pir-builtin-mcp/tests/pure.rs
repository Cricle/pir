use pir_builtin_mcp::*;
use pir_plugin_api::BuiltinPlugin;

#[test]
fn tool_names_use_the_double_underscore_namespace() {
    // `mcpNamespace` rewrites `-` only and preserves case; the plain tool name
    // sanitizes every other character (upstream `createMcpToolName`).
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
fn plugin_identity() {
    assert_eq!(McpPlugin::new().info().path, "builtin:mcp");
}
